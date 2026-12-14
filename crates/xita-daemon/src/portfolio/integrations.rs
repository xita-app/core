//! 외부 서비스 연동 — GitHub · Linear (`/v1/integrations/*`).
//!
//! - 토큰은 `$XITA_HOME/auth.toml`(0600)에 `XITA_GITHUB_TOKEN`·`XITA_LINEAR_TOKEN` 으로 둔다 (환경변수가 있으면 그게 먼저).
//!   응답에는 값을 싣지 않는다. 저장·삭제는 같은 맥에서 온 요청만 받는다.
//! - GitHub 저장소는 제품 `github_repo`(owner/repo), 없으면 `repo_path` 의 `git remote origin` 에서 찾는다.
//!   토큰이 없어도 공개 저장소는 읽는다(시간당 60회).
//! - Linear 프로젝트는 제품 `linear_project`(이름·id·주소), 없으면 이름이 제품 이름과 같은 프로젝트.
//! - 이슈를 할 일로 가져오는 것은 화면이 `/v1/ws/op` 로 한다 (필드 `source_url` 에 이슈 주소). 여기서는 이미 가져왔는지만 알려 준다.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;

use axum::extract::{ConnectInfo, Path as UrlPath, Query, State};
use axum::routing::{get, put};
use axum::{Json, Router};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use xita_domain::Workspace;

use super::{fail, flag, google, repo, text};
use crate::Shared;

pub const GITHUB_ENV: &str = "XITA_GITHUB_TOKEN";
pub const LINEAR_ENV: &str = "XITA_LINEAR_TOKEN";
const GITHUB_API: &str = "https://api.github.com";
const LINEAR_API: &str = "https://api.linear.app/graphql";

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/v1/integrations", get(status))
        .route("/v1/integrations/{service}", put(save_token).delete(remove_token))
        .route("/v1/integrations/{service}/issues", get(issues))
        .route("/v1/integrations/github/status", get(github_status))
}

fn env_of(service: &str) -> Option<&'static str> {
    match service {
        "github" => Some(GITHUB_ENV),
        "linear" => Some(LINEAR_ENV),
        _ => None,
    }
}

/* 변경 전 정책: GitHub 토큰은 환경변수·auth.toml 에서만 찾았다.
 * 변경 후 정책: 그다음으로 이 맥에 로그인된 GitHub CLI(`gh auth token`)를 쓴다 (source "gh").
 * 변경 이유: 대부분 저장소가 비공개라 토큰 없이는 404 였다. gh 에 이미 로그인돼 있으면 따로 넣지 않아도 되게.
 * 영향 범위: GitHub 요약·이슈 조회. 토큰 값은 응답·로그에 싣지 않는다. */
/* 변경 전 정책: `source` 에 표시용 이름("환경변수"·"auth.toml"·"키체인")을 실었다. 화면은 "env"·"file"·"keychain" 과 비교해
 *   어느 것과도 맞지 않았다 — xita 데스크탑은 연결 뒤 토큰 칸과 끊기 버튼이 사라져 바꾸거나 다시 연결할 수 없었다.
 * 변경 후 정책: `source` 는 id("env"·"file"·"keychain"·"gh") 로 싣는다.
 * 변경 이유: 연결 해제 뒤 다시 연동할 수 없다는 제보 (소유자 2026-11-02).
 * 영향 범위: `GET /v1/integrations` 의 source 값. 화면(xita 데스크탑·xita 웹)의 상태 문구·버튼. */
pub fn token(home: &Path, service: &str) -> Option<(String, &'static str)> {
    let env = env_of(service)?;
    xita_harness::secrets::lookup(home, env).map(|(v, src)| (v, src.id())).or_else(|| {
        if service != "github" {
            return None;
        }
        // launchd 의 PATH 에는 Homebrew 가 없을 수 있다
        ["/opt/homebrew/bin/gh", "/usr/local/bin/gh", "gh"].iter().find_map(|bin| {
            let out = std::process::Command::new(bin).args(["auth", "token"]).output().ok()?;
            let t = xita_harness::secrets::clean(&String::from_utf8_lossy(&out.stdout));
            (out.status.success() && !t.is_empty()).then_some((t, "gh"))
        })
    })
}

// ---- GitHub ------------------------------------------------------------------------

/// `git@github.com:o/r.git` · `https://github.com/o/r(.git)` · `ssh://git@github.com/o/r` → `o/r`
pub fn github_slug(remote: &str) -> Option<String> {
    let r = remote.trim();
    let rest = r
        .strip_prefix("git@github.com:")
        .or_else(|| r.split_once("github.com/").map(|(_, x)| x))
        .or_else(|| r.split_once("github.com:").map(|(_, x)| x))?;
    let rest = rest.trim_end_matches('/').trim_end_matches(".git");
    let mut parts = rest.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    let ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    (ok(owner) && ok(name)).then(|| format!("{owner}/{name}"))
}

/// 제품의 GitHub 저장소: 필드 `github_repo`, 없으면 저장소 폴더의 origin
pub fn product_repo(p: &xita_domain::Doc) -> Option<String> {
    if let Some(s) = text(p, "github_repo") {
        return github_slug(&format!("github.com/{}", s.trim_start_matches("https://github.com/")));
    }
    let dir = text(p, "repo_path").map(|r| repo::expand(&r)).filter(|d| d.is_dir())?;
    repo::git(&dir, &["remote", "get-url", "origin"]).and_then(|u| github_slug(&u))
}

