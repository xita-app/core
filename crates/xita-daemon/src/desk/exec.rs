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
                Some("processing") => apply(d, id, None, Step::Finish { ok, text, session }, "xita", &now())?,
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

/// 즉시 처리 턴. 첫 줄이 세션 제목이 된다. 논의 세션을 이으면 그 내용을 반영하라는 줄을 더한다
pub fn process_prompt(
    id: Option<&str>,
    product: Option<&str>,
    name: Option<&str>,
    repo: Option<&str>,
    item: &Value,
    continued: bool,
) -> String {
    let title = item["title"].as_str().unwrap_or_default().trim();
    let follow = if continued { "위 논의 내용을 반영해 처리하세요.\n" } else { "" };
    format!(
        "제안 처리: {title}\n\n{}\n\n{follow}사용자가 이 제안을 지금 처리하라고 했습니다. 결과 보고만 받습니다. \
         필요한 조사·수정·테스트를 끝까지 하고 로컬 커밋까지 해도 됩니다. \
         푸시·배포·스토어 업로드·DB 변경·메시지 전송처럼 바깥에 영향을 주는 일은 하지 말고 남은 일에 적으세요. \
         끝나면 이 형식으로 보고:\n## 결과 (한 줄)\n## 한 일\n## 바뀐 파일\n## 검증\n## 남은 일 (사용자 결정 필요)",
        facts(id, product, name, repo, item)
    )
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
    let input = process_prompt(Some(&id), product, name, repo.as_deref(), &e.item, continued);
    hold(&live);
    let end = hands_off_turn(&st, &live, input, &cancel).await;
    release(&live);
    reap(&st, &sid, &live);
    Outcome { ok: end.ok, text: end.text, session: Some(sid) }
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
        let p = process_prompt(Some("adv1"), None, None, None, &item, false);
        assert_eq!(p.lines().next(), Some("제안 처리: 광고 위치 바꾸기"));
        assert!(p.contains("없음 (포트폴리오 전체)") && p.contains("## 남은 일 (사용자 결정 필요)"));
        assert!(!p.contains("위 논의 내용을 반영해"));
        assert!(process_prompt(Some("adv1"), None, None, None, &item, true).contains("위 논의 내용을 반영해"));
    }
}
