//! `/v1/portfolio/*` — 앱 현황 자동 수집·분석 (계약: `docs/PORTFOLIO.md`).
//!
//! 데몬이 모으고 계산하고, xita 데스크탑·xita 웹은 보여 주고 사람의 결정만 받는다.
//! - `GET /v1/portfolio` 는 수집 캐시(`monitor/facts.json`) + workspace + 저장소 실측을 합쳐 바로 돌려준다 (바깥 호출 없음).
//! - 바깥 조회(Play·Reporting·App Store·AdMob)는 `refresh` 와 주기 수집(`[portfolio] refresh_hours`)에서만 한다.
//! - 응답은 `/v1/ws` 와 같이 HTTP 200 + `{"ok":true,…}` / `{"ok":false, code, message, recoverable}`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use axum::extract::{Path as UrlPath, Query, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use xita_domain::{Doc, Workspace};
use xita_harness::config::{self, Layers};
use xita_harness::settings;

use crate::Shared;

pub mod acquisition;
pub mod activity;
pub mod adids;
pub mod advice;
pub mod autopilot;
pub mod briefs;
pub mod dates;
pub mod deploy;
pub mod docs;
pub mod google;
pub mod integrations;
pub mod library;
pub mod listing;
pub mod marketing;
pub mod models;
pub mod outcomes;
pub mod repo;
pub mod revenue;
pub mod sales;

/// 데몬 하나에 하나. 수집이 겹치지 않게 잠그고, AdMob 동의 nonce 를 들고 있다
pub struct Portfolio {
    refresh: tokio::sync::Mutex<()>,
    refreshing: AtomicBool,
    advising: tokio::sync::Mutex<()>,
    /// state → (redirect_uri, 만료 초)
    nonces: std::sync::Mutex<HashMap<String, (String, u64)>>,
    http: reqwest::Client,
}

impl Default for Portfolio {
    fn default() -> Self {
        Self {
            refresh: tokio::sync::Mutex::new(()),
            refreshing: AtomicBool::new(false),
            advising: tokio::sync::Mutex::new(()),
            nonces: std::sync::Mutex::new(HashMap::new()),
            http: google::client(),
        }
    }
}

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/v1/portfolio", get(overview))
        .route("/v1/portfolio/refresh", post(refresh))
        .route("/v1/portfolio/revenue", get(revenue_report))
        .route("/v1/portfolio/sales", get(sales_report).post(sales_add))
        .route("/v1/portfolio/sales/{id}", axum::routing::delete(sales_remove))
        .route("/v1/portfolio/advice", get(advice_get))
        .route("/v1/portfolio/autopilot", get(autopilot_get).post(autopilot_run))
        .route("/v1/portfolio/tidy", post(tidy_run))
        .route("/v1/portfolio/autopilot/undo", post(autopilot_undo))
        .route("/v1/portfolio/analyze", post(analyze))
        .route("/v1/portfolio/advice/{id}/dismiss", post(dismiss))
        .route("/v1/portfolio/settings", get(settings_get).put(settings_put))
        .route("/v1/portfolio/admob/auth", get(admob_auth))
        .route("/v1/portfolio/admob/callback", get(admob_callback))
        .merge(deploy::routes())
        .merge(listing::routes())
        .merge(marketing::routes())
        .merge(docs::routes())
        .merge(library::routes())
        .merge(adids::routes())
        .merge(activity::routes())
        .merge(models::routes())
}

fn fail(code: &str, message: impl Into<String>) -> Json<Value> {
    Json(json!({"ok": false, "code": code, "message": message.into(), "recoverable": true}))
}

fn layers(home: &Path) -> Layers {
    Layers { home: home.to_path_buf(), profile: None, patches: vec![] }
}

// ---- 경로·설정 ---------------------------------------------------------------------

struct Keys {
    play: Option<PathBuf>,
    admob_client: Option<PathBuf>,
    admob_token: PathBuf,
}

fn keys(home: &Path) -> Keys {
    let s = settings::load(home).portfolio;
    let opt = |p: &str| (!p.trim().is_empty()).then(|| repo::expand(p.trim()));
    Keys {
        play: opt(&s.play_key),
        admob_client: opt(&s.admob_client),
        admob_token: opt(&s.admob_token).unwrap_or_else(|| home.join("admob-token.json")),
    }
}

fn present(p: Option<&PathBuf>) -> bool {
    p.is_some_and(|p| p.is_file())
}

fn tunables(home: &Path) -> config::PortfolioSection {
    config::load(&layers(home)).map(|c| c.portfolio).unwrap_or(config::PortfolioSection {
        refresh_hours: 6,
        advice_hours: 24,
        recent_commits: 30,
        autopilot: true,
        autopilot_confidence: 0.8,
        close_hours: 1,
    })
}

fn autopilot_tunables(home: &Path) -> autopilot::Tunables {
    let t = tunables(home);
    autopilot::Tunables { enabled: t.autopilot, min_confidence: t.autopilot_confidence.clamp(0.5, 0.99) }
}

/// 조언을 갱신하고 자가 관리 한 바퀴
async fn after_collect(st: &Shared) {
    /* 자동 조사가 꺼져 있으면 AI 분석(조언 보고서)도 자동으로 새로 만들지 않는다 (변경)
     * 변경 전 정책: 수집이 끝날 때마다(update_advice) 조언 보고서를 항상 다시 만들었다 — 자동 조사(auto_research)를
     *   꺼도 자가관리 섹션만 멈출 뿐 분석은 계속 돌아, 꺼 둔 자동분석이 앱·웹에 계속 갱신돼 보였다.
     * 변경 후 정책: auto_research = false 면 수집 뒤 자동 분석을 건너뛴다(스토어 수집·출시·버전 맞추기는 그대로).
     *   설정의 'AI 분석' 단추(수동)는 그대로 돈다.
     * 변경 이유: 자동분석을 꺼놨는데도 앱에 자동분석 결과가 뜬다 (소유자 2026-11-12).
     * 영향 범위: 주기 수집·'지금 수집' 뒤의 자동 분석만. 수동 분석·조언 표시는 그대로. */
    let pset = xita_harness::settings::load(&st.home).portfolio;
    if pset.auto_research != Some(false)
        && let Err(e) = update_advice(st, false).await
    {
        eprintln!("xitad advice: {e}");
    }
    match autopilot::run(st, &autopilot_tunables(&st.home)).await {
        Ok(v) if v["errors"].as_array().is_some_and(|e| !e.is_empty()) => eprintln!("xitad autopilot: {}", v["errors"]),
        Ok(_) => {}
        Err(e) => eprintln!("xitad autopilot: {e}"),
    }
    // 조사가 끝나면 정리 담당이 앱별 최종 보고로 취합한다
    briefs::refresh_quietly(st).await;
}

// ---- 문서 읽기 도우미 --------------------------------------------------------------

/// 문자열·숫자·불리언을 모두 글자로 (빈 값은 None)
fn text(d: &Doc, key: &str) -> Option<String> {
    use serde_yaml_ng::Value as Y;
    match d.meta.get(key)? {
        Y::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty() && s != "null"),
        Y::Number(n) => Some(n.to_string()),
        Y::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn flag(d: &Doc, key: &str) -> bool {
    text(d, key).is_some_and(|v| ["true", "yes", "1"].contains(&v.to_lowercase().as_str()))
}

const APP_TYPES: &[&str] = &["ANDROID", "IOS", "MACOS", "WEB", "SERVER", "CLI", "LIBRARY", "OTHER"];
const ACTIVE: &[&str] = &["BUILD", "REVIEW", "SHIP_READY"];

fn weight(status: &str) -> Option<f64> {
    Some(match status {
        "SHIPPED" => 1.0,
        "SHIP_READY" | "REVIEW" => 0.75,
        "BUILD" => 0.5,
        "PLAN" => 0.3,
        "PAUSED" => 0.2,
        "IDEA" => 0.1,
        _ => return None,
    })
}

// ---- 현황 (GET /v1/portfolio) ------------------------------------------------------

fn facts_path(root: &Path) -> PathBuf {
    advice::dir(root).join("facts.json")
}

fn load_facts(root: &Path) -> Value {
    std::fs::read_to_string(facts_path(root))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}))
}

struct Docs {
    products: Vec<Doc>,
    changes: Vec<Doc>,
    milestones: Vec<Doc>,
    releases: Vec<Doc>,
    dispatches: Vec<Doc>,
    artifacts: Vec<Doc>,
}

fn docs(ws: &Workspace) -> Docs {
    let l = |k: &str| ws.list(k).unwrap_or_default();
    Docs {
        products: l("product"),
        changes: l("change"),
        milestones: l("milestone"),
        releases: l("release"),
        dispatches: l("dispatch"),
        artifacts: l("artifact"),
    }
}

fn upper(d: &Doc, key: &str) -> String {
    text(d, key).unwrap_or_default().to_uppercase()
}

/// 제품 한 줄 (계약의 `products[]`)
fn mine<'a>(ds: &'a [Doc], id: &str) -> Vec<&'a Doc> {
    ds.iter().filter(|x| text(x, "product").as_deref() == Some(id)).collect()
}

/// 구성 하나의 실측·수집 값. 대표 구성(primary)에는 제품에 직접 적은 패키지명·bundle id·AdMob ID 가 먼저다
fn component_row(
    p: &Doc,
    c: &repo::Component,
    primary: bool,
    f: &Value,
    released_at: Option<&str>,
    max_commits: usize,
) -> Value {
    let field = |k: &str| if primary { text(p, k) } else { None };
    let android = repo::android(&c.dir);
    let package = field("package").or_else(|| android.gradle.package.clone());
    let apple = if android.gradle.package.is_none() { repo::apple(&c.dir) } else { repo::Apple::default() };
    let bundle_id = field("bundle_id").or_else(|| apple.bundle_id.clone());
    let admob_app_id = field("admob_app_id").or_else(|| android.admob_app_id.clone());
    let fc = &f["components"][&c.rel];
    let pick = |k: &str| {
        let v = fc.get(k).cloned().unwrap_or(Value::Null);
        if v.is_null() && primary { f.get(k).cloned().unwrap_or(Value::Null) } else { v }
    };
    let store = pick("store");
    let production = store["tracks"]["production"].as_u64();
    // git 실측은 HEAD 가 같으면 지난 값을 쓴다 (repo::measure)
    let (mut local, unreleased) = repo::measure(&c.dir, &android, production, released_at, max_commits);
    if let Some(v) = apple.version.clone()
        && local["version_name"].is_null()
    {
        local["version_name"] = json!(v);
    }
    let test_ads = android.test_ads || admob_app_id.as_deref().is_some_and(|a| a.starts_with(repo::TEST_PUBLISHER));
    json!({
        "name": c.name, "rel": c.rel, "path": c.dir.display().to_string(), "app_type": c.app_type,
        "package": package, "bundle_id": bundle_id, "admob_app_id": admob_app_id, "test_ads": test_ads,
        "local": local, "store": store, "unreleased": unreleased,
        "vitals": pick("vitals"), "reviews": pick("reviews"),
    })
}