fn gh(http: &reqwest::Client, token: Option<&str>, path: &str) -> reqwest::RequestBuilder {
    let mut r = http
        .get(format!("{GITHUB_API}{path}"))
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "xitad");
    if let Some(t) = token {
        r = r.bearer_auth(t);
    }
    r
}

pub async fn github_account(http: &reqwest::Client, token: &str) -> Result<String, String> {
    let v = google::send_json(gh(http, Some(token), "/user")).await?;
    v["login"].as_str().map(str::to_string).ok_or_else(|| "계정 정보를 받지 못했습니다".into())
}

/// 저장소 요약: 열린 이슈·PR 수, 최신 릴리스, 기본 브랜치의 마지막 CI
pub async fn github_summary(http: &reqwest::Client, token: Option<&str>, slug: &str) -> Result<Value, String> {
    let repo = google::send_json(gh(http, token, &format!("/repos/{slug}"))).await.map_err(|e| no_access(e, token))?;
    let pulls = google::send_json(gh(http, token, &format!("/repos/{slug}/pulls?state=open&per_page=100")))
        .await
        .map(|v| v.as_array().map_or(0, Vec::len))
        .unwrap_or(0);
    let open_total = repo["open_issues_count"].as_u64().unwrap_or(0) as usize;
    let release = google::send_json(gh(http, token, &format!("/repos/{slug}/releases/latest"))).await.ok().map(|r| {
        json!({"tag": r["tag_name"], "name": r["name"], "date": r["published_at"].as_str().map(|s| &s[..10.min(s.len())]), "url": r["html_url"]})
    });
    let branch = repo["default_branch"].as_str().unwrap_or("main").to_string();
    let ci = google::send_json(gh(http, token, &format!("/repos/{slug}/actions/runs?per_page=1&branch={branch}")))
        .await
        .ok()
        .and_then(|v| v["workflow_runs"].as_array().and_then(|a| a.first()).cloned())
        .map(|r| {
            json!({"name": r["name"], "status": r["status"], "conclusion": r["conclusion"], "url": r["html_url"],
                   "date": r["updated_at"].as_str().map(|s| &s[..10.min(s.len())])})
        });
    Ok(json!({
        "repo": slug, "url": repo["html_url"], "private": repo["private"], "stars": repo["stargazers_count"],
        "open_issues": open_total.saturating_sub(pulls), "open_prs": pulls, "release": release, "ci": ci,
        "pushed_at": repo["pushed_at"],
    }))
}

/// 비공개 저장소는 토큰 없이 404 로 온다
fn no_access(e: String, token: Option<&str>) -> String {
    if token.is_none() && e.contains("404") {
        "비공개 저장소 — 설정에서 GitHub 를 연결하세요".into()
    } else {
        e
    }
}

pub async fn github_issues(http: &reqwest::Client, token: Option<&str>, slug: &str) -> Result<Vec<Value>, String> {
    let v = google::send_json(gh(http, token, &format!("/repos/{slug}/issues?state=open&per_page=50")))
        .await
        .map_err(|e| no_access(e, token))?;
    Ok(github_issue_rows(&v))
}

/// GitHub 이슈 목록 응답 → 이슈 칸 (PR 제외)
fn github_issue_rows(v: &Value) -> Vec<Value> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter(|i| i.get("pull_request").is_none())
        .map(|i| {
            json!({
                "key": format!("#{}", i["number"]), "title": i["title"], "url": i["html_url"],
                "labels": i["labels"].as_array().into_iter().flatten().filter_map(|l| l["name"].as_str()).collect::<Vec<_>>(),
                "created_at": i["created_at"].as_str().map(|s| &s[..10.min(s.len())]), "state": "open",
                "body": i["body"].as_str().map(|b| b.chars().take(600).collect::<String>()),
            })
        })
        .collect()
}

/* GitHub 상세 — PR · Actions (새)
 * 변경 전 정책: GitHub 연동은 수집 요약(열린 PR 개수·기본 브랜치 마지막 실행 1건)과 이슈 목록만 있었다. PR·Actions 목록은 볼 수 없었다.
 * 변경 후 정책: 요청 때 바로 열린 PR(최근 수정 순 20개, 각 head 커밋의 CI 상태 포함)과 Actions 실행(최근 15개)을 읽어 돌려준다.
 *   PR 의 CI 상태는 Actions 를 쓰는 저장소가 대부분이라 check-runs 를 먼저 보고(2026-11-12 실측: rust-lang/rust PR 은
 *   combined status 가 total_count 0), check-runs 가 없으면 옛 commit status 로 본다. 4개씩 동시에, 실패하면 칸을 비운다.
 * 변경 이유: PR·액션·CI 상황을 제품 화면에서 바로 확인하기 위해 (소유자 요청 2026-11-20).
 * 영향 범위: 새 읽기 엔드포인트만. 수집 주기·요약 캐시는 그대로 (호출은 사용자가 상세를 열 때만). */
