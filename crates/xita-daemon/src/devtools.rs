//! `/v1/dev/…` — 제품 채팅 오른쪽 사이드바 (xita 웹): 탐색기 · Git · 터미널.
//!
//! xita 데스크탑은 같은 일을 앱 안에서 직접 한다 (파일 읽기·git·SwiftTerm). 브라우저는 그럴 수 없어 데몬이 대신한다.
//!
//! /* 제품 사이드바 API (새)
//!  * 변경 전 정책: 데몬은 파일 목록·git·셸을 화면에 직접 주지 않았다 (에이전트 도구로만 썼다).
//!  * 변경 후 정책: 토큰이 있는 호출자에게 폴더 목록·파일 미리보기·git 상태/diff/커밋·로그인 셸(PTY)을 준다.
//!  *   터미널 출력은 SSE(base64 조각), 입력·크기는 POST 로 받는다. 터미널은 데몬이 떠 있는 동안 남아 다시 붙을 수 있다.
//!  * 변경 이유: xita 웹 제품 채팅에도 데스크탑과 같은 터미널·탐색기·git 사이드바를 주기 위해 (사용자 요청).
//!  * 영향 범위: 새 경로만. 토큰이 곧 이 맥 사용자 권한의 셸이 되므로 토큰 보관(0600 파일, sessionStorage)이 더 중요해진다. */

use std::collections::HashMap;
use std::convert::Infallible;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use axum::extract::{Path as UrlPath, Query};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::{ApiResult, Shared, err};

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/v1/dev/files", get(files))
        .route("/v1/dev/file", get(file))
        .route("/v1/dev/file/save", post(file_save))
        .route("/v1/dev/open", post(open))
        .route("/v1/dev/git/repos", post(git_repos))
        .route("/v1/dev/git", get(git_status))
        .route("/v1/dev/git/diff", get(git_diff))
        .route("/v1/dev/git/commit", post(git_commit))
        .route("/v1/dev/git/branches", get(git_branches))
        .route("/v1/dev/git/switch", post(git_switch))
        .route("/v1/dev/term", post(term_open))
        .route("/v1/dev/term/{id}/stream", get(term_stream))
        .route("/v1/dev/term/{id}/input", post(term_input))
        .route("/v1/dev/term/{id}/resize", post(term_resize))
        .route("/v1/dev/term/{id}/close", post(term_close))
}

fn bad(msg: impl ToString) -> (StatusCode, Json<Value>) {
    err(StatusCode::BAD_REQUEST, msg)
}

/// 절대 경로만 받는다 (`~` 는 홈으로)
fn abs(raw: &str) -> ApiResult<PathBuf> {
    let p = match raw.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest),
        None => PathBuf::from(raw),
    };
    if !p.is_absolute() {
        return Err(bad("absolute path required"));
    }
    Ok(p)
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> ApiResult<T> + Send + 'static) -> ApiResult<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?
}

// ---- 탐색기 -----------------------------------------------------------------------

/// 목록에서 감추는 이름 (빌드 산출물·의존성) — xita 데스크탑 탐색기와 같다
const HIDDEN: &[&str] = &[
    ".git",
    ".build",
    "build",
    "node_modules",
    "DerivedData",
    ".gradle",
    "target",
    ".DS_Store",
    "dist",
    ".idea",
    ".swiftpm",
];

#[derive(Deserialize)]
struct PathQuery {
    path: String,
}

fn list_dir(dir: &Path) -> std::io::Result<Vec<Value>> {
    let mut rows: Vec<(bool, String, u64)> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if HIDDEN.contains(&name.as_str()) {
                return None;
            }
            // 링크는 따라가서 폴더인지 본다
            let meta = std::fs::metadata(e.path()).ok()?;
            Some((meta.is_dir(), name, meta.len()))
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())));
    Ok(rows.into_iter().map(|(dir, name, size)| json!({"name": name, "dir": dir, "size": size})).collect())
}

async fn files(Query(q): Query<PathQuery>) -> ApiResult<Json<Value>> {
    let dir = abs(&q.path)?;
    blocking(move || {
        let entries = list_dir(&dir).map_err(|e| bad(format!("{}: {e}", dir.display())))?;
        Ok(Json(json!({"path": dir, "entries": entries})))
    })
    .await
}

