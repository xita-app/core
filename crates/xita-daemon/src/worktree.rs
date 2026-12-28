//! `/v1/worktrees` — 원래 폴더가 쓰이는 중일 때만 만드는 분리 폴더(git worktree)와 합치기·버리기.
//!
//! /* 분리 폴더 (새, 2026-12-28)
//!  * 변경 전 정책: 한 폴더에는 작업 하나만 돌았다. 이미 도는 작업이 있으면 새 작업은 409 로 거절했다.
//!  * 변경 후 정책: 그 자리에서만 `<제품 폴더>/.xita/worktrees/<id>` 에 분리 폴더와 새 브랜치 `xita/<id>` 를 만들어 거기서 일한다.
//!  *   원래 브랜치에 합치는 것은 사람이 누를 때만 한다: 남은 변경 커밋 → 최신 원래 브랜치 위로 옮기기 → 검증 → 빨리감기 합치기.
//!  *   충돌하거나 검증이 실패하면 멈추고 이유를 남기며, 원래 폴더는 바뀌지 않는다. 합치면 분리 폴더와 브랜치를 지운다.
//!  *   안 합친 분리 폴더는 사람이 버리기를 누를 때까지 남는다.
//!  *   제품 폴더 안에 두는 까닭: 제품은 작업 폴더의 위 경로로 찾으므로 화면·도구의 제품 연결이 그대로 된다.
//!  * 변경 이유: 같은 제품의 작업을 섞이지 않게 동시에 하기 위해 (사용자 요청 2026-12-28).
//!  * 영향 범위: 폴더가 겹칠 때뿐이다. git 저장소가 아니거나(저장소 여럿을 묶은 폴더 포함) 브랜치 위가 아니면 전처럼 거절한다. */

use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::extract::{ConnectInfo, Path as UrlPath, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{ApiResult, Shared, err, runs};

/// 합치기 전 검증 하나의 시간 한도
const CHECK_LIMIT: Duration = Duration::from_secs(30 * 60);
/// 검증 실패 이유로 남기는 출력 끝부분 (글자)
const TAIL_CHARS: usize = 600;
/// git 에 없지만 빌드에 필요한 파일. 제품마다 더 있으면 `<제품 폴더>/.xita/worktree-files` 에 한 줄에 하나씩 적는다
const LOCAL_FILES: &[&str] = &["local.properties"];
const LOCAL_LIST: &str = ".xita/worktree-files";
/// 저장소가 무시할 경로 (`info/exclude` 에 적어 커밋되는 파일은 건드리지 않는다)
const EXCLUDES: &[&str] = &[".xita/worktrees/", ".xita/*-handoff.md"];

/// 분리 폴더 하나 (`$XITA_HOME/worktrees.json` 한 줄)
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Split {
    /// 할 일 id 또는 보고함 제안 id
    pub id: String,
    pub title: String,
    pub product: String,
    /// 이어진 할 일 (없을 수 있다)
    #[serde(default)]
    pub change: String,
    /// 원래 작업 폴더와 그 저장소의 맨 위
    pub repo: PathBuf,
    pub top: PathBuf,
    /// 분리 폴더의 맨 위와 그 안의 작업 폴더 (제품 폴더가 저장소의 하위 폴더면 그 자리)
    pub root: PathBuf,
    pub cwd: PathBuf,
    pub branch: String,
    /// 합칠 원래 브랜치와 갈라진 커밋
    pub into: String,
    pub base: String,
    pub created_ms: u64,
    /// 마지막 합치기가 멈춘 이유
    #[serde(default)]
    pub error: String,
}

fn file(home: &Path) -> PathBuf {
    home.join("worktrees.json")
}

fn lock() -> MutexGuard<'static, ()> {
    static REG: Mutex<()> = Mutex::new(());
    REG.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn load(home: &Path) -> Vec<Split> {
    std::fs::read_to_string(file(home)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save(home: &Path, list: &[Split]) -> Result<(), String> {
    std::fs::create_dir_all(home).map_err(|e| e.to_string())?;
    let text = serde_json::to_string_pretty(list).map_err(|e| e.to_string())?;
    xita_domain::store::atomic_write(&file(home), &(text + "\n")).map_err(|e| e.to_string())
}

/// 아직 합치거나 버리지 않은 분리 폴더
pub fn find(home: &Path, id: &str) -> Option<Split> {
    load(home).into_iter().find(|s| s.id == id && s.cwd.is_dir())
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(["-c", "core.quotePath=false", "-C"])
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string());
    }
    let text = format!("{}\n{}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    Err(tail(&text))
}

fn tail(text: &str) -> String {
    let t = text.trim();
    let skip = t.chars().count().saturating_sub(TAIL_CHARS);
    t.chars().skip(skip).collect()
}

/// 폴더·브랜치 이름에 쓸 수 있게
fn slug(id: &str) -> String {
    let s: String = id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '-' }).take(80).collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() { "work".into() } else { s }
}

