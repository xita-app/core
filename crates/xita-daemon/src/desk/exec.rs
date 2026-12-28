//! 보고함 세션·처리 실행기.
//!
//! - 대화로 묻기: 제품 저장소(없으면 workspace)에서 세션을 열고 논의 첫 턴을 뒤에서 돌린다.
//! - 즉시 처리: 제품마다 한 줄(제품 없는 제안은 공용 한 줄), 한 줄에 한 번에 하나. 차례가 오면 queued → processing,
//!   세션(논의 세션이 있으면 이어서)에서 무인 처리 턴을 돌리고 마지막 답을 보고로 남긴다 (reported).
//! - 턴은 `crate::start_turn` 으로 띄워 다른 화면이 그 세션을 열면 지켜보기·찍어 둔 화면·취소가 그대로 된다.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use futures::future::BoxFuture;
use serde_json::{Value, json};
use xita_harness::permissions::Mode;
use xita_loop::Cancel;

use super::check;
use super::{Desk, Entry, STOPPED_TEXT, Step, apply, attach_session, load, now, update};
use crate::portfolio::{activity, deploy, listing, repo};
use crate::{Live, Open, Shared, TurnEnd};

/// 보고함이 띄운 턴의 `origin` (지켜보는 화면이 누가 보낸 턴인지 안다)
const ORIGIN: &str = "desk";

/// 처리 하나의 결과
#[derive(Debug, Clone)]
pub struct Outcome {
    pub ok: bool,
    pub text: String,
    pub session: Option<String>,
}

/// 처리 하나 (조언 id, 시작할 때의 결정, 멈춤 손잡이)
pub type Job = Arc<dyn Fn(String, Entry, Cancel) -> BoxFuture<'static, Outcome> + Send + Sync>;

/// 처리 줄. 데몬 하나에 하나 (`super::executor`), 테스트는 가짜 처리로 따로 만든다
pub struct Exec {
    root: PathBuf,
    job: Job,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// 줄 이름 → 기다리는 조언 id
    lanes: HashMap<String, VecDeque<String>>,
    /// 일꾼이 도는 줄
    busy: HashSet<String>,
    /// 조언 id → (번호, 멈춤 손잡이). 맡길 때 만들고 끝나면 지운다
    tokens: HashMap<String, (u64, Cancel)>,
    next: u64,
}

/// 줄 이름: 제품 id, 제품 없는 제안은 공용 줄(빈 이름)
pub fn lane(item: &Value) -> String {
    item["product"].as_str().unwrap_or_default().to_string()
}

impl Exec {
    pub fn new(root: PathBuf, job: Job) -> Arc<Self> {
        Arc::new(Self { root, job, inner: Mutex::new(Inner::default()) })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 줄에 넣는다 (desk.json 은 이미 queued). 그 줄에 일꾼이 없으면 띄운다
    pub fn enqueue(self: &Arc<Self>, lane: &str, id: &str) {
        let start = {
            let mut g = self.lock();
            g.next += 1;
            let n = g.next;
            g.tokens.insert(id.to_string(), (n, Cancel::default()));
            let q = g.lanes.entry(lane.to_string()).or_default();
            if !q.iter().any(|x| x == id) {
                q.push_back(id.to_string());
            }
            g.busy.insert(lane.to_string())
        };
        if start {
            let me = self.clone();
            let lane = lane.to_string();
            tokio::spawn(async move { me.worker(lane).await });
        }
    }

    /// 줄에서 빼고, 돌고 있으면 멈춘다 (desk.json 은 부른 쪽이 이미 바꿨다)
    pub fn cancel(&self, id: &str) {
        let mut g = self.lock();
        for q in g.lanes.values_mut() {
            q.retain(|x| x != id);
        }
        if let Some((_, c)) = g.tokens.remove(id) {
            c.cancel();
        }
    }

    /// 한 줄의 일꾼: 비면 끝난다 (빈 줄 확인과 끝내기를 같은 잠금 안에서 해 넣은 것을 놓치지 않는다)
    async fn worker(self: Arc<Self>, lane: String) {
        loop {
            let next = {
                let mut g = self.lock();
                match g.lanes.get_mut(&lane).and_then(VecDeque::pop_front) {
                    Some(id) => {
                        let tok = g.tokens.get(&id).cloned();
                        Some((id, tok))
                    }
                    None => {
                        g.lanes.remove(&lane);
                        g.busy.remove(&lane);
                        None
                    }
                }
            };
            let Some((id, tok)) = next else { return };
            let (n, cancel) = tok.unwrap_or_default();
            self.run_one(&id, cancel).await;
            let mut g = self.lock();
            if g.tokens.get(&id).is_some_and(|(m, _)| *m == n) {
                g.tokens.remove(&id);
            }
        }
    }

    /* 즉시 처리 하나 (새)
     * 변경 전 정책: 없음 (새 기능).
     * 변경 후 정책: 아직 queued 일 때만 processing 으로 바꾸고(같은 잠금 안에서 확인), 처리를 돌린다. 끝나면 여전히 processing
     *   일 때만 reported(마지막 답, 정상 종료 여부)로 바꾼다. 소유자가 먼저 멈췄으면(이미 reported) 보고는 그대로 둔다.
     *   처리가 패닉해도 reported(ok:false, 오류 문구)로 남긴다.
     * 변경 이유: 보고함 즉시 처리 (소유자 2026-11-13).
     * 영향 범위: desk.json 의 그 제안 하나.
     */
    async fn run_one(&self, id: &str, cancel: Cancel) {
        let started = update(&self.root, |d| {
            if d.advice.get(id).is_none_or(|e| e.status != "queued") {
                return Ok(None);
            }
            // 같은 제품에서 함께 맡긴 제안을 이 처리 하나로 모은다
            xita_domain::desk::gather(d, id);
            apply(d, id, None, Step::Processing, "xita", &now())?;
            Ok(d.advice.get(id).cloned())
        });
        let Ok(Some(entry)) = started else { return };
        let fut = (self.job)(id.to_string(), entry, cancel.clone());
        let out = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(fut)).await.unwrap_or_else(|p| {
            Outcome { ok: false, text: format!("xita bug: {}", xita_loop::panic_text(p.as_ref())), session: None }
        });
        let ok = out.ok && !cancel.is_cancelled();
        let text = if !out.text.trim().is_empty() {
            out.text
        } else if ok {
            "처리는 끝났지만 보고 문구가 없습니다.".to_string()
        } else {
            "처리가 끝나지 못했습니다 (오류 문구 없음).".to_string()
        };
        let session = out.session;
        let res = update(&self.root, |d| {
            let status = d.advice.get(id).map(|e| e.status.clone());
            match status.as_deref() {
                Some("processing") => {
                    // 성공했고 소유자가 정할 것이 없으면 확인을 요구하지 않고 스스로 닫는다 (xita_domain::desk::needs_owner)
                    let quiet = ok && !xita_domain::desk::needs_owner(&text);
                    apply(d, id, None, Step::Finish { ok, text, session }, "xita", &now())?;
                    if quiet {
                        apply(d, id, None, Step::Done, "xita", &now())?;
                    }
                }
                // 소유자가 먼저 멈췄다: 보고는 그대로, 세션만 채운다
                Some(_) => {
                    if let Some(e) = d.advice.get_mut(id)
                        && e.session.is_none()
                    {
                        e.session = session;
                    }
                }
                None => {}
            }
            Ok(())
        });
        if let Err(e) = res {
            eprintln!("xitad desk: {}", e.message);
        }
    }
}

// ---- 세션과 턴 -------------------------------------------------------------------

/// 제안이 가리키는 제품과 작업 폴더
struct Context {
    product: Option<String>,
    name: Option<String>,
    repo: Option<PathBuf>,
    cwd: PathBuf,
}

fn context(st: &Shared, item: &Value) -> Context {
    let product = item["product"].as_str().filter(|p| !p.is_empty()).map(str::to_string);
    let doc = product.as_deref().and_then(|p| st.ws.read("product", p).ok().flatten());
    let name = doc.as_ref().and_then(|d| d.get_str("name")).map(str::to_string);
    let repo = doc
        .as_ref()
        .and_then(|d| d.get_str("repo_path"))
        .map(crate::portfolio::repo::expand)
        .filter(|p| p.is_absolute() && p.is_dir());
    let cwd = repo.clone().unwrap_or_else(|| st.ws.root().to_path_buf());
    Context { product, name, repo, cwd }
}

fn api_msg(e: (axum::http::StatusCode, axum::Json<Value>)) -> String {
    e.1.0["error"].as_str().map_or_else(|| e.0.to_string(), str::to_string)
}

/// 보고함이 쥔 세션: 화면이 닫아도(close) 턴 도중에 거둬지지 않게
fn hold(l: &Live) {
    l.holders.fetch_add(1, Ordering::SeqCst);
}

fn release(l: &Live) {
    let _ = l.holders.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| Some(n.saturating_sub(1)));
}

