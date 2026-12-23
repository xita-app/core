//! `/v1/deploy/*` — Android 빌드(`./gradlew bundleRelease`)와 Google Play 업로드 (옛 TS `portfolio/tools/deploy.py` 이식).
//!
//! - 순서: 서명·키 점검 → versionCode 올리기(숫자일 때만) → bundleRelease → edit → bundle 업로드 → 트랙 지정 → commit.
//! - 기준은 소유자의 옛 배포 도구 `deploy.py` 와 `portfolio/docs/deploy-setup.md`·`portfolio/docs/new-app-playbook.md`.
//! - 스토어 등록정보 업로드는 `listing.rs`. 작업표(같은 제품은 한 번에 하나)를 같이 쓴다.
//! - 프로덕션은 초안(draft)으로 올린다. `submit` 이면 심사까지 제출(completed)하고, 출시 이력이 없는 앱이라 거부되면 초안으로 되돌린다.
//! - `notes_only` 는 빌드·업로드 없이 트랙의 기존 릴리스 노트만 바꾼다. 노트는 ko-KR·en-US·ja-JP.
//! - 사람이 xita 웹에서 직접 시작하거나(같은 맥에서만, 프로덕션은 `confirmed`), 에이전트의 `deploy` 승인 요청이 승인되면 데몬이 시작한다.
//! - 앱 서명은 gradle 이 keystore.properties 로 한다. Play 키는 앱 폴더 `play-account.json` → 설정 `play_key` → 위 폴더의
//!   `secrets/play-account.json` 순서로 찾는다. 키 내용은 로그에 싣지 않는다.
//! - 작업은 메모리에만 있다 (데몬이 다시 뜨면 기록은 이벤트·승인 요청 결과로만 남는다).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use axum::extract::{ConnectInfo, Path as UrlPath, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use xita_domain::Workspace;

use super::{fail, google, keys, repo};
use crate::Shared;

pub(super) const PLAY_API: &str = "https://androidpublisher.googleapis.com/androidpublisher/v3";
pub(super) const PLAY_UPLOAD: &str = "https://androidpublisher.googleapis.com/upload/androidpublisher/v3";
pub const TRACKS: &[&str] = &["internal", "alpha", "beta", "production"];
/// 작업 로그 줄 수 상한 (옛 TS jobs 와 같다)
const LOG_LINES: usize = 800;
/// 빌드 시간 상한
const BUILD_SECS: u64 = 30 * 60;

pub fn routes() -> Router<Shared> {
    Router::new().route("/v1/deploy/jobs/{id}", get(job_get)).route("/v1/deploy/{product}", get(status).post(start_req))
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Opts {
    pub track: String,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub notes_en: Option<String>,
    #[serde(default)]
    pub notes_ja: Option<String>,
    /// 프로덕션을 초안 대신 심사 제출(completed)로. 출시 이력이 없는 앱은 초안으로 되돌린다
    #[serde(default)]
    pub submit: bool,
    /// 빌드·업로드 없이 트랙의 기존 릴리스 노트만 갱신
    #[serde(default)]
    pub notes_only: bool,
    #[serde(default = "yes")]
    pub bump: bool,
    #[serde(default)]
    pub dry_run: bool,
    /// 프로덕션 업로드를 사람이 확인했다 (승인된 요청은 승인이 확인이다)
    #[serde(default)]
    pub confirmed: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone)]
struct Job {
    id: String,
    product: String,
    track: String,
    dry_run: bool,
    status: &'static str,
    log: Vec<String>,
    started: String,
    finished: Option<String>,
    result: Value,
}

impl Job {
    fn json(&self) -> Value {
        json!({
            "id": self.id, "product": self.product, "track": self.track, "dry_run": self.dry_run,
            "status": self.status, "log": self.log, "started": self.started, "finished": self.finished,
            "result": self.result,
        })
    }
}

fn jobs() -> &'static Mutex<HashMap<String, Job>> {
    static J: OnceLock<Mutex<HashMap<String, Job>>> = OnceLock::new();
    J.get_or_init(Default::default)
}

pub(super) fn log(id: &str, line: impl Into<String>) {
    let mut j = jobs().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(job) = j.get_mut(id) {
        job.log.push(line.into());
        if job.log.len() > LOG_LINES {
            let cut = job.log.len() - LOG_LINES;
            job.log.drain(..cut);
        }
    }
}

pub(super) fn finish(id: &str, ok: bool, result: Value) {
    let mut j = jobs().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(job) = j.get_mut(id) {
        job.status = if ok { "done" } else { "failed" };
        job.finished = Some(xita_domain::store::now_iso());
        job.result = result;
    }
}

