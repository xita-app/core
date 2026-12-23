//! `/v1/portfolio/search`·`changelog`·`sync` — 전체 검색, 저장소 커밋 변경내역, 전체 동기화.
//!
//! 옛 TS 서버(`ops.search`, `service.changelog`, `service.sync`)와 planner 대시보드의 같은 기능 이식.
//! 동기화는 `git pull --ff-only` 만 쓴다. 로컬 커밋·충돌이 있으면 그 저장소만 실패하고 병합하지 않는다.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::extract::{ConnectInfo, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use xita_domain::{Doc, Workspace};

use super::{deploy, fail, flag, repo, text};
use crate::Shared;

const SEARCH_KINDS: [&str; 10] = [
    "product",
    "change",
    "decision",
    "artifact",
    "workbench",
    "insight",
    "release",
    "capability",
    "milestone",
    "reference",
];
const SEARCH_LIMIT: usize = 50;
const COMMITS_PER_REPO: usize = 40;
const COMMITS_TOTAL: usize = 300;
/// 인증을 기다리거나 네트워크가 멈춘 저장소가 나머지를 막지 않게
const PULL_SECS: u64 = 60;
/// 푸시 제한 시간. 저장소의 pre-push 검사가 돌 수 있어 당기기보다 길다
const PUSH_SECS: u64 = 300;
/// 작업표에서 제품 자리에 쓰는 이름 (한 번에 하나만 돈다)
const SYNC_JOB: &str = "portfolio-sync";
const SYNC_TRACK: &str = "sync";

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/v1/portfolio/search", get(search_req))
        .route("/v1/portfolio/changelog", get(changelog_req))
        .route("/v1/portfolio/sync", post(sync_req))
}

// ---- 검색 ----------------------------------------------------------------------

/// 글자 하나를 글자 하나로 낮춘다. 본문과 위치가 어긋나지 않게 (한글 안전)
fn lower(s: &str) -> Vec<char> {
    s.chars().map(|c| c.to_lowercase().next().unwrap_or(c)).collect()
}

fn position(hay: &[char], needle: &[char]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn snippet(body: &str, at: usize) -> String {
    let chars: Vec<char> = body.chars().collect();
    let end = (at + 80).min(chars.len());
    let part: String = chars[at.saturating_sub(40).min(end)..end].iter().collect();
    part.split_whitespace().collect::<Vec<_>>().join(" ")
}

/*
 * 변경 전 정책: xita 웹·API 에 문서 내용 검색이 없었다. 옛 웹 콘솔의 검색과 `xita search` 는 TS 서버에만 있었다.
 * 변경 후 정책: 제품·할 일·결정·문서·메모·인사이트·출시·기능·마일스톤·참고 자료의 id·제목·본문에서 대소문자 없이 찾아 처음 50건을 돌려준다.
 * 변경 이유: 옛 서버 대조에서 오탐으로 이식된 것처럼 보였던 누락 (소유자 지시 2026-11-06).
 * 영향 범위: 읽기 전용 API 하나, xita 웹 '검색'.
 */
fn search(ws: &Workspace, q: &str) -> Vec<Value> {
    let needle = lower(q.trim());
    if needle.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for kind in SEARCH_KINDS {
        for d in ws.list(kind).unwrap_or_default() {
            let name = text(&d, "name").or_else(|| text(&d, "title")).unwrap_or_else(|| d.id().to_string());
            let at = position(&lower(&d.body), &needle);
            if at.is_none() && position(&lower(&format!("{} {name}", d.id())), &needle).is_none() {
                continue;
            }
            hits.push(json!({
                "kind": kind, "id": d.id(), "name": name, "product": text(&d, "product"),
                "portfolio": d.get_str("portfolio").is_some() || d.get_str("imported_from").is_some(),
                "snippet": snippet(&d.body, at.unwrap_or(0)),
            }));
            if hits.len() >= SEARCH_LIMIT {
                return hits;
            }
        }
    }
    hits
}

#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
}