/* 보고함 세션 거두기 (새)
 * 변경 전 정책: 없음 (새 기능). 화면이 열지 않은 세션은 데몬이 끝날 때까지 메모리에 남는다.
 * 변경 후 정책: 보고함 턴이 끝났을 때 그 세션을 쥔 화면이 없고(holders 0) 도는 턴도 없으면 `close` 와 같이 열린 목록에서 빼고
 *   그 세션의 백그라운드 job 을 끝낸다. 로그는 남아 화면이 열면 다시 열린다. 화면이 쥐고 있으면 그 화면의 close 가 거둔다.
 * 변경 이유: 처리·논의를 여러 번 맡겨도 Runner·job 이 쌓이지 않게 (소유자 2026-11-13).
 * 영향 범위: 보고함이 띄운 턴이 끝난 세션 하나.
 */
fn reap(st: &Shared, sid: &str, live: &Arc<Live>) {
    let gone = {
        let mut map = st.live.lock().unwrap_or_else(PoisonError::into_inner);
        let idle = live.holders.load(Ordering::SeqCst) == 0
            && live.cancel.lock().unwrap_or_else(PoisonError::into_inner).is_none();
        let same = map.get(sid).is_some_and(|l| Arc::ptr_eq(l, live));
        if idle && same {
            map.remove(sid);
        }
        idle && same
    };
    if gone && let Ok(r) = live.runner.try_lock() {
        r.bench.jobs.kill_all();
        r.bench.tasks.kill_all();
    }
}

fn kind_label(kind: &str) -> &str {
    match kind {
        "revenue" => "수익 개선",
        "marketing" => "마케팅",
        "store" => "스토어 최적화",
        "pricing" => "가격·유료화",
        "feature" => "기능 제안",
        "error" => "오류 개선",
        "release" => "출시·배포",
        "work" => "진행 관리",
        other => other,
    }
}

fn impact_label(impact: &str) -> &str {
    match impact {
        "high" => "높음",
        "medium" => "중간",
        "low" => "낮음",
        other => other,
    }
}

/// 프롬프트 공통 부분: 보고함 카드 ID·제품·저장소·종류·영향·근거·할 일
fn facts(id: Option<&str>, product: Option<&str>, name: Option<&str>, repo: Option<&str>, item: &Value) -> String {
    let s = |k: &str| item[k].as_str().unwrap_or_default().trim().to_string();
    let product = match (product, name) {
        (Some(p), Some(n)) => format!("{n} ({p})"),
        (Some(p), None) => p.to_string(),
        (None, _) => "없음 (포트폴리오 전체)".to_string(),
    };
    let repo = repo.map_or_else(|| "없음 (XITA workspace 에서 일함)".to_string(), str::to_string);
    let or_none = |v: String| if v.is_empty() { "(없음)".to_string() } else { v };
    let card_id = id
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .or_else(|| item["id"].as_str().map(str::trim).filter(|x| !x.is_empty()));
    let mut id_line = card_id.map(|i| format!("- 보고함 카드 ID: {i}\n")).unwrap_or_default();
    // 자동 조사 제안은 할 일이 이미 있다 — 같은 할 일을 또 만들지 않게 알려 준다
    if let Some(c) = item["change"].as_str().filter(|c| !c.is_empty()) {
        id_line.push_str(&format!("- 이미 기록된 항목 ID: {c} (새로 만들지 말고 이것을 쓰세요)\n"));
    }
    if !s("expected").is_empty() {
        id_line.push_str(&format!("- 기대 효과: {} (볼 지표: {})\n", s("expected"), or_none(s("metric"))));
    }
    format!(
        "{id_line}- 제품: {product}\n- 저장소: {repo}\n- 종류: {} · 영향: {}\n- 근거(why): {}\n- 제안한 할 일(action): {}",
        kind_label(&s("kind")),
        impact_label(&s("impact")),
        or_none(s("why")),
        or_none(s("action")),
    )
}

/* 논의 프롬프트 보고함 연동 (변경, 2026-12-20)
 * 변경 전 정책: 논의 첫 턴 프롬프트에 보고함 카드 ID 와 정리 도구가 없었고, 사용자 의견(message)이 있어도
 *   늘 "아직 아무것도 바꾸지 마세요."가 붙어 즉시 실행·정리 지시와 충돌했다.
 * 변경 후 정책: 보고함 카드 ID 를 싣고 `xita_desk_act` 로 카드 상태(완료·기각·할 일·보류·즉시 처리)를
 *   함께 정리하도록 안내한다. 사용자 의견·지시가 함께 온 경우에는 "아직 아무것도 바꾸지 마세요." 를 빼고
 *   지시에 따라 바로 처리·정리할 수 있게 한다.
 * 변경 이유: 보고함 카드 논의 채팅에서 지시한 내용을 바로 처리하고 보고함 카드까지 한 번에 닫게 (소유자 2026-12-20).
 * 영향 범위: 보고함 '대화로 묻기' 첫 턴 프롬프트. */
/// 논의 첫 턴. 첫 줄이 세션 제목이 된다
pub fn discuss_prompt(
    id: Option<&str>,
    product: Option<&str>,
    name: Option<&str>,
    repo: Option<&str>,
    item: &Value,
    has_message: bool,
) -> String {
    let title = item["title"].as_str().unwrap_or_default().trim();
    let guide = if has_message {
        "사용자와 이 제안을 논의합니다. 아래 사용자 의견·지시를 우선해 따르세요. \
         바로 처리·완료·기각·할 일 전환·보류·즉시 처리를 지시했으면 필요한 작업을 마친 뒤 `xita_desk_act` 로 이 보고함 카드도 함께 정리하세요."
    } else {
        "사용자와 이 제안을 논의합니다. 먼저 코드·데이터에서 근거를 확인해 이 제안이 맞는지, 하면 무엇을 어떻게 할지, \
         비용·위험, 추천(할지 말지)을 짧게 정리하세요. 아직 아무것도 바꾸지 마세요. \
         이후 대화에서 사용자가 바로 처리·완료·기각·할 일 전환·보류·즉시 처리를 지시하면 필요한 작업을 마친 뒤 `xita_desk_act` 로 이 보고함 카드도 함께 정리하세요."
    };
    format!("제안 논의: {title}\n\n{}\n\n{guide}", facts(id, product, name, repo, item))
}

/* 승인 범위와 보고 규칙 (변경, 2026-12-22)
 * 변경 전 정책: 즉시 처리는 로컬 커밋에서 멈추고 업로드·배포를 늘 '남은 일'에 적었다. 확인해 달라는 말도 남은 일에 적어,
 *   정할 것이 없는 보고까지 사람이 닫아야 했다.
 * 변경 후 정책: 소유자가 끝까지 승인한 처리(ship)는 세션이 보고 끝에 ship 블록으로 올릴 것을 적으면 데몬이 이어서 올린다.
 *   세션 안의 바깥 작업은 전처럼 막는다. 가격 변경·돈 쓰는 광고·외부 게시는 승인 범위가 아니라 초안과 함께 남은 일에 적는다.
 *   남은 일에는 소유자가 정하거나 직접 해야 하는 것만 적고, 없으면 '없음'이라 적는다(그러면 보고가 스스로 닫힌다).
 * 변경 이유: 승인한 제안이 실제로 사용자에게 닿고, 정할 것 없는 보고는 확인을 요구하지 않게 (사용자 요청 2026-12-22).
 * 영향 범위: 즉시 처리 턴의 프롬프트. ship 이 아니면 바깥 작업 범위는 전과 같다. */
/// 즉시 처리 턴. 첫 줄이 세션 제목이 된다. 논의 세션을 이으면 그 내용을 반영하라는 줄을 더한다
pub fn process_prompt(
    id: Option<&str>,
    product: Option<&str>,
    name: Option<&str>,
    repo: Option<&str>,
    item: &Value,
    continued: bool,
    ship: bool,
) -> String {
    let title = item["title"].as_str().unwrap_or_default().trim();
    let follow = if continued { "위 논의 내용을 반영해 처리하세요.\n" } else { "" };
    let outside = if ship { SHIP_RULES } else { LOCAL_RULES };
    format!(
        "제안 처리: {title}\n\n{}\n\n{follow}사용자가 이 제안을 지금 처리하라고 했습니다. 결과 보고만 받습니다. \
         필요한 조사·수정·테스트를 끝까지 하고 로컬 커밋까지 해도 됩니다. {outside}\n\
         남은 일에는 사용자가 정하거나 직접 해야만 하는 것만 적고, 없으면 '없음'이라고만 적으세요. \
         확인해 달라는 말이나 선택해도 되는 후속 작업은 적지 않습니다.\n\
         끝나면 이 형식으로 보고:\n## 결과 (한 줄)\n## 한 일\n## 바뀐 파일\n## 검증\n## 남은 일 (사용자 결정 필요)",
        facts(id, product, name, repo, item)
    )
}

/// 작업만 맡긴 처리에 주는 규칙
const LOCAL_RULES: &str =
    "푸시·배포·스토어 업로드·DB 변경·메시지 전송처럼 바깥에 영향을 주는 일은 하지 말고 남은 일에 적으세요.";