fn canon(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// 분리 폴더를 만든다. 이 id 의 것이 이미 있으면 그것을 돌려준다 (다시 시작해도 하던 자리에서 잇는다)
pub fn create(home: &Path, repo: &Path, id: &str, title: &str, product: &str, change: &str) -> Result<Split, String> {
    let _g = lock();
    let mut list = load(home);
    if let Some(s) = list.iter().find(|s| s.id == id && s.cwd.is_dir()) {
        return Ok(s.clone());
    }
    let repo = canon(repo);
    let top = canon(Path::new(&git(&repo, &["rev-parse", "--show-toplevel"])?));
    let rel = repo.strip_prefix(&top).map_err(|e| e.to_string())?.to_path_buf();
    let into = git(&repo, &["symbolic-ref", "--short", "HEAD"])?;
    let base = git(&repo, &["rev-parse", "HEAD"])?;
    exclude(&repo)?;
    let name = slug(id);
    let dir = repo.join(".xita").join("worktrees");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // 사람이 폴더만 지웠거나 옛 브랜치가 남아 있으면 번호를 붙여 피한다 (남은 것은 지우지 않는다)
    let _ = git(&repo, &["worktree", "prune"]);
    let free = |n: &str| {
        !dir.join(n).exists() && git(&repo, &["show-ref", "--verify", "-q", &format!("refs/heads/xita/{n}")]).is_err()
    };
    let name = std::iter::once(name.clone())
        .chain((2..100).map(|n| format!("{name}-{n}")))
        .find(|n| free(n))
        .ok_or("쓸 수 있는 분리 폴더 이름이 없습니다")?;
    let (root, branch) = (dir.join(&name), format!("xita/{name}"));
    let path = root.display().to_string();
    git(&repo, &["worktree", "add", "-q", "-b", &branch, &path, &base])?;
    let cwd = if rel.as_os_str().is_empty() { root.clone() } else { root.join(&rel) };
    let s = Split {
        id: id.into(),
        title: title.into(),
        product: product.into(),
        change: change.into(),
        repo: repo.clone(),
        top: top.clone(),
        root: root.clone(),
        cwd: cwd.clone(),
        branch,
        into,
        base,
        created_ms: xita_domain::approvals::now_ms(),
        error: String::new(),
    };
    let ready = if cwd.is_dir() {
        copy_local(&top, &root);
        copy_local(&repo, &cwd);
        copy_one(&repo, &cwd, &format!(".xita/{id}-handoff.md"));
        list.retain(|x| x.id != id);
        list.push(s.clone());
        save(home, &list)
    } else {
        Err("제품 폴더가 저장소에 커밋돼 있지 않습니다".into())
    };
    if let Err(e) = ready {
        let _ = git(&s.repo, &["worktree", "remove", "--force", &path]);
        let _ = git(&s.repo, &["branch", "-D", &s.branch]);
        return Err(e);
    }
    Ok(s)
}

/// 분리 폴더와 위임 문서가 원래 저장소의 변경으로 보이거나 커밋되지 않게
fn exclude(repo: &Path) -> Result<(), String> {
    let common = git(repo, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    let p = Path::new(&common).join("info").join("exclude");
    let cur = std::fs::read_to_string(&p).unwrap_or_default();
    let add: Vec<&str> = EXCLUDES.iter().filter(|e| !cur.lines().any(|l| l.trim() == **e)).copied().collect();
    if add.is_empty() {
        return Ok(());
    }
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let gap = if cur.is_empty() || cur.ends_with('\n') { "" } else { "\n" };
    std::fs::write(&p, format!("{cur}{gap}{}\n", add.join("\n"))).map_err(|e| e.to_string())
}

fn copy_local(from: &Path, to: &Path) {
    let listed = std::fs::read_to_string(from.join(LOCAL_LIST)).unwrap_or_default();
    let more = listed.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'));
    for f in LOCAL_FILES.iter().copied().chain(more) {
        copy_one(from, to, f);
    }
}

/// 파일 하나를 같은 자리에. 폴더 밖을 가리키는 경로와 이미 있는 파일은 건너뛴다
fn copy_one(from: &Path, to: &Path, rel: &str) {
    let inside = Path::new(rel).components().all(|c| matches!(c, std::path::Component::Normal(_)));
    let (a, b) = (from.join(rel), to.join(rel));
    if !inside || !a.is_file() || b.exists() {
        return;
    }
    if let Some(d) = b.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Err(e) = std::fs::copy(&a, &b) {
        eprintln!("xitad: could not copy {rel} into the work folder: {e}");
    }
}

/// 그 폴더의 커밋하지 않은 변경 (파일 수)
fn dirty(dir: &Path) -> usize {
    git(dir, &["status", "--porcelain"]).map(|t| t.lines().count()).unwrap_or(0)
}

fn ahead(s: &Split) -> usize {
    let range = format!("refs/heads/{}..refs/heads/{}", s.into, s.branch);
    git(&s.root, &["rev-list", "--count", &range]).ok().and_then(|n| n.parse().ok()).unwrap_or(0)
}

/* 합치기 준비 — 분리 폴더 안에서만 일한다
 * 남은 변경을 커밋하고, 원래 브랜치가 앞서 나갔으면 그 위로 옮긴다. 충돌하면 옮기기 전으로 되돌리고 멈춘다.
 * 그 상태로 검증을 돌려, 원래 브랜치에 올라갈 코드 그대로 확인한다. */
fn prepare(s: &Split, checks: &BTreeMap<String, String>) -> Result<(), String> {
    // 데몬이 옮기는 도중에 꺼졌으면 되돌리고 다시 한다
    let _ = git(&s.root, &["rebase", "--abort"]);
    if dirty(&s.root) > 0 {
        git(&s.root, &["add", "-A"])?;
        let title = if s.title.trim().is_empty() { &s.id } else { s.title.trim() };
        git(&s.root, &["commit", "-q", "-m", title]).map_err(|e| format!("남은 변경을 커밋하지 못했습니다: {e}"))?;
    }
    if ahead(s) == 0 {
        return Err("합칠 변경이 없습니다. 필요 없으면 버리기로 정리하세요".into());
    }
    let into = format!("refs/heads/{}", s.into);
    if git(&s.root, &["merge-base", "--is-ancestor", &into, "HEAD"]).is_err()
        && let Err(e) = git(&s.root, &["rebase", &into])
    {
        let files = git(&s.root, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default();
        let _ = git(&s.root, &["rebase", "--abort"]);
        return Err(if files.is_empty() {
            format!("{} 위로 옮기지 못했습니다: {e}", s.into)
        } else {
            format!("{} 의 새 변경과 충돌합니다: {}", s.into, files.lines().collect::<Vec<_>>().join(", "))
        });
    }
    for (name, cmd) in checks {
        check(&s.root, cmd).map_err(|e| format!("검증 실패 ({name} · {cmd}): {e}"))?;
    }
    Ok(())
}

/// 검증 명령 하나를 로그인 셸로. 출력은 파일로 받아 길어도 막히지 않는다
fn check(dir: &Path, cmd: &str) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/zsh".into());
    let log = std::env::temp_dir().join(format!("xita-check-{}.log", xita_domain::store::uniq_suffix()));
    let out = std::fs::File::create(&log).map_err(|e| e.to_string())?;
    let errs = out.try_clone().map_err(|e| e.to_string())?;
    let mut child = Command::new(shell)
        .args(["-lc", cmd])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(errs)
        .process_group(0)
        .spawn()
        .map_err(|e| e.to_string())?;
    let until = std::time::Instant::now() + CHECK_LIMIT;
    let res = loop {
        match child.try_wait() {
            Ok(Some(st)) if st.success() => break Ok(()),
            Ok(Some(_)) => break Err(tail(&String::from_utf8_lossy(&std::fs::read(&log).unwrap_or_default()))),
            Ok(None) if std::time::Instant::now() >= until => {
                // 검증이 띄운 프로세스까지 함께 끝낸다
                unsafe { libc::killpg(child.id() as i32, libc::SIGKILL) };
                let _ = child.wait();
                break Err(format!("{}분 안에 끝나지 않았습니다", CHECK_LIMIT.as_secs() / 60));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(e) => break Err(e.to_string()),
        }
    };
    let _ = std::fs::remove_file(&log);
    res
}

/// 원래 브랜치에 빨리감기로 올린다. 원래 폴더의 커밋하지 않은 변경과 겹치면 git 이 거절하고 아무것도 바뀌지 않는다
fn land(s: &Split) -> Result<(), String> {
    let on = git(&s.top, &["symbolic-ref", "--short", "HEAD"]).unwrap_or_default();
    if on != s.into {
        return Err(format!("원래 폴더가 {} 브랜치가 아닙니다 (지금 {on})", s.into));
    }
    git(&s.top, &["merge", "-q", "--ff-only", &format!("refs/heads/{}", s.branch)])
        .map(|_| ())
        .map_err(|e| format!("원래 폴더에 올리지 못했습니다: {e}"))
}

/// 분리 폴더와 브랜치를 지우고 목록에서 뺀다
fn remove(home: &Path, s: &Split) -> Result<(), String> {
    let _g = lock();
    if s.root.exists() {
        git(&s.top, &["worktree", "remove", "--force", &s.root.display().to_string()])?;
    }
    let _ = git(&s.top, &["worktree", "prune"]);
    if let Err(e) = git(&s.top, &["branch", "-D", &s.branch]) {
        eprintln!("xitad: branch {} was not removed: {e}", s.branch);
    }
    let mut list = load(home);
    list.retain(|x| x.id != s.id);
    save(home, &list)
}

fn note(home: &Path, id: &str, error: &str) {
    let _g = lock();
    let mut list = load(home);
    if let Some(s) = list.iter_mut().find(|s| s.id == id) {
        s.error = error.into();
    }
    if let Err(e) = save(home, &list) {
        eprintln!("xitad: worktrees.json: {e}");
    }
}

/// 이 분리 폴더에서 일한 세션들
fn sessions_in(home: &Path, s: &Split) -> Vec<String> {
    let dirs = std::fs::read_dir(home.join("sessions")).into_iter().flatten().flatten();
    dirs.filter(|e| {
        std::fs::read_to_string(e.path().join("cwd")).is_ok_and(|c| canon(Path::new(c.trim())).starts_with(&s.root))
    })
    .map(|e| e.file_name().to_string_lossy().into_owned())
    .collect()
}

/// 분리 폴더에서 일한 세션 중 지금 턴이 도는 것이 있나
fn talking(st: &Shared, sids: &[String]) -> bool {
    let live = st.live.lock().unwrap_or_else(PoisonError::into_inner);
    sids.iter().filter_map(|id| live.get(id)).any(|l| l.cancel.lock().unwrap_or_else(PoisonError::into_inner).is_some())
}

/* 분리 폴더 치우기 — 터미널을 닫고, 그 세션들을 원래 제품 폴더로 되돌리고, 폴더와 브랜치를 지운다.
 * 세션을 되돌리지 않으면 폴더가 없어진 뒤 그 대화가 workspace 폴더로 열려 제품과 끊긴다. */
fn clear(st: &Shared, s: &Split) -> Result<(), String> {
    runs::close_in(st, &s.cwd);
    for sid in sessions_in(&st.home, s) {
        st.live.lock().unwrap_or_else(PoisonError::into_inner).remove(&sid);
        if let Err(e) = std::fs::write(st.home.join("sessions").join(&sid).join("cwd"), s.repo.display().to_string()) {
            eprintln!("xitad: session {sid}: {e}");
        }
    }
    if !s.change.is_empty() {
        mark(st, &s.change, None);
    }
    remove(&st.home, s)
}

/// 바뀐 것이 없으면 치운다 (남길 것이 없는 폴더가 쌓이지 않게). 치웠으면 true
pub fn clear_if_empty(st: &Shared, s: &Split) -> bool {
    let same = git(&s.root, &["rev-parse", "HEAD"]).is_ok_and(|h| h == s.base);
    same && dirty(&s.root) == 0 && clear(st, s).map_err(|e| eprintln!("xitad: {}: {e}", s.branch)).is_ok()
}

/// 할 일에 지금 일하는 폴더를 적는다 (마칠 때 이 폴더의 변경을 모은다). 빈 값이면 제품 폴더로 돌아간다
pub fn mark(st: &Shared, id: &str, dir: Option<&Path>) {
    let Ok(Some(mut d)) = st.ws.read("change", id) else { return };
    d.set("run_dir", dir.map(|p| p.display().to_string()).unwrap_or_default());
    if let Err(e) = st.ws.upsert("change", id, d) {
        eprintln!("xitad: {id}: {e}");
    }
}

// ---- API -------------------------------------------------------------------------

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/v1/worktrees", get(list_req))
        .route("/v1/worktrees/{id}/merge", post(merge_req))
        .route("/v1/worktrees/{id}/discard", post(discard_req))
}

/// 합치거나 버리는 중인 것 (두 번 눌러도 한 번만)
static ACTIVE: Mutex<Option<HashSet<String>>> = Mutex::new(None);

struct Active(String);

impl Active {
    fn begin(id: &str) -> Option<Self> {
        let mut g = ACTIVE.lock().unwrap_or_else(PoisonError::into_inner);
        g.get_or_insert_default().insert(id.to_string()).then(|| Self(id.to_string()))
    }

    fn has(id: &str) -> bool {
        ACTIVE.lock().unwrap_or_else(PoisonError::into_inner).as_ref().is_some_and(|s| s.contains(id))
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        if let Some(s) = ACTIVE.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            s.remove(&self.0);
        }
    }
}

fn row(st: &Shared, s: &Split) -> Value {
    json!({
        "id": s.id, "title": s.title, "product": s.product, "branch": s.branch, "into": s.into, "path": s.cwd,
        "created_ms": s.created_ms, "commits": ahead(s), "dirty": dirty(&s.root), "error": s.error,
        "merging": Active::has(&s.id), "working": runs::working_in(st, &s.cwd).is_some(),
    })
}

async fn list_req(State(st): State<Shared>, ConnectInfo(addr): ConnectInfo<SocketAddr>) -> ApiResult<Json<Value>> {
    runs::allowed(&st, &addr)?;
    let rows = tokio::task::spawn_blocking(move || {
        load(&st.home).iter().filter(|s| s.root.is_dir()).map(|s| row(&st, s)).collect::<Vec<_>>()
    });
    let rows = rows.await.map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(json!({"ok": true, "worktrees": rows})))
}