async fn search_req(State(st): State<Shared>, Query(q): Query<SearchQuery>) -> Json<Value> {
    Json(json!({"ok": true, "hits": search(&st.ws, &q.q)}))
}

// ---- 변경내역 ------------------------------------------------------------------

/// 제품의 작업 폴더들 (구성이 없으면 저장소 폴더 자체)
fn repo_dirs(p: &Doc) -> Vec<PathBuf> {
    let Some(dir) = text(p, "repo_path").map(|r| repo::expand(&r)).filter(|d| d.is_dir()) else {
        return Vec::new();
    };
    let comps = repo::components(&dir).1;
    if comps.is_empty() { vec![dir] } else { comps.into_iter().map(|c| c.dir).collect() }
}

fn active_products(ws: &Workspace) -> Vec<Doc> {
    ws.list("product").unwrap_or_default().into_iter().filter(|p| !flag(p, "archived")).collect()
}

/*
 * 변경 전 정책: xita 웹은 미배포 커밋과 채팅 Git 패널의 저장소별 최근 15개를 보여 줬다. 전 제품 커밋을 날짜순으로 묶어 보는 곳은 옛 웹 콘솔·planner 대시보드뿐이었다.
 * 변경 후 정책: 제품 저장소마다 최근 40개, 합쳐서 최근 300개를 시각 역순으로 돌려준다. 하위 폴더 구성은 그 폴더 기록만 본다.
 *   옛 코드의 `git fetch` 는 하지 않는다 (`git log` 가 HEAD 만 보므로 결과가 같고, 조회마다 네트워크를 탄다).
 * 변경 이유: 옛 기능 누락 이식 (소유자 지시 2026-11-06).
 * 영향 범위: 읽기 전용 API 하나, xita 웹 '활동'.
 */
fn changelog(ws: &Workspace, product: Option<&str>) -> Vec<Value> {
    let docs = match product {
        Some(id) => ws.read("product", id).ok().flatten().into_iter().collect(),
        None => active_products(ws),
    };
    let limit = format!("-n{COMMITS_PER_REPO}");
    let mut seen = HashSet::new();
    let mut out: Vec<Value> = Vec::new();
    for p in &docs {
        let app = text(p, "name").unwrap_or_else(|| p.id().to_string());
        for dir in repo_dirs(p) {
            let args = ["log", &limit, "--pretty=format:%h%x1f%ad%x1f%an%x1f%s", "--date=format:%Y-%m-%d %H:%M"];
            let Some(log) = repo::git_here(&dir, &args) else { continue };
            for line in log.lines() {
                let mut f = line.split('\x1f');
                let (Some(hash), Some(when), Some(author), Some(title)) = (f.next(), f.next(), f.next(), f.next())
                else {
                    continue;
                };
                if seen.insert((p.id().to_string(), hash.to_string())) {
                    out.push(json!({
                        "product": p.id(), "app": app, "hash": hash, "when": when,
                        "date": when.split(' ').next(), "author": author, "title": title,
                    }));
                }
            }
        }
    }
    out.sort_by(|a, b| b["when"].as_str().cmp(&a["when"].as_str()));
    out.truncate(COMMITS_TOTAL);
    out
}

#[derive(Deserialize)]
struct ChangelogQuery {
    #[serde(default)]
    product: Option<String>,
}

async fn changelog_req(State(st): State<Shared>, Query(q): Query<ChangelogQuery>) -> Json<Value> {
    let ws = st.ws.clone();
    let product = q.product.filter(|p| !p.is_empty());
    match tokio::task::spawn_blocking(move || changelog(&ws, product.as_deref())).await {
        Ok(entries) => Json(json!({"ok": true, "entries": entries, "sync_job": deploy::last_job(SYNC_JOB, false)})),
        Err(e) => fail("CHANGELOG", e.to_string()),
    }
}

// ---- 전체 동기화 ----------------------------------------------------------------

