//! HTTP provider 의 모델 목록 (`GET {base_url}/models`). OpenCode 무료 카탈로그는 [`crate::opencode_free`].
//!
//! `/models refresh`(또는 `xita models --remote`)로 받아 `$XITA_HOME/cache/models/<provider>.json` 에 두고,
//! 설정을 읽을 때 설정 목록 뒤에 붙인다. CLI provider(claude-cli·opencode-cli)는 목록 API 가 없어 건너뛴다 —
//! agy-cli 는 CLI provider 지만 `agy models` 로 목록을 준다. claude-cli 에는 models.dev·내장 Claude 목록
//! ([`crate::model_limits::claude_models`])을 같은 방식으로 붙인다.
//! 목록에 컨텍스트 크기(`max_input_tokens`·`context_length`·`context_window`)가 있으면 창 크기로도 쓴다.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{self, Config, ProviderSection};

fn path(home: &Path, id: &str) -> PathBuf {
    home.join("cache").join("models").join(format!("{id}.json"))
}

/// 설정 목록만 쓰는 provider 가 아니면 목록을 받는다. agy-cli 는 CLI provider 지만 `agy models` 로 목록을 준다.
fn listable(p: &ProviderSection) -> bool {
    (p.api == "agy-cli" || !config::is_cli_api(&p.api)) && p.catalog.is_none()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    /// provider 가 알려준 입력 한도 (모르면 없음)
    #[serde(default)]
    pub context: Option<u64>,
}

/// 받아 둔 목록 (예전 형식인 id 배열도 읽는다)
pub fn cached(home: &Path, id: &str) -> Vec<Model> {
    let Ok(text) = std::fs::read_to_string(path(home, id)) else { return vec![] };
    serde_json::from_str::<Vec<Model>>(&text)
        .or_else(|_| {
            serde_json::from_str::<Vec<String>>(&text)
                .map(|ids| ids.into_iter().map(|id| Model { id, context: None }).collect())
        })
        .unwrap_or_default()
}

/*
 * 변경 전 정책: 실행 중에 바뀌는 모델 목록은 OpenCode 무료 카탈로그뿐이었고, 다른 provider 는 설정 파일 목록만 썼다.
 *   (`xita models --remote` 는 원격 목록을 화면에만 보여 주고 버렸다)
 * 변경 후 정책: HTTP provider 도 `/models refresh` 로 받은 목록을 캐시에 두고, 설정 목록 뒤에 (중복 없이) 붙인다.
 *   설정 목록이 앞이라 기본 모델(`models[0]`)과 순서는 그대로다.
 * 변경 이유: provider 쪽에 모델이 추가돼도 설정을 고치지 않고 `/models` 목록·자동완성에서 고를 수 있게.
 *   목록이 컨텍스트 크기를 알려 주면 설정에 창 크기가 없는 모델의 `context_windows` 로 쓴다 (설정 값이 우선).
 * 영향 범위: 캐시가 있는 HTTP provider 의 `models`·`context_windows` (목록 표시·자동완성·자동 압축 기준·
 *   `/models` 의 "설정 목록에 없는 모델" 안내). 캐시가 없으면 전과 같다.
 */
