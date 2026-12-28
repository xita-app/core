//! `/v1/runs` — 할 일 작업 실행 (xita 데스크탑 '작업 시작').
//!
//! /* 작업 실행 (새)
//!  * 변경 전 정책: xita 데스크탑 '작업 시작'은 Terminal.app 창을 따로 열어 `xita chat "/work <id>"` 를 돌렸다.
//!  *   사용자는 xita 를 떠나 터미널 창으로 가야 했고, 앱은 그 작업이 돌고 있는지 몰랐다.
//!  * 변경 후 정책: 데몬이 PTY 에서 로그인 셸로 `xita chat [-p -m -e] "/work <id>"` (다른 에이전트를 설정했으면 그 명령 줄)을 띄운다.
//!  *   xita 데스크탑은 제품 화면 '만드는 중' 할 일에서 이 터미널을 앱 안에 붙여 보고 입력한다. 앱을 닫아도 데몬이 떠 있는 한 계속 돈다.
//!  *   할 일마다 하나만 — 살아 있는 실행이 있으면 새로 띄우지 않고 그것을 돌려준다. 끝난 실행은 닫을 때까지 목록에 남는다.
//!  * 변경 이유: 사용자 포커스가 xita 를 벗어나지 않게 (소유자 요청 2026-11-02).
//!  * 영향 범위: 새 경로만. 같은 맥(loopback)에서 온 요청만 받는다 (셸 권한). xita 웹 켜기·끄기와 상관없다. */
//!
//! /* 작업 실행 이어 가기
//!  * 변경 전 정책: 실행 목록은 데몬 메모리에만 있어 데몬이 다시 뜨면(업데이트·재부팅·비정상 종료) 작업 터미널과 진행이 사라졌다.
//!  * 변경 후 정책: 실행 목록을 `$XITA_HOME/runs.json` 에 남긴다. 데몬이 뜨면 끝나지 않았던 실행을 같은 id 로 다시 띄운다.
//!  *   xita 실행은 할 일에 이어 둔 세션(`agent_session`)이 있으면 `xita chat -s <세션>` 으로 대화를 이어 "끊긴 곳부터 계속" 을 보내고,
//!  *   세션이 아직 없으면 `/work <id>` 로 다시 시작한다. 다른 에이전트 명령은 같은 명령 줄로 다시 띄운다.
//!  *   스스로 끝났거나(`/exit`·완료) 닫은 실행은 다시 띄우지 않는다.
//!  * 변경 이유: 작업 터미널은 재시작돼도 작업을 이어 가야 한다 (소유자 요청 2026-11-02).
//!  * 영향 범위: 데몬 시작 2초 뒤. 화면은 같은 id 로 다시 붙는다 (`resumed: true`). */

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use axum::extract::{ConnectInfo, Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::devtools::{self, Term};
use crate::{ApiResult, Shared, err};

/// 동시에 살아 있는 작업 실행 수
const MAX_RUNS: usize = 12;
const EFFORTS: &[&str] = &["none", "low", "medium", "high", "xhigh", "max", "ultra"];

struct Run {
    change: String,
    product: String,
    cwd: PathBuf,
    provider: String,
    model: String,
    effort: String,
    agent: String,
    /// xita 가 아닌 에이전트의 명령 줄 (비면 xita)
    command: String,
    /// 시작 때 받은 추가 지침 (이어 띄울 때 같이 나간다)
    instruction: String,
    started_ms: u64,
    /// 데몬이 다시 떠서 이어 띄운 실행
    resumed: bool,
    /// 끝난 것을 runs.json 에 적었는가
    noted_exit: bool,
    term: Arc<Term>,
}

/// runs.json 한 줄
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Saved {
    id: String,
    change: String,
    #[serde(default)]
    product: String,
    cwd: PathBuf,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    effort: String,
    #[serde(default)]
    command: String,
    /// 시작 때 받은 추가 지침 (이어 띄울 때도 같이 나간다)
    #[serde(default)]
    instruction: String,
    started_ms: u64,
    #[serde(default)]
    exited: bool,
}

fn saved_path(home: &std::path::Path) -> PathBuf {
    home.join("runs.json")
}

fn load_saved(home: &std::path::Path) -> Vec<Saved> {
    std::fs::read_to_string(saved_path(home)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// 지금 목록을 runs.json 에 쓴다 (닫은 실행은 목록에 없으니 빠진다)
fn save(home: &std::path::Path, map: &HashMap<String, Run>) {
    let rows: Vec<Saved> = map
        .iter()
        .map(|(id, r)| Saved {
            id: id.clone(),
            change: r.change.clone(),
            product: r.product.clone(),
            cwd: r.cwd.clone(),
            provider: r.provider.clone(),
            model: r.model.clone(),
            effort: r.effort.clone(),
            command: r.command.clone(),
            instruction: r.instruction.clone(),
            started_ms: r.started_ms,
            exited: r.term.exited(),
        })
        .collect();
    if let Ok(text) = serde_json::to_string_pretty(&rows) {
        let _ = std::fs::create_dir_all(home);
        let _ = xita_domain::store::atomic_write(&saved_path(home), &(text + "\n"));
    }
}

fn runs() -> &'static Mutex<HashMap<String, Run>> {
    static RUNS: OnceLock<Mutex<HashMap<String, Run>>> = OnceLock::new();
    RUNS.get_or_init(Default::default)
}

/// 두 작업 폴더가 같은 곳인가 (C6). 심볼릭 링크·`..` 를 펴서 비교하고, 펼 수 없으면 글자 그대로 비교한다.
fn same_folder(a: &Path, b: &Path) -> bool {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    canon(a) == canon(b)
}

/// 이 폴더를 이미 쓰고 있는 살아 있는 실행의 할 일 id (C6). 새로 띄울 때와 이어 띄울 때가 같은 판정을 쓴다.
fn busy_in_folder<'a>(mut live: impl Iterator<Item = (&'a Path, &'a str)>, cwd: &Path) -> Option<&'a str> {
    live.find(|(p, _)| same_folder(p, cwd)).map(|(_, change)| change)
}

/* 보고함 처리와 작업 터미널이 같은 폴더에서 겹치지 않게 (새, 2026-12-28)
 * 변경 전 정책: 폴더 겹침은 작업 터미널끼리만 막았다. 보고함 즉시 처리는 이 목록을 보지도 알리지도 않아, 작업 터미널이 일하는
 *   저장소에서 동시에 돌 수 있었고 두 에이전트의 변경과 커밋이 섞일 수 있었다.
 * 변경 후 정책: 보고함 처리는 시작할 때 폴더를 잡고(`claim_folder`) 끝나면 놓는다. 잡혀 있는 동안 그 폴더의 작업 시작은 작업
 *   터미널끼리 겹칠 때와 같은 409 다. 반대로 작업 터미널이 턴을 돌리는 중이면 보고함 처리가 폴더를 잡지 못한다. 할 일을 마치고
 *   열려만 있는 터미널(세션이 턴 사이에 쉼)은 겹침으로 보지 않는다 — 닫지 않은 터미널이 보고함을 계속 막지 않게.
 * 변경 이유: 같은 저장소의 작업이 서로 섞이지 않게 (사용자 요청 2026-12-28).
 * 영향 범위: 제품 저장소에서 도는 보고함 처리와 `POST /v1/runs`·데몬 시작 때 이어 띄우기. 겹치지 않으면 전과 같다. */
static CLAIMS: Mutex<Vec<(u64, PathBuf, String)>> = Mutex::new(Vec::new());

/// 잡아 둔 폴더. 놓이면(drop) 풀린다
#[derive(Debug)]
pub struct FolderClaim(u64);

impl Drop for FolderClaim {
    fn drop(&mut self) {
        CLAIMS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|(n, ..)| *n != self.0);
    }
}

/// 작업 터미널이 아닌 작업이 이 폴더를 잡고 있으면 그 이름
fn claimed(cwd: &Path) -> Option<String> {
    let list = CLAIMS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    list.iter().find(|(_, p, _)| same_folder(p, cwd)).map(|(.., who)| who.clone())
}

/// 폴더를 잡는다. 다른 작업이 쓰는 중이면 그 작업(할 일 id 또는 이름)을 돌려준다.
/// `runs` 잠금 안에서 확인하고 적어, 같은 순간의 작업 시작과 둘 다 통과하지 않는다
pub fn claim_folder(st: &Shared, cwd: &Path, who: &str) -> Result<FolderClaim, String> {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let map = runs().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(busy) = working(st, &map, cwd).or_else(|| claimed(cwd)) {
        return Err(busy);
    }
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    CLAIMS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((n, cwd.to_path_buf(), who.to_string()));
    Ok(FolderClaim(n))
}

/// 그 폴더에서 지금 일하는(쉬지 않는) 작업 터미널의 할 일 id
fn working(st: &Shared, map: &HashMap<String, Run>, cwd: &Path) -> Option<String> {
    map.values().find(|r| !r.term.exited() && same_folder(&r.cwd, cwd) && !resting(st, r)).map(|r| r.change.clone())
}

/// 그 폴더에서 도는 작업 (작업 터미널이나 폴더를 잡은 작업)
pub fn working_in(st: &Shared, cwd: &Path) -> Option<String> {
    let map = runs().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    working(st, &map, cwd).or_else(|| claimed(cwd))
}

/// 그 폴더의 작업 터미널을 닫고 목록에서 뺀다 (폴더를 지우기 전)
pub fn close_in(st: &Shared, cwd: &Path) {
    let mut map = runs().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    map.retain(|_, r| {
        let here = same_folder(&r.cwd, cwd);
        if here {
            r.term.hang_up();
        }
        !here
    });
    save(&st.home, &map);
}

/// 분리 폴더에서 일하는 에이전트에게 덧붙이는 말
const SPLIT_NOTE: &str = "You are in a separate git worktree on its own branch because another task is using the main folder. Work only inside this folder. Do not merge, push, switch branches or touch the main folder: the owner merges with a button.";

/* 작업 폴더 고르기 (새, 2026-12-28)
 * 변경 전 정책: 요청한 폴더에 도는 작업이 있으면 409 로 거절했다.
 * 변경 후 정책: 그때만 분리 폴더를 만들어 거기서 시작한다. 이 할 일의 안 합친 분리 폴더가 있으면 원래 폴더가 비었어도 거기서
 *   잇는다(하던 변경이 거기 있다). 만들 수 없으면(git 저장소가 아님 등) 요청한 폴더를 그대로 돌려주어 전처럼 거절된다.
 * 변경 이유: 같은 제품의 작업을 기다리지 않고 섞이지 않게 (사용자 요청 2026-12-28).
 * 영향 범위: `POST /v1/runs` 의 작업 폴더. 겹치지 않고 분리 폴더도 없으면 요청한 폴더 그대로다. */
async fn place(st: &Shared, r: &StartReq, cwd: PathBuf) -> (PathBuf, bool) {
    if let Some(s) = crate::worktree::find(&st.home, &r.change).filter(|s| same_folder(&s.repo, &cwd)) {
        return (s.cwd, true);
    }
    {
        let map = runs().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let alive = || map.values().filter(|x| !x.term.exited());
        let taken = busy_in_folder(alive().map(|x| (x.cwd.as_path(), x.change.as_str())), &cwd).is_some();
        if alive().any(|x| x.change == r.change) || alive().count() >= MAX_RUNS || !(taken || claimed(&cwd).is_some()) {
            return (cwd, false);
        }
    }
    let title = st.ws.read("change", &r.change).ok().flatten();
    let title = title.as_ref().and_then(|d| d.get_str("name")).unwrap_or(&r.change).to_string();
    let (home, repo, id, product) = (st.home.clone(), cwd.clone(), r.change.clone(), r.product.clone());
    let make = move || crate::worktree::create(&home, &repo, &id, &title, &product, &id);
    let made = tokio::task::spawn_blocking(make).await;
    match made.map_err(|e| e.to_string()).and_then(|x| x) {
        Ok(s) => (s.cwd, true),
        Err(e) => {
            eprintln!("xitad: no separate folder for {}: {e}", r.change);
            (cwd, false)
        }
    }
}

/// 살아 있지만 턴 사이에 쉬는 xita 작업 터미널인가. 이 실행이 시작된 뒤 쓴 기록이 없으면(지난 세션의 기록) 일하는 중으로 본다
fn resting(st: &Shared, r: &Run) -> bool {
    if !r.command.is_empty() {
        return false;
    }
    let Some(sid) = agent_session(st, &r.change) else { return false };
    let touched = session_log(&st.home, &sid)
        .and_then(|p| std::fs::metadata(p).ok()?.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|d| d.as_millis() as u64 >= r.started_ms);
    touched && session_idle(&st.home, &sid)
}

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/v1/runs", get(list).post(start))
        .route("/v1/runs/{id}/stream", get(stream))
        .route("/v1/runs/{id}/input", post(input))
        .route("/v1/runs/{id}/resize", post(resize))
        .route("/v1/runs/{id}/close", post(close))
}