/// 끝까지 승인한 처리에 주는 규칙: 직접 올리지 않고 ship 블록으로 넘긴다
const SHIP_RULES: &str = "사용자가 커밋·푸시·스토어 반영·앱 배포까지 승인했습니다. 바꾼 파일은 커밋까지 마치고, 푸시·배포·업로드 명령은 \
    직접 실행하지 마세요. 올릴 것이 있으면 보고 맨 끝에 아래 블록 하나를 적으면 xitad 가 이어서 올립니다. \
    같은 앱의 다른 제안이 남아 있으면 모아서 한 번에 올립니다.\n\
    ```ship\n{\"push\": false, \"listing\": false, \"deploy\": false, \"notes_ko\": \"\", \"notes_en\": \"\"}\n```\n\
    push 는 저장소에 커밋을 남겼고 검증이 통과했으면 true 로 적습니다 (deploy 에는 푸시가 포함됩니다). \
    앱 이름에는 가격·무료·광고 없음·순위 같은 홍보 문구를 넣지 마세요 (Google Play 정책 위반이라 올리지 않습니다). \
    listing 은 xita_store_listing_set 으로 스토어 문구를 고쳤을 때만, deploy 는 앱 코드를 고쳐 테스트가 통과하고 \
    로컬 커밋까지 마쳤을 때만 true 로 적습니다. deploy 는 Google Play 에 올리는 Android 앱만 됩니다. 다른 앱은 push 까지만 적고 \
    배포에 필요한 일을 남은 일에 적으세요. deploy 면 출시 노트(notes_ko·notes_en)를 사용자가 읽을 말로 채우세요. \
    올릴 것이 없거나 검증이 실패했으면 블록을 적지 않습니다. 블록을 적은 뒤 추가 확인에서 올리면 안 되는 문제가 나오면 \
    모두 false 인 블록을 다시 적어 취소하세요. \
    가격·인앱 상품 변경, 돈 쓰는 광고, 계정 설정, DB 변경, 외부 사이트 게시는 승인 범위가 아닙니다. \
    바로 쓸 수 있는 완성된 초안을 만들어 남은 일에 적으세요.";

/// 묶음 프롬프트에 싣는 보고 하나의 길이 (글자)
const BUNDLE_REPORT_CHARS: usize = 3000;

/// 같은 제품의 제안 여럿을 한 번에 처리하는 턴. 작업·검증·보고·배포가 모두 한 번이다
fn batch_prompt(
    product: Option<&str>,
    name: Option<&str>,
    repo: Option<&str>,
    ids: &[String],
    d: &Desk,
    ship: bool,
) -> String {
    let mut list = String::new();
    for (n, (id, e)) in ids.iter().filter_map(|id| d.advice.get(id).map(|e| (id, e))).enumerate() {
        let title = e.item["title"].as_str().unwrap_or(id);
        list.push_str(&format!("\n### {}. {title}\n{}\n", n + 1, facts(Some(id), product, name, repo, &e.item)));
        let Some(r) = e.report.as_ref().filter(|r| !r.text.trim().is_empty()) else { continue };
        // 결론과 남은 일은 끝에 있어 뒤쪽을 남긴다
        let skip = r.text.chars().count().saturating_sub(BUNDLE_REPORT_CHARS);
        let text: String = r.text.chars().skip(skip).collect();
        let state = if r.ok { "성공" } else { "실패" };
        list.push_str(&format!("\n이전 처리 보고 ({state}):\n{}\n", text.trim()));
    }
    let (n, who) = (ids.len(), name.or(product).unwrap_or("제품"));
    let outside = if ship { SHIP_RULES } else { LOCAL_RULES };
    format!(
        "제안 처리: {who} 제안 {n}건 한 번에\n\n\
         사용자가 이 제품의 아래 제안 {n}건을 한 번에 처리하라고 했습니다. 결과 보고도 하나만 받습니다.\n\
         1. 모두 읽고 겹치거나 부딪치는 것을 정리한 뒤 한 흐름으로 작업하세요. 필요한 조사·수정·테스트를 끝까지 하고, 마지막에 모두 합친 상태로 검증하세요.\n\
         2. 이전 처리 보고가 붙은 제안은 이미 작업한 것입니다. git status·git log 로 확인해 다시 만들지 말고 빠진 것만 마저 하세요. \
         그 보고의 남은 일 중 아직 유효한 것은 이번 보고로 옮기세요.\n\
         3. 하나가 막히면 이유를 적고 나머지는 계속하세요.\n\
         4. 커밋하지 않은 변경 중 이 제안들과 관계없는 것은 커밋하거나 되돌리지 말고 남은 일에 적으세요. 커밋이 hook 에 막히면 우회하지 말고 \
         막힌 이유와 필요한 결정을 남은 일에 적으세요.\n\
         5. 이미 스토어에 제출한 빌드 뒤로 앱 코드가 바뀌지 않았거나 이미 올린 스토어 문구가 그대로면 다시 올리지 않습니다. \
         출시 노트는 아직 나가지 않은 변경을 모두 합쳐 언어마다 500자 안으로 적습니다.\n\n{outside}\n\
         남은 일에는 사용자가 정하거나 직접 해야만 하는 것만 적고, 없으면 '없음'이라고만 적으세요. \
         확인해 달라는 말이나 선택해도 되는 후속 작업은 적지 않습니다.\n\
         끝나면 이 형식으로 보고:\n## 결과 (한 줄)\n## 한 일 (제안마다 한 줄)\n## 바뀐 파일\n## 검증\n## 남은 일 (사용자 결정 필요)\n\n\
         ---\n처리할 제안\n{list}"
    )
}

/// 처리 세션이 올려 달라고 적은 것 (보고 끝의 ```ship 블록)
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Ship {
    pub push: bool,
    pub listing: bool,
    pub deploy: bool,
    pub notes_ko: String,
    pub notes_en: String,
}

/// 보고에서 마지막 ship 블록을 떼어 (블록 없는 보고, 올릴 것). 읽을 수 없는 블록은 보고에 그대로 두고 올리지 않는다
pub fn split_ship(text: &str) -> (String, Option<Ship>) {
    let (rest, s) = take_ship(text);
    (rest, s.filter(|s| s.push || s.listing || s.deploy))
}

/* 이번 처리의 답 전체에서 보고와 올릴 것 찾기 (새, 2026-12-23)
 * 변경 전 정책: 턴의 마지막 답 하나만 봤다. 보고 뒤에 확인 게이트가 '테스트를 다시 돌리라'고 말을 넣으면 그 짧은 답이 보고가 되어,
 *   앞 보고의 ship 블록을 놓치고(승인했는데 배포되지 않음) 보고 본문과 '남은 일'도 사라졌다.
 * 변경 후 정책: '남은 일' 칸이 있는 마지막 답을 보고로 쓰고, 그 뒤 마지막 답은 '추가 확인'으로 붙인다. ship 블록은 가장 나중에 적은
 *   것을 쓴다. 모두 false 인 블록은 취소로 본다.
 * 변경 이유: 승인한 제안이 빠짐없이 나가게 (사용자 요청 2026-12-23).
 * 영향 범위: 보고함 처리의 보고 글과 올릴 것. 답이 하나뿐이면 전과 같다. */
fn report_of(answers: &[String], last: &str) -> (String, Option<Ship>) {
    let has_todo = |t: &str| t.lines().any(|l| l.trim_start().starts_with('#') && l.contains("남은 일"));
    let wanted = answers
        .iter()
        .rev()
        .map(String::as_str)
        .chain([last])
        .find_map(|t| take_ship(t).1)
        .filter(|s| s.push || s.listing || s.deploy);
    let tail = take_ship(last).0;
    let text = match answers.iter().rev().find(|t| has_todo(t)) {
        Some(main) if !has_todo(last) && !tail.trim().is_empty() => {
            format!("{}\n\n## 추가 확인\n{}", take_ship(main).0, tail.trim())
        }
        Some(main) if !has_todo(last) => take_ship(main).0,
        _ => tail,
    };
    (text, wanted)
}

/// 언어 하나의 출시 노트 한도 (Google Play)
const NOTES_MAX: usize = 500;

/// 여러 제안의 올릴 것을 하나로. 출시 노트는 같은 줄을 빼고 이어 붙이며 한도를 넘는 줄은 뺀다
fn merge_ships(all: &[Ship]) -> Ship {
    let notes = |pick: fn(&Ship) -> &str| {
        let mut out: Vec<&str> = Vec::new();
        let mut len = 0;
        for l in all.iter().flat_map(|s| pick(s).lines()).map(str::trim).filter(|l| !l.is_empty()) {
            let n = l.chars().count() + usize::from(!out.is_empty());
            if !out.contains(&l) && len + n <= NOTES_MAX {
                out.push(l);
                len += n;
            }
        }
        out.join("\n")
    };
    Ship {
        push: all.iter().any(|s| s.push),
        listing: all.iter().any(|s| s.listing),
        deploy: all.iter().any(|s| s.deploy),
        notes_ko: notes(|s| &s.notes_ko),
        notes_en: notes(|s| &s.notes_en),
    }
}

/// 마지막 ship 블록을 떼어 그대로 읽는다 (모두 false 여도 돌려준다)
fn take_ship(text: &str) -> (String, Option<Ship>) {
    let Some(at) = text.rfind("```ship") else { return (text.to_string(), None) };
    let body = &text[at + "```ship".len()..];
    let Some(end) = body.find("```") else { return (text.to_string(), None) };
    let Ok(s) = serde_json::from_str::<Ship>(body[..end].trim()) else { return (text.to_string(), None) };
    let rest = format!("{}{}", text[..at].trim_end(), &body[end + 3..]);
    (rest.trim_end().to_string(), Some(s))
}

