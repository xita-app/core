//! `/v1/portfolio/adids/{product}` — 앱 저장소의 AdMob ID 읽기·쓰기 (`xita_domain::adids`).
//!
//! 앱 저장소 파일만 고치고 커밋하지 않는다. 쓰기는 같은 맥에서만 받는다 (옛 서버와 같다).

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Path as UrlPath, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use xita_domain::adids::{self, Patch};

use super::{deploy, fail};
use crate::Shared;

pub fn routes() -> Router<Shared> {
    Router::new().route("/v1/portfolio/adids/{product}", get(get_req).put(put_req))
}

async fn get_req(State(st): State<Shared>, UrlPath(product): UrlPath<String>) -> Json<Value> {
    let dir = match deploy::android_dir(&st.ws, &product) {
        Ok(d) => d,
        Err(e) => return Json(json!({"ok": true, "found": false, "message": e})),
    };
    match adids::read(&dir) {
        Some(ids) => Json(json!({"ok": true, "found": true, "ids": ids})),
        None => Json(json!({"ok": true, "found": false, "message": "AdIds.kt 를 찾지 못했습니다"})),
    }
}

#[derive(Deserialize)]
struct PutReq {
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    banner: Option<String>,
    #[serde(default)]
    interstitial: Option<String>,
    #[serde(default)]
    rewarded: Option<String>,
}

async fn put_req(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(product): UrlPath<String>,
    Json(b): Json<PutReq>,
) -> Json<Value> {
    if !addr.ip().is_loopback() {
        return fail("AD_IDS", "ad ids can only be changed from this machine");
    }
    let dir = match deploy::android_dir(&st.ws, &product) {
        Ok(d) => d,
        Err(e) => return fail("AD_IDS", e),
    };
    let patch = Patch { app_id: b.app_id, banner: b.banner, interstitial: b.interstitial, rewarded: b.rewarded };
    let changed = match adids::write(&dir, &patch) {
        Ok(c) => c,
        Err(e) => return fail("AD_IDS", e.to_string()),
    };
    if !changed.is_empty() {
        let title = format!("광고 ID 변경: {product}");
        let _ = st.ws.record_event("AD_IDS_UPDATED", Some(&product), None, &title, Some(&changed.join(", ")));
    }
    Json(json!({"ok": true, "found": true, "changed": changed, "ids": adids::read(&dir)}))
}