/// 미리 보는 최대 크기 (데스크탑과 같다)
const PREVIEW_MAX: u64 = 400_000;
/// 그림으로 미리 보는 최대 크기 — 화면이 data URL 로 받아 그린다
const IMAGE_MAX: u64 = 10_000_000;

/// 탐색기가 그림으로 그리는 확장자의 MIME (브라우저 `<img>` 가 그리는 것만)
fn image_mime(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "avif" => "image/avif",
        _ => return None,
    })
}

/* 파일 미리보기 — 그림 (변경, 2026-11-17)
 * 변경 전 정책: 400KB 이하 UTF-8 글만 `text` 로 주고, 그 밖은 `binary`(그림 포함)나 `too_large` 로 내용 없이 답했다.
 *   SVG 는 글이라 소스 그대로 `text` 로 갔다.
 * 변경 후 정책: 그림 확장자(png·jpg·gif·webp·svg·bmp·ico·avif)는 10MB 까지 `image`(data URL, base64)로 준다 — `text` 는 null.
 *   10MB 를 넘으면 `too_large`. 그 밖의 파일은 예전 그대로.
 * 변경 이유: 탐색기에서 그림은 그려서 보여 주기 (소유자 2026-11-17).
 * 영향 범위: `/v1/dev/file` 의 그림 파일 응답에 `image` 가 생기고 SVG 는 `text` 대신 `image` 로 간다. 다른 파일은 그대로. */
async fn file(Query(q): Query<PathQuery>) -> ApiResult<Json<Value>> {
    let path = abs(&q.path)?;
    blocking(move || {
        let meta = std::fs::metadata(&path).map_err(|e| bad(format!("{}: {e}", path.display())))?;
        if meta.is_dir() {
            return Err(bad("is a directory"));
        }
        let size = meta.len();
        if let Some(mime) = image_mime(&path) {
            if size > IMAGE_MAX {
                return Ok(Json(json!({"path": path, "size": size, "text": null, "note": "too_large"})));
            }
            let bytes = std::fs::read(&path).map_err(bad)?;
            let image = format!("data:{mime};base64,{}", b64(&bytes));
            return Ok(Json(json!({"path": path, "size": size, "text": null, "image": image})));
        }
        if size > PREVIEW_MAX {
            return Ok(Json(json!({"path": path, "size": size, "text": null, "note": "too_large"})));
        }
        let bytes = std::fs::read(&path).map_err(bad)?;
        Ok(Json(match String::from_utf8(bytes) {
            Ok(text) => json!({"path": path, "size": size, "text": text}),
            Err(_) => json!({"path": path, "size": size, "text": null, "note": "binary"}),
        }))
    })
    .await
}

#[derive(Deserialize)]
struct SaveReq {
    path: String,
    text: String,
}

/* 파일 저장 (새, 2026-11-17) — 탐색기 코드 에디터
 * 변경 전 정책: 탐색기는 읽기 전용이었다 — 데몬에 파일 쓰는 API 가 없었다.
 * 변경 후 정책: 화면이 편집한 글을 POST /v1/dev/file/save {path, text} 로 보내면 그 파일에 쓴다.
 *   이미 있는 일반 파일만(새 파일 생성·폴더 덮어쓰기 거절), 미리보기 한도(400KB)까지만 받는다.
 *   같은 폴더의 임시 파일에 쓴 뒤 rename 으로 교체(쓰다 말아도 원본이 반쪽이 되지 않는다) — 기존 파일 권한은 유지한다.
 * 변경 이유: 탐색기에서 파일 편집·저장 (소유자 2026-11-17).
 * 영향 범위: 새 경로만. 토큰이 있는 호출자의 파일 쓰기 — 터미널·git 커밋과 같은 권한 범위. */
async fn file_save(Json(body): Json<SaveReq>) -> ApiResult<Json<Value>> {
    let path = abs(&body.path)?;
    if body.text.len() as u64 > PREVIEW_MAX {
        return Err(bad("too large to save"));
    }
    blocking(move || {
        let meta = std::fs::metadata(&path).map_err(|e| bad(format!("{}: {e}", path.display())))?;
        if !meta.is_file() {
            return Err(bad("not an existing file"));
        }
        let tmp = PathBuf::from(format!("{}.xita-save-tmp", path.display()));
        std::fs::write(&tmp, body.text.as_bytes()).map_err(|e| bad(format!("write: {e}")))?;
        // 원래 파일의 권한을 임시 파일에 옮긴다 (rename 이 권한을 바꾸지 않게)
        let _ = std::fs::set_permissions(&tmp, meta.permissions());
        std::fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            bad(format!("rename: {e}"))
        })?;
        Ok(Json(json!({"ok": true, "size": body.text.len()})))
    })
    .await
}

