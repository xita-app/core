//! `/v1/memory` — xita 데스크탑이 기억(`$XITA_HOME/memory`)을 보고 고치고 지운다.
//!
//! 응답은 `/v1/ws/…` 와 같이 `{"ok":true,…}` 또는 `{ok:false, code, message}` 이고 HTTP 상태는 200 이다.
//! 검사(이름·종류·범위)는 에이전트 도구와 같은 `xita_harness::memory::Store` 가 한다.

use axum::Json;
use axum::Router;
use axum::extract::{Query, State};
use axum::routing::get;
use serde::Deserialize;
use serde_json::{Value, json};
use xita_harness::memory::Store;

use crate::Shared;

pub fn routes() -> Router<Shared> {
    Router::new().route("/v1/memory", get(list).put(put).delete(delete))
}

fn fail(message: impl Into<String>) -> Json<Value> {
    Json(json!({"ok": false, "code": "MEMORY", "message": message.into(), "recoverable": true}))
}

fn entries(store: &Store, scope: &str) -> Value {
    let rows: Vec<Value> = store
        .entries(scope)
        .into_iter()
        .map(|e| {
            let body = store.body(scope, &e.name).unwrap_or_default();
            json!({"name": e.name, "type": e.kind, "description": e.description, "body": body})
        })
        .collect();
    json!({"dir": store.dir(scope).display().to_string(), "entries": rows})
}

/// 전체 기억 + 기억이 있는 프로젝트별 기억
async fn list(State(st): State<Shared>) -> Json<Value> {
    let global = entries(&Store::for_key(&st.home, "_"), "global");
    let projects: Vec<Value> = Store::project_keys(&st.home)
        .into_iter()
        .map(|key| {
            let store = Store::for_key(&st.home, &key);
            let mut v = entries(&store, "project");
            v["path"] = json!(store.source());
            v["key"] = json!(key);
            v
        })
        .collect();
    Json(json!({"ok": true, "global": global, "projects": projects}))
}

/// 프로젝트 키는 `projects/` 아래 폴더 이름 하나여야 한다
fn store_for(st: &Shared, scope: &str, project: Option<&str>) -> Result<Store, String> {
    match (scope, project) {
        ("global", _) => Ok(Store::for_key(&st.home, "_")),
        ("project", Some(k)) if !k.is_empty() && !k.contains(['/', '\\']) && k != "." && k != ".." => {
            Ok(Store::for_key(&st.home, k))
        }
        ("project", _) => Err("project scope needs a project key".into()),
        (s, _) => Err(format!("unknown scope {s:?} (project, global)")),
    }
}

#[derive(Deserialize)]
struct PutReq {
    scope: String,
    #[serde(default)]
    project: Option<String>,
    name: String,
    #[serde(rename = "type")]
    kind: String,
    description: String,
    content: String,
}

async fn put(State(st): State<Shared>, Json(r): Json<PutReq>) -> Json<Value> {
    let store = match store_for(&st, &r.scope, r.project.as_deref()) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    match store.put(&r.scope, &r.name, &r.kind, &r.description, &r.content) {
        Ok(replaced) => Json(json!({"ok": true, "replaced": replaced})),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
struct DeleteQuery {
    scope: String,
    #[serde(default)]
    project: Option<String>,
    name: String,
}

async fn delete(State(st): State<Shared>, Query(q): Query<DeleteQuery>) -> Json<Value> {
    let store = match store_for(&st, &q.scope, q.project.as_deref()) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    match store.remove(&q.scope, &q.name) {
        Ok(()) => Json(json!({"ok": true})),
        Err(e) => fail(e),
    }
}