/// 당길 저장소 (같은 저장소는 한 번만)와 건너뛴 이유
fn pull_targets(ws: &Workspace) -> (Vec<(String, PathBuf)>, Vec<String>) {
    let (mut seen, mut targets, mut skipped) = (HashSet::new(), Vec::new(), Vec::new());
    for p in active_products(ws) {
        let dirs = repo_dirs(&p);
        if dirs.is_empty() {
            skipped.push(format!("{}: 폴더 없음", p.id()));
        }
        for dir in dirs {
            match repo::git(&dir, &["rev-parse", "--show-toplevel"]) {
                Some(top) => {
                    let top = PathBuf::from(top.trim());
                    if seen.insert(top.clone()) {
                        targets.push((p.id().to_string(), top));
                    }
                }
                None => skipped.push(format!("{}: git 저장소 아님 ({})", p.id(), dir.display())),
            }
        }
    }
    (targets, skipped)
}

/// 원격과 주고받는 git. 암호를 묻지 않고, 제한 시간이 지나면 끝낸다
async fn net_git(dir: &Path, args: &[&str], secs: u64) -> Result<std::process::Output, String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes -o ConnectTimeout=15")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(secs), cmd.output())
        .await
        .map_err(|_| format!("{secs}초 안에 끝나지 않았습니다"))?
        .map_err(|e| e.to_string())
}

/// 제품의 git 저장소 맨 위 폴더들 (같은 저장소는 한 번만)
pub fn product_repos(ws: &Workspace, product: &str) -> Vec<PathBuf> {
    let Some(p) = ws.read("product", product).ok().flatten() else { return Vec::new() };
    let mut seen = HashSet::new();
    repo_dirs(&p)
        .iter()
        .filter_map(|d| repo::git(d, &["rev-parse", "--show-toplevel"]))
        .map(|t| PathBuf::from(t.trim()))
        .filter(|t| seen.insert(t.clone()))
        .collect()
}

/* 저장소 푸시 (새, 2026-12-23)
 * 변경 전 정책: 없음. 데몬은 저장소를 당기기만 했다.
 * 변경 후 정책: 지금 브랜치를 연결된 원격 브랜치(없으면 origin 의 같은 이름)로 푸시한다. 강제로 밀지 않아, 원격에 다른 커밋이
 *   있으면 실패하고 아무것도 바꾸지 않는다. 전에 푸시하지 않은 커밋도 함께 올라간다.
 * 변경 이유: 보고함 승인이 커밋·푸시·배포까지 끝내게 (사용자 요청 2026-12-23).
 * 영향 범위: 보고함에서 끝까지 승인한 처리만 부른다. */
/// 올린 커밋 수. 원격이 없으면 None
pub async fn push(dir: &Path) -> Result<Option<usize>, String> {
    let branch = repo::git(dir, &["symbolic-ref", "--short", "-q", "HEAD"]).ok_or("브랜치 위에 있지 않습니다")?;
    let conf = |k: &str| repo::git(dir, &["config", "--get", &format!("branch.{branch}.{k}")]);
    let (remote, target) = match (conf("remote"), conf("merge")) {
        (Some(r), Some(m)) => (r, m),
        _ if repo::git(dir, &["remote", "get-url", "origin"]).is_some() => {
            ("origin".to_string(), format!("refs/heads/{branch}"))
        }
        _ => return Ok(None),
    };
    let count = |args: &[&str]| repo::git(dir, args).and_then(|n| n.trim().parse::<usize>().ok());
    let ahead = count(&["rev-list", "--count", "@{u}..HEAD"]);
    if ahead == Some(0) {
        return Ok(ahead);
    }
    let ahead = ahead.or_else(|| count(&["rev-list", "--count", "HEAD", "--not", &format!("--remotes={remote}")]));
    let out = net_git(dir, &["push", &remote, &format!("HEAD:{target}")], PUSH_SECS).await?;
    if out.status.success() {
        return Ok(Some(ahead.unwrap_or(0)));
    }
    let err = String::from_utf8_lossy(&out.stderr);
    if err.contains("fetch first") || err.contains("non-fast-forward") {
        return Err("원격에 먼저 올라온 커밋이 있습니다. 합친 뒤 다시 해야 합니다".into());
    }
    let lines: Vec<&str> = err.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let pick = |p: &[&str]| lines.iter().find(|l| p.iter().any(|x| l.starts_with(x)));
    let line = pick(&["! "]).or_else(|| pick(&["fatal:", "error:"])).or(lines.last()).copied().unwrap_or("실패");
    Err(line.chars().take(200).collect())
}