pub fn job_json(id: &str) -> Option<Value> {
    jobs().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(id).map(Job::json)
}

/// 작업표에 새 작업을 넣는다. 제품마다 한 번에 하나 (배포·등록정보 업로드 모두)
pub(super) fn begin(product: &str, track: &str, dry_run: bool) -> Result<String, String> {
    let id = format!("deploy-{}", xita_domain::store::uniq_suffix());
    let mut j = jobs().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if j.values().any(|x| x.product == product && x.status == "running") {
        return Err(format!("{product} 배포·업로드 작업이 이미 진행 중입니다"));
    }
    j.insert(
        id.clone(),
        Job {
            id: id.clone(),
            product: product.into(),
            track: track.into(),
            dry_run,
            status: "running",
            log: Vec::new(),
            started: xita_domain::store::now_iso(),
            finished: None,
            result: json!(null),
        },
    );
    Ok(id)
}

/// 승인 요청이면 작업을 띄우기 전에 running·작업 id 를 남긴다 (빨리 끝난 결과를 나중 쓰기가 덮지 않게)
pub(super) fn mark_approval_running(st: &Shared, approval: Option<&str>, job: &str, label: &str) {
    if let Some(a) = approval
        && let Ok(mut doc) = xita_domain::approvals::get(&st.ws, a)
    {
        doc.set("job", job);
        let _ = st.ws.upsert("proposal", a, doc);
        let _ = xita_domain::approvals::set_status(&st.ws, a, "running", Some(&format!("{label} {job}")));
    }
}

/// 제품의 마지막 작업. `listing` 이면 등록정보 업로드, 아니면 배포
pub(super) fn last_job(product: &str, listing: bool) -> Option<Value> {
    jobs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .filter(|j| j.product == product && (j.track == super::listing::JOB_TRACK) == listing)
        .max_by(|a, b| a.started.cmp(&b.started))
        .map(Job::json)
}

/// 제품의 Android 앱 폴더 (저장소 구성 중 ANDROID 첫 번째)
pub fn android_dir(ws: &Workspace, product: &str) -> Result<PathBuf, String> {
    let p = ws.read("product", product).map_err(|e| e.to_string())?.ok_or_else(|| format!("no product {product}"))?;
    let repo_path =
        p.get_str("repo_path").filter(|r| !r.trim().is_empty()).ok_or("저장소 폴더(repo_path)가 없습니다")?;
    let repo_dir = repo::expand(repo_path);
    let (_, comps) = repo::components(&repo_dir);
    comps
        .into_iter()
        .find(|c| c.app_type == "ANDROID")
        .map(|c| c.dir)
        .ok_or_else(|| "Android 앱(app/build.gradle)을 찾지 못했습니다".into())
}

/// `app/build.gradle(.kts)` 경로
fn gradle_file(dir: &Path) -> Option<PathBuf> {
    ["app/build.gradle.kts", "app/build.gradle"].iter().map(|r| dir.join(r)).find(|p| p.is_file())
}

/// 앱 폴더 gradle 의 applicationId
pub(super) fn package_of(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(gradle_file(dir)?).ok()?;
    repo::parse_gradle(&text).package
}

/// 앱 폴더나 그 위(저장소 맨 위까지)의 `gradlew`
fn gradlew(dir: &Path) -> Option<PathBuf> {
    dir.ancestors().take(4).map(|d| d.join("gradlew")).find(|p| p.is_file())
}

/* 버전 번호를 올려 커밋 (새, 2026-12-23)
 * 변경 전 정책: 숫자로 적힌 versionCode 는 배포가 파일만 고치고 커밋하지 않았다. 그 변경이 남아 다음 승인 배포가
 *   '커밋하지 않은 변경'으로 막혔고, 원격의 코드와 배포한 빌드의 버전이 달랐다.
 * 변경 후 정책: 승인 실행은 배포 전에 번호를 올려 그 파일만 커밋하고, 푸시한 다음 그대로 배포한다. 커밋이 안 되면 파일을 되돌린다.
 * 변경 이유: 승인 배포를 이어서 할 수 있고, 배포한 코드가 원격에 그대로 있게 (사용자 요청 2026-12-23).
 * 영향 범위: 보고함에서 끝까지 승인한 배포. 직접 시킨 배포(xita_deploy·화면)는 전과 같이 파일만 고친다. */