/*
 * 변경 전 정책: 작업 실행 API 는 같은 맥(loopback)에서 온 요청만 받았다. 다른 기기의 xita 웹에서는 에이전트 터미널을 볼 수 없었다.
 * 변경 후 정책: 같은 맥은 늘 받고, 다른 기기는 토큰이 있고 xita 웹이 켜져 있을 때 받는다 (xita 웹 사이드바 터미널 `/v1/dev` 와 같은 규칙).
 *   보기·입력·시작·끝내기 모두 같다.
 * 변경 이유: 에이전트가 작업 중인 터미널을 언제든 앱과 웹에서 보고, 웹에서도 작업을 요청할 수 있어야 한다 (소유자 요청 2026-11-03).
 * 영향 범위: `/v1/runs*`. xita 웹을 끄면 다른 기기는 다시 막힌다. 토큰이 곧 셸 권한이라는 점은 `/v1/dev` 와 같다.
 */
pub(crate) fn allowed(st: &Shared, addr: &SocketAddr) -> ApiResult<()> {
    if addr.ip().is_loopback() || crate::web::enabled(&st.home) {
        Ok(())
    } else {
        Err(err(StatusCode::FORBIDDEN, "xita web is turned off — work runs can only be used from this machine"))
    }
}

/* 실행 상태 (새, 2026-11-18)
 * 변경 전 정책: 실행 행에는 `exited: bool` 하나뿐이었다. 정상 완료·실패·신호로 죽음이 모두 "끝남"으로 같게 보였다.
 * 변경 후 정책: 종료 상태에서 `state` 를 가려 함께 준다 — running(도는 중) · completed(코드 0) · failed(그 밖).
 *   종료 코드·신호(`exit_code`·`exit_signal`)도 그대로 노출한다. `exited` 는 옛 화면을 위해 그대로 둔다.
 * 변경 이유: 실패한 작업 실행이 완료처럼 보여 소유자가 실패를 알아챌 수 없었다 (소유자 요청 2026-11-18).
 * 영향 범위: `/v1/runs` 행에 키 3개 추가(추가만이라 옛 클라이언트 무영향). 할 일(change) 상태는 바꾸지 않는다 — 그 연결은 별도 작업.
 */
/// 사람이 멈춘 것으로 보는 신호 — 데몬 종료·끝내기·kill. 실패로 세지 않는다 (C2 결정 ⑤, 2026-11-18)
const STOP_SIGNALS: &[i32] = &[libc::SIGHUP, libc::SIGINT, libc::SIGTERM, libc::SIGKILL];

/* 멈춤 신호는 실패가 아니다 (변경, 2026-11-18, C2 결정 ⑤)
 * 변경 전 정책: 신호로 죽으면 무조건 failed 로 봤다. 사람이 끝내거나 데몬이 종료돼 생긴 SIGHUP·SIGTERM 도 실패로 셌다.
 * 변경 후 정책: 멈춤 신호(HUP·INT·TERM·KILL)는 interrupted, 그 밖의 신호(SEGV·ABRT 같은 크래시)와 0 이 아닌 코드는 failed.
 * 변경 이유: 실패 집계·자동 재시도에 사람의 멈춤이 섞이면 오탐이 난다 (소유자 승인 2026-11-18).
 * 영향 범위: `/v1/runs` state 값에 interrupted 가 늘고, 화면 문구도 갈린다. completed·running 의 뜻은 그대로. */
/// 종료 상태 → 실행 상태
fn exit_state(e: devtools::Exit) -> &'static str {
    if e.code == Some(0) {
        return "completed";
    }
    if e.signal.is_some_and(|s| STOP_SIGNALS.contains(&s)) {
        return "interrupted";
    }
    "failed"
}