pub async fn github_detail(
    http: &reqwest::Client,
    token: Option<&str>,
    slug: &str,
) -> Result<(Vec<Value>, Vec<Value>), String> {
    let pulls_v = google::send_json(gh(
        http,
        token,
        &format!("/repos/{slug}/pulls?state=open&sort=updated&direction=desc&per_page=20"),
    ))
    .await
    .map_err(|e| no_access(e, token))?;
    let runs_v = google::send_json(gh(http, token, &format!("/repos/{slug}/actions/runs?per_page=15"))).await?;
    let mut pulls = parse_pulls(&pulls_v);
    let shas: Vec<String> = pulls.iter().map(|(_, s)| s.clone()).collect();
    let jobs = shas.into_iter().map(|sha| async move { pr_checks(http, token, slug, &sha).await });
    let states: Vec<Option<Value>> = futures::stream::iter(jobs).buffer_unordered(4).collect().await;
    for (row, state) in pulls.iter_mut().zip(states) {
        row.0["checks"] = state.unwrap_or(Value::Null);
    }
    Ok((pulls.into_iter().map(|(r, _)| r).collect(), parse_runs(&runs_v)))
}

/// 커밋 하나의 CI 상태: Actions(check-runs) 먼저, 없으면 옛 commit status. 둘 다 없으면 None
async fn pr_checks(http: &reqwest::Client, token: Option<&str>, slug: &str, sha: &str) -> Option<Value> {
    let checks = google::send_json(gh(http, token, &format!("/repos/{slug}/commits/{sha}/check-runs"))).await;
    if let Ok(v) = &checks
        && v["total_count"].as_i64().unwrap_or(0) > 0
    {
        return check_runs_state(v);
    }
    let v = google::send_json(gh(http, token, &format!("/repos/{slug}/commits/{sha}/status"))).await.ok()?;
    check_state(&v)
}

/// check-runs 응답 → CI 상태 칸. 돌고 있으면 pending, 끝났으면 망한 게 있는지
fn check_runs_state(v: &Value) -> Option<Value> {
    let runs = v["check_runs"].as_array()?;
    if runs.is_empty() {
        return None;
    }
    let running = runs.iter().any(|r| r["status"] != "completed");
    let failed = runs
        .iter()
        .any(|r| matches!(r["conclusion"].as_str(), Some("failure" | "timed_out" | "cancelled" | "action_required")));
    let state = if running {
        "pending"
    } else if failed {
        "failure"
    } else {
        "success"
    };
    Some(json!({"state": state, "count": runs.len()}))
}

/// 열린 PR 목록 응답 → (PR 칸, head 커밋 sha)
fn parse_pulls(v: &Value) -> Vec<(Value, String)> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let sha = p["head"]["sha"].as_str()?.to_string();
            let row = json!({
                "key": format!("#{}", p["number"]), "title": p["title"], "url": p["html_url"],
                "author": p["user"]["login"], "branch": p["head"]["ref"], "draft": p["draft"],
                "updated_at": p["updated_at"].as_str().map(|s| &s[..10.min(s.len())]),
            });
            Some((row, sha))
        })
        .collect()
}

/// combined status 응답 → 검사 상태 칸 (검사가 없으면 None)
fn check_state(v: &Value) -> Option<Value> {
    let state = v["state"].as_str().filter(|s| !s.is_empty())?;
    Some(json!({"state": state, "count": v["total_count"]}))
}

/// Actions 실행 목록 응답 → 실행 칸
fn parse_runs(v: &Value) -> Vec<Value> {
    v["workflow_runs"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            json!({
                "key": r["id"], "name": r["name"], "status": r["status"], "conclusion": r["conclusion"],
                "branch": r["head_branch"], "sha": r["head_sha"].as_str().map(|s| &s[..7.min(s.len())]),
                "url": r["html_url"], "date": r["updated_at"].as_str().map(|s| &s[..10.min(s.len())]),
                "actor": r["actor"]["login"],
            })
        })
        .collect()
}

// ---- 가져온 이슈의 상태 ------------------------------------------------------------

/// 주소의 호스트가 `host`(또는 `www.` + host)일 때 그 뒤 경로. 다른 호스트·쿼리 속 주소는 None
fn path_on(url: &str, host: &str) -> Option<String> {
    let u = url.trim();
    let u = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://")).unwrap_or(u);
    let (h, path) = u.split_once('/')?;
    (h.eq_ignore_ascii_case(host) || h.eq_ignore_ascii_case(&format!("www.{host}"))).then(|| path.to_string())
}

/// `https://github.com/o/r/issues/12(#…)` → (`o/r`, 12)
pub fn github_issue_ref(url: &str) -> Option<(String, u64)> {
    let rest = path_on(url, "github.com")?;
    let mut parts = rest.split(['/', '#', '?']);
    let (owner, name, kind, num) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    // `.`·`..` 은 API 경로를 바꿀 수 있어 받지 않는다
    if kind != "issues" || [owner, name].iter().any(|s| s.chars().all(|c| c == '.')) {
        return None;
    }
    let slug = github_slug(&format!("github.com/{owner}/{name}"))?;
    Some((slug, num.parse().ok()?))
}