/// 올린 번호. 커밋 수 방식처럼 숫자가 아니면 None
pub fn bump_and_commit(dir: &Path) -> Result<Option<u64>, String> {
    let file = gradle_file(dir).ok_or("app/build.gradle(.kts) 가 없습니다")?;
    let text = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
    let Some((new, n)) = bump_version_code(&text) else { return Ok(None) };
    xita_domain::store::atomic_write(&file, &new).map_err(|e| e.to_string())?;
    let path = file.display().to_string();
    if repo::git(dir, &["commit", "-q", "-m", &format!("chore: versionCode {n}"), "--", &path]).is_none() {
        xita_domain::store::atomic_write(&file, &text).map_err(|e| e.to_string())?;
        return Err("git commit 이 거절됐습니다".into());
    }
    Ok(Some(n))
}

/// 글자 그대로 적힌 `versionCode N` 을 N+1 로 (`gitCommitCount()` 같은 식이면 None: 올릴 필요가 없거나 모른다)
pub fn bump_version_code(text: &str) -> Option<(String, u64)> {
    let mut out = String::with_capacity(text.len() + 1);
    let mut bumped = None;
    for line in text.split_inclusive('\n') {
        if bumped.is_none()
            && let Some(expr) = repo::assigned(line, "versionCode")
            && !expr.is_empty()
            && expr.chars().all(|c| c.is_ascii_digit())
        {
            let n: u64 = expr.parse().ok()?;
            let at = line.find(expr)?;
            out.push_str(&line[..at]);
            out.push_str(&(n + 1).to_string());
            out.push_str(&line[at + expr.len()..]);
            bumped = Some(n + 1);
            continue;
        }
        out.push_str(line);
    }
    bumped.map(|n| (out, n))
}

/// 출시 노트 (ko-KR·en-US·ja-JP, 빈 것은 뺀다)
pub fn release_notes(notes: Option<&str>, notes_en: Option<&str>, notes_ja: Option<&str>) -> Vec<Value> {
    [("ko-KR", notes), ("en-US", notes_en), ("ja-JP", notes_ja)]
        .into_iter()
        .filter_map(|(lang, t)| {
            t.map(str::trim).filter(|t| !t.is_empty()).map(|t| json!({"language": lang, "text": t}))
        })
        .collect()
}

/// 트랙에 넣을 release 본문. 프로덕션은 초안(`submit` 이면 심사 제출), 나머지는 바로 배포(completed)
pub fn track_body(track: &str, version_code: u64, notes: &[Value], draft: bool, submit: bool) -> Value {
    let status = if draft || (track == "production" && !submit) { "draft" } else { "completed" };
    let mut release = json!({"versionCodes": [version_code.to_string()], "status": status});
    if !notes.is_empty() {
        release["releaseNotes"] = json!(notes);
    }
    json!({"track": track, "releases": [release]})
}

/*
 * 변경 전 정책: 공용 Play 키와 서명 설정의 마지막 후보가 위 폴더의 `planner/tools` 였다.
 * 변경 후 정책: 위 폴더의 `secrets` 로 바꿨다. planner 경로는 더 보지 않는다.
 * 변경 이유: 비밀 3종을 앱 폴더들 위의 `secrets` 로 모았고 옛 planner 폴더는 폐기 대상이다 (소유자 지시 2026-11-06).
 * 영향 범위: 배포·등록정보의 Play 키 조회, 배포 전 서명 점검. 앱 폴더 키와 설정 `play_key` 의 우선순위는 그대로다.
 */
/// Play 서비스 계정 키: 앱 폴더 `play-account.json` → 설정 `play_key` → 위 폴더의 `secrets/play-account.json`
pub fn play_key_for(dir: &Path, shared: Option<PathBuf>) -> Option<PathBuf> {
    let own = dir.join("play-account.json");
    if own.is_file() {
        return Some(own);
    }
    if let Some(k) = shared.filter(|k| k.is_file()) {
        return Some(k);
    }
    dir.ancestors().skip(1).take(4).map(|a| a.join("secrets/play-account.json")).find(|p| p.is_file())
}

/// 서명 설정 점검: gradle 이 읽는 keystore.properties 가 하나도 없으면 서명 없는 AAB 가 나와 업로드에서 실패한다 (deploy.py `check_ready`).
/// gradle 이 keystore.properties 를 언급하지 않으면(다른 방식) 막지 않는다. 환경변수 서명(`System.getenv(..STORE_FILE..)`)이 있으면 통과
pub fn signing_problem(dir: &Path, gradle_text: &str) -> Option<String> {
    if !gradle_text.contains("keystore.properties") {
        return None;
    }
    if gradle_text.contains("getenv")
        && std::env::vars().any(|(k, v)| k.ends_with("STORE_FILE") && !v.is_empty() && Path::new(&v).is_file())
    {
        return None;
    }
    // gradle 에 적힌 경로들 (rootProject 기준과 app 모듈 기준 모두) + 앱 폴더 + 위 폴더의 secrets 공용 설정
    let mut candidates: Vec<PathBuf> = vec![dir.join("keystore.properties")];
    for part in gradle_text.split('"') {
        if part.ends_with("keystore.properties") && !part.contains('\n') {
            candidates.push(dir.join(part));
            candidates.push(dir.join("app").join(part));
        }
    }
    candidates.extend(dir.ancestors().skip(1).take(4).map(|a| a.join("secrets/keystore.properties")));
    if candidates.iter().any(|p| p.is_file()) {
        return None;
    }
    Some(format!(
        "서명 설정(keystore.properties)이 없습니다 — {} 에 두세요 (없으면 서명 없는 AAB 가 나와 업로드가 실패합니다)",
        dir.display()
    ))
}