/// 실행 상태: 도는 중 / 정상 완료 / 사람이 멈춤 / 실패
fn state(term: &Term) -> &'static str {
    match term.exit() {
        None => "running",
        Some(e) => exit_state(e),
    }
}

fn row(id: &str, r: &Run) -> Value {
    let exit = r.term.exit();
    json!({
        "id": id, "change": r.change, "product": r.product, "cwd": r.cwd,
        "provider": r.provider, "model": r.model, "effort": r.effort, "agent": r.agent,
        "split": r.cwd.to_string_lossy().contains("/.xita/worktrees/"),
        "started_ms": r.started_ms, "exited": r.term.exited(), "resumed": r.resumed,
        "state": state(&r.term),
        "exit_code": exit.and_then(|e| e.code), "exit_signal": exit.and_then(|e| e.signal),
    })
}

fn find(id: &str) -> ApiResult<Arc<Term>> {
    runs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(id)
        .map(|r| r.term.clone())
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "run not found"))
}

async fn list(State(st): State<Shared>, ConnectInfo(addr): ConnectInfo<SocketAddr>) -> ApiResult<Json<Value>> {
    allowed(&st, &addr)?;
    let map = runs().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut rows: Vec<(u64, Value)> = map.iter().map(|(id, r)| (r.started_ms, row(id, r))).collect();
    rows.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
    Ok(Json(json!({"ok": true, "runs": rows.into_iter().map(|(_, v)| v).collect::<Vec<_>>()})))
}

#[derive(Deserialize)]
struct StartReq {
    change: String,
    #[serde(default)]
    product: String,
    cwd: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    effort: String,
    /// xita 가 아닌 에이전트의 명령 줄 (셸이 해석한다). 비면 xita
    #[serde(default)]
    command: String,
    /* 추가 지침 (새)
     * 변경 전 정책: 작업 시작은 늘 `/work <id>` 로만 나갔다. 이슈 등에서 시작할 때 주는 추가 설명은 전할 길이 없었다.
     * 변경 후 정책: `instruction` 을 받아 `/work <id> <지침 한 줄>` 로 합쳐 보낸다 (2000자 제한).
     * 변경 이유: 이슈를 골라 바로 작업을 시작할 때 시작 지침을 덧붙이기 위해 (소유자 요청 2026-11-20).
     * 영향 범위: command 가 비어 있을 때(xita)만. 다른 에이전트 명령은 그 줄에 이미 지침이 들어 있다. */
    #[serde(default)]
    instruction: String,
    #[serde(default = "cols")]
    cols: u16,
    #[serde(default = "rows")]
    rows: u16,
}

fn cols() -> u16 {
    120
}
fn rows() -> u16 {
    36
}

/// 이름에 쓸 수 있는 글자만 (`/work` 인자·`-p`·`-m` 값)
fn plain(s: &str) -> bool {
    !s.is_empty() && s.len() <= 200 && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:@+".contains(c))
}

/// 추가 지침을 한 줄로 (`/work <id> <지침>` 은 줄바꿈 없이 조립한다)
fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

const MAX_INSTRUCTION: usize = 2000;

/// 작업 터미널 안의 프로그램에 넘기는 실행 id. xita cli 알림을 누르면 xita 데스크탑이 이 작업 터미널을 연다
pub const RUN_ENV: &str = "XITA_RUN_ID";

/// 데몬 옆의 xita (설치본은 같은 폴더), 없으면 PATH
fn xita_bin() -> String {
    std::env::current_exe()
        .ok()
        .map(|p| p.with_file_name("xita"))
        .filter(|p| p.is_file())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "xita".into())
}

/// 띄울 명령: 로그인 셸을 거쳐 사용자 PATH(cargo·npm·gradle …)를 쓴다. xita 인자는 셸이 해석하지 않게 `"$@"` 로 넘긴다
/// `resume` = 데몬이 다시 떴을 때 이어 갈 방법 ([`Resume`])
fn command(r: &StartReq, resume: &Resume) -> Result<Command, String> {
    let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/zsh".into());
    let mut cmd = Command::new(shell);
    if !r.command.trim().is_empty() {
        if r.command.contains(['\n', '\r']) {
            return Err("command must be one line".into());
        }
        cmd.args(["-lc", r.command.trim()]);
        return Ok(cmd);
    }
    let mut args = vec![xita_bin(), "chat".to_string()];
    if !r.provider.is_empty() {
        if !plain(&r.provider) {
            return Err(format!("bad provider: {}", r.provider));
        }
        args.extend(["-p".into(), r.provider.clone()]);
    }
    if !r.model.is_empty() {
        if !plain(&r.model) {
            return Err(format!("bad model: {}", r.model));
        }
        args.extend(["-m".into(), r.model.clone()]);
    }
    if !r.effort.is_empty() {
        if !EFFORTS.contains(&r.effort.as_str()) {
            return Err(format!("bad effort: {} ({})", r.effort, EFFORTS.join("|")));
        }
        args.extend(["-e".into(), r.effort.clone()]);
    }
    match resume {
        Resume::Open(session) if plain(session) => {
            args.splice(2..2, ["-s".to_string(), session.to_string()]);
        }
        Resume::Continue(session) if plain(session) => {
            args.splice(2..2, ["-s".to_string(), session.to_string()]);
            let note = one_line(&r.instruction);
            let extra =
                if note.is_empty() { String::new() } else { format!(" Additional instruction from the owner: {note}") };
            args.push(format!(
                "Continue work item `{}` where you left off — the previous run was interrupted by a xitad restart. Check what is already done, finish the remaining work, verify it, then call xita_work_finish with a short summary.{extra}",
                r.change
            ));
        }
        _ => {
            let note = one_line(&r.instruction);
            args.push(if note.is_empty() {
                format!("/work {}", r.change)
            } else {
                format!("/work {} {note}", r.change)
            });
        }
    }
    cmd.args(["-lc", "exec \"$0\" \"$@\""]).args(args);
    Ok(cmd)
}

async fn start(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(mut r): Json<StartReq>,
) -> ApiResult<Json<Value>> {
    allowed(&st, &addr)?;
    if !plain(&r.change) {
        return Err(err(StatusCode::BAD_REQUEST, format!("bad change id: {}", r.change)));
    }
    if r.instruction.chars().count() > MAX_INSTRUCTION {
        return Err(err(StatusCode::BAD_REQUEST, format!("instruction is too long (max {MAX_INSTRUCTION} chars)")));
    }
    let cwd = PathBuf::from(shellexpand_home(&r.cwd));
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err(err(StatusCode::BAD_REQUEST, format!("{}: not a directory", cwd.display())));
    }
    // 잘못된 요청이면 폴더를 만들기 전에 거절한다
    command(&r, &Resume::Fresh).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let (cwd, split) = place(&st, &r, cwd).await;
    if split {
        r.instruction = format!("{} {SPLIT_NOTE}", r.instruction).trim().to_string();
    }
    let mut cmd = command(&r, &Resume::Fresh).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    // 잠금을 잡은 채 확인하고 띄워 같은 할 일이 두 번 뜨지 않게
    let mut map = runs().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((id, run)) = map.iter().find(|(_, x)| x.change == r.change && !x.term.exited()) {
        return Ok(Json(json!({"ok": true, "existing": true, "run": row(id, run)})));
    }
    if map.values().filter(|x| !x.term.exited()).count() >= MAX_RUNS {
        return Err(err(StatusCode::TOO_MANY_REQUESTS, "too many running work sessions"));
    }
    /* 같은 작업 폴더에서 두 실행이 겹치지 않게 (새, 2026-11-19, C6)
     * 변경 전 정책: 같은 할 일의 중복과 전체 상한(MAX_RUNS)만 막았다. 서로 다른 할 일이면 같은 폴더에서도
     *   동시에 띄워져, 두 에이전트가 같은 파일을 고르고 같은 git 색인을 써서 변경이 섞였다.
     * 변경 후 정책: 그 폴더에서 살아 있는 실행이 있으면 409 로 막고 어느 할 일이 돌고 있는지 알려 준다.
     *   판정은 작업 폴더(cwd) 기준이다 — 저장소 맨 위로 묶지 않는다. 모노레포의 구성 폴더(AndroidApp·MacApp처럼)는
     *   서로 다른 작업 폴더이므로 동시에 돌아도 되고, 저장소로 묶으면 그 정상 작업을 막는다.
     * 변경 이유: 작업 단위 diff·리뷰를 믿을 수 있게 먼저 겹침을 막는다 (분석 C6, 소유자 지시 2026-11-19).
     * 영향 범위: POST /v1/runs 로 새로 띄울 때와 데몬이 이어 띄울 때(resume). 같은 할 일을 다시 누르는 것은
     *   지금처럼 기존 실행을 돌려준다. */
    let live = || map.values().filter(|x| !x.term.exited()).map(|x| (x.cwd.as_path(), x.change.as_str()));
    if let Some(busy) = busy_in_folder(live(), &cwd).map(str::to_string).or_else(|| claimed(&cwd)) {
        return Err(err(
            StatusCode::CONFLICT,
            format!("another work session is already running in this folder ({busy})"),
        ));
    }
    // 같은 할 일의 끝난 실행은 새 실행으로 바꾼다
    map.retain(|_, x| x.change != r.change);
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let id = format!("r{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));
    cmd.env(RUN_ENV, &id);
    let term =
        devtools::spawn_command(cmd, &cwd, r.cols, r.rows).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let at = cwd.clone();
    let run = Run {
        change: r.change.clone(),
        product: r.product.clone(),
        cwd,
        provider: r.provider.clone(),
        model: r.model.clone(),
        effort: r.effort.clone(),
        agent: if r.command.trim().is_empty() { "xita".into() } else { r.command.trim().to_string() },
        command: r.command.trim().to_string(),
        instruction: one_line(&r.instruction),
        started_ms: xita_domain::approvals::now_ms(),
        resumed: false,
        noted_exit: false,
        term,
    };
    let out = row(&id, &run);
    map.insert(id, run);
    save(&st.home, &map);
    // 사람이 새로 시작했으니 지난 실행의 신호·재시도 횟수를 지운다
    clear_marks(&st, &r.change);
    if split {
        crate::worktree::mark(&st, &r.change, Some(&at));
    }
    Ok(Json(json!({"ok": true, "existing": false, "run": out})))
}