pub fn apply(cfg: &mut Config, home: &Path) {
    /* 연결 때 쓴 agy 설정을 읽을 때 정규화 (새, 2026-12-06)
     * 변경 전 정책: 연결 때 저장된 provider 블록을 그대로 썼다 — 강도 접미사가 붙은 옛 슬러그와 200K 임시 창이
     *   사용자 설정에 남아 새 규약(가족 슬러그·1M 실측 창)이 화면에 안 떴다.
     * 변경 후 정책: api 가 agy-cli 인 provider 는 모델 목록에서 강도 접미사를 떼고 중복을 없애고,
     *   창 크기가 옛 connect 가 박아 둔 임시값 200000 이면 실측 기본 1,000,000 으로 올린다.
     * 변경 이유: 사용자 설정 파일을 고치지 않고도 새 모델·창 규약이 적용되게 (소유자 제보 2026-12-06:
     *   "여전히 200k 로 보인다, 모델에 슬러그 다 붙어있다").
     * 영향 범위: agy-cli provider 의 /models 목록·창 표시·압축 기준. 설정 파일은 고치지 않는다(다른 세션의
     *   옛 슬러그로 고른 모델도 호출 때 접미사를 떼므로 계속 동작한다). */
    for p in cfg.providers.iter_mut().filter(|p| p.api == "agy-cli") {
        let mut models: Vec<String> = Vec::new();
        for m in &p.models {
            let (family, _) = xita_llm::agy_cli::split_effort(m);
            let family = family.to_string();
            if !models.contains(&family) {
                models.push(family);
            }
        }
        p.models = models;
        if p.context_window == 200_000 {
            p.context_window = 1_000_000;
        }
    }
    for p in cfg.providers.iter_mut().filter(|p| listable(p)) {
        // 지난번에 붙인 것부터 걷어 낸다 (다시 받은 목록에서 빠진 모델이 남지 않게)
        let (models, windows) = std::mem::take(&mut p.remote);
        p.models.retain(|m| !models.contains(m));
        for m in windows {
            p.context_windows.remove(&m);
        }
        for m in cached(home, &p.id) {
            if let Some(n) = m.context
                && !p.context_windows.contains_key(&m.id)
            {
                p.context_windows.insert(m.id.clone(), n);
                p.remote.1.push(m.id.clone());
            }
            if !p.models.contains(&m.id) {
                p.models.push(m.id.clone());
                p.remote.0.push(m.id);
            }
        }
    }
    // Claude 구독(claude-cli)은 목록 API 가 없다 — models.dev·내장 Claude 목록을 설정 목록 뒤에 붙인다 (model_limits::claude_models 주석)
    if cfg.providers.iter().any(|p| p.api == "claude-cli") {
        let claude = crate::model_limits::claude_models(home);
        for p in cfg.providers.iter_mut().filter(|p| p.api == "claude-cli") {
            let (models, _) = std::mem::take(&mut p.remote);
            p.models.retain(|m| !models.contains(m));
            for m in &claude {
                if !p.models.contains(m) {
                    p.models.push(m.clone());
                    p.remote.0.push(m.clone());
                }
            }
        }
    }
    // 모델별 최대 컨텍스트로 올리고(models.dev), /context-window 로 정한 창 크기가 마지막에 덮는다 (다시 받을 때마다 다시 덮는다)
    crate::model_limits::apply(cfg, home);
    crate::settings::apply(cfg, home);
}

/// 모든 HTTP provider 의 목록을 다시 받아 캐시에 쓴다. provider 마다 결과 한 줄.
pub async fn refresh(cfg: &Config, home: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    for p in cfg.providers.iter().filter(|p| listable(p)) {
        if let Some(env) = p.api_key_env.as_deref().filter(|e| crate::secrets::api_key(e).is_none()) {
            lines.push(crate::tr!("{}: 키 없음({env}), 건너뜀", "{}: no key ({env}), skipped", p.id));
            continue;
        }
        let key = p.api_key_env.as_deref().and_then(crate::secrets::api_key);
        match fetch(p, key.as_deref()).await {
            Ok(models) => {
                let saved = save(home, &p.id, &models);
                let added = models.iter().filter(|m| !p.models.contains(&m.id)).count();
                lines.push(match saved {
                    Ok(()) => {
                        crate::tr!("{}: {}개 (새로 {added}개)", "{}: {} models ({added} new)", p.id, models.len())
                    }
                    Err(e) => crate::tr!("! {}: 받았지만 저장 실패: {e}", "! {}: fetched but saving failed: {e}", p.id),
                });
            }
            Err(e) => lines.push(format!("! {}: {e}", p.id)),
        }
    }
    lines
}

/*
 * 이보다 오래된 목록만 뒤에서 다시 받는다.
 * 변경 전 정책: 12시간 — provider 쪽 모델·창 변경이 반나절 넘게 따라가지 못했다 (소유자 제보 2026-12-07:
 *   litellm 서버가 262144로 바뀌었는데 캐시는 131072 그대로).
 * 변경 후 정책: 1시간 — 10분 주기 갱신 루프와 함께 provider 변경이 최대 1시간(+최대 10분) 안에 따라간다.
 * 변경 이유: 소유자 결정 2026-12-07 ("1시간으로 줄여놔").
 * 영향 범위: listable provider 캐시 갱신 주기만. 새로 받기 전까지는 마지막 캐시를 쓴다.
 */
pub const STALE_SECS: u64 = 60 * 60;

/*
 * 변경 전 정책: HTTP provider 목록은 `/models refresh`(또는 `xita models --remote`)를 직접 쳐야만 다시 받았다.
 * 변경 후 정책: CLI·데몬이 뒤에서 이 함수를 불러, 받은 지 STALE_SECS 가 지났거나 아직 없는 목록만 다시 받는다.
 *   키가 없거나 실패하면 조용히 건너뛰고 마지막 캐시를 쓴다. 화면에는 아무것도 띄우지 않는다.
 * 변경 이유: provider 쪽에 모델이 추가돼도 직접 refresh 하기 전까지 목록에 안 나왔다.
 * 영향 범위: listable provider 의 `cache/models/<id>.json`. 붙이는 건 호출한 쪽이 `apply` 로 한다.
 */