/// 저장소에 Google Play 로 올릴 Android 앱이 없는 제품 (맥 앱·웹 등). 저장소를 모르면 false
fn no_android(st: &Shared, product: &str) -> bool {
    let doc = st.ws.read("product", product).ok().flatten();
    let dir = doc.as_ref().and_then(|d| d.get_str("repo_path")).map(repo::expand).filter(|d| d.is_dir());
    dir.is_some_and(|d| !repo::components(&d).1.iter().any(|c| c.app_type == "ANDROID"))
}

/// 배포 작업이 끝날 때까지 기다린다. 멈추면 기다리기만 그만둔다 (이미 시작한 업로드는 되돌릴 수 없다)
async fn wait_job(job: &str, cancel: &Cancel) -> Result<Value, String> {
    loop {
        let Some(j) = deploy::job_json(job) else { return Err("작업 기록이 사라졌습니다".into()) };
        match j["status"].as_str() {
            Some("running") => {}
            Some("done") => return Ok(j["result"].clone()),
            _ => return Err(j["result"]["error"].as_str().unwrap_or("실패").to_string()),
        }
        tokio::select! {
            () = tokio::time::sleep(std::time::Duration::from_secs(3)) => {}
            () = cancel.cancelled() => {
                return Err("기다리기를 멈췄습니다. 이미 시작한 업로드는 계속될 수 있습니다".into());
            }
        }
    }
}

/// 배포할 앱 폴더. 커밋하지 않은 변경이 있으면 배포하지 않는다
fn release_dir(st: &Shared, product: &str) -> Result<PathBuf, String> {
    let dir = deploy::android_dir(&st.ws, product)?;
    match repo::git(&dir, &["status", "--porcelain"]) {
        Some(t) if t.trim().is_empty() => Ok(dir),
        Some(_) => Err("커밋하지 않은 변경이 있어 배포하지 않았습니다".into()),
        None => Err("저장소 상태를 읽지 못해 배포하지 않았습니다".into()),
    }
}

/* 승인한 제안 올리기 (새, 2026-12-22)
 * 변경 전 정책: 없음. 처리 결과를 스토어에 올리는 일은 늘 사람이 따로 시켜야 했다.
 * 변경 후 정책: 소유자가 끝까지 승인했고 처리 턴이 성공했으면, 세션이 적은 대로 스토어 문구(이미지는 그대로)와 프로덕션
 *   배포(심사 제출)를 차례로 올리고 결과를 기다린다. 커밋하지 않은 변경이 있으면 배포하지 않는다. 앞이 실패하면 뒤는 하지 않는다.
 *   올라가면 할 일에 `live_at` 을 적어 성적표가 그날부터 잰다. Play Console 에서 직접 제출해야 하면 남은 일로 남긴다.
 * 변경 이유: 승인 한 번으로 매출에 닿는 데까지 끝낸다 (사용자 요청 2026-12-22).
 * 영향 범위: ship 으로 맡긴 처리만. 그 제품의 Play 등록정보·프로덕션 트랙. 업로드 규칙은 deploy·listing 모듈 그대로다. */
/* 승인에 푸시 포함 (변경, 2026-12-23)
 * 변경 전 정책: 승인해도 커밋은 이 컴퓨터에만 남고, 배포가 올린 버전 번호는 커밋되지 않아 다음 승인 배포를 막았다.
 * 변경 후 정책: 버전 번호 커밋 → 푸시 → 스토어 문구 → 배포 순서로 한다. 푸시가 거절되면(원격이 앞섬 등) 뒤를 하지 않는다.
 *   강제로 밀지 않고, 원격이 없는 저장소는 건너뛴다. 푸시만 했으면 사용자에게 나간 것이 아니라 `live_at` 을 적지 않는다.
 * 변경 이유: 승인은 커밋·푸시·배포까지라는 뜻이다 (사용자 요청 2026-12-23).
 * 영향 범위: ship 으로 맡긴 처리만. 그 제품의 저장소들에서 전에 푸시하지 않은 커밋도 함께 올라간다. */
/// (성공, 보고에 붙일 글). `changes` 는 함께 나가는 할 일들
async fn ship(st: &Shared, product: &str, changes: &[&str], s: &Ship, cancel: &Cancel) -> (bool, String) {
    let (mut done, mut todo, mut failed) = (Vec::new(), Vec::new(), None);
    let mut live = false;
    // Android 앱이 없는 제품은 푸시까지만 하고, 배포가 남았다고 알린다 (실패가 아니다)
    let other = s.deploy && no_android(st, product);
    if other {
        todo.push("Android 앱이 아니라 자동 배포는 하지 않았습니다. 이 앱의 릴리스는 따로 해야 합니다");
    }
    let deploy = s.deploy && !other;
    // 배포할 수 없는 상태면 번호를 올리지 않는다. 그 이유는 아래 배포 단계가 알린다
    if deploy
        && let Ok(dir) = release_dir(st, product)
        && let Err(e) = deploy::bump_and_commit(&dir)
    {
        failed = Some(format!("버전 번호 커밋 실패: {e}"));
    }
    if (s.push || s.deploy) && failed.is_none() {
        let repos = activity::product_repos(&st.ws, product);
        if repos.is_empty() && s.push {
            failed = Some("푸시 실패: 제품 폴더에서 git 저장소를 찾지 못했습니다".to_string());
        }
        for dir in repos {
            let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if cancel.is_cancelled() {
                failed = Some("푸시 실패: 사용자가 멈췄습니다".to_string());
                break;
            }
            match activity::push(&dir).await {
                Ok(Some(0)) => {}
                Ok(Some(n)) => done.push(format!("{name}: 커밋 {n}개를 푸시했습니다")),
                Ok(None) => done.push(format!("{name}: 연결된 원격 저장소가 없어 푸시는 건너뛰었습니다")),
                Err(e) => {
                    failed = Some(format!("푸시 실패 ({name}): {e}"));
                    break;
                }
            }
        }
    }
    if s.listing && failed.is_none() {
        let o = listing::Opts { dry_run: false, no_images: true, confirmed: true };
        // 자동으로 올리는 문구라 앱 이름의 정책 위반을 먼저 거른다
        let claims = match xita_domain::listing::load(&st.ws, product) {
            Ok(l) => l.map(|(l, _)| xita_domain::listing::title_claims(&l)).unwrap_or_default(),
            Err(e) => vec![e.to_string()],
        };
        let started = if claims.is_empty() { listing::start(st, product, o, None) } else { Err(claims.join(" · ")) };
        let r = match started {
            Ok(job) => wait_job(&job, cancel).await,
            Err(e) => Err(e),
        };
        match r {
            Ok(v) => {
                live = true;
                done.push("스토어 문구를 올렸습니다 (Google 검토 뒤 반영)".to_string());
                if v["sent_for_review"] == false {
                    todo.push("Play Console 에서 스토어 문구 변경을 검토로 보내기");
                }
            }
            Err(e) => failed = Some(format!("스토어 문구 업로드 실패: {e}")),
        }
    }
    if deploy && failed.is_none() {
        // 버전 번호는 위에서 올려 커밋했다
        let o = deploy::Opts {
            track: "production".into(),
            notes: Some(s.notes_ko.clone()),
            notes_en: Some(s.notes_en.clone()),
            submit: true,
            bump: false,
            confirmed: true,
            ..Default::default()
        };
        let r = match release_dir(st, product).and_then(|_| deploy::start(st, product, o, None)) {
            Ok(job) => wait_job(&job, cancel).await,
            Err(e) => Err(e),
        };
        live |= r.is_ok();
        match r {
            Ok(v) if v["submitted"] == true => {
                done.push(format!("빌드 {} 을 프로덕션 심사에 제출했습니다", v["version_code"]));
            }
            Ok(v) => {
                done.push(format!("빌드 {} 을 프로덕션에 초안으로 올렸습니다", v["version_code"]));
                todo.push("Play Console 에서 초안을 심사에 제출하기");
            }
            Err(e) => failed = Some(format!("배포 실패: {e}")),
        }
    }
    for id in changes.iter().filter(|_| live) {
        let Ok(Some(mut d)) = st.ws.read("change", id) else { continue };
        d.set("live_at", now());
        if let Err(e) = st.ws.upsert("change", id, d) {
            eprintln!("xitad desk: {id}: {e}");
        }
    }
    let ok = failed.is_none();
    let mut text = String::from("## 내보낸 것\n");
    for l in done.iter().chain(failed.iter()) {
        text.push_str(&format!("- {l}\n"));
    }
    if !todo.is_empty() {
        text.push_str("\n## 남은 일 (스토어)\n");
        for l in &todo {
            text.push_str(&format!("- {l}\n"));
        }
    }
    (ok, text)
}

/// 보고에서 내보낸 결과가 시작하는 자리
const OUT_HEAD: &str = "\n\n## 내보낸 것";