#[derive(Deserialize)]
struct OpenReq {
    path: String,
    /// true 면 Finder 에서 그 파일을 고른 채로 연다
    #[serde(default)]
    reveal: bool,
}

/// 이 맥의 기본 앱(또는 Finder)으로 연다
async fn open(Json(body): Json<OpenReq>) -> ApiResult<Json<Value>> {
    let path = abs(&body.path)?;
    if !path.exists() {
        return Err(bad("not found"));
    }
    let mut cmd = Command::new("/usr/bin/open");
    if body.reveal {
        cmd.arg("-R");
    }
    let ok = cmd.arg(&path).status().map(|s| s.success()).unwrap_or(false);
    Ok(Json(json!({"ok": ok})))
}

// ---- Git --------------------------------------------------------------------------

fn git(dir: &Path, args: &[&str]) -> (bool, String) {
    match Command::new("git").arg("-C").arg(dir).args(args).stdin(Stdio::null()).output() {
        Ok(o) => {
            let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
            if !o.status.success() {
                text.push_str(&String::from_utf8_lossy(&o.stderr));
            }
            (o.status.success(), text)
        }
        Err(e) => (false, e.to_string()),
    }
}

/// `git status --porcelain` 한 줄 → (상태 코드, 경로). 이름 바꿈은 새 경로.
fn parse_status(out: &str) -> Vec<Value> {
    out.lines()
        .filter(|l| l.len() > 3)
        .map(|l| {
            let code = l[..2].trim().to_string();
            let path = l[3..].rsplit(" -> ").next().unwrap_or(&l[3..]).trim_matches('"').to_string();
            json!({"code": code, "path": path})
        })
        .collect()
}

#[derive(Deserialize)]
struct ReposReq {
    dirs: Vec<String>,
}

/// 폴더들의 git 저장소 맨 위 (중복 제거). 모노레포면 하나, 여러 저장소 묶음이면 여럿
async fn git_repos(Json(body): Json<ReposReq>) -> ApiResult<Json<Value>> {
    let dirs = body.dirs.iter().map(|d| abs(d)).collect::<ApiResult<Vec<_>>>()?;
    blocking(move || {
        let mut seen: Vec<String> = Vec::new();
        for d in dirs {
            let (ok, out) = git(&d, &["rev-parse", "--show-toplevel"]);
            let top = out.trim().to_string();
            if ok && !top.is_empty() && !seen.contains(&top) {
                seen.push(top);
            }
        }
        Ok(Json(json!({"repos": seen})))
    })
    .await
}

#[derive(Deserialize)]
struct RepoQuery {
    repo: String,
    path: Option<String>,
}

async fn git_status(Query(q): Query<RepoQuery>) -> ApiResult<Json<Value>> {
    let repo = abs(&q.repo)?;
    blocking(move || {
        let (ok, branch) = git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]);
        if !ok {
            return Err(bad(branch.trim()));
        }
        let changes = parse_status(&git(&repo, &["status", "--porcelain"]).1);
        let log: Vec<String> =
            git(&repo, &["log", "-15", "--format=%h  %s  · %cr"]).1.lines().map(str::to_string).collect();
        Ok(Json(json!({"repo": repo, "branch": branch.trim(), "changes": changes, "log": log})))
    })
    .await
}

/// 한 파일의 diff. 아직 git 이 모르는 새 파일은 내용을 그대로 준다.
async fn git_diff(Query(q): Query<RepoQuery>) -> ApiResult<Json<Value>> {
    let repo = abs(&q.repo)?;
    let Some(rel) = q.path.filter(|p| !p.is_empty() && !p.starts_with('/') && !p.split('/').any(|s| s == "..")) else {
        return Err(bad("path required"));
    };
    blocking(move || {
        let untracked = !git(&repo, &["ls-files", "--error-unmatch", "--", &rel]).0;
        let text = if untracked {
            let body = std::fs::read(repo.join(&rel)).ok().and_then(|b| String::from_utf8(b).ok()).unwrap_or_default();
            format!("새 파일\n\n{body}")
        } else {
            git(&repo, &["diff", "HEAD", "--", &rel]).1
        };
        Ok(Json(json!({"text": text.chars().take(200_000).collect::<String>()})))
    })
    .await
}

