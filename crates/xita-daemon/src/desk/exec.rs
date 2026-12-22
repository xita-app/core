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
use serde_json::Value;
use xita_harness::permissions::Mode;
use xita_loop::Cancel;

use super::{Entry, STOPPED_TEXT, Step, apply, attach_session, now, update};
use crate::portfolio::{deploy, listing, repo};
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
    let outside = if ship {
        "사용자가 스토어 반영과 앱 배포까지 승인했습니다. 다만 푸시·배포·업로드 명령은 직접 실행하지 마세요. \
         올릴 것이 있으면 보고 맨 끝에 아래 블록 하나를 적으면 xitad 가 이어서 올립니다.\n\
         ```ship\n{\"listing\": false, \"deploy\": false, \"notes_ko\": \"\", \"notes_en\": \"\"}\n```\n\
         앱 이름에는 가격·무료·광고 없음·순위 같은 홍보 문구를 넣지 마세요 (Google Play 정책 위반이라 올리지 않습니다). \
         listing 은 xita_store_listing_set 으로 스토어 문구를 고쳤을 때만, deploy 는 앱 코드를 고쳐 테스트가 통과하고 \
         로컬 커밋까지 마쳤을 때만 true 로 적습니다. deploy 면 출시 노트(notes_ko·notes_en)를 사용자가 읽을 말로 채우세요. \
         올릴 것이 없거나 검증이 실패했으면 블록을 적지 않습니다. \
         가격·인앱 상품 변경, 돈 쓰는 광고, 계정 설정, DB 변경, 외부 사이트 게시는 승인 범위가 아닙니다. \
         바로 쓸 수 있는 완성된 초안을 만들어 남은 일에 적으세요."
    } else {
        "푸시·배포·스토어 업로드·DB 변경·메시지 전송처럼 바깥에 영향을 주는 일은 하지 말고 남은 일에 적으세요."
    };
    format!(
        "제안 처리: {title}\n\n{}\n\n{follow}사용자가 이 제안을 지금 처리하라고 했습니다. 결과 보고만 받습니다. \
         필요한 조사·수정·테스트를 끝까지 하고 로컬 커밋까지 해도 됩니다. {outside}\n\
         남은 일에는 사용자가 정하거나 직접 해야만 하는 것만 적고, 없으면 '없음'이라고만 적으세요. \
         확인해 달라는 말이나 선택해도 되는 후속 작업은 적지 않습니다.\n\
         끝나면 이 형식으로 보고:\n## 결과 (한 줄)\n## 한 일\n## 바뀐 파일\n## 검증\n## 남은 일 (사용자 결정 필요)",
        facts(id, product, name, repo, item)
    )
}

/// 처리 세션이 올려 달라고 적은 것 (보고 끝의 ```ship 블록)
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
#[serde(default)]
pub struct Ship {
    pub listing: bool,
    pub deploy: bool,
    pub notes_ko: String,
    pub notes_en: String,
}