/// `https://linear.app/<팀>/issue/ENG-12/<제목>` → `ENG-12`
pub fn linear_issue_ref(url: &str) -> Option<String> {
    let rest = path_on(url, "linear.app")?;
    let (_, after) = rest.split_once("/issue/")?;
    let id = after.split(['/', '#', '?']).next()?;
    let ok = id.split_once('-').is_some_and(|(team, n)| {
        !team.is_empty() && team.chars().all(|c| c.is_ascii_alphanumeric()) && n.parse::<u64>().is_ok()
    });
    ok.then(|| id.to_string())
}

/*
 * 변경 전 정책: 이슈를 할 일로 가져온 뒤(`source_url`)에는 이슈 상태를 다시 보지 않았다.
 * 변경 후 정책: 수집 때 아직 열린 할 일(`advice::ISSUE_OPEN_WORK`)의 이슈 주소만 하나씩 조회해 닫혔는지 본다.
 *   GitHub 는 `GET /repos/{o}/{r}/issues/{n}`(토큰 없으면 공개 저장소만), Linear 는 `issue(id: "ENG-12")`(토큰 있을 때만).
 *   GitHub·Linear 이슈 주소가 아니거나 Linear 토큰이 없으면 None (조회하지 않는다).
 * 변경 이유: 바깥에서 일어난 일(이슈 종료)을 AI 없이 주소(id)로 그 할 일에 바로 연결하기 위해.
 * 영향 범위: 가져온 이슈가 있는 열린 할 일 수만큼의 GitHub·Linear 읽기 요청 (`facts.json` 의 `issues`). 할 일은 고치지 않는다.
 */
/// 이슈 하나의 상태 `{"closed": bool, "state": "<이름>"}`
pub async fn issue_state(
    http: &reqwest::Client,
    gh_token: Option<&str>,
    linear_key: Option<&str>,
    url: &str,
) -> Option<Result<Value, String>> {
    if let Some((slug, n)) = github_issue_ref(url) {
        let res = google::send_json(gh(http, gh_token, &format!("/repos/{slug}/issues/{n}")))
            .await
            .map_err(|e| no_access(e, gh_token))
            .and_then(|v| github_issue_state(&v));
        return Some(res);
    }
    let id = linear_issue_ref(url)?;
    let key = linear_key?;
    let q = r#"query($id: String!) { issue(id: $id) { state { name type } } }"#;
    Some(linear(http, key, q, json!({"id": id})).await.and_then(|d| linear_issue_state(&d)))
}

fn github_issue_state(v: &Value) -> Result<Value, String> {
    let state = v["state"].as_str().ok_or("이슈 상태를 받지 못했습니다")?;
    let label = match (state, v["state_reason"].as_str()) {
        ("closed", Some("not_planned")) => "closed (not planned)",
        ("closed", _) => "closed",
        _ => "open",
    };
    Ok(json!({"closed": state == "closed", "state": label}))
}

fn linear_issue_state(d: &Value) -> Result<Value, String> {
    let s = &d["issue"]["state"];
    let kind = s["type"].as_str().ok_or("이슈 상태를 받지 못했습니다")?;
    let closed = ["completed", "canceled"].contains(&kind);
    Ok(json!({"closed": closed, "state": s["name"].as_str().unwrap_or(kind)}))
}

// ---- Linear ------------------------------------------------------------------------

async fn linear(http: &reqwest::Client, key: &str, query: &str, vars: Value) -> Result<Value, String> {
    let v = google::send_json(
        http.post(LINEAR_API).header("Authorization", key).json(&json!({"query": query, "variables": vars})),
    )
    .await?;
    if let Some(e) = v["errors"].as_array().and_then(|a| a.first()) {
        return Err(e["message"].as_str().unwrap_or("Linear 오류").to_string());
    }
    Ok(v["data"].clone())
}

pub async fn linear_account(http: &reqwest::Client, key: &str) -> Result<String, String> {
    let d = linear(http, key, "{ viewer { name email } }", json!({})).await?;
    d["viewer"]["name"].as_str().map(str::to_string).ok_or_else(|| "계정 정보를 받지 못했습니다".into())
}

/// (id, 이름) 목록
pub async fn linear_projects(http: &reqwest::Client, key: &str) -> Result<Vec<(String, String)>, String> {
    let d = linear(http, key, "{ projects(first: 100) { nodes { id name } } }", json!({})).await?;
    Ok(d["projects"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| Some((n["id"].as_str()?.to_string(), n["name"].as_str()?.to_string())))
        .collect())
}

/* 변경 전 정책: `linear_project` 필드는 프로젝트 이름이나 id 와만 비교했다. Linear 앱에서 복사한 프로젝트 주소를 넣으면 매칭되지 않았다.
 * 변경 후 정책: 주소도 받는다 — 전체 값, 마지막 경로 조각, 그리고 값 어디에든 든 uuid(8-4-4-4-12) 를 후보로 프로젝트 id 와 비교한다.
 *   이름 비교는 전체 값과만 한다 (주소 조각이 우연히 프로젝트 이름과 같은 일을 막는다).
 * 변경 이유: 소유자가 설정에 넣을 값을 Linear 에서 그대로 복사하게 하기 위해 (소유자 요청 2026-11-20).
 * 영향 범위: 이슈 조회·수집의 Linear 프로젝트 매칭. 이름·id 를 넣은 기존 제품은 그대로 매칭된다. */