fn open(st: &Shared, id: &str) -> ApiResult<(Split, Active)> {
    let s = load(&st.home).into_iter().find(|s| s.id == id);
    let s = s.ok_or_else(|| err(StatusCode::NOT_FOUND, "분리 폴더를 찾지 못했습니다"))?;
    let a = Active::begin(id).ok_or_else(|| err(StatusCode::CONFLICT, "이미 합치거나 버리는 중입니다"))?;
    if talking(st, &sessions_in(&st.home, &s)) {
        return Err(err(StatusCode::CONFLICT, busy("대화".into())));
    }
    Ok((s, a))
}

fn busy(who: String) -> String {
    format!("다른 작업({who})이 도는 중입니다. 끝난 뒤 다시 누르세요")
}

/// 합치기를 시작하고 바로 돌아온다 (검증이 오래 걸린다). 결과는 목록에서 사라지거나 `error` 로 남는다
async fn merge_req(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<Json<Value>> {
    runs::allowed(&st, &addr)?;
    let (s, active) = open(&st, &id)?;
    let mine = runs::claim_folder(&st, &s.cwd, "합치기").map_err(|w| err(StatusCode::CONFLICT, busy(w)))?;
    note(&st.home, &id, "");
    tokio::task::spawn_blocking(move || {
        let (_active, _mine) = (active, mine);
        if let Err(e) = merge(&st, &s) {
            eprintln!("xitad: merge of {} stopped: {e}", s.branch);
            note(&st.home, &s.id, &e);
        }
    });
    Ok(Json(json!({"ok": true, "merging": true})))
}

pub(crate) fn merge(st: &Shared, s: &Split) -> Result<(), String> {
    let cfg = xita_harness::config::load(&crate::layers(&st.home)).map_err(|e| e.to_string())?;
    prepare(s, &xita_harness::verify::resolve_effective(&cfg.verification, &s.root).checks)?;
    // 원래 폴더는 올리는 순간에만 잡는다
    let _origin = runs::claim_folder(st, &s.repo, "합치기").map_err(busy)?;
    land(s)?;
    clear(st, s).map_err(|e| format!("합쳤지만 분리 폴더를 정리하지 못했습니다: {e}"))
}

/// 합치지 않고 버린다. 커밋한 것까지 사라지므로 화면이 먼저 확인받는다. 되살릴 수 있게 마지막 커밋을 데몬 로그와 응답에 남긴다
async fn discard_req(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<Json<Value>> {
    runs::allowed(&st, &addr)?;
    let (s, active) = open(&st, &id)?;
    let mine = runs::claim_folder(&st, &s.cwd, "버리기").map_err(|w| err(StatusCode::CONFLICT, busy(w)))?;
    let done = tokio::task::spawn_blocking(move || {
        let (_active, _mine) = (active, mine);
        let head = git(&s.top, &["rev-parse", &format!("refs/heads/{}", s.branch)]).unwrap_or_default();
        eprintln!("xitad: discarding {} (last commit {head})", s.branch);
        clear(&st, &s).map(|()| head)
    });
    let head = done.await.map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let head = head.map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(json!({"ok": true, "last_commit": head})))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) {
        git(dir, args).unwrap_or_else(|e| panic!("git {args:?}: {e}"));
    }

    fn setup(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("xita-wt-{tag}-{}", xita_domain::store::uniq_suffix()));
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh(&repo, &["init", "-q", "-b", "main"]);
        sh(&repo, &["config", "user.email", "user@example.com"]);
        sh(&repo, &["config", "user.name", "user"]);
        sh(&repo, &["config", "core.hooksPath", "/dev/null"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        std::fs::write(repo.join(".gitignore"), "local.properties\n").unwrap();
        sh(&repo, &["add", "."]);
        sh(&repo, &["commit", "-qm", "first"]);
        (root.join("home"), canon(&repo), root)
    }

    #[test]
    fn a_split_folder_is_invisible_to_the_repo_and_keeps_local_files() {
        let (home, repo, root) = setup("make");
        std::fs::write(repo.join("local.properties"), "sdk\n").unwrap();
        std::fs::create_dir_all(repo.join(".xita")).unwrap();
        std::fs::write(repo.join(".xita/worktree-files"), "extra.env\n../outside\n").unwrap();
        std::fs::write(repo.join("extra.env"), "x\n").unwrap();
        std::fs::write(repo.join(".xita/c-1-handoff.md"), "do\n").unwrap();
        let s = create(&home, &repo, "c-1", "할 일", "app", "c-1").unwrap();
        assert!(s.cwd.starts_with(&repo), "제품 폴더 안이라 제품 연결이 된다");
        assert_eq!((s.branch.as_str(), s.into.as_str()), ("xita/c-1", "main"));
        for f in ["a.txt", "local.properties", "extra.env", ".xita/c-1-handoff.md"] {
            assert!(s.cwd.join(f).is_file(), "{f}");
        }
        let st = git(&repo, &["status", "--porcelain", "-uall"]).unwrap();
        assert!(!st.contains("worktrees/") && !st.contains("handoff"), "{st}");
        assert_eq!(create(&home, &repo, "c-1", "할 일", "app", "c-1").unwrap(), s, "다시 시작하면 같은 폴더");
        assert!(create(&home, &root, "c-2", "", "", "").is_err(), "저장소가 아니면 만들지 않는다");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn merging_commits_moves_checks_and_cleans_up() {
        let (home, repo, root) = setup("merge");
        let s = create(&home, &repo, "c.1/x", "새 기능", "app", "").unwrap();
        let none = BTreeMap::new();
        assert!(prepare(&s, &none).unwrap_err().contains("합칠 변경이 없습니다"));
        std::fs::write(s.cwd.join("b.txt"), "new\n").unwrap();
        // 그 사이 원래 브랜치가 앞서 나갔고 커밋하지 않은 변경도 있다
        std::fs::write(repo.join("c.txt"), "main\n").unwrap();
        sh(&repo, &["add", "c.txt"]);
        sh(&repo, &["commit", "-qm", "second"]);
        std::fs::write(repo.join("a.txt"), "mine\n").unwrap();
        // 검증이 실패하면 원래 폴더는 그대로
        let bad = BTreeMap::from([("test".to_string(), "echo broken; exit 3".to_string())]);
        let e = prepare(&s, &bad).unwrap_err();
        assert!(e.contains("검증 실패") && e.contains("broken"), "{e}");
        assert!(!repo.join("b.txt").exists());
        // 검증은 합쳐질 코드(원래 브랜치의 새 커밋 포함)에서 돈다
        let good = BTreeMap::from([("test".to_string(), "test -f b.txt && test -f c.txt".to_string())]);
        prepare(&s, &good).unwrap();
        land(&s).unwrap();
        remove(&home, &s).unwrap();
        assert!(repo.join("b.txt").is_file());
        assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "mine\n", "커밋하지 않은 변경은 남는다");
        assert_eq!(git(&repo, &["log", "-1", "--format=%s"]).unwrap(), "새 기능");
        assert!(!s.root.exists() && load(&home).is_empty());
        assert!(git(&repo, &["show-ref", "--verify", "refs/heads/xita/c-1-x"]).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_conflict_or_an_overlapping_edit_changes_nothing() {
        let (home, repo, root) = setup("conflict");
        let s = create(&home, &repo, "c-1", "t", "app", "").unwrap();
        std::fs::write(s.cwd.join("a.txt"), "split\n").unwrap();
        // 원래 폴더에서 같은 파일을 고치는 중이면 올리지 않는다
        std::fs::write(repo.join("a.txt"), "editing\n").unwrap();
        prepare(&s, &BTreeMap::new()).unwrap();
        assert!(land(&s).is_err());
        assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "editing\n");
        // 커밋돼 충돌하면 파일 이름을 알리고 옮기기 전으로 돌아간다
        sh(&repo, &["commit", "-qam", "theirs"]);
        let before = git(&s.root, &["rev-parse", "HEAD"]).unwrap();
        let e = prepare(&s, &BTreeMap::new()).unwrap_err();
        assert!(e.contains("충돌") && e.contains("a.txt"), "{e}");
        assert_eq!(git(&s.root, &["rev-parse", "HEAD"]).unwrap(), before);
        assert_eq!(dirty(&s.root), 0);
        // 원래 폴더가 다른 브랜치면 올리지 않는다
        sh(&repo, &["switch", "-qc", "other"]);
        assert!(land(&s).unwrap_err().contains("main 브랜치가 아닙니다"));
        remove(&home, &s).unwrap();
        assert!(!s.root.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_product_in_a_subfolder_works_in_the_same_place() {
        let (home, repo, root) = setup("sub");
        let app = repo.join("AndroidApp");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("x.kt"), "x\n").unwrap();
        assert!(create(&home, &app, "c-0", "", "", "").is_err(), "커밋되지 않은 하위 폴더");
        assert!(!app.join(".xita/worktrees/c-0").exists());
        sh(&repo, &["add", "AndroidApp/x.kt"]);
        sh(&repo, &["commit", "-qm", "app"]);
        std::fs::write(app.join("local.properties"), "sdk\n").unwrap();
        let s = create(&home, &app, "c-1", "", "app", "").unwrap();
        assert!(s.cwd.ends_with("AndroidApp") && s.cwd.join("x.kt").is_file() && s.cwd.starts_with(&app));
        assert!(s.cwd.join("local.properties").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }
}