fn product_row(p: &Doc, d: &Docs, facts: &Value, hist: &revenue::History, max_commits: usize, today: i64) -> Value {
    let id = p.id().to_string();
    let repo_path = text(p, "repo_path");
    let dir = repo_path.as_deref().map(repo::expand).filter(|d| d.is_dir());
    let f = &facts["products"][&id];
    let changes = mine(&d.changes, &id);
    let released_at = mine(&d.releases, &id)
        .into_iter()
        .filter(|r| upper(r, "status") == "RELEASED")
        .filter_map(|r| text(r, "released_at"))
        .max();
    let ready: Vec<Value> = changes
        .iter()
        .filter(|c| ["REVIEW", "SHIP_READY"].contains(&upper(c, "status").as_str()))
        .map(|c| json!({"id": c.id(), "name": text(c, "name").unwrap_or_else(|| c.id().to_string()), "status": upper(c, "status")}))
        .collect();
    let comps = dir.as_deref().map(|d| repo::components(d).1).unwrap_or_default();
    let mut rows: Vec<Value> = comps
        .iter()
        .enumerate()
        .map(|(i, c)| component_row(p, c, i == 0, f, released_at.as_deref(), max_commits))
        .collect();
    for r in &mut rows {
        r["unreleased"]["ready_changes"] = json!(ready);
    }
    let first = rows.first().cloned().unwrap_or(Value::Null);
    let set_type = text(p, "app_type").map(|t| t.to_uppercase()).filter(|t| APP_TYPES.contains(&t.as_str()));
    let (app_type, source) = match set_type {
        Some(t) => (t, "set"),
        None => (first["app_type"].as_str().unwrap_or("OTHER").to_string(), "detected"),
    };
    // 저장소가 없으면 제품에 적은 값만
    let package = first["package"].as_str().map(str::to_string).or_else(|| text(p, "package"));
    let bundle_id = first["bundle_id"].as_str().map(str::to_string).or_else(|| text(p, "bundle_id"));
    let admob_app_id =
        rows.iter().find_map(|r| r["admob_app_id"].as_str().map(str::to_string)).or_else(|| text(p, "admob_app_id"));
    let store = if first.is_null() { f.get("store").cloned().unwrap_or(Value::Null) } else { first["store"].clone() };
    let local = (!first.is_null()).then(|| first["local"].clone());
    let unreleased = (!first.is_null()).then(|| first["unreleased"].clone());
    let count = |s: &str| changes.iter().filter(|c| upper(c, "status") == s).count();
    let doing: Vec<String> = changes
        .iter()
        .filter(|c| ACTIVE.contains(&upper(c, "status").as_str()))
        .take(5)
        .map(|c| text(c, "name").unwrap_or_else(|| c.id().to_string()))
        .collect();
    let milestone = mine(&d.milestones, &id)
        .into_iter()
        .filter(|m| !text(m, "status").unwrap_or_default().eq_ignore_ascii_case("done"))
        .min_by_key(|m| text(m, "target_date").unwrap_or_else(|| "9999".into()))
        .map(|m| {
            let linked: Vec<f64> = d
                .changes
                .iter()
                .filter(|c| text(c, "milestone_id").as_deref() == Some(m.id()))
                .filter_map(|c| weight(&upper(c, "status")))
                .collect();
            let progress = if linked.is_empty() {
                0
            } else {
                (linked.iter().sum::<f64>() / linked.len() as f64 * 100.0).round() as u64
            };
            let target = text(m, "target_date");
            let overdue = target.as_deref().and_then(dates::parse_day).is_some_and(|t| t < today);
            json!({"id": m.id(), "name": text(m, "name").unwrap_or_else(|| m.id().to_string()),
                   "target_date": target, "progress": progress, "overdue": overdue})
        });
    let status = text(p, "production_status").or_else(|| text(p, "status")).unwrap_or_default().to_uppercase();
    let test_ads = rows.iter().any(|r| r["test_ads"] == true)
        || admob_app_id.as_deref().is_some_and(|a| a.starts_with(repo::TEST_PUBLISHER));
    // 출시 준비물은 Android 구성에서만 본다 (등록정보 레코드가 있으면 문구는 있는 것)
    let missing_assets: Vec<&str> = rows
        .iter()
        .find(|r| r["app_type"] == "ANDROID")
        .and_then(|r| r["path"].as_str())
        .map(|path| {
            let record = xita_domain::listing::doc_id(&id);
            let has_listing = d.artifacts.iter().any(|a| a.id() == record);
            repo::missing_assets(Path::new(path), &id, has_listing)
        })
        .unwrap_or_default();
    json!({
        "id": id,
        "name": text(p, "name").unwrap_or_else(|| p.id().to_string()),
        "archived": flag(p, "archived"),
        "status": status,
        "monetization": text(p, "monetization"),
        "app_type": app_type, "app_type_source": source,
        "package": package, "bundle_id": bundle_id, "admob_app_id": admob_app_id, "web_url": text(p, "web_url"),
        "test_ads": test_ads,
        "missing_assets": missing_assets,
        "repo_path": repo_path.as_deref().map(|r| repo::expand(r).display().to_string()),
        "repo_exists": dir.is_some(),
        "local": local,
        "store": store,
        "github": f.get("github").cloned().unwrap_or(Value::Null),
        "github_repo": integrations::product_repo(p),
        "linear": f.get("linear").cloned().unwrap_or(Value::Null),
        "unreleased": unreleased,
        "components": rows,
        "revenue": admob_app_id.as_deref().and_then(|a| revenue::product_summary(hist, a, today)),
        "vitals": if first.is_null() { f.get("vitals").cloned().unwrap_or(Value::Null) } else { first["vitals"].clone() },
        "reviews": if first.is_null() { f.get("reviews").cloned().unwrap_or(Value::Null) } else { first["reviews"].clone() },
        "work": {
            "idea": count("IDEA"), "plan": count("PLAN"), "build": count("BUILD"), "review": count("REVIEW"),
            "ship_ready": count("SHIP_READY"), "paused": count("PAUSED"), "doing": doing,
        },
        "milestone": milestone,
    })
}

fn conflict_targets(root: &Path) -> usize {
    let raw = xita_ws::calls::xita_ws_conflicts(&root.display().to_string());
    let v: Value = serde_json::from_str(&raw).unwrap_or_default();
    v["conflicts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["target_id"].as_str())
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

/* 제품 실측 나눠 돌리기 (새, 2026-12-11)
 * 변경 전 정책: 현황은 제품마다 저장소를 하나씩 차례로 읽었다 (git 을 기다리는 동안 다른 제품은 놀았다).
 * 변경 후 정책: 코어 수만큼 스레드를 띄워 제품을 나눠 읽는다. 결과 순서는 제품 순서 그대로다. 제품이 하나면 스레드를 띄우지 않는다.
 *   build 는 spawn_blocking 안에서 돌므로 이 스레드들도 데몬의 다른 요청을 막지 않는다.
 * 변경 이유: 웹 새로고침 첫 화면이 2초 넘게 걸렸다 (사용자 2026-12-11).
 * 영향 범위: GET /v1/portfolio 와 이를 쓰는 조언·자동 실행의 현황 계산 시간. 값은 그대로다. */
/// `items` 를 순서대로 `f` 에 넣은 결과 (여러 스레드에서 나눠 돈다, 패닉은 그대로 올린다)
fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let n = std::thread::available_parallelism().map_or(1, |n| n.get()).min(items.len());
    if n <= 1 {
        return items.iter().map(f).collect();
    }
    let next = AtomicUsize::new(0);
    let mut out: Vec<(usize, R)> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..n)
            .map(|_| {
                s.spawn(|| {
                    let mut mine = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(i) else { break };
                        mine.push((i, f(item)));
                    }
                    mine
                })
            })
            .collect();
        workers.into_iter().flat_map(|w| w.join().unwrap_or_else(|e| std::panic::resume_unwind(e))).collect()
    });
    out.sort_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, r)| r).collect()
}

/// 현황 전체. 파일·git 을 읽으므로 spawn_blocking 안에서 부른다
fn build(ws: &Workspace, home: &Path, refreshing: bool) -> (Value, Docs) {
    let root = ws.root();
    let d = docs(ws);
    let facts = load_facts(root);
    let hist = revenue::load(root);
    let tun = tunables(home);
    let today = dates::today();
    let mut products: Vec<Value> =
        par_map(&d.products, |p| product_row(p, &d, &facts, &hist, tun.recent_commits, today));
    // 판매(Play 판매 보고서·직접 적은 판매) 30일 요약
    let (packages, names) = sales_packages(&products);
    let sales_r = sales::report(root, &packages, &names, 30, None, today, true);
    let mut per_product = sales::product_summaries(&sales_r);
    for p in &mut products {
        if let Some(s) = p["id"].as_str().and_then(|id| per_product.remove(id)) {
            p["sales"] = s;
        }
    }
    // 제품별 주문 수와 스토어 유입 (기록이 있는 제품만)
    let mut orders = sales::orders(root, &packages, today);
    let traffic = acquisition::load(root);
    for p in &mut products {
        if let Some(o) = p["id"].as_str().and_then(|id| orders.remove(id)) {
            p["orders"] = o;
        }
        if let Some(a) = p["package"].as_str().and_then(|pkg| acquisition::summary(&traffic, pkg)) {
            p["acquisition"] = a;
        }
    }
    let sales_7d = sales::totals_7d(&sales_r);
    let live: Vec<&Value> = products.iter().filter(|p| p["archived"] != true).collect();
    let k = keys(home);
    let status_of = |c: &Doc| upper(c, "status");
    /* 에이전트 기록은 사람 큐 숫자에 넣지 않는다 (변경, 2026-11-28)
     * 변경 전 정책: in_progress·needs_you 가 모든 할 일의 BUILD·REVIEW·SHIP_READY 를 셌다.
     * 변경 후 정책: origin=agent 인 에이전트 자기 기록은 상태 숫자에서 뺀다(출처 없는 옛 항목은 owner 로 본다).
     *   실행 실패 신호(run_attention)는 출처와 무관하게 그대로 센다 — 실패는 사람이 봐야 할 신호다.
     * 변경 이유: 에이전트 작업이 사람 검토 큐에 쌓이는 것은 무의미 — 앱에는 사람이 직접 진행할 것만 보여야 한다 (소유자 2026-11-28).
     * 영향 범위: /v1/portfolio totals 의 in_progress·needs_you. 할 일 목록·보드 화면도 같은 규칙으로 거른다.
     *
     * (변경, 2026-12-09) 에이전트가 마친 일도 사람 큐에서 뺀다
     * 변경 전 정책: 소유자 할 일(origin=owner)은 에이전트가 xita_work_finish 로 마쳐도 REVIEW·SHIP_READY 로 숫자에 남았다.
     * 변경 후 정책: 작업 결과(review) 문서가 있는 REVIEW·SHIP_READY 는 origin 과 상관없이 에이전트 몫으로 보고 뺀다.
     *   이 할 일은 자동 정리·자가 관리가 규칙으로 SHIPPED 로 닫는다(autopilot::close_finished) — 닫히기 전에도 숫자에 넣지 않는다.
     *   앱 isAgentRecord·웹 ownerTask 와 같은 규칙(둘 다 pull 로 받는 review 문서로 판정).
     * 변경 이유: 에이전트가 마친 할 일은 규칙으로 닫는다 (사용자 결정 2026-12-09).
     * 영향 범위: totals.in_progress·needs_you. review 없는 REVIEW·SHIP_READY 와 실행 실패 신호는 그대로 센다. */
    let reviewed = autopilot::review_index(&ws.list("review").unwrap_or_default());
    let owner_change = |c: &Doc| {
        text(c, "origin").as_deref() != Some("agent")
            && !(matches!(status_of(c).as_str(), "REVIEW" | "SHIP_READY") && reviewed.contains_key(c.id()))
    };
    let in_progress = d.changes.iter().filter(|c| ACTIVE.contains(&status_of(c).as_str()) && owner_change(c)).count();
    let review = d
        .changes
        .iter()
        .filter(|c| ["REVIEW", "SHIP_READY"].contains(&status_of(c).as_str()) && owner_change(c))
        .count();
    /* 실행이 남긴 확인 필요를 센다 (변경, 2026-11-18, C2)
     * 변경 전 정책: needs_you 는 REVIEW·SHIP_READY 할 일 + git 충돌 + 사람이 손으로 넣은 dispatch 상태뿐이었다.
     *   core 는 dispatch 상태를 쓰지 않으므로 실행이 실패해도 숫자가 늘지 않았다.
     * 변경 후 정책: 실행이 할 일에 남긴 run_attention(failed·unfinished·retry_spent)을 함께 센다.
     *   이미 끝난 할 일(REVIEW 이후)은 세지 않는다 — review 쪽에서 이미 세고, finish 한 일에 중복으로 붙지 않게.
     * 변경 이유: 실패·finish 없이 끝난 실행이 보고함에 안 잡혔다 (소유자 승인 2026-11-18).
     * 영향 범위: `/v1/portfolio` 의 totals.needs_you 하나. 값이 늘 수 있으며, 옛 데몬이 남긴 필드가 없으면 지금과 같다. */
    let run_attention = d
        .changes
        .iter()
        .filter(|c| !["REVIEW", "SHIP_READY", "SHIPPED", "CANCELLED"].contains(&status_of(c).as_str()))
        .filter(|c| text(c, "run_attention").is_some())
        .count();
    let waiting = d
        .dispatches
        .iter()
        .filter(|x| ["AWAITING_INPUT", "RESULT_READY", "FAILED"].contains(&upper(x, "status").as_str()))
        .count();
    let unreleased = live
        .iter()
        .filter(|p| {
            let u = &p["unreleased"];
            // 문서·빌드 설정만 바뀐 것은 미배포로 세지 않는다 (repo::user_facing_path)
            let reaches_users = u["user_facing"].as_u64() != Some(0);
            (reaches_users && (u["count"].as_u64().unwrap_or(0) > 0 || u["builds_ahead"].as_i64().unwrap_or(0) > 0))
                || u["ready_changes"].as_array().is_some_and(|a| !a.is_empty())
        })
        .count();
    let (rev7, prev7) = match revenue::totals(&hist, today) {
        Some((a, b)) => (json!(a), json!(b)),
        None => (Value::Null, Value::Null),
    };
    let v = json!({
        "ok": true,
        "collected_at": facts["collected_at"],
        "refreshing": refreshing,
        "connections": {
            "play": present(k.play.as_ref()),
            "admob": k.admob_token.is_file(),
            "admob_client": present(k.admob_client.as_ref()),
        },
        "totals": {
            "products": live.len(),
            "live": live.iter().filter(|p| p["status"] == "PRODUCTION").count(),
            "revenue_7d": rev7, "revenue_prev_7d": prev7,
            "sales_7d": sales_7d,
            "unreleased": unreleased,
            "in_progress": in_progress,
            "needs_you": review + conflict_targets(root) + waiting + run_attention,
        },
        "products": products,
    });
    (v, d)
}