pub async fn refresh_stale(cfg: &Config, home: &Path) {
    let stale = |id: &str| {
        std::fs::metadata(path(home, id))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_none_or(|age| age.as_secs() >= STALE_SECS)
    };
    for p in cfg.providers.iter().filter(|p| listable(p) && stale(&p.id)) {
        let key = match p.api_key_env.as_deref() {
            Some(env) => match crate::secrets::api_key(env) {
                Some(k) => Some(k),
                None => continue,
            },
            None => None,
        };
        if let Ok(models) = fetch(p, key.as_deref()).await {
            let _ = save(home, &p.id, &models);
        }
    }
}

/// 받은 목록을 캐시에 쓴다
pub fn save(home: &Path, id: &str, models: &[Model]) -> std::io::Result<()> {
    let file = path(home, id);
    if let Some(d) = file.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(&file, serde_json::to_string(models).unwrap_or_default())
}

/// 캐시를 지운다 (provider 연결을 끊을 때)
pub fn forget(home: &Path, id: &str) {
    let _ = std::fs::remove_file(path(home, id));
}

/// 목록을 받는다. agy-cli 는 `agy models` (CLI), 그 밖은 `GET /models`.
pub async fn fetch(p: &ProviderSection, key: Option<&str>) -> Result<Vec<Model>, String> {
    if p.api == "agy-cli" {
        let command = p.command.clone().unwrap_or_else(|| "agy".into());
        return xita_llm::agy_cli::list_models(&command)
            .await
            .map(|ids| ids.into_iter().map(|(id, context)| Model { id, context }).collect());
    }
    let url = if p.api == "anthropic-messages" {
        format!("{}/v1/models", p.base_url)
    } else {
        format!("{}/models", p.base_url)
    };
    let client = reqwest::Client::builder().timeout(Duration::from_secs(15)).build().map_err(|e| e.to_string())?;
    let mut req = client.get(&url);
    if let Some(key) = key {
        req = req.bearer_auth(key).header("x-api-key", key).header("anthropic-version", "2023-06-01");
    }
    let r = req.send().await.map_err(|e| e.to_string())?;
    if !r.status().is_success() {
        return Err(format!("HTTP {}", r.status()));
    }
    let v: Value = r.json().await.map_err(|e| e.to_string())?;
    parse(&v)
}

/// 이름으로 보아 채팅 모델이 아닌 것 (목록 API 가 종류를 알려 주지 않는 provider 용)
const NON_CHAT: &[&str] =
    &["image", "video", "audio", "-asr", "tts", "t2v", "i2v", "embed", "rerank", "realtime", "wan2", "wan3"];

/*
 * 변경 전 정책: provider 가 돌려준 목록을 모두 모델로 붙였다.
 * 변경 후 정책: 일부 항목에만 컨텍스트 크기가 있으면(LiteLLM: 채팅 모델만 `max_input_tokens`) 크기 없는 항목을 빼고,
 *   이름에 이미지·영상·음성·임베딩 표시(`NON_CHAT`)가 있는 항목도 뺀다. 설정 파일에 적은 모델은 이 규칙과 상관없이 남는다.
 * 변경 이유: 채팅 에이전트가 고를 수 없는 모델이 /models 선택기를 채우지 않게.
 * 영향 범위: `/models refresh` 로 받는 HTTP provider 목록 (`{"data": [{"id": ...}]}`, OpenAI·Anthropic 형식).
 *   이름 규칙에 걸린 채팅 모델은 설정에 적으면 쓸 수 있다.
 */
