//! `/v1/update` — 업데이트 채널 (settings.toml `update_channel`). 받기는 `xita update` 가 한다.
//!
//! /* 업데이트 채널 화면 (새)
//!  * 변경 전 정책: 채널은 `xita update --beta/--stable` 로만 고르고 저장되지 않았다. 안정판을 깔면 베타를 받지 않았다.
//!  * 변경 후 정책: xita 데스크탑·xita 웹 설정의 '베타 업데이트 받기' 스위치가 이 경로로 `update_channel` 을 저장한다.
//!  *   저장된 값이 없으면 깔린 버전(이 데몬의 릴리스)의 채널로 보인다.
//!  * 변경 이유: 소유자 요청 (2026-11-03) — 베타 채널을 켜 둬야 베타도 업데이트되게.
//!  * 영향 범위: settings.toml `update_channel` 한 값. 실제 내려받기·설치는 하지 않는다. */

use std::path::Path;

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use xita_harness::settings;

use crate::Shared;

pub fn routes() -> Router<Shared> {
    Router::new().route("/v1/update", get(get_channel).put(put_channel))
}

/// 깔린 릴리스가 베타인가 (소스 빌드는 테스트용이라 베타로 본다)
fn installed_beta() -> bool {
    option_env!("XITA_RELEASE").is_none_or(|r| r.contains("-beta."))
}

fn channel_json(home: &Path) -> Value {
    let saved = settings::load(home).update_channel.filter(|c| c == "beta" || c == "stable");
    let beta = saved.as_deref().map_or_else(installed_beta, |c| c == "beta");
    json!({"ok": true, "channel": if beta { "beta" } else { "stable" }, "saved": saved.is_some(),
           "installed": option_env!("XITA_RELEASE")})
}

async fn get_channel(State(st): State<Shared>) -> Json<Value> {
    Json(channel_json(&st.home))
}

/// `{channel: "beta" | "stable"}`
async fn put_channel(State(st): State<Shared>, Json(body): Json<Value>) -> Json<Value> {
    let ch = body["channel"].as_str().unwrap_or_default();
    if ch != "beta" && ch != "stable" {
        return Json(
            json!({"ok": false, "code": "SETTINGS", "message": "channel 은 beta 또는 stable", "recoverable": true}),
        );
    }
    match settings::update(&st.home, |s| s.update_channel = Some(ch.to_string())) {
        Ok(_) => Json(channel_json(&st.home)),
        Err(e) => Json(json!({"ok": false, "code": "SETTINGS", "message": e.to_string(), "recoverable": true})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_channel_wins_over_installed() {
        let home = std::env::temp_dir().join(format!("xita-update-ch-{}", xita_domain::store::uniq_suffix()));
        assert_eq!(channel_json(&home)["saved"], false);
        assert_eq!(channel_json(&home)["channel"], if installed_beta() { "beta" } else { "stable" });
        settings::update(&home, |s| s.update_channel = Some("stable".into())).unwrap();
        assert_eq!(channel_json(&home)["channel"], "stable");
        settings::update(&home, |s| s.update_channel = Some("beta".into())).unwrap();
        let v = channel_json(&home);
        assert_eq!((v["channel"].as_str(), v["saved"].as_bool()), (Some("beta"), Some(true)));
        let _ = std::fs::remove_dir_all(&home);
    }
}