/*
 * 변경 전 정책 (2): production 은 늘 초안, 노트는 ko·en, 키는 설정의 play_key 하나, 서명 점검 없음, commit 단계의 초안 앱 거부는 처리하지 않았다.
 * 변경 후 정책 (2): 소유자 배포 도구(planner deploy.py)와 맞춘다 — `submit` 이면 production 을 심사 제출(completed)로 올리고
 *   초안 앱 거부(트랙 지정이든 commit 이든)면 초안으로 다시 올린다. ja-JP 노트, `notes_only`(노트만 갱신), 앱 폴더 키 우선,
 *   서명 설정 사전 점검(리허설은 건너뜀), 이미 올라간 versionCode 재사용 시 "새 커밋 없음" 경고.
 * 변경 이유: Play 업로드는 planner 문서·도구와 각 프로젝트의 배포 방식대로 (소유자 요청 2026-11-02).
 * 영향 범위: `POST /v1/deploy/{product}` body 새 필드(submit·notes_ja·notes_only), 에이전트 `xita_deploy` 승인 요청, xita 웹 배포 탭.
 *   기본값(제출 안 함·노트만 아님)은 전과 같다.
 */
/*
 * 변경 전 정책: 빌드·스토어 업로드는 옛 TS 서버(deploy.py)에만 있었고 xitad 에는 없었다.
 * 변경 후 정책: 데몬이 작업 하나로 빌드·업로드한다. 제품마다 한 번에 하나만 돈다. 프로덕션은 `confirmed`(사람 확인 또는 승인된 요청)가
 *   있어야 시작하고 Play 에는 초안으로 올린다. 리허설(`dry_run`)은 빌드까지만 하고 versionCode 를 올리지 않는다.
 * 변경 이유: 결정 D2 (소유자 2026-11-02) — 배포를 옮긴다. 에이전트 요청은 결정 #5 정책표에 따라 승인 뒤에만 여기로 온다.
 * 영향 범위: 제품 저장소의 app/build.gradle(.kts) versionCode, 빌드 산출물, Play 트랙. 이벤트 `DEPLOYED`.
 */
pub fn start(st: &Shared, product: &str, o: Opts, approval: Option<String>) -> Result<String, String> {
    if !TRACKS.contains(&o.track.as_str()) {
        return Err(format!("track must be one of {}", TRACKS.join(", ")));
    }
    if o.track == "production" && !o.dry_run && !o.confirmed {
        return Err("프로덕션 배포는 확인(confirmed)이 필요합니다".into());
    }
    if o.track == "production" && o.notes_only && !o.confirmed {
        return Err("프로덕션 노트 갱신은 확인(confirmed)이 필요합니다".into());
    }
    let dir = android_dir(&st.ws, product)?;
    if !o.notes_only && gradlew(&dir).is_none() {
        return Err(format!("gradlew 가 없습니다: {}", dir.display()));
    }
    let key = play_key_for(&dir, keys(&st.home).play);
    if !o.dry_run && key.is_none() {
        return Err(
            "Play 키(서비스 계정)를 찾지 못했습니다 — 앱 폴더의 play-account.json 이나 설정의 play_key 를 지정하세요"
                .into(),
        );
    }
    if !o.dry_run && !o.notes_only {
        let text = gradle_file(&dir).and_then(|f| std::fs::read_to_string(f).ok()).unwrap_or_default();
        if let Some(p) = signing_problem(&dir, &text) {
            return Err(p);
        }
    }
    let id = begin(product, &o.track, o.dry_run)?;
    mark_approval_running(st, approval.as_deref(), &id, "배포 작업");
    let (st, product, job) = (st.clone(), product.to_string(), id.clone());
    tokio::spawn(async move {
        // 작업이 패닉해도 running 으로 남지 않게 실패로 거둔다
        let out = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(run(&job, &dir, key.as_deref(), &o)))
            .await
            .unwrap_or_else(|_| Err("배포 작업이 비정상 종료했습니다 (xita 버그)".into()));
        let ok = out.is_ok();
        let result = out.unwrap_or_else(|e| json!({"error": e}));
        if let Some(e) = result["error"].as_str() {
            log(&job, format!("✗ {e}"));
        }
        if ok && o.notes_only {
            let title = format!("출시 노트 갱신: {product} · {}", o.track);
            let _ = st.ws.record_event("RELEASE_NOTES_UPDATED", Some(&product), None, &title, o.notes.as_deref());
        } else if ok && !o.dry_run {
            let title = format!("배포: {product} → {} (v{})", o.track, result["version_code"]);
            let _ = st.ws.record_event("DEPLOYED", Some(&product), None, &title, o.notes.as_deref());
        }
        finish(&job, ok, result.clone());
        if let Some(a) = approval {
            let note = if ok {
                format!(
                    "{} {}",
                    if o.notes_only {
                        "노트 갱신 완료"
                    } else if o.dry_run {
                        "빌드 완료"
                    } else {
                        "업로드 완료"
                    },
                    result
                )
            } else {
                result["error"].as_str().unwrap_or("실패").to_string()
            };
            let _ = xita_domain::approvals::set_status(&st.ws, &a, if ok { "applied" } else { "failed" }, Some(&note));
        }
    });
    Ok(id)
}