/// 저장소 하나를 당긴다. 결과는 출력의 마지막 줄
async fn pull(dir: &Path) -> Result<String, String> {
    let out = net_git(dir, &["pull", "--ff-only"], PULL_SECS).await?;
    let stream = if out.status.success() { &out.stdout } else { &out.stderr };
    let text = String::from_utf8_lossy(stream);
    let last: String =
        text.lines().rfind(|l| !l.trim().is_empty()).unwrap_or_default().trim().chars().take(160).collect();
    if out.status.success() { Ok(last) } else { Err(last) }
}

async fn run_sync(st: &Shared, job: &str) -> Result<Value, String> {
    let ws = st.ws.clone();
    let (targets, skipped) = tokio::task::spawn_blocking(move || pull_targets(&ws)).await.map_err(|e| e.to_string())?;
    for s in &skipped {
        deploy::log(job, format!("· {s}"));
    }
    let (mut pulled, mut failed) = (0usize, Vec::new());
    for (id, dir) in &targets {
        match pull(dir).await {
            Ok(m) => {
                pulled += 1;
                deploy::log(job, format!("✓ {id}: {m}"));
            }
            Err(e) => {
                deploy::log(job, format!("✗ {id}: {e}"));
                failed.push(id.clone());
            }
        }
    }
    deploy::log(job, "스토어 정보를 모으는 중…");
    super::collect(st).await?;
    let bg = st.clone();
    tokio::spawn(async move { super::after_collect(&bg).await });
    deploy::log(job, format!("끝: 저장소 {pulled}개 성공, {}개 실패, {}개 건너뜀", failed.len(), skipped.len()));
    Ok(json!({"pulled": pulled, "failed": failed, "skipped": skipped.len()}))
}

/*
 * 변경 전 정책: 앱 저장소를 한 번에 당기는 기능이 옛 TS 서버(`xita sync`)·planner 대시보드에만 있었다. `/v1/portfolio/refresh` 는 스토어 정보만 모은다.
 * 변경 후 정책: 제품 저장소를 저장소마다 한 번 `git pull --ff-only` 한 뒤 수집을 돌린다. 실패한 저장소는 건너뛰고 끝까지 간다.
 *   같은 맥에서만 받고, 한 번에 하나만 돈다. 진행은 작업표(`GET /v1/deploy/jobs/{id}`)로 본다.
 * 변경 이유: 옛 기능 누락 이식 (소유자 지시 2026-11-06).
 * 영향 범위: 앱 저장소의 현재 브랜치(빨리 감기만). 커밋 수로 정해지는 versionCode 가 그만큼 오른다. 이벤트 `PORTFOLIO_SYNCED`.
 */