/* 같은 제품은 모아서 한 번에 내보내기 (새, 2026-12-23)
 * 변경 전 정책: 승인한 제안마다 처리가 끝나는 대로 따로 푸시·배포했다. 같은 앱의 제안 둘을 승인하면 몇 분 사이에 빌드가 둘 제출됐다.
 * 변경 후 정책: 처리를 시작할 때 맡겨져 있던 제안은 이미 한 처리로 모여 있다(xita_domain::desk::gather). 처리 중에 같은 제품을 더
 *   승인했으면 올릴 것을 `pending` 에 적고 미뤘다가, 줄의 마지막 처리가 성공했을 때 합쳐서 한 번 내보낸다. 실패하거나 멈추면
 *   내보내지 않고 남겨, 그 제품의 다음 처리나 '다시 처리'가 성공할 때 함께 나간다.
 * 변경 이유: 한 앱의 변경을 배포 한 번으로 내보내게 (사용자 요청 2026-12-23).
 * 영향 범위: 끝까지 승인한 처리의 푸시·스토어 문구·배포 시점. 제품이 다르면 서로 기다리지 않는다. */
/// 보고에 붙일 (성공, 글). 내보내거나 알릴 것이 없으면 None
async fn hand_over(
    st: &Shared,
    product: &str,
    id: &str,
    wanted: Option<Ship>,
    cancel: &Cancel,
) -> Option<(bool, String)> {
    let root = st.ws.root().to_path_buf();
    let mine = wanted.is_some();
    if let Some(s) = wanted {
        let saved = update(&root, |d| {
            if let Some(e) = d.advice.get_mut(id) {
                e.pending = Some(json!(s));
            }
            Ok(())
        });
        if let Err(e) = saved {
            return Some((false, format!("## 내보낸 것\n- 내보낼 것을 적어 두지 못했습니다: {}\n", e.message)));
        }
    }
    let d = load(&root);
    let ready: Vec<(&String, &Entry)> = d
        .advice
        .iter()
        .filter(|(_, e)| lane(&e.item) == product && e.pending.is_some() && e.status != "deleted")
        .collect();
    let waiting = d
        .advice
        .iter()
        .filter(|(k, e)| k.as_str() != id && e.ship && e.status == "queued" && lane(&e.item) == product)
        .count();
    if ready.is_empty() || (waiting > 0 && !mine) {
        return None;
    }
    if waiting > 0 {
        let t = format!(
            "## 내보낸 것\n- 아직 내보내지 않았습니다. 같은 앱의 남은 제안 {waiting}건이 끝나면 한 번에 내보냅니다\n"
        );
        return Some((true, t));
    }
    let ships: Vec<Ship> =
        ready.iter().filter_map(|(_, e)| serde_json::from_value(e.pending.clone().unwrap_or_default()).ok()).collect();
    let changes: Vec<&str> = ready
        .iter()
        .flat_map(|(_, e)| std::iter::once(*e).chain(e.with.iter().filter_map(|m| d.advice.get(m))))
        .filter_map(|e| e.change.as_deref().or_else(|| e.item["change"].as_str()))
        .collect();
    let (ok, mut note) = ship(st, product, &changes, &merge_ships(&ships), cancel).await;
    if ready.len() > 1 {
        let titles: Vec<&str> = ready.iter().filter_map(|(_, e)| e.item["title"].as_str()).collect();
        let head = format!("## 내보낸 것\n- 제안 {}건을 모아 한 번에: {}\n", ready.len(), titles.join(" · "));
        note = note.replacen("## 내보낸 것\n", &head, 1);
    }
    if ok {
        let ids: Vec<String> = ready.iter().map(|(k, _)| (*k).clone()).collect();
        let res = update(&root, |d| {
            for k in &ids {
                let Some(e) = d.advice.get_mut(k) else { continue };
                e.pending = None;
                if k != id
                    && let Some(r) = &mut e.report
                {
                    let body = r.text.split(OUT_HEAD).next().unwrap_or_default().to_string();
                    r.text = format!("{body}\n\n{note}");
                }
            }
            Ok(())
        });
        if let Err(e) = res {
            eprintln!("xitad desk: {}", e.message);
        }
    }
    Some((ok, note))
}

fn prompt_parts(c: &Context) -> (Option<&str>, Option<&str>, Option<String>) {
    (c.product.as_deref(), c.name.as_deref(), c.repo.as_ref().map(|r| r.display().to_string()))
}

/// 논의 세션을 연다: 작업 폴더 = 제품 저장소(없으면 workspace), 권한 모드 = 설정 기본값
pub fn open_session(st: &Shared, item: &Value) -> Result<(String, Arc<Live>), String> {
    let c = context(st, item);
    let open = Open { cwd: Some(c.cwd), ..Default::default() };
    st.open(&open, true).map_err(api_msg)
}

/* 논의 첫 턴 (새)
 * 변경 전 정책: 없음 (새 기능).
 * 변경 후 정책: 연 세션에서 '제안 논의' 첫 턴을 뒤에서 돌린다 (origin "desk"). 화면이 그 세션을 열면 찍어 둔 화면·지켜보기로
 *   이어 그린다. 턴 동안 보고함이 세션을 쥐어(holders) 화면이 닫아도 턴이 끊기지 않는다. 사람이 답하는 승인은 그대로다.
 * 변경 이유: 보고함 '대화로 묻기' (소유자 2026-11-13).
 * 영향 범위: 새로 연 세션 하나의 첫 턴.
 */
/* 소유자 의견 먼저 (변경, 2026-11-27)
 * 변경 전 정책: 물어보기는 늘 정해진 분석 프롬프트로 첫 턴을 자동 실행해, 소유자가 의견을 보탤 수 없었다.
 * 변경 후 정책: 소유자가 적어 보낸 의견·지시(message)가 있으면 첫 턴 끝에 '사용자 의견·지시'로 붙여 그 뜻을 따른다.
 * 변경 이유: 그냥 확인만 시킬지, 이미 처리된 걸 정리하라고 할지 소유자가 정해서 넘겨야 한다 (소유자 2026-11-27).
 * 영향 범위: 논의 첫 턴 프롬프트. message 가 없으면 종전과 같다. */
pub fn start_discussion(st: &Shared, sid: String, live: Arc<Live>, id: &str, item: &Value, message: Option<&str>) {
    let c = context(st, item);
    let (product, name, repo) = prompt_parts(&c);
    let msg = message.map(str::trim).filter(|m| !m.is_empty());
    let mut input = discuss_prompt(Some(id), product, name, repo.as_deref(), item, msg.is_some());
    if let Some(m) = msg {
        input.push_str(&format!("\n\n## 사용자 의견·지시\n{m}\n위 의견을 우선해 따르세요."));
    }
    hold(&live);
    let st = st.clone();
    // 새 세션이라 보통 바로 잡힌다: 응답 전에 턴을 띄워 화면이 열면 도는 턴이 보이게
    let now = live.runner.clone().try_lock_owned().ok();
    let started = now.map(|g| {
        crate::start_turn_auto(st.clone(), live.clone(), g, input.clone(), Vec::new(), Some(ORIGIN.into()), None).1
    });
    tokio::spawn(async move {
        let h = match started {
            Some(h) => h,
            None => {
                let g = live.runner.clone().lock_owned().await;
                crate::start_turn_auto(st.clone(), live.clone(), g, input, Vec::new(), Some(ORIGIN.into()), None).1
            }
        };
        let _ = h.await;
        release(&live);
        reap(&st, &sid, &live);
    });
}

/// 데몬의 실제 처리 (세션·턴)
pub fn session_job(st: Shared) -> Job {
    Arc::new(move |id, entry, cancel| {
        let st = st.clone();
        Box::pin(async move { process(st, id, entry, cancel).await })
    })
}

/// 저장소를 다시 확인하는 간격과 기다리는 한도
const FOLDER_POLL: std::time::Duration = std::time::Duration::from_secs(3);
const FOLDER_WAIT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// 저장소에서 일하는 다른 작업이 끝나기를 기다려 폴더를 잡는다. 비어 있으면 바로 잡는다
async fn wait_folder(st: &Shared, dir: &std::path::Path, cancel: &Cancel) -> Result<crate::runs::FolderClaim, String> {
    let until = tokio::time::Instant::now() + FOLDER_WAIT;
    loop {
        if cancel.is_cancelled() {
            return Err(STOPPED_TEXT.into());
        }
        let busy = match crate::runs::claim_folder(st, dir, "보고함 처리") {
            Ok(claim) => return Ok(claim),
            Err(busy) => busy,
        };
        if tokio::time::Instant::now() >= until {
            return Err(format!(
                "시작하지 못했습니다. 같은 저장소에서 다른 작업({busy})이 {}분 넘게 돌고 있습니다. 그 작업이 끝난 뒤 다시 처리해 주세요.",
                FOLDER_WAIT.as_secs() / 60
            ));
        }
        tokio::select! {
            () = tokio::time::sleep(FOLDER_POLL) => {}
            () = cancel.cancelled() => {}
        }
    }
}

/// 분리 폴더에서 하는 처리에 덧붙이는 규칙
const SPLIT_RULES: &str = "\n\n지금 작업 폴더는 원래 저장소가 아니라 따로 만든 git worktree 이고 브랜치도 따로입니다. 이 폴더 안에서만 일하고, \
    합치기·푸시·브랜치 바꾸기는 하지 마세요. 합치기는 사용자가 버튼으로 합니다.";

