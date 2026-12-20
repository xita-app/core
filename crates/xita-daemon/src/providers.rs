//! `/v1/providers` — xita 데스크탑·xita 웹의 모델 연결 관리 (CLI `xita connect`·`/models` 와 같은 코드).
//!
//! 키를 바꾸는 쓰기(추가·삭제·기본·모델 갱신)는 같은 맥(loopback)에서 온 요청만 받는다.
//! 목록 읽기와 모델 대체 순서 변경(`PUT /v1/providers/fallback`)은 키를 다루지 않으므로 토큰 인증만으로 어느 기기에서든 받는다.

use std::net::SocketAddr;
use std::path::Path;

use axum::extract::{ConnectInfo, Path as UrlPath, State};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use xita_harness::config::{self, Layers};
use xita_harness::connect::{self, KeyNeed};
use xita_harness::{remote_models, secrets, settings};

use crate::Shared;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/v1/providers", get(list).post(add))
        .route("/v1/providers/default", put(set_default))
        .route("/v1/providers/fallback", put(set_fallback))
        .route("/v1/providers/{id}", delete(remove))
        .route("/v1/providers/{id}/models", post(models))
}

fn fail(message: impl Into<String>) -> Json<Value> {
    Json(json!({"ok": false, "code": "PROVIDER", "message": message.into(), "recoverable": true}))
}

fn layers(home: &Path) -> Layers {
    Layers { home: home.to_path_buf(), profile: None, patches: vec![] }
}

fn local(addr: &SocketAddr) -> Result<(), Json<Value>> {
    if addr.ip().is_loopback() { Ok(()) } else { Err(fail("providers can only be managed from this machine")) }
}

fn key_need(k: KeyNeed) -> &'static str {
    match k {
        KeyNeed::Required => "required",
        KeyNeed::Optional => "optional",
        KeyNeed::None => "none",
    }
}

/// 목록 응답 (계약의 `GET /v1/providers`)
pub fn list_json(home: &Path) -> Result<Value, String> {
    let cfg = config::load(&layers(home)).map_err(|e| e.to_string())?;
    let editable: Vec<String> = connect::profiles(home).into_iter().map(|(id, _)| id).collect();
    let providers: Vec<Value> = cfg
        .providers
        .iter()
        .map(|p| {
            let key = match p.api_key_env.as_deref() {
                None => "none",
                Some(env) if secrets::lookup(home, env).is_some() => "set",
                Some(_) => "missing",
            };
            json!({
                "id": p.id, "api": p.api, "preset": p.preset, "base_url": p.base_url,
                "models": p.models, "key": key, "editable": editable.contains(&p.id),
            })
        })
        .collect();
    let presets: Vec<Value> = connect::PRESETS
        .iter()
        .map(|p| json!({"id": p.id, "label": p.name, "key": key_need(p.key), "base_url": p.base_url, "api": p.api, "hint": p.key_hint}))
        .collect();
    let default_model = (!cfg.default_provider.is_empty()).then(|| {
        cfg.default_model.clone().or_else(|| {
            cfg.providers
                .iter()
                .find(|p| p.id == cfg.default_provider)
                .and_then(|p| p.default_model().map(str::to_string))
        })
    });
    let chain: Vec<String> =
        settings::fallback_chain(&cfg, home).into_iter().map(|(p, m)| format!("{p}/{m}")).collect();
    Ok(json!({
        "ok": true,
        "default": {"provider": cfg.default_provider, "model": default_model.flatten()},
        "fallback": {"chain": chain, "custom": settings::load(home).fallback.is_some()},
        "providers": providers,
        "presets": presets,
    }))
}

async fn list(State(st): State<Shared>) -> Json<Value> {
    /* 목록 읽기는 어느 기기에서든 받는다 (변경, 2026-11-27)
     * 변경 전 정책: GET 목록도 loopback 만 받아, 다른 기기(Tailscale)의 xita 웹에서 기획 모델 목록이 비었다.
     * 변경 후 정책: 읽기는 토큰 인증만 거치면 받는다 — 응답에 키 값이 없고 있는지만(set/missing) 실린다.
     *   추가·삭제·기본·대체·모델 갱신(쓰기)은 loopback 전용 그대로.
     * 변경 이유: 웹에서 기획 모델이 아무것도 안 나옴 (소유자 2026-11-27). usage.rs 의 비밀 없는 읽기와 같은 규칙.
     * 영향 범위: GET /v1/providers 만. 쓰기 경로의 local() 가드는 그대로. */
    match list_json(&st.home) {
        Ok(v) => Json(v),
        Err(e) => fail(e),
    }
}