async fn run(job: &str, dir: &Path, key: Option<&Path>, o: &Opts) -> Result<Value, String> {
    let gfile = gradle_file(dir).ok_or("app/build.gradle(.kts) 가 없습니다")?;
    let text = std::fs::read_to_string(&gfile).map_err(|e| e.to_string())?;
    let g = repo::parse_gradle(&text);
    let pkg = g.package.clone().ok_or("applicationId 를 읽지 못했습니다")?;
    log(job, format!("앱 {pkg} · {}", dir.display()));
    let notes = release_notes(o.notes.as_deref(), o.notes_en.as_deref(), o.notes_ja.as_deref());
    if o.notes_only {
        return notes_only(job, &pkg, key.ok_or("Play 키가 없습니다")?, o, &notes).await;
    }
    if o.bump && !o.dry_run {
        match bump_version_code(&text) {
            Some((new, n)) => {
                xita_domain::store::atomic_write(&gfile, &new).map_err(|e| e.to_string())?;
                log(job, format!("versionCode → {n}"));
            }
            None => log(job, "versionCode 가 숫자가 아니라 올리지 않습니다 (git 커밋 수 방식이면 그대로 둡니다)"),
        }
    }
    // 올린 뒤 값으로 다시 읽는다
    let text = std::fs::read_to_string(&gfile).map_err(|e| e.to_string())?;
    let vc = repo::parse_gradle(&text).version_code.and_then(|v| repo::local_version_code(dir, &v));
    log(job, "빌드: ./gradlew bundleRelease");
    let gw = gradlew(dir).ok_or("gradlew 가 없습니다")?;
    let mut cmd = tokio::process::Command::new(&gw);
    cmd.arg("bundleRelease").arg("-q").current_dir(dir).kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(BUILD_SECS), cmd.output())
        .await
        .map_err(|_| "빌드 시간 초과 (30분)".to_string())?
        .map_err(|e| format!("gradlew 를 실행하지 못했습니다: {e}"))?;
    for line in String::from_utf8_lossy(&out.stdout).lines().chain(String::from_utf8_lossy(&out.stderr).lines()) {
        log(job, line.to_string());
    }
    if !out.status.success() {
        return Err(format!("빌드 실패 (exit {})", out.status.code().unwrap_or(-1)));
    }
    let aab = newest_aab(dir).ok_or("빌드 산출물(app/build/outputs/bundle/release/*.aab)이 없습니다")?;
    log(job, format!("산출물 {}", aab.display()));
    if o.dry_run {
        return Ok(json!({"dry_run": true, "aab": aab.display().to_string(), "version_code": vc, "package": pkg}));
    }
    let key = key.ok_or("Play 키가 없습니다")?;
    let http = google::client();
    let token = google::play_token(&http, key).await?;
    let base = format!("{PLAY_API}/applications/{pkg}/edits");
    // edit 을 여는 순간부터 commit 까지 이 앱의 다른 edit(트랙 조회)을 막는다
    let _edit = google::edit_lock(&pkg).lock_owned().await;
    let bytes = tokio::fs::read(&aab).await.map_err(|e| e.to_string())?;
    let upload = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(15 * 60))
        .build()
        .map_err(|e| e.to_string())?;
    // 다른 도구(직접 배포·Play Console)가 그사이 edit 을 열어 만료되면 새 edit 으로 한 번 더 올린다
    let mut attempt = 0;
    let (eid, up) = loop {
        attempt += 1;
        let edit = google::send_json(http.post(&base).bearer_auth(&token).json(&json!({}))).await?;
        let eid = edit["id"].as_str().ok_or("edit id 없음")?.to_string();
        log(job, "Play edit 생성");
        log(job, format!("업로드 {} KB", bytes.len() / 1024));
        let up = google::send_json(
            upload
                .post(format!("{PLAY_UPLOAD}/applications/{pkg}/edits/{eid}/bundles?uploadType=media"))
                .bearer_auth(&token)
                .header("Content-Type", "application/octet-stream")
                .body(bytes.clone()),
        )
        .await;
        match up {
            Err(e) if attempt == 1 && edit_expired(&e) => {
                log(job, "edit 이 만료돼 새 edit 으로 다시 올립니다 (다른 곳에서 같은 앱의 edit 을 열었습니다)");
            }
            up => break (eid, up),
        }
    };
    let version_code = match up {
        Ok(v) => v["versionCode"].as_u64().or(vc).ok_or("업로드 응답에 versionCode 가 없습니다")?,
        // 같은 번들을 이미 올렸으면 그 versionCode 를 트랙에 다시 건다 (옛 deploy.py 와 같다)
        Err(e) if e.contains("already been used") => {
            let v = e
                .split("Version code ")
                .nth(1)
                .and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next())
                .and_then(|n| n.parse().ok())
                .or(vc)
                .ok_or(e.clone())?;
            log(job, format!("versionCode {v} 는 이미 올라가 있어 그대로 트랙에 지정합니다"));
            log(
                job,
                "! versionCode 가 git 커밋 수로 정해지는 앱은 새 커밋이 없으면 새 코드가 올라가지 않습니다 — 커밋한 뒤 다시 배포하세요",
            );
            v
        }
        Err(e) => return Err(format!("업로드 실패: {e}")),
    };
    let track_url = format!("{base}/{eid}/tracks/{}", o.track);
    let submit = o.submit && o.track == "production";
    // 초안 앱(출시 이력 없음) 거부는 트랙 지정에서도, commit 에서도 난다 ("Only releases with status draft may be created on draft app.")
    let mut draft = false;
    if let Err(e) = put_and_commit(
        &http,
        &token,
        &base,
        &eid,
        &track_url,
        &track_body(&o.track, version_code, &notes, false, submit),
    )
    .await
    {
        if !e.to_lowercase().contains("draft") {
            return Err(e);
        }
        draft = true;
        log(job, "출시 이력이 없는 앱이라 초안(draft)으로 올립니다 — Play Console 에서 심사 제출이 필요합니다");
        put_and_commit(
            &http,
            &token,
            &base,
            &eid,
            &track_url,
            &track_body(&o.track, version_code, &notes, true, false),
        )
        .await?;
    }
    let draft = draft || (o.track == "production" && !submit);
    log(
        job,
        format!(
            "✓ {} 트랙 · versionCode {version_code}{}",
            o.track,
            if draft {
                " (초안)"
            } else if submit {
                " (심사 제출)"
            } else {
                ""
            }
        ),
    );
    Ok(
        json!({"track": o.track, "version_code": version_code, "package": pkg, "draft": draft, "submitted": submit && !draft}),
    )
}