fn shellexpand_home(p: &str) -> String {
    match (p.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(home)) => format!("{home}/{rest}"),
        _ => p.to_string(),
    }
}

async fn stream(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<impl IntoResponse> {
    allowed(&st, &addr)?;
    Ok(devtools::stream(find(&id)?))
}

#[derive(Deserialize)]
struct Input {
    data: String,
}

async fn input(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
    Json(b): Json<Input>,
) -> ApiResult<Json<Value>> {
    allowed(&st, &addr)?;
    find(&id)?.write(b.data.as_bytes()).map_err(|e| err(StatusCode::GONE, e))?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct Size {
    cols: u16,
    rows: u16,
}

async fn resize(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
    Json(b): Json<Size>,
) -> ApiResult<Json<Value>> {
    allowed(&st, &addr)?;
    find(&id)?.resize(b.cols, b.rows);
    Ok(Json(json!({"ok": true})))
}

/// 실행을 끝내고 목록에서 뺀다
async fn close(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<Json<Value>> {
    allowed(&st, &addr)?;
    let mut map = runs().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(r) = map.remove(&id) {
        r.term.hang_up();
    }
    save(&st.home, &map);
    Ok(Json(json!({"ok": true})))
}

/// 데몬이 뜨면 끝나지 않았던 실행을 다시 띄우고, 그 뒤로는 끝난 실행을 runs.json 에 적는다
pub fn spawn_loop(st: Shared) {
    tokio::spawn(async move {
        // HTTP 가 먼저 떠야 xita chat 이 데몬에 붙는다
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let st2 = st.clone();
        let _ = tokio::task::spawn_blocking(move || resume(&st2)).await;
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            let mut map = runs().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            // 사람이 접은(CANCELLED) 할 일의 실행은 멈춘다. PAUSED 는 살려 두되 다시 띄우지 않는다 (C2 결정 ④)
            for r in map.values().filter(|r| !r.term.exited()) {
                if item_status(&st, &r.change).as_deref() == Some("CANCELLED") {
                    eprintln!("xitad: work run for {} stopped — its work item was cancelled", r.change);
                    r.term.hang_up();
                }
            }
            let mut changed = false;
            for r in map.values_mut().filter(|r| !r.noted_exit && r.term.exited()) {
                r.noted_exit = true;
                changed = true;
                let how = state(&r.term);
                let exit = r.term.exit();
                // 실패로 끝난 실행은 데몬 로그에도 남긴다 (화면을 안 보고 있어도 알 수 있게)
                if how == "failed" {
                    let e = exit.unwrap_or(devtools::Exit { code: None, signal: None });
                    eprintln!("xitad: work run for {} failed (code {:?}, signal {:?})", r.change, e.code, e.signal);
                }
                note_end(&st, &r.change, how, exit);
            }
            if changed {
                save(&st.home, &map);
            }
        }
    });
}

/* 실행 결과를 할 일에 남긴다 (새, 2026-11-18, C2)
 * 변경 전 정책: 실행이 어떻게 끝났는지 데몬 메모리에만 있었다. runs.json 은 데몬이 다시 뜰 때 끝난 행을 버리므로
 *   실패 기록이 재시작과 함께 사라졌고, 보고함 숫자(needs_you)는 사람이 손으로 넣은 dispatch 상태만 셌다.
 * 변경 후 정책: 끝난 사실을 할 일 필드에 적는다 — run_state·run_exit_code·run_exit_signal, 그리고 사람이 볼 이유
 *   run_attention(failed 실패 / unfinished 끝났는데 할 일이 아직 열림 / retry_spent 재시도 소진).
 *   할 일 상태(status)는 바꾸지 않는다: 완료는 에이전트의 xita_work_finish 가 정본이다 (결정 ①②).
 * 변경 이유: 실패가 보고함에 안 잡히고 재시작으로 사라졌다. 상태 enum 을 늘리지 않고 durable 하게 남긴다.
 * 영향 범위: change 문서 필드 4개 추가(없으면 빈 값). `agent_session` 과 같은 자리·같은 방식. needs_you 가 이 값을 센다. */
/// 사람이 확인할 이유를 셈할 열려 있는 상태 (에이전트가 아직 일을 끝내지 않음)
const OPEN: &[&str] = &["PLAN", "BUILD"];

/// 실행이 끝난 사실을 할 일에 적는다 (상태는 그대로)
fn note_end(st: &Shared, change: &str, how: &str, exit: Option<devtools::Exit>) {
    let Ok(Some(mut d)) = st.ws.read("change", change) else { return };
    let status = d.get_str("status").unwrap_or_default().to_ascii_uppercase();
    d.set("run_state", how);
    match exit.and_then(|e| e.code) {
        Some(c) => d.set("run_exit_code", i64::from(c)),
        None => d.set("run_exit_code", ""),
    }
    match exit.and_then(|e| e.signal) {
        Some(s) => d.set("run_exit_signal", i64::from(s)),
        None => d.set("run_exit_signal", ""),
    }
    // 이미 끝난 할 일(REVIEW 이후)은 볼 것이 없다 — 에이전트가 finish 했거나 사람이 접었다
    let attention = if FINISHED.contains(&status.as_str()) {
        ""
    } else if how == "failed" {
        "failed"
    } else if OPEN.contains(&status.as_str()) {
        // 정상 종료든 멈춤이든 일이 안 끝났으면 확인이 필요하다 (exit 0 을 완료로 보지 않는다)
        "unfinished"
    } else {
        ""
    };
    d.set("run_attention", attention);
    let _ = st.ws.upsert("change", change, d);
}

/// 할 일의 지금 상태 (대문자)
fn item_status(st: &Shared, change: &str) -> Option<String> {
    st.ws.read("change", change).ok().flatten().and_then(|d| d.get_str("status").map(str::to_ascii_uppercase))
}

/// 새로 시작하면 지난 실행의 신호를 지운다 (재시도 횟수도 새로 센다)
fn clear_marks(st: &Shared, change: &str) {
    let Ok(Some(mut d)) = st.ws.read("change", change) else { return };
    for k in ["run_state", "run_attention", "run_exit_code", "run_exit_signal"] {
        d.set(k, "");
    }
    d.set("run_resumes", 0_i64);
    let _ = st.ws.upsert("change", change, d);
}

/// 할 일에 이어 둔 xita 세션
fn agent_session(st: &Shared, change: &str) -> Option<String> {
    st.ws.read("change", change).ok().flatten().and_then(|d| d.get_str("agent_session").map(str::to_string))
}

/// 데몬이 다시 뜰 때 xita 실행을 어떻게 다시 띄우나
#[derive(Debug, Clone, PartialEq, Eq)]
enum Resume {
    /// 새로 시작한다 (`/work <id>`)
    Fresh,
    /// 그 세션을 열기만 한다 — 쉬고 있던 실행이라 말을 보내지 않는다
    Open(String),
    /// 그 세션을 열고 끊긴 곳부터 이어 하라고 보낸다
    Continue(String),
}

/// 끝난 할 일 (쉬던 실행은 다시 띄우지 않는다)
const FINISHED: &[&str] = &["REVIEW", "SHIP_READY", "SHIPPED", "CANCELLED"];

/* 쉬던 실행은 말 없이 (변경, 2026-11-16)
 * 변경 전 정책: 데몬이 뜨면 끝나지 않은 xita 실행마다 "끊긴 곳부터 계속" 을 보냈다. 쉬고 있던 실행도, 이미 끝난 할 일도 그랬다.
 * 변경 후 정책: 세션 기록의 마지막이 턴 끝이 아니면(턴 중간에 끊김) 전처럼 이어 하라고 보낸다. 쉬고 있었으면 세션만 다시 열고
 *   말은 보내지 않는다. 쉬고 있었거나 세션이 없고, 할 일이 이미 REVIEW·SHIP_READY·SHIPPED·CANCELLED 면 다시 띄우지 않고 목록에서 뺀다.
 * 변경 이유: 끝난 두 실행이 데몬이 뜰 때마다 같은 확인 턴(추론 최대)을 29번·9번 다시 돌렸다 (소유자 2026-11-16).
 * 영향 범위: 데몬 시작 때의 xita 실행 다시 띄우기. 다른 에이전트 명령 줄·새로 시작한 실행은 그대로.
 */
/// 다시 띄울 방법. None = 다시 띄우지 않는다
fn resume_plan(session: Option<&str>, idle: bool, finished: bool) -> Option<Resume> {
    match session {
        Some(sid) if !idle => Some(Resume::Continue(sid.to_string())),
        _ if finished => None,
        Some(sid) => Some(Resume::Open(sid.to_string())),
        None => Some(Resume::Fresh),
    }
}

fn item_finished(st: &Shared, change: &str) -> bool {
    st.ws
        .read("change", change)
        .ok()
        .flatten()
        .and_then(|d| d.get_str("status").map(str::to_ascii_uppercase))
        .is_some_and(|s| FINISHED.contains(&s.as_str()))
}

/* 자동 재시도에 상한 (새, 2026-11-18, C2 결정 ③④)
 * 변경 전 정책: 데몬이 다시 뜰 때 끝나지 않은 실행은 무조건 다시 띄웠다. 같은 실행이 계속 죽으면 데몬이 뜰 때마다
 *   같은 턴을 다시 돌려 토큰을 태웠다(29회 사고). 사람이 PAUSED·CANCELLED 로 옮겨도 턴 중간에 끊긴 실행은 다시 떴다.
 * 변경 후 정책: 할 일별로 이어 띄운 횟수를 세고(run_resumes) 2회를 넘으면 다시 띄우지 않는다 — 대신
 *   run_attention=retry_spent 로 남겨 사람이 본다. PAUSED·CANCELLED 는 횟수와 무관하게 다시 띄우지 않는다.
 * 변경 이유: 실패 반복의 비용 상한과 사람의 멈춤 의사를 지켜야 한다 (소유자 승인 2026-11-18).
 * 영향 범위: 데몬 시작 때의 다시 띄우기만. 사람이 직접 시작하는 실행은 횟수를 0 으로 새로 센다. */
/// 한 할 일을 데몬이 자동으로 이어 띄울 수 있는 횟수
const MAX_RESUMES: u64 = 2;

/// 사람이 멈추거나 접은 할 일 — 턴 중간에 끊겼어도 다시 띄우지 않는다
const NEVER_RESUME: &[&str] = &["PAUSED", "CANCELLED"];

/// 이어 띄울 수 있나. 불가면 이유를 할 일에 남긴다
fn resume_allowed(st: &Shared, change: &str) -> bool {
    let Ok(Some(mut d)) = st.ws.read("change", change) else { return true };
    let status = d.get_str("status").unwrap_or_default().to_ascii_uppercase();
    if NEVER_RESUME.contains(&status.as_str()) {
        eprintln!("xitad: work run for {change} not resumed — its work item is {status}");
        return false;
    }
    let used = d.get_u64("run_resumes").unwrap_or(0);
    if used >= MAX_RESUMES {
        eprintln!("xitad: work run for {change} not resumed — already retried {used} times");
        d.set("run_attention", "retry_spent");
        let _ = st.ws.upsert("change", change, d);
        return false;
    }
    d.set("run_resumes", (used + 1) as i64);
    let _ = st.ws.upsert("change", change, d);
    true
}

/// 세션 기록 파일 (`session.vN.jsonl` 중 가장 새 버전)
fn session_log(home: &std::path::Path, sid: &str) -> Option<PathBuf> {
    std::fs::read_dir(home.join("sessions").join(sid))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("session.v") && n.ends_with(".jsonl"))
        })
        .max()
}