/* 처리할 폴더 고르기 (새, 2026-12-28)
 * 변경 전 정책: 저장소에서 다른 작업이 돌면 끝날 때까지 기다렸다.
 * 변경 후 정책: 저장소가 비었으면 전처럼 거기서 한다. 쓰는 중이면 분리 폴더를 만들어 바로 시작한다. 이 제안의 안 합친 분리 폴더가
 *   있으면 거기서 잇는다. 배포까지 승인한 처리와 논의 세션을 잇는 처리는 원래 저장소에서만 하므로 차례를 기다린다. 배포까지
 *   승인했는데 안 합친 변경이 있으면, 그 변경이 빠진 채 나가지 않게 시작하지 않고 먼저 합치라고 알린다.
 * 변경 이유: 같은 제품의 작업을 섞이지 않게 동시에 하고, 배포는 원래 폴더에서만 한다 (사용자 결정 2026-12-28).
 * 영향 범위: 저장소가 겹칠 때의 보고함 처리. 분리 폴더를 만들 수 없으면(git 저장소가 아님 등) 기다린다. */
async fn folder(
    st: &Shared,
    repo: &std::path::Path,
    id: &str,
    e: &Entry,
    cancel: &Cancel,
) -> Result<(crate::runs::FolderClaim, Option<crate::worktree::Split>), String> {
    use crate::worktree;
    let mine = std::iter::once(id).chain(e.with.iter().map(String::as_str)).find_map(|i| worktree::find(&st.home, i));
    if let Some(s) = mine {
        if e.ship {
            return Err(format!(
                "시작하지 않았습니다. 이 제안의 변경이 아직 분리 폴더({})에 있어, 배포하면 빠집니다. 작업 보드에서 먼저 합친 뒤 다시 승인해 주세요.",
                s.branch
            ));
        }
        return Ok((wait_folder(st, &s.cwd, cancel).await?, Some(s)));
    }
    if let Ok(claim) = crate::runs::claim_folder(st, repo, "보고함 처리") {
        return Ok((claim, None));
    }
    if !e.ship && e.session.is_none() {
        let text = |k: &str| e.item[k].as_str().unwrap_or_default().to_string();
        let change = e.change.clone().unwrap_or_else(|| text("change"));
        let (home, dir, key, title, product) =
            (st.home.clone(), repo.to_path_buf(), id.to_string(), text("title"), text("product"));
        let made =
            tokio::task::spawn_blocking(move || worktree::create(&home, &dir, &key, title.trim(), &product, &change));
        match made.await.map_err(|e| e.to_string()).and_then(|x| x) {
            Ok(s) => {
                worktree::mark(st, &s.change, Some(&s.cwd));
                return Ok((wait_folder(st, &s.cwd, cancel).await?, Some(s)));
            }
            Err(e) => eprintln!("xitad desk: no separate folder for {id}: {e}"),
        }
    }
    Ok((wait_folder(st, repo, cancel).await?, None))
}

/* 즉시 처리 턴 (새)
 * 변경 전 정책: 없음 (새 기능).
 * 변경 후 정책: 논의 세션이 있으면 그 세션을 이어 쓰고(열리지 않으면 새로), 없으면 제품 저장소에서 새 세션(auto)을 연다.
 *   그 세션의 턴이 이미 돌고 있으면 끝날 때까지 기다린다. 턴 동안 attended=false(묻는 작업은 거절)·hands-off(바깥 작업 거절)·
 *   권한 모드 auto 로 두고, 턴이 잠금을 놓기 직전에 원래대로 되돌린다. 소유자가 멈추면 기존 cancel 과 같이 승인 대기를
 *   거절하고 턴을 취소한다.
 * 변경 이유: 보고함 '즉시 처리' — AI 가 처리하고 보고만 남긴다 (소유자 2026-11-13).
 * 영향 범위: 처리에 쓰는 세션 하나의 그 턴. 이어 쓴 논의 세션의 모드·승인 설정은 턴이 끝나면 돌아온다.
 */
async fn process(st: Shared, id: String, e: Entry, cancel: Cancel) -> Outcome {
    let root = st.ws.root().to_path_buf();
    let mut c = context(&st, &e.item);
    // 처리와 내보내기가 끝날 때까지 폴더를 잡아 둔다 (runs::claim_folder)
    let (_folder, split) = match c.repo.as_deref() {
        Some(dir) => match folder(&st, dir, &id, &e, &cancel).await {
            Ok((claim, split)) => (Some(claim), split),
            Err(text) => return Outcome { ok: false, text, session: e.session },
        },
        None => (None, None),
    };
    if let Some(s) = &split {
        c.cwd = s.cwd.clone();
        c.repo = Some(s.cwd.clone());
    }
    let cont = e.session.as_deref().and_then(|sid| {
        st.open(&Open { id: Some(sid.to_string()), cwd: Some(c.cwd.clone()), ..Default::default() }, true).ok()
    });
    let continued = cont.is_some();
    let opened = match cont {
        Some(x) => Ok(x),
        None => {
            let open = Open { cwd: Some(c.cwd.clone()), mode: Some(Mode::Auto.as_str().into()), ..Default::default() };
            st.open(&open, true)
        }
    };
    let (sid, live) = match opened {
        Ok(x) => x,
        Err(err) => {
            return Outcome {
                ok: false,
                text: format!("세션을 열지 못했습니다: {}", api_msg(err)),
                session: e.session,
            };
        }
    };
    attach_session(&root, &id, &sid);
    let (product, name, repo) = prompt_parts(&c);
    let mut input = if e.with.is_empty() {
        process_prompt(Some(&id), product, name, repo.as_deref(), &e.item, continued, e.ship)
    } else {
        let ids: Vec<String> = std::iter::once(&id).chain(&e.with).cloned().collect();
        batch_prompt(product, name, repo.as_deref(), &ids, &load(&root), e.ship)
    };
    if split.is_some() {
        input.push_str(SPLIT_RULES);
    }
    let before = match c.repo.clone() {
        Some(dir) => {
            let home = st.home.clone();
            tokio::task::spawn_blocking(move || check::before(&home, &dir)).await.ok().flatten().map(Arc::new)
        }
        None => None,
    };
    hold(&live);
    let end = hands_off_turn(&st, &live, input, ORIGIN, &cancel).await;
    // 실패한 턴의 글은 오류 문구다: 앞의 답과 섞지 않는다
    let (mut text, mut wanted) = if end.ok { report_of(&end.answers, &end.text) } else { split_ship(&end.text) };
    let mut ok = end.ok;
    let mut checked = None;
    if let (true, Some(b)) = (end.ok && !cancel.is_cancelled(), before) {
        let title = e.item["title"].as_str().unwrap_or_default().trim().to_string();
        let request = if e.with.is_empty() {
            facts(None, product, name, repo.as_deref(), &e.item)
        } else {
            let d = load(&root);
            let all = std::iter::once(&id).chain(&e.with).filter_map(|i| d.advice.get(i));
            all.map(|x| {
                let t = x.item["title"].as_str().unwrap_or_default();
                format!("### {t}\n{}\n", facts(None, product, name, repo.as_deref(), &x.item))
            })
            .collect()
        };
        checked = inspect(&st, &live, (&title, &request), &b, e.ship, (&mut text, &mut wanted), &cancel).await;
    }
    release(&live);
    reap(&st, &sid, &live);
    if let Some((v, note)) = checked {
        text = format!("{text}\n\n{note}");
        // 재현된 문제가 남은 변경은 내보내지 않는다
        if e.ship && matches!(v, check::Verdict::Fail { .. }) {
            ok = false;
            text.push_str("\n- 고치거나 그대로 둘지 정한 뒤 다시 승인해 주세요. 이번에는 내보내지 않았습니다");
        }
    }
    // 소유자가 끝까지 승인한 처리만, 턴이 성공했을 때만 올린다
    if let (true, true, Some(p)) = (e.ship, ok && !cancel.is_cancelled(), product)
        && let Some((shipped, note)) = hand_over(&st, p, &id, wanted, &cancel).await
    {
        ok = shipped;
        text = format!("{text}\n\n{note}");
    }
    if let Some(s) = split {
        let (st2, s2) = (st.clone(), s.clone());
        let empty = tokio::task::spawn_blocking(move || crate::worktree::clear_if_empty(&st2, &s2)).await;
        if !empty.unwrap_or(false) {
            text = format!(
                "{text}\n\n## 남은 일 (합치기)\n- 다른 작업이 저장소를 쓰고 있어 분리 폴더({})에서 했습니다. 작업 보드에서 합치기를 눌러야 {} 브랜치에 들어갑니다.",
                s.branch, s.into
            );
        }
    }
    Outcome { ok, text, session: Some(sid) }
}