pub(super) fn edit_expired(e: &str) -> bool {
    e.contains("edit has expired") || e.contains("edit has been deleted")
}

/* commit 요청
 * 변경 전 정책: commit 은 본문 없는 POST 였다. 본문이 없으면 Content-Length 가 빠져 Google 앞단이 HTTP 411(Length Required)로 거부했다.
 * 변경 후 정책: 빈 본문과 `Content-Length: 0` 을 붙여 보낸다.
 * 변경 이유: xita 에서 한 production 배포가 commit 에서 411 로 실패 (2026-11-03).
 * 영향 범위: 배포·노트 갱신의 commit. */
pub(super) fn commit_req(http: &reqwest::Client, url: String, token: &str) -> reqwest::RequestBuilder {
    http.post(url).bearer_auth(token).header(reqwest::header::CONTENT_LENGTH, "0").body("")
}

/// 트랙 지정 + commit (`changesNotSentForReview` 를 거부하는 앱은 빼고 다시 commit)
async fn put_and_commit(
    http: &reqwest::Client,
    token: &str,
    base: &str,
    eid: &str,
    track_url: &str,
    body: &Value,
) -> Result<(), String> {
    google::send_json(http.put(track_url).bearer_auth(token).json(body))
        .await
        .map_err(|e| format!("트랙 지정 실패: {e}"))?;
    let commit =
        google::send_json(commit_req(http, format!("{base}/{eid}:commit?changesNotSentForReview=true"), token)).await;
    if let Err(e) = commit {
        if !e.contains("must not be set") {
            return Err(format!("commit 실패: {e}"));
        }
        google::send_json(commit_req(http, format!("{base}/{eid}:commit"), token))
            .await
            .map_err(|e| format!("commit 실패: {e}"))?;
    }
    Ok(())
}