async fn snapshot(st: &Shared) -> Result<(Value, Docs), String> {
    let ws = st.ws.clone();
    let home = st.home.clone();
    let refreshing = st.portfolio.refreshing.load(Ordering::SeqCst);
    /* 답을 기다리는 카드를 보고함 숫자에 센다 (새, 2026-11-19, D2)
     * 변경 전 정책: needs_you 는 할 일·git 충돌·수동 dispatch·실행 신호(C2)만 셌다. 에이전트가 질문·승인을 기다려도
     *   숫자가 늘지 않아, 화면을 열지 않으면 사람이 답해야 하는지 알 수 없었다.
     * 변경 후 정책: 이 데몬에서 열려 있는 질문·승인 카드 수를 더하고 totals.waiting_cards 로 따로 보인다.
     * 변경 이유: 질문 대기가 보고함에 안 잡혔다 (분석 D2, 소유자 지시 2026-11-19).
     * 영향 범위: /v1/portfolio totals 두 키. 카드는 턴 동안만 있으므로 답하면 저절로 줄고, 데몬을 다시 띄우면 0 이다. */
    let waiting_cards: usize =
        st.live.lock().unwrap_or_else(std::sync::PoisonError::into_inner).values().map(|l| l.cards.waiting().0).sum();
    let (mut v, d) =
        tokio::task::spawn_blocking(move || build(&ws, &home, refreshing)).await.map_err(|e| e.to_string())?;
    if waiting_cards > 0 {
        let was = v["totals"]["needs_you"].as_u64().unwrap_or(0);
        v["totals"]["needs_you"] = json!(was + waiting_cards as u64);
        v["totals"]["waiting_cards"] = json!(waiting_cards);
    }
    Ok((v, d))
}

async fn overview(State(st): State<Shared>) -> Json<Value> {
    match snapshot(&st).await {
        Ok((v, _)) => Json(v),
        Err(e) => fail("PORTFOLIO", e),
    }
}

// ---- 수집 (POST /v1/portfolio/refresh, 주기) ------------------------------------------

struct Target {
    id: String,
    /// 구성의 상대 경로 (`.` = 제품 폴더 맨 위). 대표 구성이면 primary
    rel: String,
    primary: bool,
    package: Option<String>,
    bundle_id: Option<String>,
    /// bundle id 를 저장소에서 찾았다 (직접 배포 앱일 수 있어 App Store 에 없어도 오류로 남기지 않는다)
    bundle_detected: bool,
}