/// 바뀐 것을 검수하고, 재현된 문제는 만든 세션에 돌려보내 고친다 (check.rs). 바뀐 것이 없으면 None.
/// 고치면 보고와 올릴 것을 새 보고로 바꾼다
async fn inspect(
    st: &Shared,
    live: &Arc<Live>,
    (title, request): (&str, &str),
    b: &Arc<check::Before>,
    ship: bool,
    (text, wanted): (&mut String, &mut Option<Ship>),
    cancel: &Cancel,
) -> Option<(check::Verdict, String)> {
    let look = |b: Arc<check::Before>| tokio::task::spawn_blocking(move || b.changed().map(|e| (e, check::mark(&b))));
    let made = {
        let r = live.runner.lock().await;
        (r.sel.provider.clone(), r.sel.model.clone())
    };
    let (mut fixed, mut touched) = (0, false);
    loop {
        let Some((e, mark)) = look(b.clone()).await.ok().flatten() else {
            // 고치면서 변경을 모두 되돌렸으면 그 사실을 남긴다
            let v = check::Verdict::Unread("지적을 고친 뒤 남은 변경이 없습니다".into());
            return (fixed > 0).then(|| (v.clone(), check::note(&v, fixed, touched)));
        };
        let v = check::review(st, title, request, b, &e, &made, cancel).await;
        let b2 = b.clone();
        let after = tokio::task::spawn_blocking(move || check::mark(&b2)).await.ok().flatten();
        touched |= after != mark;
        let check::Verdict::Fail { found, .. } = &v else {
            return Some((v.clone(), check::note(&v, fixed, touched)));
        };
        if fixed >= check::MAX_FIX || cancel.is_cancelled() {
            return Some((v.clone(), check::note(&v, fixed, touched)));
        }
        let end = hands_off_turn(st, live, check::fix_prompt(found, ship), ORIGIN, cancel).await;
        if !end.ok {
            return Some((v.clone(), check::note(&v, fixed, touched)));
        }
        fixed += 1;
        let (t, w) = report_of(&end.answers, &end.text);
        *text = t;
        // 새 보고에 ship 블록이 아예 없으면 처음에 적은 것을 쓴다 (모두 false 로 적었으면 취소)
        if w.is_some() || end.answers.iter().chain([&end.text]).any(|a| take_ship(a).1.is_some()) {
            *wanted = w;
        }
    }
}

/* 보고함 밖의 무인 턴 (새, 2026-12-24)
 * 변경 전 정책: 무인 처리 턴(auto·hands-off·attended=false, 끝나면 원복)은 보고함 즉시 처리만 띄웠다.
 * 변경 후 정책: 다른 기능도 같은 규칙으로 무인 턴을 띄운다 — 작업 폴더에서 새 세션(auto)을 열고, 연 세션 id 를 `opened` 로 먼저
 *   알린 뒤 턴을 돌리고, 끝나면 세션을 거둔다. 턴의 `origin` 은 부른 쪽이 정한다.
 *   모델·생각 깊이(`choice`)를 주면 그것으로 세션을 연다(모르는 값이면 세션을 열지 못했다고 돌려준다). 비면 xita 기본 모델.
 * 변경 이유: 마케팅 메뉴의 콘텐츠 생성이 보고함과 같은 안전 규칙(바깥 게시 금지)으로, 고른 모델로 돌게 (소유자 요청 2026-12-24).
 * 영향 범위: 새로 연 세션 하나의 그 턴. 보고함 처리 경로는 그대로다(origin "desk"). */
pub(crate) async fn unattended_turn(
    st: &Shared,
    cwd: PathBuf,
    choice: crate::Choice,
    input: String,
    origin: &str,
    cancel: &Cancel,
    opened: impl FnOnce(&str),
) -> TurnEnd {
    let open = Open { choice, cwd: Some(cwd), mode: Some(Mode::Auto.as_str().into()), ..Default::default() };
    let (sid, live) = match st.open(&open, true) {
        Ok(x) => x,
        Err(err) => {
            return TurnEnd {
                ok: false,
                text: format!("세션을 열지 못했습니다: {}", api_msg(err)),
                answers: Vec::new(),
            };
        }
    };
    opened(&sid);
    hold(&live);
    let end = hands_off_turn(st, &live, input, origin, cancel).await;
    release(&live);
    reap(st, &sid, &live);
    end
}

