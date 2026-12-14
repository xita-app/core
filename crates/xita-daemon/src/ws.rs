//! `/v1/ws/*` — 관리 앱(xita 데스크탑)이 쓰는 workspace 연산.
//!
//! 옛 macOS 앱이 Rust FFI 로 부르던 함수(`xita_ws::calls`)를 그대로 HTTP 로 연다. 응답은 FFI 와 같은 JSON
//! (`{"ok":true,…}` 또는 `{ok:false, code, message, recoverable}`)이고 HTTP 상태는 항상 200 이다. 앱은 `ok` 로 가른다.
//! workspace 경로는 데몬이 정한다(`XITA_WORKSPACE`, 기본 `~/.xita-workspace`).

use std::path::PathBuf;

use axum::Json;
use axum::Router;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use serde::Deserialize;
use serde_json::{Value, json};
use xita_ws::calls;

use crate::Shared;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/v1/ws", get(info))
        .route("/v1/ws/pull", get(pull))
        .route("/v1/ws/conflicts", get(conflicts))
        .route("/v1/ws/op", post(op))
        .route("/v1/ws/doc/{target}/{id}", get(doc))
        .route("/v1/ws/doc/{target}/{id}/body", put(body))
        .route("/v1/ws/changes/{id}/approve", post(approve))
        .route("/v1/ws/readiness/{product}", get(readiness).post(patch_readiness))
        .route("/v1/ws/ship-template/{product}", post(ship_template))
        .route("/v1/ws/ship-template", get(ship_template_preview))
        .route("/v1/ws/handoff/{product}/{change}", get(handoff))
        .route("/v1/ws/handoffs", get(handoffs))
        .route("/v1/ws/transitions/{status}", get(transitions))
        .route("/v1/ws/agents", get(agents))
        .route("/v1/ws/git", get(git))
        .route("/v1/ws/settings", get(settings).put(save_settings))
}

fn root(st: &Shared) -> String {
    st.ws.root().display().to_string()
}

fn raw(body: String) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// 파일을 읽고 쓰는 연산이라 async 스레드를 막지 않게 돌린다
async fn blocking(f: impl FnOnce() -> String + Send + 'static) -> Response {
    match tokio::task::spawn_blocking(f).await {
        Ok(s) => raw(s),
        Err(e) => {
            raw(json!({"ok": false, "code": "INTERNAL", "message": e.to_string(), "recoverable": false}).to_string())
        }
    }
}

async fn info(State(st): State<Shared>) -> Json<Value> {
    Json(json!({"ok": true, "root": root(&st)}))
}

#[derive(Deserialize)]
struct PullQuery {
    #[serde(default)]
    cursor: u64,
}

async fn pull(State(st): State<Shared>, Query(q): Query<PullQuery>) -> Response {
    let r = root(&st);
    blocking(move || calls::xita_ws_pull(&r, q.cursor)).await
}

async fn conflicts(State(st): State<Shared>) -> Response {
    let r = root(&st);
    blocking(move || calls::xita_ws_conflicts(&r)).await
}

#[derive(Deserialize)]
struct OpReq {
    op_id: String,
    device_id: String,
    target: String,
    target_id: String,
    #[serde(default)]
    base_revision: u64,
    kind: String,
    /// 순서를 지키려고 객체 대신 [키, 값] 목록
    #[serde(default)]
    fields: Vec<(String, String)>,
}

async fn op(State(st): State<Shared>, Json(o): Json<OpReq>) -> Response {
    let r = root(&st);
    blocking(move || {
        calls::xita_ws_apply_op_fields(
            &r,
            &o.op_id,
            &o.device_id,
            &o.target,
            &o.target_id,
            o.base_revision,
            &o.kind,
            &o.fields,
        )
    })
    .await
}

async fn doc(State(st): State<Shared>, UrlPath((target, id)): UrlPath<(String, String)>) -> Response {
    let r = root(&st);
    blocking(move || calls::xita_ws_get_doc(&r, &target, &id)).await
}

#[derive(Deserialize)]
struct BodyReq {
    body: String,
}