/// `linear_project` 값에서 프로젝트 id 후보들: 전체(소문자), 마지막 경로 조각
fn linear_refs(field: &str) -> Vec<String> {
    let f = field.trim().trim_end_matches('/').to_lowercase();
    let mut out = vec![f.clone()];
    if let Some((_, last)) = f.rsplit_once('/') {
        let last = last.trim_end_matches('/').to_string();
        if last != f {
            out.push(last);
        }
    }
    out
}

/// 값 어디에든 든 uuid(8-4-4-4-12). ASCII 만 있어 슬라이스는 글자 경계다
fn uuid_in(s: &str) -> Option<String> {
    let b = s.as_bytes();
    if b.len() < 36 {
        return None;
    }
    let at = |i: usize| -> bool {
        (0..36).all(|k| match k {
            8 | 13 | 18 | 23 => b[i + k] == b'-',
            _ => b[i + k].is_ascii_hexdigit(),
        })
    };
    (0..=b.len() - 36).find(|&i| at(i)).map(|i| s[i..i + 36].to_ascii_lowercase())
}

/// 제품에 맞는 Linear 프로젝트: `linear_project`(이름·id·주소) 또는 제품 이름과 같은 이름
pub fn match_project(projects: &[(String, String)], field: Option<&str>, name: &str) -> Option<(String, String)> {
    let norm = |s: &str| s.trim().trim_end_matches('/').to_lowercase();
    match field.map(norm).filter(|f| !f.is_empty()) {
        Some(w) => projects
            .iter()
            .find(|(id, n)| {
                let idn = norm(id);
                idn == w
                    || norm(n) == w
                    || linear_refs(&w).into_iter().any(|r| r == idn)
                    || uuid_in(&w).is_some_and(|u| u == idn)
            })
            .cloned(),
        None => projects.iter().find(|(_, n)| norm(n) == norm(name)).cloned(),
    }
}

/// 열린 이슈 (끝났거나 취소된 것 제외)
pub async fn linear_issues(http: &reqwest::Client, key: &str, project: &str) -> Result<Vec<Value>, String> {
    let q = r#"query($id: String!) { project(id: $id) { issues(first: 100, filter: { state: { type: { nin: ["completed", "canceled"] } } }) { nodes { identifier title url createdAt description state { name type } labels { nodes { name } } } } } }"#;
    let d = linear(http, key, q, json!({"id": project})).await?;
    Ok(d["project"]["issues"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| {
            json!({
                "key": i["identifier"], "title": i["title"], "url": i["url"],
                "labels": i["labels"]["nodes"].as_array().into_iter().flatten().filter_map(|l| l["name"].as_str()).collect::<Vec<_>>(),
                "created_at": i["createdAt"].as_str().map(|s| &s[..10.min(s.len())]),
                "state": i["state"]["name"], "state_type": i["state"]["type"],
                "body": i["description"].as_str().map(|b| b.chars().take(600).collect::<String>()),
            })
        })
        .collect())
}

/// 이슈 요약 (수집 캐시용): 열린 수 · 진행 중 수
pub fn linear_summary(project: &(String, String), issues: &[Value]) -> Value {
    let started = issues.iter().filter(|i| i["state_type"] == "started").count();
    json!({"project": project.1, "project_id": project.0, "open": issues.len(), "in_progress": started})
}

// ---- 라우트 ------------------------------------------------------------------------

async fn status(State(st): State<Shared>) -> Json<Value> {
    let http = &st.portfolio.http;
    let mut out = json!({"ok": true});
    for service in ["github", "linear"] {
        let row = match token(&st.home, service) {
            None => json!({"configured": false}),
            Some((t, src)) => {
                let who =
                    if service == "github" { github_account(http, &t).await } else { linear_account(http, &t).await };
                match who {
                    Ok(a) => json!({"configured": true, "source": src, "account": a}),
                    Err(e) => json!({"configured": true, "source": src, "error": e}),
                }
            }
        };
        out[service] = row;
    }
    Json(out)
}

fn local_only(addr: &SocketAddr) -> Result<(), Json<Value>> {
    if addr.ip().is_loopback() {
        Ok(())
    } else {
        Err(fail("INTEGRATIONS", "tokens can only be changed from this machine"))
    }
}

#[derive(Deserialize)]
struct TokenReq {
    token: String,
}

/// 토큰을 확인한 뒤 저장한다 (틀린 토큰은 저장하지 않는다)
async fn save_token(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(service): UrlPath<String>,
    Json(r): Json<TokenReq>,
) -> Json<Value> {
    if let Err(e) = local_only(&addr) {
        return e;
    }
    let Some(env) = env_of(&service) else { return fail("INTEGRATIONS", format!("unknown service {service}")) };
    let t = xita_harness::secrets::clean(&r.token);
    if t.is_empty() {
        return fail("INTEGRATIONS", "토큰이 비었습니다");
    }
    let http = &st.portfolio.http;
    let who = if service == "github" { github_account(http, &t).await } else { linear_account(http, &t).await };
    let account = match who {
        Ok(a) => a,
        Err(e) => return fail("INTEGRATIONS", format!("토큰을 확인하지 못했습니다 — {e}")),
    };
    match xita_harness::secrets::store(&st.home, env, Some(&t)) {
        Ok(()) => Json(json!({"ok": true, "account": account})),
        Err(e) => fail("INTEGRATIONS", e.to_string()),
    }
}