#[derive(Deserialize)]
struct CommitReq {
    repo: String,
    message: String,
}

/* 커밋 (xita 웹 Git 탭)
 * 변경 전 정책: 커밋은 xita 데스크탑 Git 탭(확인 창)이나 에이전트만 했다.
 * 변경 후 정책: 화면이 확인을 받은 뒤 부른다. 모든 변경을 올리고(`add -A`) 받은 메시지로 커밋한다 — 데스크탑과 같다. push 는 하지 않는다.
 * 변경 이유: 웹 사이드바도 데스크탑과 같은 일을 하게 (사용자 요청).
 * 영향 범위: 그 저장소의 작업 트리·로컬 브랜치 하나. */
async fn git_commit(Json(body): Json<CommitReq>) -> ApiResult<Json<Value>> {
    let repo = abs(&body.repo)?;
    let msg = body.message.trim().to_string();
    if msg.is_empty() {
        return Err(bad("message is empty"));
    }
    blocking(move || {
        let (ok, out) = git(&repo, &["add", "-A"]);
        if !ok {
            return Ok(Json(json!({"ok": false, "output": out})));
        }
        let (ok, out) = git(&repo, &["commit", "-m", &msg]);
        Ok(Json(json!({"ok": ok, "output": out.chars().take(2000).collect::<String>()})))
    })
    .await
}

/// 로컬 브랜치 이름들 (이름순). detached HEAD 같은 `(…)` 줄은 뺀다.
fn local_branches(repo: &Path) -> Vec<String> {
    git(repo, &["branch", "--format=%(refname:short)"])
        .1
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('('))
        .map(str::to_string)
        .collect()
}

/* 브랜치 목록·바꾸기 (xita 웹 채팅 상태 줄)
 * 변경 전 정책: 채팅 상태 줄은 지금 브랜치 이름만 보였고, 브랜치를 바꾸려면 터미널에서 git 을 직접 썼다.
 * 변경 후 정책: 로컬 브랜치 목록과 지금 브랜치를 주고, 목록에 있는 로컬 브랜치로만 `git switch` 한다.
 *   커밋 안 한 변경이 덮이면 git 이 거절하고 그 출력을 그대로 돌려준다 (강제로 바꾸지 않는다).
 * 변경 이유: 상태 줄 브랜치를 눌러 목록을 보고 바로 바꾸게 (소유자 2026-11-04).
 * 영향 범위: 그 저장소의 작업 트리·HEAD. 원격·새 브랜치 만들기는 하지 않는다. */
async fn git_branches(Query(q): Query<RepoQuery>) -> ApiResult<Json<Value>> {
    let repo = abs(&q.repo)?;
    blocking(move || {
        let (ok, current) = git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]);
        if !ok {
            return Err(bad(current.trim()));
        }
        Ok(Json(json!({"current": current.trim(), "branches": local_branches(&repo)})))
    })
    .await
}

#[derive(Deserialize)]
struct SwitchReq {
    repo: String,
    branch: String,
}

async fn git_switch(Json(body): Json<SwitchReq>) -> ApiResult<Json<Value>> {
    let repo = abs(&body.repo)?;
    let branch = body.branch.trim().to_string();
    blocking(move || {
        // 목록에 있는 이름만 받는다 (옵션처럼 보이는 값·없는 브랜치를 git 에 넘기지 않는다)
        if !local_branches(&repo).contains(&branch) {
            return Err(bad("unknown branch"));
        }
        let (ok, out) = git(&repo, &["switch", &branch]);
        Ok(Json(json!({"ok": ok, "output": out.chars().take(2000).collect::<String>()})))
    })
    .await
}

// ---- 터미널 -----------------------------------------------------------------------

/// 다시 붙을 때 먼저 보내는 최근 출력 크기
const SCROLLBACK: usize = 256 * 1024;
/// 한 데몬에서 동시에 여는 터미널 수
const MAX_TERMS: usize = 16;