/// 빌드·업로드 없이 트랙의 첫 릴리스 노트만 바꾼다 (versionCode·상태는 트랙 값 그대로, deploy.py `--notes-only`)
async fn notes_only(job: &str, pkg: &str, key: &Path, o: &Opts, notes: &[Value]) -> Result<Value, String> {
    if notes.is_empty() {
        return Err("바꿀 출시 노트가 없습니다 (notes·notes_en·notes_ja)".into());
    }
    let http = google::client();
    let token = google::play_token(&http, key).await?;
    let base = format!("{PLAY_API}/applications/{pkg}/edits");
    let _edit = google::edit_lock(pkg).lock_owned().await;
    let edit = google::send_json(http.post(&base).bearer_auth(&token).json(&json!({}))).await?;
    let eid = edit["id"].as_str().ok_or("edit id 없음")?.to_string();
    let track_url = format!("{base}/{eid}/tracks/{}", o.track);
    let track = google::send_json(http.get(&track_url).bearer_auth(&token))
        .await
        .map_err(|e| format!("트랙 조회 실패: {e}"))?;
    let mut release =
        track["releases"].get(0).cloned().ok_or_else(|| format!("{} 트랙에 릴리스가 없습니다", o.track))?;
    release["releaseNotes"] = json!(notes);
    put_and_commit(&http, &token, &base, &eid, &track_url, &json!({"track": o.track, "releases": [release.clone()]}))
        .await?;
    log(job, format!("✓ {} 트랙 노트 갱신 · versionCode {}", o.track, release["versionCodes"]));
    Ok(json!({"track": o.track, "notes_only": true, "version_codes": release["versionCodes"], "package": pkg}))
}

fn newest_aab(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir.join("app/build/outputs/bundle/release"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "aab"))
        .max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok())
}

// ---- HTTP ---------------------------------------------------------------------

/// 배포 탭: 앱·키 상태, 로컬 versionCode, (키가 있으면) 트랙별 versionCode, 마지막 작업
async fn status(State(st): State<Shared>, UrlPath(product): UrlPath<String>) -> Json<Value> {
    let dir = match android_dir(&st.ws, &product) {
        Ok(d) => d,
        Err(e) => return Json(json!({"ok": true, "android": false, "message": e})),
    };
    let g = gradle_file(&dir).and_then(|f| std::fs::read_to_string(f).ok()).map(|t| repo::parse_gradle(&t));
    let vc = g.as_ref().and_then(|g| g.version_code.as_ref()).and_then(|v| repo::local_version_code(&dir, v));
    let pkg = g.as_ref().and_then(|g| g.package.clone());
    let key = play_key_for(&dir, keys(&st.home).play);
    let signing = g.as_ref().map(|_| {
        let text = gradle_file(&dir).and_then(|f| std::fs::read_to_string(f).ok()).unwrap_or_default();
        signing_problem(&dir, &text)
    });
    let tracks = match (&key, &pkg) {
        (Some(k), Some(p)) => {
            let http = google::client();
            match google::play_token(&http, k).await {
                Ok(t) => google::play_tracks(&http, &t, p).await.unwrap_or_else(|e| json!({"error": e})),
                Err(e) => json!({"error": e}),
            }
        }
        _ => json!(null),
    };
    let last = last_job(&product, false);
    Json(json!({
        "ok": true, "android": true, "dir": dir.display().to_string(), "package": pkg, "version_code": vc,
        "gradlew": gradlew(&dir).is_some(), "play_key": key.is_some(), "signing_problem": signing.flatten(),
        "tracks": tracks, "last_job": last,
    }))
}

async fn start_req(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(product): UrlPath<String>,
    Json(o): Json<Opts>,
) -> Json<Value> {
    if !addr.ip().is_loopback() {
        return fail("DEPLOY", "deploy can only be started from this machine");
    }
    match start(&st, &product, o, None) {
        Ok(id) => Json(json!({"ok": true, "job": id})),
        Err(e) => fail("DEPLOY", e),
    }
}