fn targets(ws: &Workspace) -> Vec<Target> {
    ws.list("product")
        .unwrap_or_default()
        .iter()
        .filter(|p| !flag(p, "archived"))
        .flat_map(|p| {
            let dir = text(p, "repo_path").map(|r| repo::expand(&r)).filter(|d| d.is_dir());
            let comps = dir.as_deref().map(|d| repo::components(d).1).unwrap_or_default();
            // 저장소가 없어도 제품에 적은 패키지명·bundle id 로 스토어를 본다
            let dirs: Vec<(String, Option<PathBuf>)> = if comps.is_empty() {
                vec![(".".into(), None)]
            } else {
                comps.into_iter().map(|c| (c.rel, Some(c.dir))).collect()
            };
            dirs.into_iter()
                .enumerate()
                .map(|(i, (rel, d))| {
                    let primary = i == 0;
                    let field = |k: &str| if primary { text(p, k) } else { None };
                    let package =
                        field("package").or_else(|| d.as_deref().and_then(|d| repo::android(d).gradle.package));
                    let set = field("bundle_id");
                    let found = || d.as_deref().filter(|_| package.is_none()).and_then(|d| repo::apple(d).bundle_id);
                    let bundle_detected = set.is_none();
                    Target {
                        id: p.id().to_string(),
                        rel,
                        primary,
                        bundle_id: set.or_else(found),
                        bundle_detected,
                        package,
                    }
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// 성공하면 새 값 + checked_at, 실패하면 지난 값을 두고 error 만 바꾼다
fn stamp(prev: &Value, res: Result<Value, String>, now: &str) -> Value {
    match res {
        Ok(mut v) => {
            v["checked_at"] = json!(now);
            v["error"] = Value::Null;
            v
        }
        Err(e) => {
            let mut v = if prev.is_object() { prev.clone() } else { json!({}) };
            v["error"] = json!(e);
            v
        }
    }
}

/*
 * 변경 전 정책: 스토어 버전·광고 수익·리뷰는 꺼진 TS 서버(xita 웹)만 모았고 xita 데스크탑은 이관 때 적어 둔 store_tracks 만 봤다.
 * 변경 후 정책: 데몬이 Play(트랙·리뷰·바이탈)·App Store·AdMob 을 읽기 전용으로 모아 `monitor/facts.json`·
 *   `revenue/admob-daily.json` 에 둔다. 실패한 조회는 지난 값을 두고 error 만 남긴다. 제품 문서는 고치지 않는다.
 * 변경 이유: xita 데스크탑·웹이 같은 현황을 자동으로 보게 (사람은 결과만 본다).
 * 영향 범위: settings `[portfolio]` 에 키 경로가 있는 경우의 바깥 조회. workspace 의 monitor·revenue 파일.
 */
async fn collect(st: &Shared) -> Result<(), String> {
    let pf = &st.portfolio;
    let _guard = match pf.refresh.try_lock() {
        Ok(g) => g,
        Err(_) => {
            // 이미 모으는 중: 그 결과를 같이 기다린다
            let _w = pf.refresh.lock().await;
            return Ok(());
        }
    };
    pf.refreshing.store(true, Ordering::SeqCst);
    let res = collect_inner(st).await;
    pf.refreshing.store(false, Ordering::SeqCst);
    res
}

async fn collect_inner(st: &Shared) -> Result<(), String> {
    let root = st.ws.root().to_path_buf();
    let k = keys(&st.home);
    let http = st.portfolio.http.clone();
    let ws = st.ws.clone();
    let list = tokio::task::spawn_blocking(move || targets(&ws)).await.map_err(|e| e.to_string())?;
    let prev = load_facts(&root);
    let now = xita_domain::store::now_iso();
    let mut errors: Vec<String> = Vec::new();

    let play = match &k.play {
        Some(p) if p.is_file() => Some(google::play_token(&http, p).await),
        _ => None,
    };
    if let Some(Err(e)) = &play {
        errors.push(format!("Play: {e}"));
    }
    let token = play.as_ref().and_then(|r| r.as_ref().ok()).cloned();
    let play_err = play.as_ref().and_then(|r| r.as_ref().err()).cloned();

    let packages: std::collections::BTreeSet<String> = list.iter().filter_map(|t| t.package.clone()).collect();
    let jobs = list.into_iter().map(|t| {
        let http = http.clone();
        let token = token.clone();
        let play_err = play_err.clone();
        let old = prev["products"][&t.id]["components"][&t.rel].clone();
        let old = if old.is_object() { old } else if t.primary { prev["products"][&t.id].clone() } else { json!({}) };
        let now = now.clone();
        async move {
            let mut out = json!({});
            if let Some(pkg) = &t.package {
                if let Some(tok) = &token {
                    let tracks = google::play_tracks(&http, tok, pkg).await.map(|tr| json!({"source": "play", "tracks": tr, "version": null, "rating": null, "ratings": null}));
                    out["store"] = stamp(&old["store"], tracks, &now);
                    out["reviews"] = stamp(&old["reviews"], google::play_reviews(&http, tok, pkg).await, &now);
                    out["vitals"] = stamp(&old["vitals"], google::play_vitals(&http, tok, pkg).await, &now);
                } else if let Some(e) = &play_err {
                    for key in ["store", "reviews", "vitals"] {
                        out[key] = stamp(&old[key], Err(e.clone()), &now);
                    }
                }
            }
            if let Some(b) = &t.bundle_id
                && out.get("store").is_none()
            {
                let r = google::appstore(&http, b).await.map(|a| {
                    json!({"source": "appstore", "tracks": null, "version": a["version"], "rating": a["rating"], "ratings": a["ratings"]})
                });
                // 저장소에서 찾은 bundle id 가 App Store 에 없으면 직접 배포 앱으로 보고 비워 둔다
                if !(t.bundle_detected && r.is_err()) {
                    out["store"] = stamp(&old["store"], r, &now);
                }
            }
            (t.id, t.rel, t.primary, out)
        }
    });
    let found: Vec<(String, String, bool, Value)> = futures::stream::iter(jobs).buffer_unordered(4).collect().await;
    // 구성마다 components[rel] 에, 대표 구성은 예전처럼 제품 맨 위에도 둔다
    let mut rows: BTreeMap<String, Value> = BTreeMap::new();
    for (id, rel, primary, out) in found {
        let row = rows.entry(id).or_insert_with(|| json!({}));
        if out.as_object().is_some_and(|o| !o.is_empty()) {
            if primary {
                for (k, v) in out.as_object().into_iter().flatten() {
                    row[k] = v.clone();
                }
            }
            row["components"][&rel] = out;
        }
    }

    if k.admob_token.is_file() {
        match google::admob_days(&http, &k.admob_token, 30).await {
            Ok(fresh) => {
                let r = root.clone();
                tokio::task::spawn_blocking(move || revenue::merge_save(&r, &fresh))
                    .await
                    .map_err(|e| e.to_string())?
                    .unwrap_or_else(|e| errors.push(format!("수익 기록 저장: {e}")));
            }
            Err(e) => errors.push(format!("AdMob: {e}")),
        }
    }

    /* 변경 전 정책: 판매 수익은 모으지 않았다 (광고 수익만).
     * 변경 후 정책: 판매 보고서 버킷이 설정돼 있으면 이번 달과 지난 두 달 판매 보고서를 받아 날짜별로 바꿔 넣는다.
     * 변경 이유: 유료 앱 판매 수익도 리포트로 보기 위해 (사용자 요청).
     * 영향 범위: `revenue/sales-daily.json`. 버킷을 못 읽으면 오류만 남기고 다른 수집은 계속한다. */
    let bucket = sales::bucket_name(&settings::load(&st.home).portfolio.play_sales_bucket);
    if let (Some(b), Some(tok)) = (bucket, token.as_ref()) {
        let mut fresh = sales::Days::new();
        let mut months = Vec::new();
        for (y, m) in sales::recent_months(dates::today(), 3) {
            match google::gcs_object(&http, tok, &b, &sales::month_object(y, m)).await {
                Ok(Some(zip)) => match tokio::task::spawn_blocking(move || sales::unzip_csv(&zip)).await {
                    Ok(Ok(csv)) => {
                        months.push(format!("{y:04}-{m:02}"));
                        fresh.extend(sales::parse_report(&csv));
                    }
                    Ok(Err(e)) => errors.push(format!("판매 보고서 {y}-{m:02}: {e}")),
                    Err(e) => errors.push(e.to_string()),
                },
                Ok(None) => {}
                Err(e) => {
                    errors.push(format!("판매 보고서: {e}"));
                    break;
                }
            }
        }
        if months.is_empty() && !errors.iter().any(|e| e.starts_with("판매 보고서")) {
            errors.push("판매 보고서: 최근 석 달 보고서가 없습니다 — 버킷 이름과 판매가 있었는지 확인하세요".into());
        }
        if !months.is_empty() {
            let r = root.clone();
            tokio::task::spawn_blocking(move || sales::save_months(&r, &months, &fresh))
                .await
                .map_err(|e| e.to_string())?
                .unwrap_or_else(|e| errors.push(format!("판매 기록 저장: {e}")));
        }
        errors.extend(acquisition::collect(&http, tok, &b, &root, packages.into_iter().collect()).await);
    }

    /* 변경 전 정책: GitHub·Linear 연동은 xita 데스크탑이 환경변수 토큰으로 "연결 테스트"만 했다 (앱을 Finder 로 열면 환경변수가 없어 늘 미설정).
     * 변경 후 정책: 데몬이 수집 때 제품마다 GitHub 저장소(origin 자동 매핑) 요약과 Linear 프로젝트(이름 매핑) 이슈 수를 모은다.
     *   토큰은 auth.toml(설정 화면에서 저장). GitHub 토큰이 없으면 공개 저장소만.
     * 변경 이유: 외부 서비스를 실제로 연동해 이슈·PR·CI 를 현황에 보이기 위해 (사용자 요청).
     * 영향 범위: facts 의 products[].github·linear. 실패는 그 제품의 error 로만 남는다. */
    let gh_token = integrations::token(&st.home, "github").map(|(t, _)| t);
    let ws = st.ws.clone();
    let gh_targets =
        tokio::task::spawn_blocking(move || integrations::github_targets(&ws)).await.map_err(|e| e.to_string())?;
    let gh_jobs = gh_targets.into_iter().map(|(id, slug)| {
        let http = http.clone();
        let tok = gh_token.clone();
        let old = prev["products"][&id]["github"].clone();
        let now = now.clone();
        async move { (id, stamp(&old, integrations::github_summary(&http, tok.as_deref(), &slug).await, &now)) }
    });
    let gh_rows: Vec<(String, Value)> = futures::stream::iter(gh_jobs).buffer_unordered(4).collect().await;
    for (id, v) in gh_rows {
        rows.entry(id).or_insert_with(|| json!({}))["github"] = v;
    }
    if let Some((key, _)) = integrations::token(&st.home, "linear") {
        match integrations::linear_projects(&http, &key).await {
            Ok(projects) => {
                let ws = st.ws.clone();
                let targets = tokio::task::spawn_blocking(move || integrations::linear_targets(&ws))
                    .await
                    .map_err(|e| e.to_string())?;
                for (id, name, field) in targets {
                    let Some(proj) = integrations::match_project(&projects, field.as_deref(), &name) else { continue };
                    let res = integrations::linear_issues(&http, &key, &proj.0)
                        .await
                        .map(|is| integrations::linear_summary(&proj, &is));
                    let old = prev["products"][&id]["linear"].clone();
                    rows.entry(id).or_insert_with(|| json!({}))["linear"] = stamp(&old, res, &now);
                }
            }
            Err(e) => errors.push(format!("Linear: {e}")),
        }
    }

    // 가져온 이슈가 닫혔는지 (정책은 integrations::issue_state). 열린 할 일의 이슈만, 실패하면 지난 값 + error.
    // 한 건은 ISSUE_CHECK_SECS 에서 끊는다 (xita 데스크탑 새로고침 대기 300초 안에 끝나게)
    let ws = st.ws.clone();
    let tracked = tokio::task::spawn_blocking(move || tracked_issues(&ws)).await.map_err(|e| e.to_string())?;
    let linear_key = integrations::token(&st.home, "linear").map(|(k, _)| k);
    let issue_jobs = tracked.into_iter().map(|url| {
        let (http, gh_tok, lin_key) = (http.clone(), gh_token.clone(), linear_key.clone());
        let old = prev["issues"][&url].clone();
        let now = now.clone();
        async move {
            let call = integrations::issue_state(&http, gh_tok.as_deref(), lin_key.as_deref(), &url);
            let res = tokio::time::timeout(std::time::Duration::from_secs(ISSUE_CHECK_SECS), call)
                .await
                .unwrap_or_else(|_| Some(Err(format!("{ISSUE_CHECK_SECS}초 안에 답이 없음"))));
            res.map(|r| (url, stamp(&old, r, &now)))
        }
    });
    let issues: serde_json::Map<String, Value> =
        futures::stream::iter(issue_jobs).buffer_unordered(4).filter_map(futures::future::ready).collect().await;

    let products: serde_json::Map<String, Value> =
        rows.into_iter().filter(|(_, v)| v.as_object().is_some_and(|o| !o.is_empty())).collect();
    let facts = json!({"collected_at": now, "products": products, "issues": issues, "errors": errors});
    let text = serde_json::to_string_pretty(&facts).map_err(|e| e.to_string())? + "\n";
    xita_domain::store::atomic_write(&facts_path(&root), &text).map_err(|e| e.to_string())?;
    let mut state = advice::load_state(&root);
    state["last_refresh"] = json!(now);
    advice::save_state(&root, &state)
}

async fn refresh(State(st): State<Shared>) -> Json<Value> {
    if let Err(e) = collect(&st).await {
        return fail("PORTFOLIO", e);
    }
    let bg = st.clone();
    tokio::spawn(async move {
        after_collect(&bg).await;
    });
    overview(State(st)).await
}

/// 데몬이 뜬 동안 `refresh_hours` 마다 모으고 조언을 갱신한다. 0 이면 돌지 않는다.
/// 끝난 할 일 규칙 정리는 따로 `close_hours` 마다 돈다 (`autopilot::close_tick`)
pub fn spawn_loop(st: Shared) {
    let closer = st.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        loop {
            let hours = tunables(&closer.home).close_hours;
            if hours > 0 {
                match autopilot::close_tick(&closer, &autopilot_tunables(&closer.home)).await {
                    Ok((c, d)) if c > 0 => eprintln!("xitad autopilot: 끝난 할 일 {c}개 닫음, 보고 {d}개 확인"),
                    Ok(_) => {}
                    Err(e) => eprintln!("xitad autopilot close: {e}"),
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(hours.max(1) * 3600)).await;
        }
    });
    tokio::spawn(async move {
        // 띄우자마자 바깥 조회를 몰아서 하지 않는다
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        loop {
            let hours = tunables(&st.home).refresh_hours;
            if hours == 0 {
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                continue;
            }
            let root = st.ws.root().to_path_buf();
            let last = advice::load_state(&root)["last_refresh"].as_str().and_then(parse_secs);
            let due = last.is_none_or(|t| dates::now_secs().saturating_sub(t) >= hours * 3600);
            if due {
                if let Err(e) = collect(&st).await {
                    eprintln!("xitad portfolio: {e}");
                }
                after_collect(&st).await;
            }
            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
        }
    });
}

/// `2026-10-28T09:00:00.000Z` → 초
fn parse_secs(iso: &str) -> Option<u64> {
    let day = dates::parse_day(iso)?;
    let t = iso.get(11..19).unwrap_or("00:00:00");
    let mut it = t.split(':').map(|x| x.parse::<u64>().unwrap_or(0));
    let (h, m, s) = (it.next().unwrap_or(0), it.next().unwrap_or(0), it.next().unwrap_or(0));
    Some(day as u64 * 86_400 + h * 3600 + m * 60 + s)
}

// ---- 조언 -------------------------------------------------------------------------

/// 한 번 수집에서 상태를 볼 가져온 이슈 최대 수 (GitHub 토큰 없는 한도 시간당 60회 안쪽)
const ISSUE_CHECK_MAX: usize = 30;
/// 이슈 하나를 기다리는 최대 초 (동시 4건이라 최악 30건 ≈ 8 × 15초)
const ISSUE_CHECK_SECS: u64 = 15;

/// 상태를 볼 이슈 주소: 보관 안 된 제품의 열린 할 일(`advice::ISSUE_OPEN_WORK`)이 가져온 GitHub·Linear 이슈.
/// 진행 중(BUILD)부터, 같으면 주소순으로 `ISSUE_CHECK_MAX` 개
fn tracked_issues(ws: &Workspace) -> Vec<String> {
    let archived: std::collections::BTreeSet<String> = ws
        .list("product")
        .unwrap_or_default()
        .iter()
        .filter(|p| flag(p, "archived"))
        .map(|p| p.id().to_string())
        .collect();
    let mut list: Vec<(bool, String)> = ws
        .list("change")
        .unwrap_or_default()
        .iter()
        .filter(|c| advice::ISSUE_OPEN_WORK.contains(&upper(c, "status").as_str()))
        .filter(|c| text(c, "product").is_none_or(|p| !archived.contains(&p)))
        .filter_map(|c| Some((upper(c, "status") != "BUILD", text(c, "source_url")?)))
        .filter(|(_, u)| integrations::github_issue_ref(u).is_some() || integrations::linear_issue_ref(u).is_some())
        .collect();
    list.sort();
    let mut seen = std::collections::BTreeSet::new();
    list.into_iter().map(|(_, u)| u).filter(|u| seen.insert(u.clone())).take(ISSUE_CHECK_MAX).collect()
}

fn work_rows(d: &Docs, facts: &Value) -> (Vec<advice::WorkRow>, Vec<advice::WorkRow>) {
    let row = |x: &Doc, date: &str| advice::WorkRow {
        id: x.id().to_string(),
        product: text(x, "product").unwrap_or_default(),
        name: text(x, "name").unwrap_or_else(|| x.id().to_string()),
        status: text(x, "status").unwrap_or_default().to_uppercase(),
        date: text(x, date).unwrap_or_default(),
        ..Default::default()
    };
    let change = |c: &Doc| advice::WorkRow {
        agent: text(c, "agent_session").is_some(),
        issue_closed: text(c, "source_url").and_then(|u| {
            let i = &facts["issues"][&u];
            (i["closed"] == true).then(|| (u.clone(), i["state"].as_str().unwrap_or("closed").to_string()))
        }),
        ..row(c, "updated_at")
    };
    (d.changes.iter().map(change).collect(), d.milestones.iter().map(|m| row(m, "target_date")).collect())
}

/// AI 한 번 부르기. 고를 모델: 요청값 → settings `[portfolio] advice_*` → 기본 선택
async fn ask(
    home: &Path,
    provider: Option<String>,
    model: Option<String>,
    system: &str,
    user: String,
) -> Result<String, String> {
    // 조언도 섹션처럼 채팅에서 마지막에 쓴 값을 따르지 않는다 (models::default_effort 주석)
    ask_effort(home, provider, model, xita_llm::Effort::parse(models::DEFAULT_EFFORT), system, user).await
}

/* AI 호출에 effort (새, 2026-11-19)
 * 변경 전 정책: 자가 관리·분석의 AI 호출은 effort 를 정하지 못해 늘 provider 기본값으로 갔다.
 * 변경 후 정책: 고른 effort 를 select 에 넘기고 요청에 싣는다(지원하지 않으면 하네스가 한 단계씩 낮춘다).
 * 변경 이유: 할 일 자동정리를 누르면 모델·effort 를 고를 수 있게 (사용자 처리메모 1, 2026-11-19).
 * 영향 범위: effort 를 넘기는 호출만. 기존 ask() 는 None 이라 전과 같다. */
async fn ask_effort(
    home: &Path,
    provider: Option<String>,
    model: Option<String>,
    effort: Option<xita_llm::Effort>,
    system: &str,
    user: String,
) -> Result<String, String> {
    let cfg = config::load(&layers(home)).map_err(|e| e.to_string())?;
    let s = settings::load(home).portfolio;
    let nonempty = |x: String| (!x.trim().is_empty()).then_some(x);
    let (provider, model) = match provider.and_then(nonempty) {
        Some(p) => (Some(p), model.and_then(nonempty)),
        None => match nonempty(s.advice_provider) {
            Some(p) => (Some(p), model.and_then(nonempty).or_else(|| nonempty(s.advice_model))),
            None => (None, None),
        },
    };
    let sel = xita_harness::select(&cfg, provider.as_deref(), model.as_deref(), effort).map_err(|e| e.to_string())?;
    if sel.provider.is_empty() {
        return Err("분석에 쓸 모델이 없습니다 — 설정에서 모델을 고르세요".into());
    }
    let p = xita_harness::provider_section(&cfg, &sel.provider).map_err(|e| e.to_string())?;
    if let Some(env) = xita_harness::missing_key(p) {
        return Err(format!("{} 키({env})가 없습니다", p.id));
    }
    let prov = xita_harness::build_provider(p, home).map_err(|e| e.to_string())?;
    let mut req = xita_llm::Request::new(
        sel.model.clone(),
        vec![xita_llm::Message::system(system), xita_llm::Message::user(user)],
    );
    // 자가 관리(코드 리뷰·경쟁 앱)는 생각하는 모델에서 답이 길다
    req.max_tokens = Some(12_000);
    req.effort = sel.effort;
    let sink = |_: xita_llm::StreamEvent| {};
    let out = prov.complete(&req, &sink).await.map_err(|e| e.message.chars().take(200).collect::<String>())?;
    if out.text.trim().is_empty() {
        return Err("모델이 빈 답을 줬습니다".into());
    }
    Ok(format!("{}/{}\n{}", sel.provider, sel.model, out.text))
}

struct Analysis {
    product: Option<String>,
    provider: Option<String>,
    model: Option<String>,
}

/// 신호를 다시 계산하고 조언을 만든다. `force` 가 아니면 신호가 같고 advice_hours 가 안 지났을 때 AI 를 부르지 않는다
async fn update_advice(st: &Shared, force: bool) -> Result<(), String> {
    run_analysis(st, Analysis { product: None, provider: None, model: None }, force).await
}

/* 보고함 결정을 분석 입력에 (새)
 * 변경 전 정책: 분석 입력은 수치·신호뿐이었다.
 * 변경 후 정책: `declined`(보고함에서 지운 제안 최근 40개: title·product·reason·note)와 `in_progress`(논의·처리 줄·보고·할 일로
 *   넘어간 제안 제목)를 더한다. 제품 분석은 그 제품 것만.
 * 변경 이유: 지운 제안·진행 중 제안을 다음 분석이 다시 내지 않게 (소유자 2026-11-13).
 * 영향 범위: AI 에 보내는 facts JSON. 규칙 조언·신호 해시는 그대로.
 */
fn add_desk_facts(facts: &mut Value, root: &Path, product: Option<&str>) {
    facts["declined"] = json!(crate::desk::declined(root, product));
    facts["in_progress"] = json!(crate::desk::in_progress(root, product));
}

/* 제품이 하는 일과 확정된 결정 (새, 2026-12-22)
 * 변경 전 정책: 분석은 제품 이름과 수치만 받아, 이름으로 기능을 짐작하거나 이미 정한 것(예: 유료 유지)을 뒤집는 제안을 냈다.
 * 변경 후 정책: 제품마다 한 줄 설명(`about`: 제품 문서의 summary·description, 없으면 경쟁 조사가 정리한 하는 일)과
 *   소유자의 결정 제목(`owner_decisions`, 대체된 것 제외, 최대 10개)을 함께 준다.
 * 변경 이유: 앱에 맞고 결정을 지키는 제안을 받는다 (사용자 요청 2026-12-22).
 * 영향 범위: AI 에 보내는 facts JSON. 규칙 조언·신호는 그대로. */
fn add_product_context(f: &mut Value, products: &[Doc], state: &Value, decisions: &[Doc]) {
    let Some(pid) = f["id"].as_str().map(str::to_string) else { return };
    let doc = products.iter().find(|p| p.id() == pid);
    let about = doc.and_then(|p| text(p, "summary").or_else(|| text(p, "description"))).or_else(|| {
        let p = &state["profiles"][&pid]["profile"];
        p["job"].as_str().map(|j| format!("{} — {j}", p["category"].as_str().unwrap_or_default()))
    });
    f["about"] = json!(about);
    let decided: Vec<String> = decisions
        .iter()
        .filter(|d| text(d, "product").as_deref() == Some(&pid) && upper(d, "status") != "SUPERSEDED")
        .filter_map(|d| text(d, "name"))
        .take(10)
        .collect();
    f["owner_decisions"] = json!(decided);
}

/* 분석 (변경)
 * 변경 전 정책: AI 입력은 수치·신호뿐이었고, 끝에 분석 시작 때 읽은 state.json 을 그대로 다시 썼다 (분석 도중 숨긴 조언이 사라질 수 있었다).
 * 변경 후 정책: AI 입력에 보고함 결정(`add_desk_facts`)을 더하고, 끝에는 state.json 을 다시 읽어 `last_advice` 만 바꿔 쓴다.
 * 변경 이유: 보고함 삭제가 state.json `dismissed` 에도 들어가는데 분석이 몇 분 걸리는 동안 넣은 것이 덮이지 않게 (소유자 2026-11-13).
 * 영향 범위: 수동·자동 분석. 신호가 같고 advice_hours 안이면 AI 를 부르지 않는 조건은 그대로.
 */
async fn run_analysis(st: &Shared, a: Analysis, force: bool) -> Result<(), String> {
    let _g = st.portfolio.advising.lock().await;
    let (v, d) = snapshot(st).await?;
    let root = st.ws.root().to_path_buf();
    let today = dates::today();
    let products: Vec<Value> = v["products"].as_array().cloned().unwrap_or_default();
    let (changes, milestones) = work_rows(&d, &load_facts(&root));
    let signals = advice::rule_signals(&products, &changes, &milestones, today);
    let hash = advice::signals_hash(&signals);
    let prev = advice::raw_latest(&root);
    let state = advice::load_state(&root);
    let advice_hours = tunables(&st.home).advice_hours;
    let fresh_enough = state["last_advice"]
        .as_str()
        .and_then(parse_secs)
        .is_some_and(|t| dates::now_secs().saturating_sub(t) < advice_hours * 3600);
    let same = prev.as_ref().is_some_and(|p| p["signals_hash"] == hash.as_str());
    if !force && a.product.is_none() && same && fresh_enough {
        return Ok(());
    }
    let known: Vec<String> = products.iter().filter_map(|p| p["id"].as_str().map(str::to_string)).collect();
    let mut errors = Vec::new();
    let (system, mut facts, max) = match &a.product {
        Some(pid) => {
            let p =
                products.iter().find(|p| p["id"] == pid.as_str()).ok_or_else(|| format!("unknown product: {pid}"))?;
            let mine: Vec<&Value> = signals.iter().filter(|s| s["product"] == pid.as_str()).collect();
            (advice::PRODUCT_SYSTEM, json!({"product": advice::product_facts(p, true), "signals": mine}), 6)
        }
        None => {
            let live: Vec<Value> =
                products.iter().filter(|p| p["archived"] != true).map(|p| advice::product_facts(p, false)).collect();
            let totals = &v["totals"];
            (advice::PORTFOLIO_SYSTEM, json!({"totals": totals, "products": live, "signals": signals}), 8)
        }
    };
    add_desk_facts(&mut facts, &root, a.product.as_deref());
    let decisions = st.ws.list("decision").unwrap_or_default();
    if a.product.is_some() {
        add_product_context(&mut facts["product"], &d.products, &state, &decisions);
    } else {
        for p in facts["products"].as_array_mut().into_iter().flatten() {
            add_product_context(p, &d.products, &state, &decisions);
        }
    }
    let rule = |only: Option<&str>| -> Vec<Value> {
        let s: Vec<Value> = signals.iter().filter(|s| only.is_none_or(|p| s["product"] == p)).cloned().collect();
        advice::from_signals(&s)
    };
    let (new_advice, source) = match ask(&st.home, a.provider.clone(), a.model.clone(), system, facts.to_string()).await
    {
        Ok(reply) => {
            let (src, body) = reply.split_once('\n').unwrap_or(("", &reply));
            let parsed = advice::parse_ai(body, &known, a.product.as_deref(), max);
            if parsed.is_empty() {
                errors.push(format!("{src}: 답에서 조언을 읽지 못했습니다"));
                (rule(a.product.as_deref()), "rule".to_string())
            } else {
                (parsed, src.to_string())
            }
        }
        Err(e) => {
            errors.push(e);
            (rule(a.product.as_deref()), "rule".to_string())
        }
    };
    // 제품 분석은 그 제품 조언만 바꿔 끼운다
    let advice_list = match &a.product {
        Some(pid) => {
            let mut keep: Vec<Value> = prev
                .as_ref()
                .and_then(|p| p["advice"].as_array().cloned())
                .unwrap_or_default()
                .into_iter()
                .filter(|x| x["product"] != pid.as_str() && x["project"] != pid.as_str())
                .collect();
            keep.splice(0..0, new_advice);
            keep
        }
        None => new_advice,
    };
    let now = xita_domain::store::now_iso();
    let report = json!({"at": now, "source": source, "signals_hash": hash, "signals": signals, "advice": advice_list, "errors": errors});
    advice::save_report(&root, &report)?;
    let mut state = advice::load_state(&root);
    state["last_advice"] = json!(now);
    advice::save_state(&root, &state)
}

fn advice_json(root: &Path) -> Json<Value> {
    Json(json!({"ok": true, "report": advice::visible(root)}))
}

async fn advice_get(State(st): State<Shared>) -> Json<Value> {
    advice_json(st.ws.root())
}

#[derive(Deserialize, Default)]
struct AnalyzeReq {
    product: Option<String>,
    provider: Option<String>,
    model: Option<String>,
}

async fn analyze(State(st): State<Shared>, body: Option<Json<AnalyzeReq>>) -> Json<Value> {
    let b = body.map(|Json(b)| b).unwrap_or_default();
    let a = Analysis { product: b.product.filter(|p| !p.is_empty()), provider: b.provider, model: b.model };
    match run_analysis(&st, a, true).await {
        Ok(()) => {
            // 새 조언도 정리 담당이 앱별 최종 보고로 다시 취합한다 (화면은 기다리지 않는다)
            let bg = st.clone();
            tokio::spawn(async move { briefs::refresh_quietly(&bg).await });
            advice_json(st.ws.root())
        }
        Err(e) => fail("PORTFOLIO", e),
    }
}

async fn dismiss(State(st): State<Shared>, UrlPath(id): UrlPath<String>) -> Json<Value> {
    let root = st.ws.root();
    let mut s = advice::load_state(root);
    s["dismissed"][&id] = json!(xita_domain::store::now_iso());
    match advice::save_state(root, &s) {
        Ok(()) => advice_json(root),
        Err(e) => fail("PORTFOLIO", e),
    }
}

// ---- 자가 관리 ---------------------------------------------------------------------

fn autopilot_json(st: &Shared) -> Json<Value> {
    let state = advice::load_state(st.ws.root());
    let pset = xita_harness::settings::load(&st.home).portfolio;
    Json(json!({"ok": true, "enabled": autopilot_tunables(&st.home).enabled, "running": autopilot::running(),
        "auto_research": pset.auto_research != Some(false), "sections_off": pset.sections_off,
        "last": state["last_autopilot"], "result": state["last_autopilot_result"], "recent": autopilot::recent(st.ws.root(), 60)}))
}

async fn autopilot_get(State(st): State<Shared>) -> Json<Value> {
    autopilot_json(&st)
}

/// 지금 한 바퀴를 뒤에서 시작한다 (수집 없이 마지막 값으로, AI 를 여러 번 불러 몇 분 걸린다). 상태는 GET 의 `running`
async fn autopilot_run(State(st): State<Shared>) -> Json<Value> {
    if !autopilot::running() {
        let bg = st.clone();
        tokio::spawn(async move {
            if let Err(e) = autopilot::run(&bg, &autopilot_tunables(&bg.home)).await {
                eprintln!("xitad autopilot: {e}");
            }
        });
        // 시작 표시가 GET 에 보이게
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    autopilot_json(&st)
}

#[derive(Deserialize)]
struct UndoReq {
    op_id: String,
}

/* 할 일 자동정리 (새, 2026-11-19)
 * 변경 전 정책: 할 일 판정은 자가 관리 한 바퀴(POST /v1/portfolio/autopilot) 안에서만, 정해진 섹션 모델로 돌았다.
 * 변경 후 정책: 할 일 정리만 따로 시작한다. 본문에서 모델·effort·추가 지시·제품을 받는다(빈 값 = xita 기본값, 본문 없어도 된다).
 *   진행 상태는 GET /v1/portfolio/autopilot 의 running 을 같이 쓴다 — 둘이 겹치지 않는다.
 * 변경 이유: 할일·보고함에서 자동정리를 누르면 모델·effort 를 묻고 추가 지시도 받게 (사용자 처리메모 1, 2026-11-19).
 * 영향 범위: 새 라우트 하나. 기존 autopilot·undo 동작은 그대로. */
#[derive(Deserialize, Default)]
struct TidyReq {
    #[serde(default)]
    provider: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    effort: String,
    #[serde(default)]
    instruction: String,
    #[serde(default)]
    product: String,
}

async fn tidy_run(State(st): State<Shared>, body: axum::body::Bytes) -> Json<Value> {
    let req: TidyReq = if body.is_empty() {
        TidyReq::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(r) => r,
            Err(e) => return fail("PORTFOLIO", format!("정리 요청을 읽지 못했습니다: {e}")),
        }
    };
    if !autopilot::running() {
        let bg = st.clone();
        let r = autopilot::TidyRequest {
            provider: req.provider,
            model: req.model,
            effort: req.effort,
            instruction: req.instruction,
            product: req.product,
        };
        tokio::spawn(async move {
            match autopilot::tidy(&bg, &autopilot_tunables(&bg.home), r).await {
                Ok(v) => {
                    if let Some(e) = v["errors"].as_array().filter(|a| !a.is_empty()) {
                        eprintln!("xitad tidy: {e:?}");
                    }
                }
                Err(e) => eprintln!("xitad tidy: {e}"),
            }
            briefs::refresh_quietly(&bg).await;
        });
        // 시작 표시가 GET 에 보이게
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    autopilot_json(&st)
}

async fn autopilot_undo(State(st): State<Shared>, Json(b): Json<UndoReq>) -> Json<Value> {
    match autopilot::undo(&st.ws, &b.op_id) {
        Ok(()) => Json(json!({"ok": true, "recent": autopilot::recent(st.ws.root(), 60)})),
        Err(e) => fail("PORTFOLIO", e),
    }
}

// ---- 수익 -------------------------------------------------------------------------

#[derive(Deserialize)]
struct RevenueQuery {
    days: Option<i64>,
    product: Option<String>,
}

async fn revenue_report(State(st): State<Shared>, Query(q): Query<RevenueQuery>) -> Json<Value> {
    let ws = st.ws.clone();
    let home = st.home.clone();
    let days = q.days.unwrap_or(30).clamp(1, 365);
    let res = tokio::task::spawn_blocking(move || {
        let (v, _) = build(&ws, &home, false);
        let mut apps = BTreeMap::new();
        for p in v["products"].as_array().into_iter().flatten() {
            if let (Some(app), Some(id)) = (p["admob_app_id"].as_str(), p["id"].as_str()) {
                apps.insert(app.to_string(), (id.to_string(), p["name"].as_str().unwrap_or(id).to_string()));
            }
        }
        revenue::report(&revenue::load(ws.root()), &apps, days, q.product.as_deref(), dates::today())
    })
    .await;
    match res {
        Ok(v) => Json(v),
        Err(e) => fail("PORTFOLIO", e.to_string()),
    }
}

// ---- 판매 -------------------------------------------------------------------------

/* 변경 전 정책: 판매 행은 제품의 대표 패키지(첫 구성) 하나로만 제품에 이었다. 다른 구성의 패키지 판매는 패키지명 그대로 '모르는 앱'이었다.
 * 변경 후 정책: 대표 패키지와 모든 구성(components)의 패키지를 그 제품에 잇는다.
 * 변경 이유: 판매 추이를 제품마다 빠짐없이 보이게 (소유자 요청 2026-11-02).
 * 영향 범위: 수익 › 판매 탭과 제품 판매 요약의 제품 매칭. */
/// 패키지 → (제품 id, 이름), 제품 id → 이름
fn sales_packages(products: &[Value]) -> (BTreeMap<String, (String, String)>, BTreeMap<String, String>) {
    let mut packages = BTreeMap::new();
    let mut names = BTreeMap::new();
    for p in products {
        let (Some(id), name) = (p["id"].as_str(), p["name"].as_str()) else { continue };
        let name = name.unwrap_or(id).to_string();
        let comps = p["components"].as_array().into_iter().flatten().filter_map(|c| c["package"].as_str());
        for pkg in p["package"].as_str().into_iter().chain(comps) {
            packages.entry(pkg.to_string()).or_insert_with(|| (id.to_string(), name.clone()));
        }
        names.insert(id.to_string(), name);
    }
    (packages, names)
}

async fn sales_report(State(st): State<Shared>, Query(q): Query<RevenueQuery>) -> Json<Value> {
    let ws = st.ws.clone();
    let home = st.home.clone();
    let days = q.days.unwrap_or(30).clamp(1, 365);
    let res = tokio::task::spawn_blocking(move || {
        let (v, _) = build(&ws, &home, false);
        let products = v["products"].as_array().cloned().unwrap_or_default();
        let (packages, names) = sales_packages(&products);
        let connected = sales::bucket_name(&settings::load(&home).portfolio.play_sales_bucket).is_some();
        let mut r = sales::report(ws.root(), &packages, &names, days, q.product.as_deref(), dates::today(), connected);
        // 마지막 수집에서 판매 보고서를 못 읽었으면 그 이유
        let errs: Vec<Value> = load_facts(ws.root())["errors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|e| e.as_str().is_some_and(|s| s.starts_with("판매")))
            .cloned()
            .collect();
        r["errors"] = json!(errs);
        r
    })
    .await;
    match res {
        Ok(v) => Json(v),
        Err(e) => fail("PORTFOLIO", e.to_string()),
    }
}

/// 판매 한 건 적기 `{date, product, amount, currency, source?, note?}`
async fn sales_add(State(st): State<Shared>, Json(body): Json<Value>) -> Json<Value> {
    match sales::add_manual(st.ws.root(), &body) {
        Ok(e) => Json(json!({"ok": true, "entry": e})),
        Err(e) => fail("PORTFOLIO", e),
    }
}

async fn sales_remove(State(st): State<Shared>, UrlPath(id): UrlPath<String>) -> Json<Value> {
    match sales::remove_manual(st.ws.root(), &id) {
        Ok(()) => Json(json!({"ok": true})),
        Err(e) => fail("PORTFOLIO", e),
    }
}

// ---- 설정 -------------------------------------------------------------------------

fn settings_json(home: &Path) -> Value {
    let s = settings::load(home).portfolio;
    let k = keys(home);
    json!({
        "ok": true,
        "settings": {
            "play_key": s.play_key, "admob_client": s.admob_client, "admob_token": s.admob_token,
            "play_sales_bucket": s.play_sales_bucket,
            "advice_provider": s.advice_provider, "advice_model": s.advice_model,
        },
        "present": {
            "play_key": present(k.play.as_ref()),
            "admob_client": present(k.admob_client.as_ref()),
            "admob_token": k.admob_token.is_file(),
            "play_sales_bucket": sales::bucket_name(&s.play_sales_bucket).is_some(),
        },
    })
}

async fn settings_get(State(st): State<Shared>) -> Json<Value> {
    Json(settings_json(&st.home))
}

/// 보낸 키만 바꾼다. 분석 provider 는 있는 것이어야 한다
pub fn apply_settings(home: &Path, body: &Value) -> Result<(), String> {
    let v = if body["settings"].is_object() { &body["settings"] } else { body };
    let obj = v.as_object().ok_or("settings 객체가 필요합니다")?;
    const KEYS: &[&str] =
        &["play_key", "admob_client", "admob_token", "play_sales_bucket", "advice_provider", "advice_model"];
    for (k, x) in obj {
        if !KEYS.contains(&k.as_str()) {
            return Err(format!("unknown setting: {k}"));
        }
        if !x.is_string() {
            return Err(format!("{k} must be a string"));
        }
    }
    let get = |k: &str| obj.get(k).and_then(Value::as_str).map(|s| s.trim().to_string());
    // 버킷은 콘솔에서 복사한 gs:// 주소도 받아 이름만 남긴다
    let bucket = match get("play_sales_bucket") {
        Some(b) if !b.is_empty() => {
            Some(sales::bucket_name(&b).ok_or("판매 보고서 버킷 이름이 올바르지 않습니다 (gs://pubsite_prod_rev_…)")?)
        }
        other => other,
    };
    if let Some(p) = get("advice_provider").filter(|p| !p.is_empty()) {
        let cfg = config::load(&layers(home)).map_err(|e| e.to_string())?;
        let ps = xita_harness::provider_section(&cfg, &p).map_err(|e| e.to_string())?;
        if let Some(m) = get("advice_model").filter(|m| !m.is_empty())
            && !ps.models.iter().any(|x| x == &m)
        {
            return Err(format!("{p} has no model {m}"));
        }
    }
    settings::update(home, |s| {
        let t = &mut s.portfolio;
        for (k, slot) in [
            ("play_key", &mut t.play_key),
            ("admob_client", &mut t.admob_client),
            ("admob_token", &mut t.admob_token),
            ("play_sales_bucket", &mut t.play_sales_bucket),
            ("advice_provider", &mut t.advice_provider),
            ("advice_model", &mut t.advice_model),
        ] {
            let x = if k == "play_sales_bucket" { bucket.clone() } else { get(k) };
            if let Some(x) = x {
                *slot = x;
            }
        }
    })
    .map(|_| ())
}

async fn settings_put(State(st): State<Shared>, Json(body): Json<Value>) -> Json<Value> {
    match apply_settings(&st.home, &body) {
        Ok(()) => Json(settings_json(&st.home)),
        Err(e) => fail("SETTINGS", e),
    }
}

// ---- AdMob 동의 -------------------------------------------------------------------

fn nonce() -> String {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 16];
    let _ = ring::rand::SystemRandom::new().fill(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Google "데스크톱 앱" 유형 OAuth 클라이언트는 loopback 주소만 받는다: Host 의 포트를 127.0.0.1 에 붙인다
fn redirect_uri(headers: &HeaderMap) -> String {
    let port = headers
        .get("host")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.rsplit_once(':'))
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .unwrap_or(4317);
    format!("http://127.0.0.1:{port}/v1/portfolio/admob/callback")
}

async fn admob_auth(State(st): State<Shared>, headers: HeaderMap) -> Json<Value> {
    let k = keys(&st.home);
    let Some(file) = k.admob_client.filter(|p| p.is_file()) else {
        return fail("ADMOB", "AdMob OAuth 클라이언트 파일 경로를 먼저 설정하세요");
    };
    let (id, _) = match google::oauth_client(&file) {
        Ok(c) => c,
        Err(e) => return fail("ADMOB", e),
    };
    let redirect = redirect_uri(&headers);
    let state = nonce();
    let mut n = st.portfolio.nonces.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = dates::now_secs();
    n.retain(|_, (_, exp)| *exp > now);
    n.insert(state.clone(), (redirect.clone(), now + 900));
    Json(json!({"ok": true, "url": google::auth_url(&id, &redirect, &state)}))
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

fn page(title: &str, msg: &str) -> Response {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    Html(format!(
        "<!doctype html><meta charset=utf-8><title>XITA</title><body style=\"font:15px -apple-system,system-ui;padding:48px;color:#222\"><h2>{}</h2><p>{}</p></body>",
        esc(title),
        esc(msg)
    ))
    .into_response()
}

/// 토큰 없이 받는 유일한 경로. `state` 가 우리가 만든 것일 때만 코드를 바꾼다
async fn admob_callback(State(st): State<Shared>, Query(q): Query<CallbackQuery>) -> Response {
    let entry = q
        .state
        .as_deref()
        .and_then(|s| st.portfolio.nonces.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(s));
    let Some((redirect, exp)) = entry else {
        return page("연결하지 못했습니다", "요청이 만료됐거나 올바르지 않습니다. 앱에서 다시 시도하세요.");
    };
    if exp < dates::now_secs() {
        return page("연결하지 못했습니다", "요청이 만료됐습니다. 앱에서 다시 시도하세요.");
    }
    if let Some(e) = q.error {
        return page("연결을 취소했습니다", &format!("Google 이 돌려준 사유: {e}"));
    }
    let Some(code) = q.code else { return page("연결하지 못했습니다", "동의 코드가 없습니다.") };
    let k = keys(&st.home);
    let client = match k.admob_client.as_deref().map(google::oauth_client) {
        Some(Ok(c)) => c,
        Some(Err(e)) => return page("연결하지 못했습니다", &e),
        None => return page("연결하지 못했습니다", "AdMob 클라이언트 파일 경로가 없습니다."),
    };
    let tok = match google::exchange_code(&st.portfolio.http, (&client.0, &client.1), &code, &redirect).await {
        Ok(t) => t,
        Err(e) => return page("연결하지 못했습니다", &e),
    };
    if let Err(e) = write_secret(&k.admob_token, &tok.to_string()) {
        return page("연결하지 못했습니다", &format!("토큰 파일을 쓰지 못했습니다: {e}"));
    }
    page("AdMob 이 연결됐습니다", "이 창을 닫고 XITA 로 돌아가세요. 다음 수집부터 광고 수익이 보입니다.")
}

fn write_secret(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(path, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws() -> Workspace {
        let p =
            std::env::temp_dir().join(format!("xita-pf-{}-{}", std::process::id(), xita_domain::store::uniq_suffix()));
        let _ = std::fs::remove_dir_all(&p);
        Workspace::open(p)
    }

    fn doc(pairs: &[(&str, &str)]) -> Doc {
        let mut d = Doc::default();
        for (k, v) in pairs {
            d.set(k, *v);
        }
        d
    }

    /* 끝난 할 일 1시간 정리 (새, 2026-12-09)
     * close_tick 은 한 번에 상한(MAX_MOVES)을 넘는 것도 다 닫고, 작업 결과 없는 것은 두고, 자가 관리가 꺼져 있으면 쉰다. */
    #[tokio::test]
    async fn close_tick_closes_every_finished_task_in_one_go() {
        use std::sync::Arc;
        let root = std::env::temp_dir().join(format!("xita-close-{}", xita_domain::store::uniq_suffix()));
        let seed = Workspace::open(&root);
        for i in 0..23 {
            let id = format!("t{i}");
            let status = if i % 2 == 0 { "REVIEW" } else { "SHIP_READY" };
            seed.upsert(
                "change",
                &id,
                doc(&[("product", "app"), ("name", "마친 일"), ("status", status), ("origin", "owner")]),
            )
            .unwrap();
            seed.upsert("review", &format!("{id}-r1"), doc(&[("type", "review"), ("change", id.as_str())])).unwrap();
        }
        seed.upsert("change", "wait", doc(&[("product", "app"), ("name", "결과 없음"), ("status", "REVIEW")])).unwrap();
        let st = Arc::new(crate::AppState {
            home: root.join("home"),
            token: "tok".into(),
            ws: Workspace::open(&root),
            live: Default::default(),
            portfolio: Default::default(),
        });
        let off = autopilot::Tunables { enabled: false, min_confidence: 0.8 };
        assert_eq!(autopilot::close_tick(&st, &off).await.unwrap(), (0, 0), "자가 관리를 끄면 쉰다");
        let on = autopilot::Tunables { enabled: true, min_confidence: 0.8 };
        let (closed, _) = autopilot::close_tick(&st, &on).await.unwrap();
        assert_eq!(closed, 23, "상한 20 을 넘어도 한 번에 다");
        let status = |id: &str| seed.read("change", id).unwrap().unwrap().get_str("status").map(str::to_string);
        assert!((0..23).all(|i| status(&format!("t{i}")).as_deref() == Some("SHIPPED")));
        assert_eq!(status("wait").as_deref(), Some("REVIEW"), "작업 결과가 없으면 그대로");
        assert_eq!(autopilot::close_tick(&st, &on).await.unwrap().0, 0, "다시 돌면 할 일 없음");
        let _ = std::fs::remove_dir_all(&root);
    }

    /* 할 일 자동정리 라우트 (새, 2026-11-19 · 변경 2026-12-09)
     * 본문 없이도(기본값) 되고, 모델·effort·추가 지시·제품을 받으며, 깨진 본문은 거절한다.
     * 앱·웹 버튼이 보내는 빈 본문만으로, 모델 설정이 하나도 없어도 작업 결과가 있는 REVIEW·SHIP_READY 를 규칙으로 닫는다.
     * 제품 문서가 없어 AI 판정 대상이 없다(모델을 부르지 않는다). */
    #[tokio::test]
    async fn tidy_route_accepts_choice_and_instruction() {
        use std::sync::Arc;
        let root = std::env::temp_dir().join(format!("xita-tidy-{}", xita_domain::store::uniq_suffix()));
        let seed = Workspace::open(&root);
        seed.upsert(
            "change",
            "t-done",
            doc(&[("product", "app"), ("name", "마친 일"), ("status", "REVIEW"), ("origin", "owner")]),
        )
        .unwrap();
        seed.upsert("review", "t-done-r1", doc(&[("type", "review"), ("change", "t-done")])).unwrap();
        seed.upsert(
            "change",
            "t-wait",
            doc(&[("product", "app"), ("name", "결과 없음"), ("status", "REVIEW"), ("origin", "owner")]),
        )
        .unwrap();
        let st = Arc::new(crate::AppState {
            home: root.join("home"),
            token: "tok".into(),
            ws: Workspace::open(&root),
            live: Default::default(),
            portfolio: Default::default(),
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let app = crate::router(st);
        tokio::spawn(async move {
            let _ = axum::serve(l, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
        });
        let c = reqwest::Client::new();
        assert_eq!(c.post(format!("{base}/v1/portfolio/tidy")).send().await.unwrap().status(), 401, "토큰 필요");
        let post = |body: Option<Value>| {
            let r = c.post(format!("{base}/v1/portfolio/tidy")).bearer_auth("tok");
            async move {
                let r = match body {
                    Some(b) => r.json(&b),
                    None => r,
                };
                r.send().await.unwrap().json::<Value>().await.unwrap()
            }
        };
        let v = post(None).await;
        assert_eq!(v["ok"], true, "본문 없이도 기본값으로 시작: {v}");
        // 뒤에서 도는 정리가 끝나길 기다린다 (규칙 정리는 모델 없이 곧바로)
        let status = |id: &str| seed.read("change", id).unwrap().unwrap().get_str("status").map(str::to_string);
        for _ in 0..100 {
            if !autopilot::running() && status("t-done").as_deref() == Some("SHIPPED") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(status("t-done").as_deref(), Some("SHIPPED"), "작업 결과가 있는 소유자 REVIEW 는 규칙으로 닫힌다");
        assert_eq!(status("t-wait").as_deref(), Some("REVIEW"), "작업 결과가 없으면 그대로");
        let log = autopilot::recent(&root, 10);
        assert!(
            log.iter()
                .any(|e| e["kind"] == "move" && e["target"] == "t-done" && e["by"] == "rule" && e["op_id"].is_string()),
            "보고함에서 되돌릴 기록이 남는다: {log:?}"
        );
        let v = post(Some(json!({"provider": "p", "model": "m", "effort": "high",
            "instruction": "이미 반영된 것만 정리", "product": "app"})))
        .await;
        assert_eq!(v["ok"], true, "모델·effort·지시·제품을 받는다: {v}");
        let bad = c
            .post(format!("{base}/v1/portfolio/tidy"))
            .bearer_auth("tok")
            .header("content-type", "application/json")
            .body("{oops")
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!((bad["ok"].clone(), bad["code"].clone()), (json!(false), json!("PORTFOLIO")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tracks_open_imported_issues_and_feeds_rules() {
        let w = ws();
        w.upsert("product", "app", doc(&[("name", "앱")])).unwrap();
        w.upsert("product", "old", doc(&[("name", "옛 앱"), ("archived", "true")])).unwrap();
        let gh = "https://github.com/o/r/issues/1";
        let lin = "https://linear.app/t/issue/ENG-2/x";
        for (id, product, status, url) in [
            ("c-plan", "app", "PLAN", lin),
            ("c-build", "app", "BUILD", gh),
            ("c-dup", "app", "IDEA", gh),
            ("c-done", "app", "SHIPPED", "https://github.com/o/r/issues/3"),
            ("c-pr", "app", "BUILD", "https://github.com/o/r/pull/4"),
            ("c-arch", "old", "BUILD", "https://github.com/o/r/issues/5"),
        ] {
            w.upsert("change", id, doc(&[("product", product), ("name", id), ("status", status), ("source_url", url)]))
                .unwrap();
        }
        w.upsert(
            "change",
            "c-agent",
            doc(&[("product", "app"), ("name", "a"), ("status", "BUILD"), ("agent_session", "s-1")]),
        )
        .unwrap();
        assert_eq!(
            tracked_issues(&w),
            vec![gh.to_string(), lin.to_string()],
            "열린 할 일의 이슈만, BUILD 먼저, 중복 없이"
        );

        let facts = json!({"issues": {gh: {"closed": true, "state": "closed"}, lin: {"closed": false, "state": "In Progress"}}});
        let (changes, milestones) = work_rows(&docs(&w), &facts);
        let by = |id: &str| changes.iter().find(|c| c.id == id).unwrap().clone();
        assert_eq!(by("c-build").issue_closed, Some((gh.to_string(), "closed".to_string())));
        assert_eq!(by("c-plan").issue_closed, None, "열린 이슈");
        assert!(by("c-agent").agent && !by("c-build").agent);
        assert!(milestones.is_empty());
        let (plain, _) = work_rows(&docs(&w), &json!({}));
        assert!(plain.iter().all(|c| c.issue_closed.is_none()), "수집 전엔 신호 없음");
    }

    #[test]
    fn builds_overview_rows_from_workspace() {
        let w = ws();
        let home = std::env::temp_dir().join(format!("xita-pf-home-{}", xita_domain::store::uniq_suffix()));
        w.upsert(
            "product",
            "app",
            doc(&[
                ("name", "앱"),
                ("production_status", "PRODUCTION"),
                ("app_type", "android"),
                ("package", "com.x"),
                ("admob_app_id", "ca-app-pub-3940256099942544~1"),
            ]),
        )
        .unwrap();
        w.upsert("product", "old", doc(&[("name", "옛 앱"), ("archived", "true")])).unwrap();
        w.upsert(
            "change",
            "c1",
            doc(&[("product", "app"), ("name", "기능"), ("status", "BUILD"), ("milestone_id", "m1")]),
        )
        .unwrap();
        w.upsert("change", "c2", doc(&[("product", "app"), ("name", "다 됨"), ("status", "SHIP_READY")])).unwrap();
        w.upsert(
            "milestone",
            "m1",
            doc(&[("product", "app"), ("name", "베타"), ("status", "planned"), ("target_date", "2000-01-01")]),
        )
        .unwrap();
        let (v, _) = build(&w, &home, false);
        assert_eq!(v["ok"], true);
        let p = v["products"].as_array().unwrap().iter().find(|p| p["id"] == "app").unwrap();
        assert_eq!(p["app_type"], "ANDROID");
        assert_eq!(p["app_type_source"], "set");
        assert_eq!(p["package"], "com.x");
        assert_eq!(p["test_ads"], true);
        assert_eq!(p["work"]["build"], 1);
        assert_eq!(p["work"]["doing"].as_array().unwrap().len(), 2);
        assert_eq!(p["milestone"]["progress"], 50);
        assert_eq!(p["milestone"]["overdue"], true);
        assert_eq!(p["local"], Value::Null, "저장소 없음");
        assert_eq!(v["totals"]["products"], 1, "보관 제외");
        assert_eq!(v["totals"]["in_progress"], 2);
        assert_eq!(v["totals"]["needs_you"], 1);
        assert_eq!(v["totals"]["revenue_7d"], Value::Null);
        assert_eq!(v["connections"]["play"], false);
        let old = v["products"].as_array().unwrap().iter().find(|p| p["id"] == "old").unwrap();
        assert_eq!(old["archived"], true);

        /* 실행이 남긴 확인 필요가 보고함 숫자에 잡힌다 (C2, 2026-11-18) */
        // 열린 할 일에 실패 신호 → 숫자가 는다
        w.upsert(
            "change",
            "c1",
            doc(&[
                ("product", "app"),
                ("name", "기능"),
                ("status", "BUILD"),
                ("milestone_id", "m1"),
                ("run_attention", "failed"),
            ]),
        )
        .unwrap();
        let (v2, _) = build(&w, &home, false);
        assert_eq!(v2["totals"]["needs_you"], 2, "실패한 실행이 보고함에 잡힌다");

        // finish 없이 끝난 경우도 잡힌다
        w.upsert(
            "change",
            "c3",
            doc(&[("product", "app"), ("name", "멎은 일"), ("status", "BUILD"), ("run_attention", "unfinished")]),
        )
        .unwrap();
        let (v3, _) = build(&w, &home, false);
        assert_eq!(v3["totals"]["needs_you"], 3);

        // 이미 끝난 할 일의 신호는 세지 않는다 (review 쪽과 중복 방지)
        w.upsert(
            "change",
            "c2",
            doc(&[("product", "app"), ("name", "다 됨"), ("status", "SHIP_READY"), ("run_attention", "failed")]),
        )
        .unwrap();
        let (v4, _) = build(&w, &home, false);
        assert_eq!(v4["totals"]["needs_you"], 3, "SHIP_READY 는 이미 review 에서 셌다");

        // 에이전트 자기 기록(origin=agent)은 사람 큐 숫자에 넣지 않는다 (소유자 2026-11-28)
        w.upsert(
            "change",
            "c4",
            doc(&[("product", "app"), ("name", "에이전트 기록"), ("status", "REVIEW"), ("origin", "agent")]),
        )
        .unwrap();
        w.upsert(
            "change",
            "c5",
            doc(&[("product", "app"), ("name", "에이전트 작업"), ("status", "BUILD"), ("origin", "agent")]),
        )
        .unwrap();
        let (v5, _) = build(&w, &home, false);
        assert_eq!(v5["totals"]["needs_you"], 3, "에이전트 REVIEW 는 세지 않는다");
        assert_eq!(v5["totals"]["in_progress"], v4["totals"]["in_progress"], "에이전트 BUILD 도 세지 않는다");

        // 에이전트가 마친(작업 결과가 있는) 소유자 REVIEW·SHIP_READY 도 사람 큐 숫자에 넣지 않는다 (사용자 결정 2026-12-09)
        w.upsert(
            "change",
            "c6",
            doc(&[("product", "app"), ("name", "마친 일"), ("status", "REVIEW"), ("origin", "owner")]),
        )
        .unwrap();
        w.upsert("review", "c6-r1", doc(&[("type", "review"), ("change", "c6")])).unwrap();
        let (v6, _) = build(&w, &home, false);
        assert_eq!(v6["totals"]["needs_you"], 3, "작업 결과가 있는 REVIEW 는 세지 않는다");
        assert_eq!(v6["totals"]["in_progress"], v5["totals"]["in_progress"]);
        // 작업 결과가 있어도 BUILD 로 돌아온 일은 사람 몫이다
        w.upsert("review", "c1-r1", doc(&[("type", "review"), ("change", "c1")])).unwrap();
        let (v7, _) = build(&w, &home, false);
        assert_eq!(v7["totals"]["in_progress"], v6["totals"]["in_progress"], "BUILD 는 결과 문서와 무관하게 센다");
        // 결과가 없는 소유자 REVIEW 는 그대로 센다
        w.upsert(
            "change",
            "c7",
            doc(&[("product", "app"), ("name", "검토 대기"), ("status", "REVIEW"), ("origin", "owner")]),
        )
        .unwrap();
        let (v8, _) = build(&w, &home, false);
        assert_eq!(v8["totals"]["needs_you"], 4, "결과가 없는 REVIEW 는 센다");
        let _ = std::fs::remove_dir_all(w.root());
    }

    #[test]
    fn analysis_knows_what_each_app_does_and_what_was_decided() {
        let mut p = doc(&[("name", "SampleApp"), ("summary", "화면 번역")]);
        p.set("id", "app");
        let old = doc(&[("product", "app"), ("name", "옛 결정"), ("status", "SUPERSEDED")]);
        let now = doc(&[("product", "app"), ("name", "유료 유지"), ("status", "ACTIVE")]);
        let other = doc(&[("product", "b"), ("name", "남의 결정")]);
        let mut f = json!({"id": "app"});
        add_product_context(&mut f, &[p], &json!({}), &[old, now, other]);
        assert_eq!((f["about"].as_str(), &f["owner_decisions"]), (Some("화면 번역"), &json!(["유료 유지"])));
        // 설명이 없으면 경쟁 조사가 정리한 하는 일
        let mut f = json!({"id": "b"});
        let state = json!({"profiles": {"b": {"profile": {"category": "도구", "job": "수평 재기"}}}});
        add_product_context(&mut f, &[], &state, &[]);
        assert_eq!(f["about"], "도구 — 수평 재기");
    }

    /// 나눠 돌려도 결과는 넣은 순서 그대로다 (늦게 끝나는 항목이 섞여도)
    #[test]
    fn par_map_keeps_input_order() {
        let items: Vec<u64> = (0..64).collect();
        let out = par_map(&items, |n| {
            std::thread::sleep(std::time::Duration::from_millis((64 - n) % 5));
            n * 10
        });
        assert_eq!(out, items.iter().map(|n| n * 10).collect::<Vec<_>>());
        assert!(par_map(&Vec::<u64>::new(), |n| *n).is_empty());
        assert_eq!(par_map(&[7u64], |n| n + 1), vec![8]);
    }

    #[test]
    fn settings_put_validates_and_merges() {
        let home = std::env::temp_dir().join(format!("xita-pf-set-{}", xita_domain::store::uniq_suffix()));
        apply_settings(&home, &json!({"play_key": "~/k.json"})).unwrap();
        apply_settings(&home, &json!({"settings": {"admob_client": "/c.json"}})).unwrap();
        let v = settings_json(&home);
        assert_eq!(v["settings"]["play_key"], "~/k.json");
        assert_eq!(v["settings"]["admob_client"], "/c.json");
        assert_eq!(v["present"]["play_key"], false);
        assert!(apply_settings(&home, &json!({"nope": "x"})).is_err());
        assert!(apply_settings(&home, &json!({"advice_provider": "no-such-provider"})).is_err());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn stamp_keeps_old_values_on_failure() {
        let old = json!({"tracks": {"production": 3}, "checked_at": "t0"});
        let v = stamp(&old, Err("권한 없음 (403)".into()), "t1");
        assert_eq!(v["tracks"]["production"], 3);
        assert_eq!(v["error"], "권한 없음 (403)");
        let v = stamp(&old, Ok(json!({"tracks": {}})), "t1");
        assert_eq!(v["checked_at"], "t1");
        assert_eq!(v["error"], Value::Null);
    }

    #[test]
    fn analysis_facts_carry_desk_decisions() {
        let w = ws();
        let root = w.root().to_path_buf();
        let it = |id: &str, product: &str| json!({"id": id, "product": product, "title": format!("제안 {id}")});
        let at = "2026-11-13T00:00:00.000Z";
        let del = crate::desk::Step::Delete { reason: "already".into(), note: "지난주에 함".into() };
        let todo = crate::desk::Step::Todo { change: "c".into() };
        crate::desk::update(&root, |d| {
            crate::desk::apply(d, "x", Some(&it("x", "app")), del, "owner", at)?;
            crate::desk::apply(d, "y", Some(&it("y", "app")), todo, "owner", at)?;
            crate::desk::apply(d, "z", Some(&it("z", "other")), crate::desk::Step::Queue, "owner", at)
        })
        .unwrap();
        let mut f = json!({"signals": []});
        add_desk_facts(&mut f, &root, None);
        assert_eq!(
            f["declined"],
            json!([{"title": "제안 x", "product": "app", "reason": "already", "note": "지난주에 함"}])
        );
        let mut busy: Vec<&str> = f["in_progress"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        busy.sort_unstable();
        assert_eq!(busy, ["제안 y", "제안 z"]);
        assert_eq!(f["signals"], json!([]), "다른 입력은 그대로");
        let mut one = json!({});
        add_desk_facts(&mut one, &root, Some("other"));
        assert_eq!(one["declined"], json!([]), "제품 분석은 그 제품만");
        assert_eq!(one["in_progress"], json!(["제안 z"]));
        for system in [advice::PORTFOLIO_SYSTEM, advice::PRODUCT_SYSTEM] {
            let tail = system.rsplit("추가 규칙").next().unwrap();
            assert!(tail.contains("declined") && tail.contains("in_progress") && tail.contains("already=이미 했음"));
            assert!(system.contains("출력은 JSON 하나만"), "원래 규칙은 그대로");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn redirect_uses_loopback_with_request_port() {
        let mut h = HeaderMap::new();
        h.insert("host", "localhost:4319".parse().unwrap());
        assert_eq!(redirect_uri(&h), "http://127.0.0.1:4319/v1/portfolio/admob/callback");
        assert_eq!(parse_secs("1970-01-02T00:00:10.000Z"), Some(86_410));
    }
}