async fn remove_token(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(service): UrlPath<String>,
) -> Json<Value> {
    if let Err(e) = local_only(&addr) {
        return e;
    }
    let Some(env) = env_of(&service) else { return fail("INTEGRATIONS", format!("unknown service {service}")) };
    /* 변경 전 정책: auth.toml 의 토큰만 지웠다. 키체인에 넣어 둔 토큰은 남아 끊어도 계속 '연결됨'이었다.
     * 변경 후 정책: auth.toml 과 키체인(xita 항목)에서 모두 지운다. 그래도 남는 출처(환경변수·gh 로그인)는 `still` 로 알려 준다.
     * 변경 이유: 끊기가 실제로 끊기게 (소유자 제보 2026-11-02).
     * 영향 범위: `DELETE /v1/integrations/{service}`. 환경변수와 gh 로그인은 xita 가 지우지 않는다. */
    if let Err(e) = xita_harness::secrets::store(&st.home, env, None) {
        return fail("INTEGRATIONS", e.to_string());
    }
    xita_harness::secrets::forget_keychain(env);
    let home = st.home.clone();
    let svc = service.clone();
    let still = tokio::task::spawn_blocking(move || token(&home, &svc).map(|(_, src)| src)).await.ok().flatten();
    Json(json!({"ok": true, "still": still}))
}

#[derive(Deserialize)]
struct IssuesQuery {
    product: String,
}

/// 할 일로 이미 가져온 이슈 주소 → 할 일 id (두 번 만들어지면 먼저 만든 것)
fn imported(ws: &Workspace) -> BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    for c in ws.list("change").unwrap_or_default().iter() {
        if let Some(u) = text(c, "source_url") {
            out.entry(u).or_insert_with(|| c.id().to_string());
        }
    }
    out
}

/// 제품에 연결된 저장소·프로젝트의 열린 이슈. `imported` 는 이미 할 일로 가져온 것, `change` 는 그 할 일 id
async fn issues(
    State(st): State<Shared>,
    UrlPath(service): UrlPath<String>,
    Query(q): Query<IssuesQuery>,
) -> Json<Value> {
    let Ok(Some(p)) = st.ws.read("product", &q.product) else {
        return fail("INTEGRATIONS", format!("unknown product {}", q.product));
    };
    let http = &st.portfolio.http;
    let (res, target) = match service.as_str() {
        "github" => {
            let Some(slug) = product_repo(&p) else {
                return fail(
                    "INTEGRATIONS",
                    "연결된 GitHub 저장소가 없습니다 (제품 정보의 GitHub 저장소 또는 저장소 폴더의 origin)",
                );
            };
            let tok = token(&st.home, "github").map(|(t, _)| t);
            (github_issues(http, tok.as_deref(), &slug).await, slug)
        }
        "linear" => {
            let Some((key, _)) = token(&st.home, "linear") else {
                return fail("INTEGRATIONS", "Linear 가 연결되지 않았습니다");
            };
            let projects = match linear_projects(http, &key).await {
                Ok(p) => p,
                Err(e) => return fail("INTEGRATIONS", e),
            };
            let name = text(&p, "name").unwrap_or_else(|| p.id().to_string());
            let Some(proj) = match_project(&projects, text(&p, "linear_project").as_deref(), &name) else {
                return fail(
                    "INTEGRATIONS",
                    "맞는 Linear 프로젝트가 없습니다 (제품 정보의 Linear 프로젝트에 이름을 적으세요)",
                );
            };
            (linear_issues(http, &key, &proj.0).await, proj.1)
        }
        _ => return fail("INTEGRATIONS", format!("unknown service {service}")),
    };
    let done = imported(&st.ws);
    match res {
        Ok(list) => {
            let list: Vec<Value> = list
                .into_iter()
                .map(|mut i| {
                    let taken = i["url"].as_str().and_then(|u| done.get(u).map(|id| (u, id)));
                    if let Some((_, id)) = taken {
                        i["imported"] = json!(true);
                        i["change"] = json!(id);
                        return i;
                    }
                    i["imported"] = json!(false);
                    i
                })
                .collect();
            Json(json!({"ok": true, "service": service, "target": target, "issues": list}))
        }
        Err(e) => fail("INTEGRATIONS", e),
    }
}

/// 제품 저장소의 PR·Actions 실행 (요청 때 바로 읽는다)
async fn github_status(State(st): State<Shared>, Query(q): Query<IssuesQuery>) -> Json<Value> {
    let Ok(Some(p)) = st.ws.read("product", &q.product) else {
        return fail("INTEGRATIONS", format!("unknown product {}", q.product));
    };
    let Some(slug) = product_repo(&p) else {
        return fail(
            "INTEGRATIONS",
            "연결된 GitHub 저장소가 없습니다 (제품 정보의 GitHub 저장소 또는 저장소 폴더의 origin)",
        );
    };
    let tok = token(&st.home, "github").map(|(t, _)| t);
    let http = &st.portfolio.http;
    match github_detail(http, tok.as_deref(), &slug).await {
        Ok((prs, runs)) => Json(json!({"ok": true, "service": "github", "target": slug, "prs": prs, "runs": runs})),
        Err(e) => fail("INTEGRATIONS", e),
    }
}