async fn job_get(UrlPath(id): UrlPath<String>) -> Json<Value> {
    match job_json(&id) {
        Some(j) => Json(json!({"ok": true, "job": j})),
        None => fail("DEPLOY", format!("no job {id}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn commit_sends_an_explicit_zero_length() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut c, _) = l.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = c.read(&mut buf).await.unwrap();
            c.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}").await.unwrap();
            String::from_utf8_lossy(&buf[..n]).to_lowercase()
        });
        let http = reqwest::Client::new();
        let _ = commit_req(&http, format!("http://{addr}/e:commit"), "t").send().await;
        let req = server.await.unwrap();
        assert!(req.starts_with("post /e:commit"), "{req}");
        assert!(req.contains("content-length: 0"), "411 without it: {req}");
    }

    #[tokio::test]
    async fn track_reads_skip_while_a_deploy_holds_the_edit() {
        let pkg = "app.test.editlock";
        let held = google::edit_lock(pkg).lock_owned().await;
        let e = google::play_tracks(&google::client(), "t", pkg).await.unwrap_err();
        assert!(e.contains("배포 중"), "{e}");
        drop(held);
        assert!(google::edit_lock(pkg).try_lock_owned().is_ok());
        assert!(edit_expired("This edit has expired, please create a new Edit."));
    }

    #[test]
    fn bumps_only_a_literal_version_code() {
        let kts = "android {\n    defaultConfig {\n        // versionCode 는 아래\n        versionCode = 41\n        versionName = \"1.4\"\n    }\n}\n";
        let (out, n) = bump_version_code(kts).unwrap();
        assert_eq!(n, 42);
        assert!(out.contains("versionCode = 42\n") && out.contains("// versionCode 는 아래"), "{out}");
        assert_eq!(out.len(), kts.len());
        let groovy = "defaultConfig {\n  versionCode 7\n}\n";
        assert_eq!(bump_version_code(groovy).unwrap().0, "defaultConfig {\n  versionCode 8\n}\n");
        assert!(bump_version_code("versionCode = gitCommitCount() + 100\n").is_none());
        assert!(bump_version_code("versionCode = baseCode\n").is_none());
    }

    #[test]
    fn production_is_a_draft_and_notes_skip_blanks() {
        let notes = release_notes(Some("버그 수정"), Some("  "), None);
        assert_eq!(notes, vec![json!({"language": "ko-KR", "text": "버그 수정"})]);
        assert_eq!(release_notes(None, Some("fix"), Some("修正"))[1], json!({"language": "ja-JP", "text": "修正"}));
        let b = track_body("production", 42, &notes, false, false);
        assert_eq!(b["releases"][0]["status"], "draft");
        assert_eq!(b["releases"][0]["versionCodes"][0], "42");
        assert_eq!(track_body("internal", 42, &[], false, false)["releases"][0]["status"], "completed");
        assert!(track_body("internal", 42, &[], false, false)["releases"][0].get("releaseNotes").is_none());
        assert_eq!(track_body("internal", 42, &[], true, false)["releases"][0]["status"], "draft");
        assert_eq!(track_body("production", 42, &[], false, true)["releases"][0]["status"], "completed", "submit");
        assert_eq!(
            track_body("production", 42, &[], true, true)["releases"][0]["status"],
            "draft",
            "draft app fallback"
        );
    }

    #[test]
    fn keys_and_signing_follow_the_secrets_layout() {
        let root = std::env::temp_dir().join(format!("xita-deploy-{}", xita_domain::store::uniq_suffix()));
        let app = root.join("apps/MyApp");
        let secrets = root.join("apps/secrets");
        let old = root.join("apps/planner/tools");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&secrets).unwrap();
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("play-account.json"), "{}").unwrap();
        std::fs::write(old.join("keystore.properties"), "storeFile=x").unwrap();
        assert_eq!(play_key_for(&app, None), None, "the old planner folder is not looked at");
        std::fs::write(secrets.join("play-account.json"), "{}").unwrap();
        assert_eq!(play_key_for(&app, None), Some(secrets.join("play-account.json")), "shared key");
        std::fs::write(app.join("play-account.json"), "{}").unwrap();
        assert_eq!(play_key_for(&app, None), Some(app.join("play-account.json")), "the app's own key first");

        let gradle = "val p = rootProject.file(\"../secrets/keystore.properties\")\nval q = rootProject.file(\"keystore.properties\")\n";
        assert!(signing_problem(&app, gradle).is_some(), "no keystore anywhere");
        std::fs::write(secrets.join("keystore.properties"), "storeFile=x").unwrap();
        assert!(signing_problem(&app, gradle).is_none(), "shared keystore");
        // 그룹 폴더 안의 깊은 앱: gradle 경로가 달라도 위 폴더의 secrets 를 찾는다
        let deep = root.join("apps/Group/deep");
        std::fs::create_dir_all(&deep).unwrap();
        assert!(signing_problem(&deep, "rootProject.file(\"keystore.properties\")").is_none(), "found above");
        assert!(
            signing_problem(&app, "signingConfigs { }").is_none(),
            "gradle without keystore.properties is not checked"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