fn parse(v: &Value) -> Result<Vec<Model>, String> {
    let data = v["data"].as_array().ok_or("response has no model list (data)")?;
    let models: Vec<Model> = data
        .iter()
        .filter_map(|m| {
            let id = m["id"].as_str().filter(|s| !s.is_empty())?.to_string();
            let lower = id.to_lowercase();
            if NON_CHAT.iter().any(|k| lower.contains(k)) {
                return None;
            }
            let context = ["max_input_tokens", "context_length", "context_window"]
                .iter()
                .find_map(|k| m[*k].as_u64())
                .filter(|n| *n > 0);
            Some(Model { id, context })
        })
        .collect();
    if models.iter().any(|m| m.context.is_some()) {
        return Ok(models.into_iter().filter(|m| m.context.is_some()).collect());
    }
    Ok(models)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_list_and_appends_after_configured() {
        let ids = |v: Vec<Model>| v.into_iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(ids(parse(&json!({"data": [{"id": "a"}, {"id": ""}, {"id": "b"}]})).unwrap()), vec!["a", "b"]);
        assert!(parse(&json!({"models": []})).is_err());
        let litellm = parse(&json!({"data": [
            {"id": "chat", "max_input_tokens": 262144},
            {"id": "image-edit"},
        ]}))
        .unwrap();
        assert_eq!(
            litellm,
            vec![Model { id: "chat".into(), context: Some(262144) }],
            "크기 없는 항목은 채팅 모델이 아님"
        );
        let named = parse(&json!({"data": [
            {"id": "qwen3.7-max"}, {"id": "wan3.0-video"}, {"id": "qwen-audio-3.0-asr-flash"}, {"id": "qwen-image-3.0-pro"},
        ]}))
        .unwrap();
        assert_eq!(ids(named), vec!["qwen3.7-max"], "이름으로 채팅이 아닌 모델을 뺀다");

        let home = config::test_home("remote-models");
        let layers = config::Layers { home: home.clone(), profile: None, patches: vec![] };
        let base = config::load(&layers).unwrap();
        let lite = base.providers.iter().find(|p| p.id == "lite").unwrap().models.clone();
        let cli = base.providers.iter().find(|p| config::is_cli_api(&p.api)).unwrap();
        let (cli_id, cli_models) = (cli.id.clone(), cli.models.clone());
        std::fs::create_dir_all(home.join("cache/models")).unwrap();
        let fresh =
            [Model { id: "new-1".into(), context: Some(77_000) }, Model { id: lite[0].clone(), context: Some(1) }];
        std::fs::write(path(&home, "lite"), serde_json::to_string(&fresh).unwrap()).unwrap();
        std::fs::write(path(&home, &cli_id), r#"["nope"]"#).unwrap();
        let cfg = config::load(&layers).unwrap();
        let got = &cfg.providers.iter().find(|p| p.id == "lite").unwrap().models;
        assert_eq!(got[..lite.len()], lite[..], "설정 목록이 앞");
        assert_eq!(got[lite.len()..], ["new-1".to_string()], "새 모델만 뒤에, 중복 없이");
        let litep = cfg.providers.iter().find(|p| p.id == "lite").unwrap();
        assert_eq!(litep.window_for("new-1"), 77_000, "목록의 크기를 창으로");

        // 다시 받은 목록에서 빠진 모델은 사라지고, 설정 모델은 남는다
        let mut cfg = cfg;
        std::fs::write(path(&home, "lite"), r#"[{"id":"new-2"}]"#).unwrap();
        apply(&mut cfg, &home);
        let litep = cfg.providers.iter().find(|p| p.id == "lite").unwrap();
        assert_eq!(litep.models[lite.len()..], ["new-2".to_string()]);
        assert_eq!(litep.models[..lite.len()], lite[..]);
        assert_eq!(litep.window_for("new-1"), litep.context_window, "걷어 낸 모델의 창도 지운다");
        assert_eq!(
            litep.window_for(&lite[0]),
            base.providers.iter().find(|p| p.id == "lite").unwrap().window_for(&lite[0])
        );
        assert_eq!(cfg.providers.iter().find(|p| p.id == cli_id).unwrap().models, cli_models, "CLI provider 는 그대로");
    }

    #[test]
    fn normalizes_legacy_agy_provider_blocks_on_load() {
        // 연결 때 쓴 옛 블록: 강도 접미사가 붙은 슬러그 + 200K 임시 창 (소유자 providers.toml 실측 2026-12-06)
        let home = config::test_home("remote-models-agy");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("providers.toml"),
            r#"[[providers]]
api = "agy-cli"
context_window = 200000
id = "gemini-sub"
models = ["gemini-4-neon-high", "gemini-4-neon-medium", "gemini-4-carbon-high", "gemini-pro-orchestrator"]
timeout_secs = 600
"#,
        )
        .unwrap();
        let layers = config::Layers { home: home.clone(), profile: None, patches: vec![] };
        let cfg = config::load(&layers).unwrap();
        let p = cfg.providers.iter().find(|p| p.id == "gemini-sub").unwrap();
        assert_eq!(
            p.models,
            ["gemini-4-neon".to_string(), "gemini-4-carbon".to_string(), "gemini-pro-orchestrator".to_string()],
            "강도 접미사를 떼고 가족으로 모은다: {:?}",
            p.models
        );
        assert_eq!(p.context_window, 1_000_000, "옛 임시 창은 실측 기본으로 올라간다");
        let _ = std::fs::remove_dir_all(&home);
    }
}