/// 그 세션이 턴 사이에 쉬고 있었나 (기록의 마지막 이벤트가 턴 끝). 기록을 못 읽으면 false — 끊긴 것으로 본다
fn session_idle(home: &std::path::Path, sid: &str) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Some(mut f) = session_log(home, sid).and_then(|p| std::fs::File::open(p).ok()) else { return false };
    // 마지막 줄만 보면 되므로 끝의 64KB 만 읽는다
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if f.seek(SeekFrom::Start(len.saturating_sub(64 * 1024))).is_err() {
        return false;
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return false;
    }
    String::from_utf8_lossy(&buf)
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .and_then(|l| serde_json::from_str::<Value>(l).ok())
        .is_some_and(|v| v["type"] == "turn/end")
}

fn resume(st: &Shared) {
    let saved = load_saved(&st.home);
    if saved.is_empty() {
        return;
    }
    let mut map = runs().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let todo: Vec<Saved> = saved.into_iter().filter(|s| !s.exited && !map.contains_key(&s.id)).collect();
    for s in todo {
        let r = StartReq {
            change: s.change.clone(),
            product: s.product.clone(),
            cwd: s.cwd.display().to_string(),
            provider: s.provider.clone(),
            model: s.model.clone(),
            effort: s.effort.clone(),
            command: s.command.clone(),
            instruction: s.instruction.clone(),
            cols: cols(),
            rows: rows(),
        };
        let how = if s.command.is_empty() {
            let session = agent_session(st, &s.change);
            let idle = session.as_deref().is_some_and(|sid| session_idle(&st.home, sid));
            resume_plan(session.as_deref(), idle, item_finished(st, &s.change))
        } else {
            Some(Resume::Fresh)
        };
        let Some(how) = how else {
            eprintln!("xitad: work run {} ({}) was idle and its work item is finished; not resumed", s.id, s.change);
            continue;
        };
        /* 이어 띄울 때도 같은 작업 폴더는 하나만 (새, 2026-11-19, C6)
         * 변경 전 정책: 저장된 실행을 순서대로 모두 다시 띄웠다. 데몬이 죽기 전에 같은 폴더에서 겹쳐 돌던
         *   실행들이 재시작 후에도 함께 살아나, 새로 띄울 때만 막는 폴더 제한이 복원에서 무력화됐다.
         * 변경 후 정책: 그 폴더에 이미 이어 띄운 실행이 있으면 이 실행은 띄우지 않고 이유를 남긴다.
         *   세션 기록은 그대로 남아 있어, 사용자가 그 할 일을 다시 시작하면 같은 세션을 잇는다(작업을 잃지 않는다).
         * 변경 이유: 폴더 제한을 복원 경로에서도 지키되 원래 작업을 잃지 않게 한다 (분석 C6 후속).
         * 영향 범위: 데몬 시작 시 복원뿐. 재시도 횟수를 세기 전에 걸러 안 띄울 실행이 횟수를 쓰지 않는다. */
        let live = map.values().filter(|x| !x.term.exited()).map(|x| (x.cwd.as_path(), x.change.as_str()));
        if let Some(busy) = busy_in_folder(live, &s.cwd).map(str::to_string).or_else(|| claimed(&s.cwd)) {
            eprintln!(
                "xitad: work run {} ({}) shares its folder with resumed work {}; not resumed (start it again to continue its session)",
                s.id, s.change, busy
            );
            continue;
        }
        // 띄우기로 정해진 뒤에만 횟수를 센다 — 안 띄울 실행이 재시도 횟수를 쓰지 않게
        if !resume_allowed(st, &s.change) {
            continue;
        }
        let spawned = command(&r, &how).map_err(|e| e.to_string()).and_then(|mut cmd| {
            cmd.env(RUN_ENV, &s.id);
            devtools::spawn_command(cmd, &s.cwd, r.cols, r.rows).map_err(|e| e.to_string())
        });
        match spawned {
            Ok(term) => {
                map.insert(
                    s.id.clone(),
                    Run {
                        change: s.change,
                        product: s.product,
                        cwd: s.cwd,
                        provider: s.provider,
                        model: s.model,
                        effort: s.effort,
                        agent: if s.command.is_empty() { "xita".into() } else { s.command.clone() },
                        command: s.command,
                        instruction: s.instruction,
                        started_ms: s.started_ms,
                        resumed: true,
                        noted_exit: false,
                        term,
                    },
                );
            }
            Err(e) => eprintln!("xitad: could not resume work run {} ({}): {e}", s.id, s.change),
        }
    }
    save(&st.home, &map);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(v: Value) -> StartReq {
        serde_json::from_value(v).unwrap()
    }

    fn command_new(r: &StartReq) -> Result<Command, String> {
        command(r, &Resume::Fresh)
    }

    /// 같은 작업 폴더 판정 (C6, 2026-11-19) — 심볼릭 링크·상대 조각을 펴서 비교한다
    #[test]
    fn same_folder_sees_through_links_and_dotdot() {
        let root = std::env::temp_dir().join(format!("xita-c6-{}", std::process::id()));
        let a = root.join("repoA");
        let b = root.join("repoB");
        std::fs::create_dir_all(a.join("sub")).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        assert!(same_folder(&a, &a), "같은 폴더");
        assert!(same_folder(&a, &a.join("sub").join("..")), ".. 를 펴면 같은 폴더");
        assert!(!same_folder(&a, &b), "다른 폴더는 동시에 돌아도 된다 (모노레포 구성 폴더)");
        assert!(!same_folder(&a, &a.join("sub")), "하위 폴더는 다른 작업 폴더다");
        #[cfg(unix)]
        {
            let link = root.join("linkA");
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&a, &link).unwrap();
            assert!(same_folder(&a, &link), "심볼릭 링크로 와도 같은 폴더로 본다");
        }
        // 없는 경로는 펼 수 없으므로 글자 그대로 비교한다 (시작 요청에서 먼저 걸러진다)
        let gone = root.join("gone");
        assert!(same_folder(&gone, &gone));
        assert!(!same_folder(&gone, &a));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 폴더를 이미 쓰는 실행을 찾는 판정 (C6) — 새로 띄울 때와 이어 띄울 때가 같은 함수를 쓴다
    #[test]
    fn busy_in_folder_names_the_work_that_holds_it() {
        let root = std::env::temp_dir().join(format!("xita-c6b-{}", std::process::id()));
        let a = root.join("repoA");
        let b = root.join("repoB");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let live = [(a.as_path(), "first"), (b.as_path(), "second")];
        assert_eq!(busy_in_folder(live.iter().copied(), &a), Some("first"), "먼저 잡은 할 일을 알려 준다");
        assert_eq!(busy_in_folder(live.iter().copied(), &b), Some("second"));
        assert_eq!(busy_in_folder(live.iter().copied(), &root.join("repoC")), None, "빈 폴더는 막지 않는다");
        assert_eq!(busy_in_folder(std::iter::empty(), &a), None, "살아 있는 실행이 없으면 막지 않는다");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 보고함 처리와 작업 터미널이 같은 폴더를 함께 쓰지 않는다. 쉬는 터미널은 막지 않는다 (2026-12-28)
    #[tokio::test]
    async fn desk_work_and_work_runs_share_one_folder_rule() {
        let (st, root) = app("claim");
        let (repo, other) = (root.join("repo"), root.join("other"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let begin = |id: &str, dir: &Path| {
            let r = req(json!({"change": id, "product": "app", "cwd": dir, "command": "sleep 30"}));
            start(State(st.clone()), ConnectInfo(addr), Json(r))
        };
        let (a, b) =
            (format!("a-{}", xita_domain::store::uniq_suffix()), format!("b-{}", xita_domain::store::uniq_suffix()));

        // 보고함이 잡은 동안 같은 폴더의 작업 시작은 409, 다른 폴더는 된다
        let held = claim_folder(&st, &repo, "보고함 처리").unwrap();
        assert_eq!(claim_folder(&st, &repo.join("."), "둘째").unwrap_err(), "보고함 처리");
        let e = begin(&a, &repo).await.unwrap_err();
        assert_eq!(e.0, StatusCode::CONFLICT);
        assert_eq!(e.1.0["error"], "another work session is already running in this folder (보고함 처리)");
        drop(claim_folder(&st, &other, "다른 폴더").unwrap());
        // 놓으면 바로 시작된다. 도는 터미널이 있으면 보고함이 못 잡는다
        drop(held);
        change(&st, &a, "BUILD");
        assert_eq!(begin(&a, &repo).await.unwrap().0["existing"], false);
        assert_eq!(claim_folder(&st, &repo, "보고함 처리").unwrap_err(), a);
        assert!(begin(&b, &repo).await.is_err(), "작업 터미널끼리의 규칙은 그대로");

        // xita 터미널: 턴이 도는 중이면 막고, 턴이 끝나 쉬면 막지 않는다. 시작 전의 기록은 믿지 않는다
        let dir = st.home.join("sessions").join("s1");
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("session.v1.jsonl");
        let mut d = st.ws.read("change", &a).unwrap().unwrap();
        d.set("agent_session", "s1");
        st.ws.upsert("change", &a, d).unwrap();
        let set = |f: &dyn Fn(&mut Run)| runs().lock().unwrap().values_mut().filter(|r| r.change == a).for_each(f);
        set(&|r| r.command.clear());
        std::fs::write(&log, "{\"type\":\"turn/start\"}\n").unwrap();
        set(&|r| r.started_ms = 0);
        assert!(claim_folder(&st, &repo, "보고함 처리").is_err(), "턴이 도는 중");
        std::fs::write(&log, "{\"type\":\"turn/end\"}\n").unwrap();
        drop(claim_folder(&st, &repo, "보고함 처리").expect("쉬는 터미널"));
        set(&|r| r.started_ms = u64::MAX);
        assert!(claim_folder(&st, &repo, "보고함 처리").is_err(), "지난 세션의 기록");
        runs().lock().unwrap().retain(|_, r| {
            let mine = r.change == a;
            if mine {
                r.term.hang_up();
            }
            !mine
        });
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 겹칠 때만 분리 폴더에서 시작하고, 합치면 원래 폴더에 올라가며 터미널·폴더·표시가 정리된다 (2026-12-28)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_overlapping_start_gets_its_own_folder_and_merges_back() {
        let (st, root) = app("split");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let o = Command::new("git").arg("-C").arg(&repo).args(args).output().unwrap();
            assert!(o.status.success(), "{args:?} {}", String::from_utf8_lossy(&o.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        for (k, v) in [("user.email", "user@example.com"), ("user.name", "user"), ("core.hooksPath", "/dev/null")] {
            git(&["config", k, v]);
        }
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "first"]);
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let begin = |id: &str| {
            let r = req(json!({"change": id, "product": "app", "cwd": repo, "command": "sleep 30"}));
            start(State(st.clone()), ConnectInfo(addr), Json(r))
        };
        let (a, b) =
            (format!("a-{}", xita_domain::store::uniq_suffix()), format!("b-{}", xita_domain::store::uniq_suffix()));
        change(&st, &a, "BUILD");
        change(&st, &b, "BUILD");
        let one = begin(&a).await.unwrap().0;
        assert_eq!(
            (one["run"]["cwd"].as_str(), &one["run"]["split"]),
            (repo.to_str(), &json!(false)),
            "비었으면 원래 폴더"
        );
        assert!(field(&st, &a, "run_dir").is_none());
        let two = begin(&b).await.unwrap().0;
        let dir = PathBuf::from(two["run"]["cwd"].as_str().unwrap());
        assert_eq!(two["run"]["split"], true);
        assert!(dir.join("a.txt").is_file() && dir.to_string_lossy().contains("/.xita/worktrees/"));
        assert_eq!(field(&st, &b, "run_dir").as_deref(), dir.to_str());
        assert_eq!(begin(&b).await.unwrap().0["existing"], true, "다시 눌러도 같은 실행");

        std::fs::write(dir.join("b.txt"), "new\n").unwrap();
        let s = crate::worktree::find(&st.home, &b).unwrap();
        let (st2, s2) = (st.clone(), s.clone());
        let merge = move || crate::worktree::merge(&st2, &s2);
        let e = tokio::task::spawn_blocking(merge.clone()).await.unwrap().unwrap_err();
        assert!(e.contains(&a), "원래 폴더에서 일하는 중이면 올리지 않는다: {e}");
        assert!(!repo.join("b.txt").exists());
        close_in(&st, &repo);
        tokio::task::spawn_blocking(merge).await.unwrap().unwrap();
        assert!(repo.join("b.txt").is_file() && !s.root.exists());
        assert!(field(&st, &b, "run_dir").is_none());
        assert!(!runs().lock().unwrap().values().any(|r| r.change == a || r.change == b), "터미널도 닫힌다");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_resumed_xita_run_continues_its_session() {
        let r = req(json!({"change": "c-1", "cwd": "/tmp", "model": "glm-5.3"}));
        let a = argv(&command(&r, &Resume::Continue("1a2b-c3".into())).unwrap());
        assert_eq!(&a[3..7], ["chat", "-s", "1a2b-c3", "-m"]);
        assert!(a.last().unwrap().starts_with("Continue work item `c-1`"), "{a:?}");
        let fresh = argv(&command(&r, &Resume::Continue("bad id".into())).unwrap());
        assert_eq!(fresh.last().unwrap(), "/work c-1", "a bad session id starts over");
    }

    #[test]
    fn an_idle_run_reopens_quietly_and_a_finished_idle_run_stays_closed() {
        let cont = Some(Resume::Continue("s1".into()));
        assert_eq!(resume_plan(Some("s1"), false, true), cont, "턴 중간에 끊겼으면 끝난 할 일이어도 잇는다");
        assert_eq!(resume_plan(Some("s1"), true, false), Some(Resume::Open("s1".into())), "쉬던 실행은 말 없이 연다");
        assert_eq!(resume_plan(Some("s1"), true, true), None, "끝난 할 일의 쉬던 실행은 다시 띄우지 않는다");
        assert_eq!(resume_plan(None, false, false), Some(Resume::Fresh));
        assert_eq!(resume_plan(None, false, true), None, "세션도 없고 끝난 할 일");
        let r = req(json!({"change": "c-1", "cwd": "/tmp"}));
        let a = argv(&command(&r, &Resume::Open("1a2b-c3".into())).unwrap());
        assert_eq!(&a[3..], ["chat", "-s", "1a2b-c3"], "말 없이 세션만 연다");
        // 세션 기록의 마지막 이벤트로 쉬던 실행을 가린다
        let home = std::env::temp_dir().join(format!("xita-runs-idle-{}", xita_domain::store::uniq_suffix()));
        let dir = home.join("sessions").join("s1");
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("session.v1.jsonl");
        let head = "{\"seq\":1,\"type\":\"turn/start\",\"turn\":1}\n".repeat(3000);
        std::fs::write(
            &log,
            format!("{head}{{\"seq\":2,\"type\":\"turn/end\",\"turn\":1,\"reason\":\"completed\"}}\n"),
        )
        .unwrap();
        assert!(session_idle(&home, "s1"), "마지막이 턴 끝 (긴 기록도 끝만 읽는다)");
        std::fs::write(&log, "{\"seq\":1,\"type\":\"turn/start\",\"turn\":1}\n{\"seq\":2,\"type\":\"step/start\"}\n")
            .unwrap();
        assert!(!session_idle(&home, "s1"), "턴 중간");
        assert!(!session_idle(&home, "ghost"), "기록이 없으면 끊긴 것으로 본다");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn saved_runs_roundtrip() {
        let home = std::env::temp_dir().join(format!("xita-runs-{}", xita_domain::store::uniq_suffix()));
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 5"]);
        let term = devtools::spawn_command(cmd, std::path::Path::new("/tmp"), 80, 24).unwrap();
        let mut map = HashMap::new();
        map.insert(
            "r1-1".to_string(),
            Run {
                change: "c-1".into(),
                product: "p".into(),
                cwd: "/tmp".into(),
                provider: "zai".into(),
                model: "glm-5.3".into(),
                effort: "high".into(),
                agent: "xita".into(),
                command: String::new(),
                instruction: String::new(),
                started_ms: 7,
                resumed: false,
                noted_exit: false,
                term: term.clone(),
            },
        );
        save(&home, &map);
        let back = load_saved(&home);
        assert_eq!(back.len(), 1);
        assert_eq!(
            (back[0].id.as_str(), back[0].change.as_str(), back[0].effort.as_str(), back[0].exited),
            ("r1-1", "c-1", "high", false)
        );
        term.hang_up();
        map.clear();
        save(&home, &map);
        assert!(load_saved(&home).is_empty(), "closed runs are dropped");
        let _ = std::fs::remove_dir_all(&home);
    }

    fn argv(c: &Command) -> Vec<String> {
        c.get_args().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn xita_args_are_passed_without_the_shell_reading_them() {
        let c = command_new(&req(
            json!({"change": "c-1", "cwd": "/tmp", "provider": "zai", "model": "glm-5.3", "effort": "high"}),
        ))
        .unwrap();
        let a = argv(&c);
        assert_eq!(a[0], "-lc");
        assert_eq!(a[1], "exec \"$0\" \"$@\"");
        assert!(a[2].ends_with("xita"));
        assert_eq!(&a[3..], ["chat", "-p", "zai", "-m", "glm-5.3", "-e", "high", "/work c-1"]);
        let plain_run = argv(&command_new(&req(json!({"change": "c-1", "cwd": "/tmp"}))).unwrap());
        assert_eq!(&plain_run[3..], ["chat", "/work c-1"], "no model: the default model");
        assert!(command_new(&req(json!({"change": "c", "cwd": "/tmp", "model": "a b"}))).is_err());
        assert!(command_new(&req(json!({"change": "c", "cwd": "/tmp", "model": "$(rm)"}))).is_err());
        assert!(command_new(&req(json!({"change": "c", "cwd": "/tmp", "effort": "turbo"}))).is_err());
        let other =
            argv(&command_new(&req(json!({"change": "c", "cwd": "/tmp", "command": "claude 'do it'"}))).unwrap());
        assert_eq!(other, ["-lc", "claude 'do it'"]);
        assert!(command_new(&req(json!({"change": "c", "cwd": "/tmp", "command": "a\nb"}))).is_err());
        assert!(!plain("c 1") && !plain("") && plain("prd-ab12_c3"));
    }

    #[test]
    fn an_instruction_rides_along_the_work_command() {
        // 추가 지침은 한 줄로 합쳐 `/work <id> <지침>` 이 된다
        let a = argv(
            &command_new(&req(
                json!({"change": "c-1", "cwd": "/tmp", "instruction": "이슈 #12 를 고치고\n 테스트도 넣어라"}),
            ))
            .unwrap(),
        );
        assert_eq!(a.last().unwrap(), "/work c-1 이슈 #12 를 고치고 테스트도 넣어라");
        // 이어 띄울 때도 지침이 따라간다
        let r = command(
            &req(json!({"change": "c-1", "cwd": "/tmp", "instruction": "do it"})),
            &Resume::Continue("1a2b".into()),
        )
        .unwrap();
        assert!(argv(&r).last().unwrap().ends_with("Additional instruction from the owner: do it"));
        // 다른 에이전트 명령 줄에는 붙지 않는다 (지침이 이미 그 줄에 있다)
        let other = argv(
            &command_new(&req(json!({"change": "c", "cwd": "/tmp", "command": "claude 'x'", "instruction": "do it"})))
                .unwrap(),
        );
        assert_eq!(other, ["-lc", "claude 'x'"]);
    }

    #[test]
    fn a_run_streams_output_and_ends() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf ready; read x; printf \"got:$x\""]);
        let t = devtools::spawn_command(cmd, std::path::Path::new("/tmp"), 80, 24).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        t.write(b"hi\n").unwrap();
        for _ in 0..50 {
            if t.exited() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(t.exited(), "the process ended");
    }

    #[test]
    fn a_run_tells_completed_from_failed_and_keeps_the_exit_code() {
        fn sh(arg: &str) -> Arc<Term> {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", arg]);
            devtools::spawn_command(cmd, std::path::Path::new("/tmp"), 80, 24).unwrap()
        }
        fn ended(t: &Term) -> devtools::Exit {
            for _ in 0..100 {
                if let Some(e) = t.exit() {
                    return e;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            panic!("the process did not end");
        }

        let live = sh("sleep 5");
        assert_eq!(state(&live), "running");
        assert_eq!(live.exit(), None, "도는 중에는 종료 상태가 없다");
        live.hang_up();

        let ok = sh("exit 0");
        assert_eq!(ended(&ok), devtools::Exit { code: Some(0), signal: None });
        assert_eq!(state(&ok), "completed");

        let bad = sh("exit 3");
        assert_eq!(ended(&bad), devtools::Exit { code: Some(3), signal: None });
        assert_eq!(state(&bad), "failed");

        // 멈춤 신호(TERM·HUP·INT·KILL)는 사람이 끝낸 것 — 실패로 세지 않는다 (C2 결정 ⑤)
        let killed = sh("kill -TERM $$");
        let e = ended(&killed);
        assert_eq!(e.code, None, "신호로 죽으면 코드가 없다");
        assert_eq!(e.signal, Some(libc::SIGTERM));
        assert_eq!(state(&killed), "interrupted");
        let hup = sh("kill -HUP $$");
        assert_eq!(ended(&hup).signal, Some(libc::SIGHUP));
        assert_eq!(state(&hup), "interrupted");

        // 크래시 신호는 실패다 — 멈춤과 갈라야 집계가 맞는다
        let crashed = sh("kill -ABRT $$");
        assert_eq!(ended(&crashed).signal, Some(libc::SIGABRT));
        assert_eq!(state(&crashed), "failed");

        // API 행이 실패와 그 이유를 실어 보낸다
        let run = Run {
            change: "c-1".into(),
            product: "p".into(),
            cwd: "/tmp".into(),
            provider: String::new(),
            model: String::new(),
            effort: String::new(),
            agent: "xita".into(),
            command: String::new(),
            instruction: String::new(),
            started_ms: 7,
            resumed: false,
            noted_exit: true,
            term: bad,
        };
        let v = row("r1-1", &run);
        assert_eq!(v["state"], "failed");
        assert_eq!(v["exit_code"], 3);
        assert!(v["exit_signal"].is_null());
        assert_eq!(v["exited"], true, "옛 화면용 exited 는 그대로");
    }

    /// 테스트용 데몬 상태 (할 일 문서를 읽고 쓸 workspace)
    fn app(name: &str) -> (Shared, PathBuf) {
        let root = std::env::temp_dir().join(format!("xita-c2-{name}-{}", xita_domain::store::uniq_suffix()));
        std::fs::create_dir_all(&root).unwrap();
        let st = Arc::new(crate::AppState {
            home: root.join("home"),
            token: "t".into(),
            ws: xita_domain::store::Workspace::open(&root),
            live: Default::default(),
            portfolio: Default::default(),
        });
        (st, root)
    }

    fn change(st: &Shared, id: &str, status: &str) {
        let mut d = xita_domain::Doc::default();
        d.set("name", "할 일");
        d.set("product", "app");
        d.set("status", status);
        st.ws.upsert("change", id, d).unwrap();
    }

    /// 필드 읽기 — 문자열·숫자 모두 (집계의 text() 와 같은 방식)
    fn field(st: &Shared, id: &str, key: &str) -> Option<String> {
        let d = st.ws.read("change", id).unwrap().unwrap();
        d.get_str(key).map(str::to_string).or_else(|| d.get_u64(key).map(|n| n.to_string()))
    }

    #[test]
    fn an_ended_run_marks_its_work_item_without_moving_its_status() {
        let (st, root) = app("note");
        change(&st, "c-1", "BUILD");

        // 실패: 이유를 남기되 상태는 BUILD 그대로 (자동 REVIEW 이동 없음 — 결정 ①②)
        note_end(&st, "c-1", "failed", Some(devtools::Exit { code: Some(7), signal: None }));
        assert_eq!(field(&st, "c-1", "run_attention").as_deref(), Some("failed"));
        assert_eq!(field(&st, "c-1", "run_state").as_deref(), Some("failed"));
        assert_eq!(field(&st, "c-1", "run_exit_code").as_deref(), Some("7"));
        assert_eq!(field(&st, "c-1", "status").as_deref(), Some("BUILD"), "상태는 사람이 정한다");

        // 코드 0 으로 끝났어도 할 일이 아직 열려 있으면 확인 필요 (exit 0 은 완료가 아니다)
        note_end(&st, "c-1", "completed", Some(devtools::Exit { code: Some(0), signal: None }));
        assert_eq!(field(&st, "c-1", "run_attention").as_deref(), Some("unfinished"));
        assert_eq!(field(&st, "c-1", "run_exit_code").as_deref(), Some("0"));

        // 사람이 멈춘 것도 일이 안 끝났으면 확인 필요, 신호가 남는다
        note_end(&st, "c-1", "interrupted", Some(devtools::Exit { code: None, signal: Some(15) }));
        assert_eq!(field(&st, "c-1", "run_attention").as_deref(), Some("unfinished"));
        assert_eq!(field(&st, "c-1", "run_exit_signal").as_deref(), Some("15"));
        assert!(field(&st, "c-1", "run_exit_code").is_none(), "신호로 죽으면 코드를 비운다");

        // 에이전트가 finish 해서 REVIEW 면 볼 것이 없다 (중복 집계 방지)
        change(&st, "c-2", "REVIEW");
        note_end(&st, "c-2", "completed", Some(devtools::Exit { code: Some(0), signal: None }));
        assert!(field(&st, "c-2", "run_attention").is_none());
        assert_eq!(field(&st, "c-2", "run_state").as_deref(), Some("completed"));

        // 접은 할 일도 볼 것이 없다
        change(&st, "c-3", "CANCELLED");
        note_end(&st, "c-3", "failed", Some(devtools::Exit { code: Some(1), signal: None }));
        assert!(field(&st, "c-3", "run_attention").is_none());

        // 없는 할 일은 조용히 넘어간다
        note_end(&st, "ghost", "failed", None);

        // 새로 시작하면 지난 신호가 지워진다
        clear_marks(&st, "c-1");
        assert!(field(&st, "c-1", "run_attention").is_none());
        assert!(field(&st, "c-1", "run_state").is_none());
        assert_eq!(st.ws.read("change", "c-1").unwrap().unwrap().get_u64("run_resumes"), Some(0));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn automatic_retries_stop_at_the_cap_and_paused_items_never_resume() {
        let (st, root) = app("retry");
        change(&st, "c-1", "BUILD");
        assert!(resume_allowed(&st, "c-1"), "첫 재시도");
        assert!(resume_allowed(&st, "c-1"), "두 번째 재시도");
        assert!(!resume_allowed(&st, "c-1"), "상한을 넘으면 멈춘다");
        assert_eq!(field(&st, "c-1", "run_attention").as_deref(), Some("retry_spent"));
        assert_eq!(st.ws.read("change", "c-1").unwrap().unwrap().get_u64("run_resumes"), Some(MAX_RESUMES));

        // 사람이 새로 시작하면 횟수가 새로 세어진다
        clear_marks(&st, "c-1");
        assert!(resume_allowed(&st, "c-1"));

        // 사람이 멈추거나 접은 할 일은 턴 중간에 끊겼어도 다시 띄우지 않는다 (결정 ④)
        for status in ["PAUSED", "CANCELLED"] {
            change(&st, "c-2", status);
            assert!(!resume_allowed(&st, "c-2"), "{status} 는 다시 띄우지 않는다");
            assert_eq!(
                st.ws.read("change", "c-2").unwrap().unwrap().get_u64("run_resumes"),
                None,
                "횟수를 쓰지 않는다"
            );
        }

        // 할 일 문서가 없으면 지금처럼 띄운다 (막지 않는다)
        assert!(resume_allowed(&st, "ghost"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