async fn body(
    State(st): State<Shared>,
    UrlPath((target, id)): UrlPath<(String, String)>,
    Json(b): Json<BodyReq>,
) -> Response {
    let r = root(&st);
    blocking(move || calls::xita_ws_set_body(&r, &target, &id, &b.body)).await
}

async fn approve(State(st): State<Shared>, UrlPath(id): UrlPath<String>) -> Response {
    let r = root(&st);
    let ws = st.ws.clone();
    blocking(move || {
        // 앱에서 승인해도 저널에 남긴다 (에이전트·승인 실행 경로와 같은 규칙: xita_undo 로 되돌릴 수 있어야 한다)
        if let Err(e) = xita_harness::work_tools::journal_ship(&ws, &r, &id) {
            return serde_json::json!({"ok": false, "message": e.to_string()}).to_string();
        }
        calls::xita_ws_approve_change(&r, &id)
    })
    .await
}

async fn readiness(State(st): State<Shared>, UrlPath(product): UrlPath<String>) -> Response {
    let r = root(&st);
    blocking(move || calls::xita_ws_readiness(&r, &product)).await
}

#[derive(Deserialize)]
struct ReadinessReq {
    kind: String,
    item: String,
    status: String,
    #[serde(default)]
    progress: u64,
}

async fn patch_readiness(
    State(st): State<Shared>,
    UrlPath(product): UrlPath<String>,
    Json(q): Json<ReadinessReq>,
) -> Response {
    let r = root(&st);
    blocking(move || calls::xita_patch_readiness(&r, &product, &q.kind, &q.item, &q.status, q.progress)).await
}

#[derive(Deserialize)]
struct TemplateReq {
    #[serde(default = "web_saas", alias = "type")]
    product_type: String,
}

fn web_saas() -> String {
    "WEB_SAAS".into()
}

async fn ship_template(
    State(st): State<Shared>,
    UrlPath(product): UrlPath<String>,
    Json(t): Json<TemplateReq>,
) -> Response {
    let r = root(&st);
    blocking(move || calls::xita_apply_ship_template(&r, &product, &t.product_type)).await
}

async fn ship_template_preview(Query(t): Query<TemplateReq>) -> Response {
    raw(calls::xita_ship_template_preview(&t.product_type))
}

async fn handoff(State(st): State<Shared>, UrlPath((product, change)): UrlPath<(String, String)>) -> Response {
    let r = root(&st);
    blocking(move || calls::xita_build_handoff(&r, &product, &change)).await
}

/// `.xita/handoffs/*.md` 이름 (최근 것 먼저)
async fn handoffs(State(st): State<Shared>) -> Json<Value> {
    let dir = st.ws.meta_dir().join("handoffs");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .map(|it| {
            it.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(".md"))
                .collect()
        })
        .unwrap_or_default();
    names.sort_by(|a, b| b.cmp(a));
    Json(json!({"ok": true, "dir": dir.display().to_string(), "files": names}))
}

async fn transitions(UrlPath(status): UrlPath<String>) -> Response {
    raw(calls::xita_valid_transitions(&status))
}

async fn agents() -> Response {
    blocking(calls::xita_detect_agents).await
}

#[derive(Deserialize)]
struct GitQuery {
    dir: String,
}

async fn git(Query(q): Query<GitQuery>) -> Response {
    blocking(move || calls::xita_git_inspect(&q.dir)).await
}

fn settings_path(st: &Shared) -> PathBuf {
    st.ws.meta_dir().join("settings.json")
}

/// 앱 설정(`.xita/settings.json`) — 없으면 `{}`
async fn settings(State(st): State<Shared>) -> Json<Value> {
    let v = std::fs::read_to_string(settings_path(&st))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or_else(|| json!({}));
    Json(json!({"ok": true, "settings": v}))
}

async fn save_settings(State(st): State<Shared>, Json(v): Json<Value>) -> Json<Value> {
    let path = settings_path(&st);
    let res = path
        .parent()
        .map(std::fs::create_dir_all)
        .transpose()
        .and_then(|_| std::fs::write(&path, serde_json::to_vec_pretty(&v).unwrap_or_default()));
    match res {
        Ok(_) => Json(json!({"ok": true})),
        Err(e) => Json(json!({"ok": false, "code": "IO", "message": e.to_string(), "recoverable": true})),
    }
}