/// 보고에서 마지막 ship 블록을 떼어 (블록 없는 보고, 올릴 것). 읽을 수 없는 블록은 보고에 그대로 두고 올리지 않는다
pub fn split_ship(text: &str) -> (String, Option<Ship>) {
    let Some(at) = text.rfind("```ship") else { return (text.to_string(), None) };
    let body = &text[at + "```ship".len()..];
    let Some(end) = body.find("```") else { return (text.to_string(), None) };
    let Ok(s) = serde_json::from_str::<Ship>(body[..end].trim()) else { return (text.to_string(), None) };
    let rest = format!("{}{}", text[..at].trim_end(), &body[end + 3..]);
    (rest.trim_end().to_string(), (s.listing || s.deploy).then_some(s))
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

/* 승인한 제안 올리기 (새, 2026-12-22)
 * 변경 전 정책: 없음. 처리 결과를 스토어에 올리는 일은 늘 사람이 따로 시켜야 했다.
 * 변경 후 정책: 소유자가 끝까지 승인했고 처리 턴이 성공했으면, 세션이 적은 대로 스토어 문구(이미지는 그대로)와 프로덕션
 *   배포(심사 제출)를 차례로 올리고 결과를 기다린다. 커밋하지 않은 변경이 있으면 배포하지 않는다. 앞이 실패하면 뒤는 하지 않는다.
 *   올라가면 할 일에 `live_at` 을 적어 성적표가 그날부터 잰다. Play Console 에서 직접 제출해야 하면 남은 일로 남긴다.
 * 변경 이유: 승인 한 번으로 매출에 닿는 데까지 끝낸다 (사용자 요청 2026-12-22).
 * 영향 범위: ship 으로 맡긴 처리만. 그 제품의 Play 등록정보·프로덕션 트랙. 업로드 규칙은 deploy·listing 모듈 그대로다. */
/// (성공, 보고에 붙일 글)
async fn ship(st: &Shared, product: &str, change: Option<&str>, s: &Ship, cancel: &Cancel) -> (bool, String) {
    let (mut done, mut todo, mut failed) = (Vec::new(), Vec::new(), None);
    if s.listing {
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
                done.push("스토어 문구를 올렸습니다 (Google 검토 뒤 반영)".to_string());
                if v["sent_for_review"] == false {
                    todo.push("Play Console 에서 스토어 문구 변경을 검토로 보내기");
                }
            }
            Err(e) => failed = Some(format!("스토어 문구 업로드 실패: {e}")),
        }
    }
    if s.deploy && failed.is_none() {
        let r = match deploy::android_dir(&st.ws, product) {
            Ok(dir) => match repo::git(&dir, &["status", "--porcelain"]) {
                Some(t) if t.trim().is_empty() => {
                    let o = deploy::Opts {
                        track: "production".into(),
                        notes: Some(s.notes_ko.clone()),
                        notes_en: Some(s.notes_en.clone()),
                        submit: true,
                        bump: true,
                        confirmed: true,
                        ..Default::default()
                    };
                    match deploy::start(st, product, o, None) {
                        Ok(job) => wait_job(&job, cancel).await,
                        Err(e) => Err(e),
                    }
                }
                Some(_) => Err("커밋하지 않은 변경이 있어 배포하지 않았습니다".into()),
                None => Err("저장소 상태를 읽지 못해 배포하지 않았습니다".into()),
            },
            Err(e) => Err(e),
        };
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
    if !done.is_empty()
        && let Some(id) = change
        && let Ok(Some(mut d)) = st.ws.read("change", id)
    {
        d.set("live_at", now());
        if let Err(e) = st.ws.upsert("change", id, d) {
            eprintln!("xitad desk: {id}: {e}");
        }
    }
    let ok = failed.is_none();
    let mut text = String::from("## 스토어 반영\n");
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
    let c = context(&st, &e.item);
    let cont = e
        .session
        .as_deref()
        .and_then(|sid| st.open(&Open { id: Some(sid.to_string()), ..Default::default() }, true).ok());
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
    let input = process_prompt(Some(&id), product, name, repo.as_deref(), &e.item, continued, e.ship);
    hold(&live);
    let end = hands_off_turn(&st, &live, input, &cancel).await;
    release(&live);
    reap(&st, &sid, &live);
    let (text, wanted) = split_ship(&end.text);
    let (mut ok, mut text) = (end.ok, text);
    // 소유자가 끝까지 승인한 처리만, 턴이 성공했을 때만 올린다
    if let (true, true, Some(s), Some(p)) = (e.ship, end.ok && !cancel.is_cancelled(), wanted, product) {
        let change = e.change.as_deref().or_else(|| e.item["change"].as_str());
        let (shipped, note) = ship(&st, p, change, &s, &cancel).await;
        ok = shipped;
        text = format!("{text}\n\n{note}");
    }
    Outcome { ok, text, session: Some(sid) }
}

async fn hands_off_turn(st: &Shared, live: &Arc<Live>, input: String, cancel: &Cancel) -> TurnEnd {
    let stopped = || TurnEnd { ok: false, text: STOPPED_TEXT.into() };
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
        Some(ORIGIN.into()),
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
        TurnEnd { ok: false, text: format!("xita bug: {e}") }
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
            let (ok, text) = ship(&st, "ghost", Some("c1"), &s, &Cancel::default()).await;
            assert!(!ok && text.contains(want), "{text}");
            assert_eq!(text.matches("실패").count(), 1, "앞이 실패하면 뒤는 하지 않는다: {text}");
        }
        assert!(st.ws.read("change", "c1").unwrap().unwrap().get_str("live_at").is_none());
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