async fn hands_off_turn(st: &Shared, live: &Arc<Live>, input: String, origin: &str, cancel: &Cancel) -> TurnEnd {
    let stopped = || TurnEnd { ok: false, text: STOPPED_TEXT.into(), answers: Vec::new() };
    let guard = tokio::select! {
        g = live.runner.clone().lock_owned() => g,
        () = cancel.cancelled() => return stopped(),
    };
    if cancel.is_cancelled() {
        return stopped();
    }
    let a = live.approvals.clone();
    let before = (a.attended(), a.hands_off(), a.mode());
    a.set_attended(false);
    a.set_hands_off(true);
    a.set_mode(Mode::Auto);
    let back = a.clone();
    let restore = move || {
        back.set_attended(before.0);
        back.set_hands_off(before.1);
        back.set_mode(before.2);
    };
    let (_, mut handle) = crate::start_turn_auto(
        st.clone(),
        live.clone(),
        guard,
        input,
        Vec::new(),
        Some(origin.into()),
        Some(Box::new(restore)),
    );
    let res = tokio::select! {
        r = &mut handle => r,
        () = cancel.cancelled() => {
            live.approvals.deny_all();
            if let Some(c) = live.cancel.lock().unwrap_or_else(PoisonError::into_inner).clone() {
                c.cancel();
            }
            (&mut handle).await
        }
    };
    res.unwrap_or_else(|e| {
        // 턴 작업이 끝을 알리지 못하고 죽었으면 여기서 되돌린다
        a.set_attended(before.0);
        a.set_hands_off(before.1);
        a.set_mode(before.2);
        TurnEnd { ok: false, text: format!("xita bug: {e}"), answers: Vec::new() }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts_start_with_the_session_title() {
        let item = serde_json::json!({"title": "광고 위치 바꾸기", "kind": "revenue", "impact": "high", "why": "eCPM 하락", "action": "배너를 하단으로"});
        let d = discuss_prompt(Some("adv1"), Some("app"), Some("앱"), Some("/r/app"), &item, false);
        assert_eq!(d.lines().next(), Some("제안 논의: 광고 위치 바꾸기"));
        assert!(d.contains("보고함 카드 ID: adv1") && d.contains("xita_desk_act"));
        assert!(d.contains("앱 (app)") && d.contains("/r/app") && d.contains("수익 개선") && d.contains("높음"));
        assert!(d.contains("eCPM 하락") && d.contains("배너를 하단으로") && d.contains("아직 아무것도 바꾸지 마세요"));
        let d_msg = discuss_prompt(Some("adv1"), Some("app"), Some("앱"), Some("/r/app"), &item, true);
        assert!(!d_msg.contains("아직 아무것도 바꾸지 마세요"));
        assert!(d_msg.contains("xita_desk_act"));
        let p = process_prompt(Some("adv1"), None, None, None, &item, false, false);
        assert_eq!(p.lines().next(), Some("제안 처리: 광고 위치 바꾸기"));
        assert!(p.contains("없음 (포트폴리오 전체)") && p.contains("## 남은 일 (사용자 결정 필요)"));
        assert!(
            !p.contains("위 논의 내용을 반영해") && !p.contains("```ship"),
            "승인하지 않았으면 올리는 길을 알리지 않는다"
        );
        assert!(process_prompt(Some("adv1"), None, None, None, &item, true, false).contains("위 논의 내용을 반영해"));
        let s = process_prompt(Some("adv1"), None, None, None, &item, false, true);
        assert!(s.contains("```ship") && s.contains("가격·인앱 상품 변경"));
    }

    /// 올리지 못하면 실패로 보고하고, 올린 것으로 적지 않는다
    #[tokio::test]
    async fn a_failed_upload_is_reported_and_not_marked_live() {
        let root = std::env::temp_dir().join(format!("xita-ship-{}", xita_domain::store::uniq_suffix()));
        let st = Arc::new(crate::AppState {
            home: root.join("home"),
            token: "t".into(),
            ws: xita_domain::Workspace::open(&root),
            live: Default::default(),
            portfolio: Default::default(),
        });
        let mut c = xita_domain::Doc::default();
        c.set("product", "ghost");
        c.set("name", "제안");
        st.ws.upsert("change", "c1", c).unwrap();
        for (s, want) in [
            (Ship { listing: true, deploy: true, ..Ship::default() }, "스토어 문구 업로드 실패"),
            (Ship { deploy: true, ..Ship::default() }, "배포 실패"),
        ] {
            let (ok, text) = ship(&st, "ghost", &["c1"], &s, &Cancel::default()).await;
            assert!(!ok && text.contains(want), "{text}");
            assert_eq!(text.matches("실패").count(), 1, "앞이 실패하면 뒤는 하지 않는다: {text}");
        }
        assert!(st.ws.read("change", "c1").unwrap().unwrap().get_str("live_at").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 승인은 푸시까지 한다. 버전 번호를 올린 커밋도 함께 올라가고, 푸시만으로는 나간 것으로 적지 않는다
    #[tokio::test]
    async fn an_approved_change_is_pushed_before_release() {
        let root = std::env::temp_dir().join(format!("xita-ship-push-{}", xita_domain::store::uniq_suffix()));
        let (app, bare) = (root.join("app"), root.join("origin.git"));
        std::fs::create_dir_all(app.join("app")).unwrap();
        let git = |args: &[&str]| repo::git(&app, args).unwrap_or_else(|| panic!("git {args:?}"));
        std::fs::write(app.join("gradlew"), "").unwrap();
        std::fs::write(app.join("app/build.gradle"), "defaultConfig {\n  versionCode 7\n}\n").unwrap();
        git(&["init", "-q"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "one"]);
        git(&["init", "-q", "--bare", &bare.display().to_string()]);
        git(&["remote", "add", "origin", &bare.display().to_string()]);
        let st = Arc::new(crate::AppState {
            home: root.join("home"),
            token: "t".into(),
            ws: xita_domain::Workspace::open(root.join("ws")),
            live: Default::default(),
            portfolio: Default::default(),
        });
        let mut p = xita_domain::Doc::default();
        p.set("name", "앱");
        p.set("repo_path", app.display().to_string());
        st.ws.upsert("product", "app", p).unwrap();
        let mut c = xita_domain::Doc::default();
        c.set("product", "app");
        c.set("name", "제안");
        st.ws.upsert("change", "c1", c).unwrap();
        let remote = || repo::git(&bare, &["for-each-ref", "--format=%(objectname)", "refs/heads"]).unwrap();

        let push = Ship { push: true, ..Ship::default() };
        let (ok, text) = ship(&st, "app", &["c1"], &push, &Cancel::default()).await;
        assert!(ok && text.contains("커밋 1개를 푸시했습니다"), "{text}");
        assert_eq!(remote(), git(&["rev-parse", "HEAD"]));
        assert!(st.ws.read("change", "c1").unwrap().unwrap().get_str("live_at").is_none(), "아직 사용자에게 안 나갔다");

        // 배포 전 단계: 번호를 올린 커밋이 남고 작업 폴더는 깨끗하다
        assert_eq!(deploy::bump_and_commit(&app), Ok(Some(8)));
        assert_eq!(git(&["log", "-1", "--format=%s"]), "chore: versionCode 8");
        assert!(release_dir(&st, "app").is_ok(), "번호를 올려도 다음 배포가 막히지 않는다");
        ship(&st, "app", &[], &push, &Cancel::default()).await;
        assert_eq!(remote(), git(&["rev-parse", "HEAD"]));

        // 커밋하지 않은 변경이 있으면 번호도 올리지 않고 배포하지 않는다
        std::fs::write(app.join("wip.txt"), "x").unwrap();
        let deploy = Ship { deploy: true, ..Ship::default() };
        let (ok, text) = ship(&st, "app", &["c1"], &deploy, &Cancel::default()).await;
        assert!(!ok && text.contains("커밋하지 않은 변경"), "{text}");
        assert_eq!(git(&["log", "-1", "--format=%s"]), "chore: versionCode 8");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 보고 뒤에 확인 게이트가 말을 더 시켜도 앞 보고의 본문과 올릴 것을 놓치지 않는다
    #[test]
    fn a_follow_up_answer_does_not_lose_the_report_or_the_ship_block() {
        let report = "## 결과\n고침\n## 남은 일\n없음\n\n```ship\n{\"deploy\": true, \"notes_ko\": \"새 기능\"}\n```";
        let answers = ["[1/3] 코드를 본다".to_string(), report.to_string(), "테스트를 다시 돌려 통과".to_string()];
        let (text, s) = report_of(&answers, &answers[2]);
        assert!(s.is_some_and(|s| s.deploy && s.notes_ko == "새 기능"));
        assert!(text.starts_with("## 결과\n고침") && text.ends_with("## 추가 확인\n테스트를 다시 돌려 통과"), "{text}");
        assert!(!text.contains("ship") && !xita_domain::desk::needs_owner(&text), "{text}");
        // 나중에 모두 false 로 다시 적으면 취소다
        let undo = "실패\n```ship\n{\"deploy\": false}\n```".to_string();
        assert_eq!(report_of(&[report.to_string(), undo.clone()], &undo).1, None);
        // 답이 하나면 전과 같다
        assert_eq!(report_of(&[], report), split_ship(report));
    }

    #[test]
    fn merged_notes_drop_repeats_and_fit_the_limit() {
        let s = |ko: &str, listing: bool| Ship { deploy: !listing, listing, notes_ko: ko.into(), ..Ship::default() };
        let m = merge_ships(&[s("• 타일\n• 안정성", false), s("• 안정성\n• 진단", true)]);
        assert!(m.deploy && m.listing && !m.push);
        assert_eq!(m.notes_ko, "• 타일\n• 안정성\n• 진단");
        let m = merge_ships(&[s(&"가".repeat(300), false), s(&"나".repeat(300), false), s("짧은 줄", false)]);
        assert_eq!(m.notes_ko, format!("{}\n짧은 줄", "가".repeat(300)), "한도를 넘는 줄만 뺀다");
    }

    /// 처리 중에 같은 제품을 더 승인하면 미뤘다가 마지막에 한 번만 나간다
    #[tokio::test]
    async fn approvals_for_one_product_go_out_together() {
        let root = std::env::temp_dir().join(format!("xita-ship-once-{}", xita_domain::store::uniq_suffix()));
        let (app, bare) = (root.join("app"), root.join("origin.git"));
        std::fs::create_dir_all(&app).unwrap();
        // Android 앱이 없는 제품: 배포를 적어도 푸시까지만 하고 실패로 보지 않는다
        std::fs::write(app.join("Package.swift"), "").unwrap();
        let git = |args: &[&str]| repo::git(&app, args).unwrap_or_else(|| panic!("git {args:?}"));
        git(&["init", "-q"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "one"]);
        git(&["init", "-q", "--bare", &bare.display().to_string()]);
        git(&["remote", "add", "origin", &bare.display().to_string()]);
        let remote = || repo::git(&bare, &["for-each-ref", "--format=%(objectname)", "refs/heads"]).unwrap();
        let st = Arc::new(crate::AppState {
            home: root.join("home"),
            token: "t".into(),
            ws: xita_domain::Workspace::open(root.join("ws")),
            live: Default::default(),
            portfolio: Default::default(),
        });
        let mut p = xita_domain::Doc::default();
        p.set("name", "앱");
        p.set("repo_path", app.display().to_string());
        st.ws.upsert("product", "app", p).unwrap();
        let ws = st.ws.root().to_path_buf();
        let put = |id: &str, status: &str, item: Value| {
            let report = xita_domain::desk::Report { text: "## 결과\n끝".into(), ok: true, ..Default::default() };
            let e = Entry { status: status.into(), item, ship: true, report: Some(report), ..Entry::default() };
            update(&ws, |d| Ok(d.advice.insert(id.to_string(), e.clone()))).unwrap();
        };
        put("a", "processing", json!({"product": "app", "title": "가"}));
        put("b", "queued", json!({"product": "app", "title": "나"}));
        put("z", "queued", json!({"product": "other", "title": "다른 앱"}));
        let push = || Some(Ship { push: true, ..Ship::default() });
        let none = Cancel::default();

        let (ok, text) = hand_over(&st, "app", "a", push(), &none).await.unwrap();
        assert!(ok && text.contains("남은 제안 1건"), "{text}");
        assert!(remote().is_empty(), "줄이 남아 있으면 내보내지 않는다");
        update(&ws, |d| {
            d.advice.get_mut("a").unwrap().set("done", "xita", "t");
            d.advice.get_mut("b").unwrap().set("processing", "xita", "t");
            Ok(())
        })
        .unwrap();
        let deploy = Some(Ship { deploy: true, ..Ship::default() });
        let (ok, text) = hand_over(&st, "app", "b", deploy, &none).await.unwrap();
        assert!(ok && text.contains("제안 2건을 모아 한 번에: 가 · 나"), "{text}");
        assert!(text.contains("Android 앱이 아니라") && xita_domain::desk::needs_owner(&text), "{text}");
        assert_eq!(remote(), git(&["rev-parse", "HEAD"]));
        let d = load(&ws);
        assert!(d.advice.values().all(|e| e.pending.is_none()));
        assert!(d.advice["a"].report.as_ref().unwrap().text.contains("한 번에"), "먼저 끝난 보고에도 결과를 적는다");
        assert!(hand_over(&st, "app", "b", None, &none).await.is_none(), "두 번 내보내지 않는다");

        let ids = ["a".to_string(), "b".to_string()];
        let p = batch_prompt(Some("app"), Some("앱"), None, &ids, &d, true);
        assert_eq!(p.lines().next(), Some("제안 처리: 앱 제안 2건 한 번에"));
        assert!(p.contains("### 1. 가") && p.contains("### 2. 나") && p.contains("이전 처리 보고 (성공)"), "{p}");
        assert!(p.contains("```ship") && !batch_prompt(None, None, None, &ids, &d, false).contains("```ship"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ship_block_is_read_and_removed_from_the_report() {
        let text = "## 결과\n바꿈\n## 남은 일\n없음\n\n```ship\n{\"listing\": true, \"notes_ko\": \"새 문구\"}\n```\n";
        let (rest, s) = split_ship(text);
        let s = s.unwrap();
        assert!(s.listing && !s.deploy && s.notes_ko == "새 문구");
        assert!(!rest.contains("ship") && !xita_domain::desk::needs_owner(&rest));
        // 올릴 것이 없거나 읽을 수 없으면 올리지 않는다
        assert_eq!(split_ship("끝\n```ship\n{\"listing\": false}\n```").1, None);
        let bad = "끝\n```ship\n{listing}\n```";
        assert_eq!(split_ship(bad), (bad.to_string(), None));
        assert_eq!(split_ship("블록 없음").1, None);
    }
}