/// 수집 대상 제품마다의 GitHub 저장소 (보관된 것 제외)
pub fn github_targets(ws: &Workspace) -> Vec<(String, String)> {
    ws.list("product")
        .unwrap_or_default()
        .iter()
        .filter(|p| !flag(p, "archived"))
        .filter_map(|p| Some((p.id().to_string(), product_repo(p)?)))
        .collect()
}

/// 수집 대상 제품마다의 (id, 이름, linear_project 필드)
pub fn linear_targets(ws: &Workspace) -> Vec<(String, String, Option<String>)> {
    ws.list("product")
        .unwrap_or_default()
        .iter()
        .filter(|p| !flag(p, "archived"))
        .map(|p| (p.id().to_string(), text(p, "name").unwrap_or_else(|| p.id().to_string()), text(p, "linear_project")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_slugs_from_remotes() {
        assert_eq!(github_slug("git@github.com:xita-app/core.git").as_deref(), Some("xita-app/core"));
        assert_eq!(github_slug("https://github.com/xita-app/desktop").as_deref(), Some("xita-app/desktop"));
        assert_eq!(github_slug("ssh://git@github.com/o/r.git/").as_deref(), Some("o/r"));
        assert_eq!(github_slug("https://gitlab.com/o/r"), None);
        assert_eq!(github_slug("git@github.com:onlyowner"), None);
    }

    #[test]
    fn linear_project_by_field_or_name() {
        let ps = vec![("p1".to_string(), "SampleApp".to_string()), ("p2".to_string(), "Other".to_string())];
        assert_eq!(match_project(&ps, None, "sampleapp").map(|p| p.0), Some("p1".into()));
        assert_eq!(match_project(&ps, Some("other"), "sampleapp").map(|p| p.0), Some("p2".into()));
        assert_eq!(match_project(&ps, Some("p2"), "x").map(|p| p.1), Some("Other".into()));
        assert_eq!(match_project(&ps, None, "nope"), None);
        let started = linear_summary(&ps[0], &[json!({"state_type": "started"}), json!({"state_type": "unstarted"})]);
        assert_eq!(started["open"], 2);
        assert_eq!(started["in_progress"], 1);
    }

    #[test]
    fn linear_project_by_url() {
        let id = "5a1b2c3d-4e5f-6a7b-8c9d-0e1f2a3b4c5d";
        let ps = vec![(id.to_string(), "SampleApp".to_string())];
        // Linear 가 만드는 주소 그대로
        assert_eq!(
            match_project(&ps, Some(&format!("https://linear.app/team/project/sample-app/{id}")), "x").map(|p| p.0),
            Some(id.into())
        );
        // 마지막 조각이 id
        assert_eq!(match_project(&ps, Some(id), "x").map(|p| p.0), Some(id.into()));
        assert_eq!(match_project(&ps, Some(&format!("{id}/")), "x").map(|p| p.0), Some(id.into()));
        // 대문자 uuid 도 소문자로 맞는다
        assert_eq!(match_project(&ps, Some("5A1B2C3D-4E5F-6A7B-8C9D-0E1F2A3B4C5D"), "x").map(|p| p.0), Some(id.into()));
        // uuid 가 아닌 조각은 id 와 맞지 않는다
        assert_eq!(match_project(&ps, Some("https://linear.app/team/project/sample-app"), "x"), None);
        assert_eq!(match_project(&ps, Some("  "), "x"), None, "빈 칸은 이름 매칭으로");
        assert_eq!(uuid_in("no uuid here"), None);
        assert_eq!(uuid_in(&format!("see {id} in text")).as_deref(), Some(id));
    }

    #[test]
    fn github_prs_and_runs_rows() {
        let pulls = json!([
            {"number": 12, "title": "Fix login", "html_url": "https://github.com/o/r/pull/12",
             "user": {"login": "wj"}, "draft": false, "updated_at": "2026-11-20T01:02:03Z",
             "head": {"ref": "fix/login", "sha": "a1b2c3d4e5"}},
            {"number": 13, "title": "WIP", "html_url": "https://github.com/o/r/pull/13",
             "user": {"login": "wj"}, "draft": true, "updated_at": "2026-11-19T01:02:03Z",
             "head": {"ref": "wip", "sha": null}},
            {"number": 3, "title": "is a PR", "html_url": "u", "user": {}, "head": {"sha": "z"}},
        ]);
        let rows = parse_pulls(&pulls);
        assert_eq!(rows.len(), 2, "head sha 없는 것은 뺀다");
        assert_eq!(
            (rows[0].0["key"].as_str(), rows[0].0["branch"].as_str(), rows[1].1.as_str()),
            (Some("#12"), Some("fix/login"), "z")
        );
        assert_eq!(rows[0].0["updated_at"], "2026-11-20");
        assert_eq!(rows[0].1, "a1b2c3d4e5");

        let runs = json!({"workflow_runs": [
            {"id": 9876, "name": "CI", "status": "completed", "conclusion": "success", "head_branch": "main",
             "head_sha": "a1b2c3d4e5f6", "html_url": "https://github.com/o/r/actions/runs/1",
             "updated_at": "2026-11-20T01:02:03Z", "actor": {"login": "wj"}},
            {"id": 9877, "name": "Release", "status": "in_progress", "conclusion": null, "head_branch": null,
             "head_sha": "x", "html_url": "u", "updated_at": null, "actor": null}
        ]});
        let rr = parse_runs(&runs);
        assert_eq!(rr.len(), 2);
        assert_eq!(rr[0]["key"], json!(9876), "실행 id 를 key 로 싣는다 (같은 날 재실행도 구분)");
        assert_eq!(
            (rr[0]["sha"].as_str(), rr[0]["date"].as_str(), rr[0]["actor"].as_str()),
            (Some("a1b2c3d"), Some("2026-11-20"), Some("wj"))
        );
        assert_eq!(rr[1]["conclusion"], Value::Null);

        assert_eq!(
            check_state(&json!({"state": "failure", "total_count": 3})),
            Some(json!({"state": "failure", "count": 3}))
        );
        assert_eq!(check_state(&json!({"state": "", "total_count": 0})), None, "검사가 없으면 칸을 비운다");
        // Actions(check-runs): 돌는 중 → pending, 끝나면 망한 결론이 있는지
        let runs = |rs: &[(Value, Value)]| json!({"total_count": rs.len(), "check_runs": rs.iter().map(|(s, c)| json!({"status": s, "conclusion": c})).collect::<Vec<_>>()});
        assert_eq!(
            check_runs_state(&runs(&[("in_progress".into(), Value::Null), ("completed".into(), "success".into())])),
            Some(json!({"state": "pending", "count": 2}))
        );
        assert_eq!(
            check_runs_state(&runs(&[("completed".into(), "success".into()), ("completed".into(), "failure".into())])),
            Some(json!({"state": "failure", "count": 2}))
        );
        assert_eq!(
            check_runs_state(&runs(&[("completed".into(), "success".into()), ("completed".into(), "skipped".into())])),
            Some(json!({"state": "success", "count": 2}))
        );
        assert_eq!(check_runs_state(&json!({"total_count": 0, "check_runs": []})), None, "check-runs 없으면 폴백으로");

        let issues = json!([
            {"number": 1, "title": "a", "html_url": "u1", "labels": [{"name": "bug"}], "created_at": "2026-11-01T00:00:00Z", "body": "b"},
            {"number": 2, "title": "pr", "html_url": "u2", "pull_request": {}, "created_at": "2026-11-01T00:00:00Z"}
        ]);
        let rows = github_issue_rows(&issues);
        assert_eq!(rows.len(), 1, "PR 은 이슈 목록에서 뺀다");
        assert_eq!(rows[0]["labels"], json!(["bug"]));
    }

    #[test]
    fn issue_refs_and_states() {
        assert_eq!(github_issue_ref("https://github.com/o/r/issues/12"), Some(("o/r".into(), 12)));
        assert_eq!(github_issue_ref("https://github.com/o/r/issues/7#issuecomment-1"), Some(("o/r".into(), 7)));
        assert_eq!(github_issue_ref("https://github.com/o/r/pull/3"), None);
        assert_eq!(github_issue_ref("https://github.com/o/r/issues/x"), None);
        assert_eq!(github_issue_ref("https://github.com/o"), None);
        assert_eq!(linear_issue_ref("https://linear.app/team/issue/ENG-12/dark-mode").as_deref(), Some("ENG-12"));
        assert_eq!(linear_issue_ref("https://linear.app/team/issue/ENG-3").as_deref(), Some("ENG-3"));
        assert_eq!(linear_issue_ref("https://linear.app/team/project/x"), None);
        assert_eq!(linear_issue_ref("https://linear.app/team/issue/nope/x"), None);
        assert_eq!(linear_issue_ref("https://example.com/a"), None);
        assert_eq!(github_issue_ref("https://github.com/../x/issues/1"), None, "경로 조각");
        assert_eq!(github_issue_ref("https://github.com/o/../issues/1"), None);
        assert_eq!(github_issue_ref("https://evilgithub.com/o/r/issues/1"), None, "다른 호스트");
        assert_eq!(github_issue_ref("https://x.com/?u=github.com/o/r/issues/1"), None, "쿼리 속 주소");
        assert_eq!(github_issue_ref("www.github.com/o/r/issues/2"), Some(("o/r".into(), 2)));
        assert_eq!(linear_issue_ref("https://notlinear.app/t/issue/ENG-1"), None);

        let gh = |s: Value| github_issue_state(&s).unwrap();
        assert_eq!(gh(json!({"state": "open"})), json!({"closed": false, "state": "open"}));
        assert_eq!(gh(json!({"state": "closed", "state_reason": "completed"}))["closed"], true);
        assert_eq!(gh(json!({"state": "closed", "state_reason": "not_planned"}))["state"], "closed (not planned)");
        assert!(github_issue_state(&json!({"message": "Not Found"})).is_err());
        let ln = |t: &str| linear_issue_state(&json!({"issue": {"state": {"name": "Done", "type": t}}})).unwrap();
        assert_eq!((ln("completed")["closed"].as_bool(), ln("canceled")["closed"].as_bool()), (Some(true), Some(true)));
        assert_eq!(ln("started")["closed"], false);
        assert!(linear_issue_state(&json!({"issue": null})).is_err());
    }
}