async fn sync_req(State(st): State<Shared>, ConnectInfo(addr): ConnectInfo<SocketAddr>) -> Json<Value> {
    if !addr.ip().is_loopback() {
        return fail("SYNC", "sync can only be started from this machine");
    }
    let Ok(id) = deploy::begin(SYNC_JOB, SYNC_TRACK, false) else {
        return fail("SYNC", "전체 동기화가 이미 진행 중입니다");
    };
    let (bg, job) = (st.clone(), id.clone());
    tokio::spawn(async move {
        let out = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(run_sync(&bg, &job)))
            .await
            .unwrap_or_else(|_| Err("동기화가 비정상 종료했습니다 (xita 버그)".into()));
        match out {
            Ok(result) => {
                let _ = bg.ws.record_event("PORTFOLIO_SYNCED", None, None, "전체 동기화", Some(&result.to_string()));
                deploy::finish(&job, true, result);
            }
            Err(e) => {
                deploy::log(&job, format!("✗ {e}"));
                deploy::finish(&job, false, json!({"error": e}));
            }
        }
    });
    Json(json!({"ok": true, "job": id}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xita-activity-{tag}-{}", xita_domain::store::uniq_suffix()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=tester", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn repo_with_commit(dir: &Path, file: &str, title: &str) {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q", "-b", "main"]);
        commit(dir, file, title);
    }

    fn commit(dir: &Path, file: &str, title: &str) {
        std::fs::write(dir.join(file), title).unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", title]);
    }

    fn product(ws: &Workspace, id: &str, repo: &Path, archived: bool) {
        let mut p = Doc::default();
        p.set("name", id);
        p.set("repo_path", repo.display().to_string());
        if archived {
            p.set("archived", "true");
        }
        ws.upsert("product", id, p).unwrap();
    }

    #[test]
    fn search_finds_names_and_bodies_without_breaking_korean() {
        let root = temp("search");
        let ws = Workspace::open(&root);
        let mut d = Doc::default();
        d.set("name", "배포 안내");
        d.set("portfolio", "my-apps");
        d.body = format!("{}업로드 키는 Secrets 폴더에 둔다.{}", "가".repeat(60), "나".repeat(120));
        ws.upsert("artifact", "guide", d).unwrap();
        let mut c = Doc::default();
        c.set("name", "결제 버그");
        c.set("product", "novel");
        ws.upsert("change", "pay-bug", c).unwrap();

        let hits = search(&ws, "secrets");
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0]["kind"], "artifact");
        assert_eq!(hits[0]["portfolio"], true);
        assert!(hits[0]["snippet"].as_str().unwrap().contains("Secrets 폴더"), "{hits:?}");
        let hits = search(&ws, " 결제 ");
        assert_eq!((hits[0]["kind"].as_str(), hits[0]["product"].as_str()), (Some("change"), Some("novel")));
        assert_eq!(search(&ws, "pay-bug").len(), 1, "id 도 찾는다");
        assert!(search(&ws, "  ").is_empty());
        assert!(search(&ws, "없는말").is_empty());
        for i in 0..60 {
            let mut m = Doc::default();
            m.set("name", "많은 메모");
            ws.upsert("workbench", &format!("m{i}"), m).unwrap();
        }
        assert_eq!(search(&ws, "많은").len(), SEARCH_LIMIT);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn changelog_lists_commits_by_product() {
        let root = temp("log");
        let ws = Workspace::open(root.join("ws"));
        repo_with_commit(&root.join("a"), "a.txt", "first a");
        commit(&root.join("a"), "a.txt", "second a");
        repo_with_commit(&root.join("b"), "b.txt", "only b");
        std::fs::create_dir_all(root.join("plain")).unwrap();
        product(&ws, "a", &root.join("a"), false);
        product(&ws, "b", &root.join("b"), false);
        product(&ws, "old", &root.join("b"), true);
        product(&ws, "plain", &root.join("plain"), false);

        let all = changelog(&ws, None);
        assert_eq!(all.len(), 3, "보관한 제품·git 아닌 폴더는 빠진다: {all:?}");
        assert!(all.iter().all(|e| e["author"] == "tester" && e["when"].as_str().unwrap().len() == 16));
        let a = changelog(&ws, Some("a"));
        assert_eq!(a[0]["title"], "second a", "{a:?}");
        assert_eq!(a[0]["app"], "a");
        assert_eq!(a.len(), 2);
        assert_eq!(changelog(&ws, Some("old")).len(), 1, "직접 고르면 보관한 제품도 본다");
        assert!(changelog(&ws, Some("ghost")).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pull_targets_visits_each_repository_once() {
        let root = temp("targets");
        let ws = Workspace::open(root.join("ws"));
        repo_with_commit(&root.join("shared"), "s.txt", "s");
        std::fs::create_dir_all(root.join("plain")).unwrap();
        product(&ws, "one", &root.join("shared"), false);
        product(&ws, "two", &root.join("shared"), false);
        product(&ws, "old", &root.join("shared"), true);
        product(&ws, "plain", &root.join("plain"), false);
        product(&ws, "gone", &root.join("gone"), false);
        let (targets, skipped) = pull_targets(&ws);
        assert_eq!(targets.len(), 1, "{targets:?}");
        assert_eq!(skipped.len(), 2, "{skipped:?}");
        assert!(skipped.iter().any(|s| s.contains("gone")) && skipped.iter().any(|s| s.contains("plain")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn push_sends_pending_commits_and_never_forces() {
        let root = temp("push");
        let bare = root.join("origin.git");
        let sh = |args: &[&str]| assert!(Command::new("git").args(args).output().unwrap().status.success(), "{args:?}");
        let path = |p: &Path| p.display().to_string();
        let (a, b) = (root.join("a"), root.join("b"));
        repo_with_commit(&a, "a.txt", "one");
        assert_eq!(push(&a).await, Ok(None), "원격이 없으면 할 것이 없다");
        sh(&["init", "-q", "--bare", &path(&bare)]);
        sh(&["-C", &path(&a), "remote", "add", "origin", &path(&bare)]);
        let branch = repo::git(&a, &["symbolic-ref", "--short", "HEAD"]).unwrap();
        let head = |d: &Path| repo::git(d, &["rev-parse", &format!("refs/heads/{branch}")]).unwrap();
        assert_eq!(push(&a).await, Ok(Some(1)), "연결된 브랜치가 없으면 origin 의 같은 이름으로");
        assert_eq!(head(&bare), head(&a));

        sh(&["clone", "-q", "-b", &branch, &path(&bare), &path(&b)]);
        assert_eq!(push(&b).await, Ok(Some(0)), "올릴 것이 없으면 그대로");
        commit(&b, "b.txt", "two");
        commit(&b, "b.txt", "three");
        assert_eq!(push(&b).await, Ok(Some(2)), "밀린 커밋을 모두 올린다");
        assert_eq!(head(&bare), head(&b));

        // 원격이 앞서 있으면 거절되고 원격은 그대로다
        commit(&a, "a.txt", "other");
        let before = head(&bare);
        let e = push(&a).await.unwrap_err();
        assert!(e.contains("먼저 올라온 커밋"), "{e}");
        assert_eq!(head(&bare), before);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn pull_only_fast_forwards() {
        let root = temp("pull");
        let origin = root.join("origin");
        repo_with_commit(&origin, "o.txt", "one");
        let out = Command::new("git").arg("clone").arg("-q").arg(&origin).arg(root.join("clone")).output().unwrap();
        assert!(out.status.success());
        let clone = root.join("clone");

        assert!(pull(&clone).await.is_ok(), "받을 것이 없어도 성공");
        commit(&origin, "o.txt", "two");
        assert!(pull(&clone).await.is_ok());
        assert_eq!(std::fs::read_to_string(clone.join("o.txt")).unwrap(), "two");

        // 양쪽에 커밋이 있으면 병합하지 않고 실패한다
        commit(&origin, "o.txt", "three");
        commit(&clone, "local.txt", "local");
        let head = |d: &Path| repo::git(d, &["rev-parse", "HEAD"]).unwrap();
        let before = head(&clone);
        assert!(pull(&clone).await.is_err());
        assert_eq!(head(&clone), before);
        assert_eq!(std::fs::read_to_string(clone.join("o.txt")).unwrap(), "two");
        assert!(pull(&root.join("nope")).await.is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