async fn add(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(draft): Json<connect::Draft>,
) -> Json<Value> {
    if let Err(e) = local(&addr) {
        return e;
    }
    let cfg = match config::load(&layers(&st.home)) {
        Ok(c) => c,
        Err(e) => return fail(e.to_string()),
    };
    match connect::connect(&st.home, &cfg, &draft).await {
        Ok(c) => {
            // 고른 모델이 아직 없으면 방금 연결한 것을 기본으로 (CLI connect 가 바로 전환하는 것과 같다)
            if settings::load(&st.home).provider.is_none() {
                let _ = settings::update(&st.home, |s| {
                    s.provider = Some(c.id.clone());
                    s.model = Some(c.model.clone());
                });
            }
            Json(json!({"ok": true, "provider": c.id, "model": c.model, "lines": c.lines}))
        }
        Err(e) => fail(e),
    }
}

async fn remove(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
) -> Json<Value> {
    if let Err(e) = local(&addr) {
        return e;
    }
    match connect::disconnect(&st.home, &layers(&st.home), &id) {
        Ok(lines) => Json(json!({"ok": true, "lines": lines})),
        Err(e) => fail(e),
    }
}

/// 모델 목록을 다시 받는다. CLI·카탈로그 provider 는 설정의 목록 그대로
async fn models(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
) -> Json<Value> {
    if let Err(e) = local(&addr) {
        return e;
    }
    let cfg = match config::load(&layers(&st.home)) {
        Ok(c) => c,
        Err(e) => return fail(e.to_string()),
    };
    let Some(p) = cfg.providers.iter().find(|p| p.id == id) else { return fail(format!("unknown provider: {id}")) };
    if config::is_cli_api(&p.api) || p.catalog.is_some() {
        return Json(json!({"ok": true, "models": p.models}));
    }
    let key = p.api_key_env.as_deref().and_then(|env| secrets::lookup(&st.home, env)).map(|(k, _)| k);
    match remote_models::fetch(p, key.as_deref()).await {
        Ok(list) => {
            let _ = remote_models::save(&st.home, &id, &list);
            Json(json!({"ok": true, "models": list.iter().map(|m| m.id.clone()).collect::<Vec<_>>()}))
        }
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
struct DefaultReq {
    provider: String,
    model: String,
}

/// 새 세션 기본 모델 (settings provider·model) — `/models` 로 고르는 것과 같다
pub fn apply_default(home: &Path, provider: &str, model: &str) -> Result<(), String> {
    let cfg = config::load(&layers(home)).map_err(|e| e.to_string())?;
    let p = xita_harness::provider_section(&cfg, provider).map_err(|e| e.to_string())?;
    if !p.models.iter().any(|m| m == model) {
        return Err(format!("{provider} has no model {model}"));
    }
    settings::update(home, |s| {
        s.provider = Some(provider.to_string());
        s.model = Some(model.to_string());
    })
    .map(|_| ())
}

async fn set_default(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(r): Json<DefaultReq>,
) -> Json<Value> {
    if let Err(e) = local(&addr) {
        return e;
    }
    match apply_default(&st.home, &r.provider, &r.model) {
        Ok(()) => match list_json(&st.home) {
            Ok(v) => Json(v),
            Err(e) => fail(e),
        },
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
struct FallbackReq {
    /// `None` = config.toml 값으로 되돌리기, 빈 목록 = 끔
    chain: Option<Vec<String>>,
}

/*
 * 변경 전 정책: 모델 대체 순서는 config.toml `[fallback] chain` 과 `/fallback` 으로만 정했다.
 * 변경 후 정책: xita 데스크탑·xita 웹 설정이 `PUT /v1/providers/fallback {chain}` 으로 같은 settings.toml `fallback` 을 고친다.
 *   `chain: null` 은 config 값으로 되돌리고, 빈 목록은 끈다. 정의되지 않은 provider·형식이 틀린 항목은 받지 않고, 겹치면 하나만 남긴다.
 * 변경 이유: 대체 순서를 화면에서 지정하게 (소유자 요청 2026-11-02).
 * 영향 범위: 턴 단위 모델 대체와 기획 위저드의 대체 순서. 토큰 인증이 있으면 어느 기기에서든 변경 가능.
 */
pub fn apply_fallback(home: &Path, chain: Option<Vec<String>>) -> Result<(), String> {
    let cfg = config::load(&layers(home)).map_err(|e| e.to_string())?;
    let chain = match chain {
        None => None,
        Some(list) => {
            let mut out: Vec<String> = Vec::new();
            for e in list {
                let e = e.trim().to_string();
                match e.split_once('/') {
                    Some((p, m)) if !m.is_empty() && cfg.providers.iter().any(|s| s.id == p) => {}
                    Some((p, m)) if !m.is_empty() => return Err(format!("provider {p} is not defined")),
                    _ => return Err(format!("write it as provider/model: {e}")),
                }
                if !out.contains(&e) {
                    out.push(e);
                }
            }
            Some(out)
        }
    };
    settings::update(home, |s| s.fallback = chain).map(|_| ())
}

/* 모델 대체 순서 원격 변경 허용 (변경, 2026-12-21)
 * 변경 전 정책: PUT /v1/providers/fallback 도 loopback(local) 가드로 막혀 다른 기기(Tailscale)의 xita 웹에서 순서를 바꿀 수 없었다.
 * 변경 후 정책: 토큰 인증만 통과하면 어느 기기에서든 settings.toml 의 fallback 순서를 바꿀 수 있다(키·provider 정의는 건드리지 않는다).
 * 변경 이유: 원격 웹 설정에서 대체모델 순서를 조정할 때 `providers can only be managed from this machine` 오류가 뜨던 문제 해결.
 * 영향 범위: PUT /v1/providers/fallback 만. 키를 다루는 POST/DELETE /v1/providers·models·default 의 loopback 가드는 그대로.
 */
async fn set_fallback(State(st): State<Shared>, Json(r): Json<FallbackReq>) -> Json<Value> {
    match apply_fallback(&st.home, r.chain).and_then(|()| list_json(&st.home)) {
        Ok(v) => Json(v),
        Err(e) => fail(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> std::path::PathBuf {
        let h = std::env::temp_dir().join(format!("xita-prov-{}", xita_domain::store::uniq_suffix()));
        let _ = std::fs::remove_dir_all(&h);
        std::fs::create_dir_all(&h).unwrap();
        h
    }

    #[test]
    fn lists_providers_presets_and_default_without_keys() {
        let h = home();
        std::fs::write(
            h.join("config.toml"),
            "[[providers]]\nid = \"mine\"\nbase_url = \"http://127.0.0.1:9/v1\"\napi_key_env = \"XITA_TEST_NO_SUCH_KEY_ENV\"\nmodels = [\"a\", \"b\"]\ntimeout_secs = 5\n",
        )
        .unwrap();
        let v = list_json(&h).unwrap();
        let mine = v["providers"].as_array().unwrap().iter().find(|p| p["id"] == "mine").unwrap();
        assert_eq!(mine["key"], "missing");
        assert_eq!(mine["editable"], false, "config.toml 행은 지울 수 없다");
        assert_eq!(mine["models"], json!(["a", "b"]));
        assert!(v["presets"].as_array().unwrap().iter().any(|p| p["id"] == "zai" && p["key"] == "required"));
        assert_eq!(v["default"]["provider"], "");
        apply_default(&h, "mine", "b").unwrap();
        let v = list_json(&h).unwrap();
        assert_eq!(v["default"], json!({"provider": "mine", "model": "b"}));
        assert!(apply_default(&h, "mine", "zzz").is_err());
        assert!(apply_default(&h, "nope", "a").is_err());
        assert!(!v.to_string().contains("XITA_TEST_NO_SUCH_KEY_ENV\":"), "키 값 자리는 없다");
        let _ = std::fs::remove_dir_all(&h);
    }

    #[test]
    fn fallback_order_is_validated_and_listed() {
        let h = home();
        std::fs::write(
            h.join("config.toml"),
            "[[providers]]\nid = \"mine\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"a\", \"b\"]\ntimeout_secs = 5\n",
        )
        .unwrap();
        assert_eq!(list_json(&h).unwrap()["fallback"], json!({"chain": [], "custom": false}));
        apply_fallback(&h, Some(vec!["mine/b".into(), "mine/a".into(), "mine/b".into()])).unwrap();
        assert_eq!(list_json(&h).unwrap()["fallback"], json!({"chain": ["mine/b", "mine/a"], "custom": true}));
        assert!(apply_fallback(&h, Some(vec!["nope/a".into()])).is_err());
        assert!(apply_fallback(&h, Some(vec!["mine".into()])).is_err());
        assert_eq!(list_json(&h).unwrap()["fallback"]["chain"], json!(["mine/b", "mine/a"]), "실패하면 그대로");
        apply_fallback(&h, Some(vec![])).unwrap();
        assert_eq!(list_json(&h).unwrap()["fallback"], json!({"chain": [], "custom": true}));
        apply_fallback(&h, None).unwrap();
        assert_eq!(list_json(&h).unwrap()["fallback"]["custom"], false);
        let _ = std::fs::remove_dir_all(&h);
    }
}