/// 끝난 프로세스의 종료 상태. 신호로 죽었으면 `code` 가 없고 `signal` 이 있다. 둘 다 없으면 알 수 없음.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Exit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

impl Exit {
    /// 화면·API 가 쓰는 JSON (`null` = 모르는 값)
    pub(crate) fn to_json(self) -> Value {
        json!({"code": self.code, "signal": self.signal})
    }
}

pub(crate) struct Out {
    buf: Vec<u8>,
    /// `None` = 셸이 끝남
    tx: broadcast::Sender<Option<Vec<u8>>>,
    /// `None` = 아직 도는 중
    exit: Option<Exit>,
}

pub(crate) struct Term {
    master: File,
    pid: i32,
    out: Mutex<Out>,
}

impl Term {
    pub(crate) fn exited(&self) -> bool {
        self.exit().is_some()
    }

    /// 끝난 프로세스의 종료 상태 (`None` = 아직 도는 중)
    pub(crate) fn exit(&self) -> Option<Exit> {
        self.out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).exit
    }

    /// 프로세스 묶음을 끝낸다
    pub(crate) fn hang_up(&self) {
        // SAFETY: setsid 로 만든 프로세스 묶음에 신호만 보낸다
        unsafe { libc::kill(-self.pid, libc::SIGHUP) };
    }

    pub(crate) fn write(&self, data: &[u8]) -> std::io::Result<()> {
        (&self.master).write_all(data)
    }

    pub(crate) fn resize(&self, cols: u16, rows: u16) {
        let ws = winsize(cols, rows);
        // SAFETY: 살아 있는 master fd 와 지역 winsize
        unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
    }
}

fn terms() -> &'static Mutex<HashMap<String, Arc<Term>>> {
    static TERMS: OnceLock<Mutex<HashMap<String, Arc<Term>>>> = OnceLock::new();
    TERMS.get_or_init(Default::default)
}

fn winsize(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize { ws_row: rows.max(2), ws_col: cols.max(10), ws_xpixel: 0, ws_ypixel: 0 }
}

/// PTY 를 열고 `shell -l` 을 그 폴더에서 띄운다. 출력은 스레드 하나가 읽어 보관·전달한다.
fn spawn(shell: &str, cwd: &Path, cols: u16, rows: u16) -> std::io::Result<Arc<Term>> {
    let mut cmd = Command::new(shell);
    cmd.arg("-l");
    spawn_command(cmd, cwd, cols, rows)
}

/// 주어진 명령을 PTY 에서 그 폴더로 띄운다 (`spawn` 과 작업 실행 `runs` 가 같이 쓴다)
pub(crate) fn spawn_command(mut cmd: Command, cwd: &Path, cols: u16, rows: u16) -> std::io::Result<Arc<Term>> {
    let (mut m, mut s): (libc::c_int, libc::c_int) = (0, 0);
    let mut ws = winsize(cols, rows);
    // SAFETY: 출력 인자는 모두 유효한 지역 변수를 가리킨다
    if unsafe { libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null_mut(), &mut ws) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: openpty 가 막 연 fd 라 다른 소유자가 없다
    let (master, slave) = unsafe { (File::from_raw_fd(m), OwnedFd::from_raw_fd(s)) };
    // 셸이 master 를 물려받지 않게
    unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    cmd.current_dir(cwd)
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    if std::env::var_os("LANG").is_none() {
        cmd.env("LANG", "ko_KR.UTF-8");
    }
    // SAFETY: fork 뒤 exec 전에는 async-signal-safe 호출(setsid·ioctl)만 한다
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    // slave 쪽 fd 는 셸만 들고 있어야 셸이 끝날 때 읽기가 끝난다
    drop(cmd);
    let (tx, _) = broadcast::channel(1024);
    let term = Arc::new(Term {
        master: master.try_clone()?,
        pid: child.id() as i32,
        out: Mutex::new(Out { buf: Vec::new(), tx, exit: None }),
    });
    let reader = term.clone();
    let mut src = master;
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match src.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut o = reader.out.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    o.buf.extend_from_slice(&chunk[..n]);
                    if o.buf.len() > SCROLLBACK {
                        let cut = o.buf.len() - SCROLLBACK;
                        o.buf.drain(..cut);
                    }
                    let _ = o.tx.send(Some(chunk[..n].to_vec()));
                }
            }
        }
        /* 종료 상태 보존 (변경, 2026-11-18)
         * 변경 전 정책: 자식의 종료 상태(`child.wait()`)를 버리고 `exited = true` 만 남겼다. 그래서 작업 실행이
         *   정상 완료인지 실패인지 구분할 수 없었고, 데스크탑·웹은 실패도 "끝남"으로만 보였다.
         * 변경 후 정책: 종료 코드와 신호를 남겨 `Term::exit()` 로 읽는다. `exited()` 는 그 유무로 판정한다.
         * 변경 이유: 실패한 작업 실행을 드러내야 한다 — 실패가 조용히 완료처럼 보이는 것이 가장 위험하다 (소유자 요청 2026-11-18).
         * 영향 범위: PTY 를 쓰는 모든 터미널(작업 실행·웹 터미널). `exited()` 의 뜻은 그대로라 기존 호출자는 영향 없다. */
        let exit = match child.wait() {
            Ok(s) => Exit { code: s.code(), signal: s.signal() },
            Err(_) => Exit { code: None, signal: None },
        };
        let mut o = reader.out.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        o.exit = Some(exit);
        let _ = o.tx.send(None);
    });
    Ok(term)
}

/// 웹 터미널을 모두 닫는다 (xita 웹을 끌 때)
pub fn close_all() {
    let all: Vec<Arc<Term>> =
        terms().lock().unwrap_or_else(std::sync::PoisonError::into_inner).drain().map(|(_, t)| t).collect();
    for t in all {
        t.hang_up();
    }
}

fn find(id: &str) -> ApiResult<Arc<Term>> {
    terms()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(id)
        .cloned()
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "terminal not found"))
}

#[derive(Deserialize)]
struct TermOpen {
    cwd: String,
    #[serde(default = "default_cols")]
    cols: u16,
    #[serde(default = "default_rows")]
    rows: u16,
}

fn default_cols() -> u16 {
    100
}
fn default_rows() -> u16 {
    30
}

async fn term_open(Json(body): Json<TermOpen>) -> ApiResult<Json<Value>> {
    let cwd = abs(&body.cwd)?;
    if !cwd.is_dir() {
        return Err(bad(format!("{}: not a directory", cwd.display())));
    }
    {
        let mut map = terms().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        map.retain(|_, t| !t.exited());
        if map.len() >= MAX_TERMS {
            return Err(err(StatusCode::TOO_MANY_REQUESTS, "too many terminals"));
        }
    }
    let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/zsh".into());
    let term = spawn(&shell, &cwd, body.cols, body.rows).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let id = format!("t{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));
    terms().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(id.clone(), term);
    Ok(Json(json!({"id": id, "cwd": cwd})))
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// 출력 흐름: 먼저 보관한 최근 출력(`data`), 그다음 새 출력(`data`), 셸이 끝나면 `exit`
async fn term_stream(
    UrlPath(id): UrlPath<String>,
) -> ApiResult<Sse<impl futures::Stream<Item = Result<Event, Infallible>>>> {
    Ok(stream(find(&id)?))
}

/// 터미널 출력 SSE (`/v1/dev/term/{id}/stream`·`/v1/runs/{id}/stream`)
///
/// /* exit 이벤트에 종료 상태 (변경, 2026-11-18)
///  * 변경 전 정책: 셸이 끝나면 `exit` 이벤트를 빈 `{}` 로 보냈다. 화면은 끝났다는 사실만 알았다.
///  * 변경 후 정책: `{"code":…,"signal":…}` 를 보낸다 (모르는 값은 null). 이미 끝난 터미널에 붙어도 같은 값을 받는다.
///  * 변경 이유: 실패로 끝난 작업 실행을 화면이 구분해야 한다 (소유자 요청 2026-11-18).
///  * 영향 범위: `exit` 이벤트의 data 뿐. 이벤트 이름·순서·`data` 조각은 그대로라 옛 화면은 계속 동작한다. */
pub(crate) fn stream(term: Arc<Term>) -> Sse<impl futures::Stream<Item = Result<Event, Infallible>>> {
    // 보관본과 구독을 같은 잠금 안에서 잡아 사이 출력이 빠지거나 겹치지 않게
    let (snap, rx, exit) = {
        let o = term.out.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        (o.buf.clone(), o.tx.subscribe(), o.exit)
    };
    let mut first = vec![Event::default().event("data").data(b64(&snap))];
    if let Some(e) = exit {
        first.push(Event::default().event("exit").data(e.to_json().to_string()));
    }
    let head = futures::stream::iter(first.into_iter().map(Ok));
    // 끝남 신호(None)는 종료 상태를 적은 뒤에 오므로, 받은 시점에 term.exit() 가 이미 채워져 있다
    let tail = futures::stream::unfold((rx, exit.is_some(), term), |(mut rx, done, t)| async move {
        if done {
            return None;
        }
        loop {
            match rx.recv().await {
                Ok(Some(bytes)) => {
                    return Some((Ok(Event::default().event("data").data(b64(&bytes))), (rx, false, t)));
                }
                Ok(None) => {
                    let data = t.exit().map_or_else(|| "{}".to_string(), |e| e.to_json().to_string());
                    return Some((Ok(Event::default().event("exit").data(data)), (rx, true, t)));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    use futures::StreamExt;
    Sse::new(head.chain(tail)).keep_alive(KeepAlive::default())
}

#[derive(Deserialize)]
struct TermInput {
    data: String,
}

async fn term_input(UrlPath(id): UrlPath<String>, Json(body): Json<TermInput>) -> ApiResult<Json<Value>> {
    find(&id)?.write(body.data.as_bytes()).map_err(|e| err(StatusCode::GONE, e))?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct TermSize {
    cols: u16,
    rows: u16,
}

async fn term_resize(UrlPath(id): UrlPath<String>, Json(body): Json<TermSize>) -> ApiResult<Json<Value>> {
    find(&id)?.resize(body.cols, body.rows);
    Ok(Json(json!({"ok": true})))
}

/// 셸 프로세스 묶음을 끝내고 목록에서 뺀다
async fn term_close(UrlPath(id): UrlPath<String>) -> ApiResult<Json<Value>> {
    let term = terms().lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&id);
    if let Some(t) = term {
        t.hang_up();
    }
    Ok(Json(json!({"ok": true})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_lines() {
        let rows = parse_status(" M src/a.rs\n?? new.txt\nR  old.rs -> new.rs\n");
        assert_eq!(rows[0], json!({"code": "M", "path": "src/a.rs"}));
        assert_eq!(rows[1], json!({"code": "??", "path": "new.txt"}));
        assert_eq!(rows[2], json!({"code": "R", "path": "new.rs"}));
    }

    #[test]
    fn listing_hides_build_dirs_and_sorts_folders_first() {
        let d = std::env::temp_dir().join(format!("xita-dev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("node_modules")).unwrap();
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(d.join("b.txt"), "x").unwrap();
        std::fs::write(d.join("A.md"), "x").unwrap();
        let names: Vec<String> =
            list_dir(&d).unwrap().iter().map(|v| v["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, ["src", "A.md", "b.txt"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn branches_list_and_switch_only_known_names() {
        let d = std::env::temp_dir().join(format!("xita-dev-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let run = |args: &[&str]| assert!(git(&d, args).0, "git {args:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "init"]);
        run(&["branch", "feature/x"]);
        assert_eq!(local_branches(&d), ["feature/x", "main"]);
        assert!(git(&d, &["switch", "feature/x"]).0);
        assert_eq!(git(&d, &["rev-parse", "--abbrev-ref", "HEAD"]).1.trim(), "feature/x");
        assert!(!local_branches(&d).contains(&"--orphan".to_string()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn relative_paths_are_rejected() {
        assert!(abs("src").is_err());
        assert!(abs("/tmp").is_ok());
    }

    #[test]
    fn image_extensions_map_to_mime() {
        assert_eq!(image_mime(Path::new("/x/a.PNG")), Some("image/png"));
        assert_eq!(image_mime(Path::new("/x/a.jpeg")), Some("image/jpeg"));
        assert_eq!(image_mime(Path::new("/x/a.svg")), Some("image/svg+xml"));
        assert_eq!(image_mime(Path::new("/x/a.txt")), None);
        assert_eq!(image_mime(Path::new("/x/noext")), None);
    }

    #[tokio::test]
    async fn file_preview_gives_images_as_data_url_and_keeps_text() {
        let d = std::env::temp_dir().join(format!("xita-dev-img-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let ask = |p: &Path| file(Query(PathQuery { path: p.to_string_lossy().into_owned() }));
        // 그림은 data URL, text 는 null
        let png = d.join("pic.png");
        std::fs::write(&png, [0x89, b'P', b'N', b'G', 0x0d, 0x0a]).unwrap();
        let r = ask(&png).await.unwrap().0;
        assert!(r["image"].as_str().unwrap().starts_with("data:image/png;base64,"), "{r}");
        assert!(r["text"].is_null());
        // SVG 도 그림으로 (예전엔 소스 text)
        let svg = d.join("icon.svg");
        std::fs::write(&svg, "<svg xmlns=\"http://www.w3.org/2000/svg\"/>").unwrap();
        let r = ask(&svg).await.unwrap().0;
        assert!(r["image"].as_str().unwrap().starts_with("data:image/svg+xml;base64,"), "{r}");
        // 글 파일은 예전 그대로
        let txt = d.join("a.txt");
        std::fs::write(&txt, "hi\n").unwrap();
        let r = ask(&txt).await.unwrap().0;
        assert_eq!(r["text"], "hi\n");
        assert!(r.get("image").is_none());
        // 그림이 아닌 바이너리는 그대로 binary
        let bin = d.join("a.bin");
        std::fs::write(&bin, [0xff, 0xfe, 0x00]).unwrap();
        let r = ask(&bin).await.unwrap().0;
        assert_eq!(r["note"], "binary");
        // 10MB 넘는 그림은 too_large
        let big = d.join("big.png");
        std::fs::write(&big, vec![0u8; (IMAGE_MAX + 1) as usize]).unwrap();
        let r = ask(&big).await.unwrap().0;
        assert_eq!(r["note"], "too_large");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn file_save_replaces_atomically_and_keeps_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("xita-dev-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("a.txt");
        std::fs::write(&f, "old").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        let save = |p: &Path, text: &str| {
            file_save(Json(SaveReq { path: p.to_string_lossy().into_owned(), text: text.to_string() }))
        };
        // 저장 → 내용 교체, 권한 유지, 임시 파일 없음
        let r = save(&f, "new\n한글").await.unwrap().0;
        assert_eq!(r["ok"], true);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "new\n한글");
        assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!f.with_file_name("a.txt.xita-save-tmp").exists());
        // 없는 파일·폴더는 거절 (새 파일 생성 안 함)
        assert!(save(&d.join("none.txt"), "x").await.is_err());
        assert!(save(&d, "x").await.is_err());
        // 한도(400KB) 초과 거절
        let big = "x".repeat(400_001);
        assert!(save(&f, &big).await.is_err());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "new\n한글", "거절 뒤 원본 그대로");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn pty_runs_a_shell_and_ends() {
        /* 로그인 프로파일과 무관하게 (변경)
         * 변경 전 정책: spawn()(-l 로그인 셸)로 띄워 그 안에서 echo·exit 를 확인했다 — ~/.profile 이 끝나지 않는
         *   셸을 만드는 맥(예: kiro-cli init 훅이 물려 있으면)에서는 셸이 exit 를 먹지 않아 테스트가 환경마다 깨졌다.
         * 변경 후 정책: spawn_command 로 로그인 없는 /bin/sh 를 띄운다 — 이 테스트가 보려는 것은 PTY 배선(출력·종료 감지)이지
         *   사용자 셸 프로파일이 아니다. 실제 터미널의 -l 은 그대로.
         * 변경 이유: 이 맥에서만 "shell did not exit" 로 릴리스 테스트가 막혔다 (2026-11-12).
         * 영향 범위: 테스트만. 제품 터미널(spawn) 동작은 그대로. */
        let cmd = Command::new("/bin/sh");
        let term = spawn_command(cmd, Path::new("/"), 80, 24).expect("spawn");
        let mut rx = term.out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).tx.subscribe();
        (&term.master).write_all(b"echo xita-$((40+2))\nexit\n").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            {
                let o = term.out.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if o.exit.is_some() {
                    break;
                }
            }
            assert!(std::time::Instant::now() < deadline, "shell did not exit");
            let _ = rx.try_recv();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let text = String::from_utf8_lossy(&term.out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).buf)
            .into_owned();
        assert!(text.contains("xita-42"), "{text}");
    }
}
