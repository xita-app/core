//! provider 연결 (`/connect`·`/logout`): 종류 고르기 → 이름 → 주소 → 키 → `/models` 로 확인 → 저장 → 전환.
//!
//! - 연결할 때마다 이름이 다른 프로필(`[[providers]]` 행)이 하나씩 늘어난다. 같은 종류를 여러 번
//!   연결해도 된다 (LiteLLM 서버 둘, custom 주소 여럿). 이미 있는 프로필 이름은 덮지 않고 거절한다.
//! - 행은 `$XITA_HOME/providers.toml` 에 쓴다. 손으로 쓴 `config.toml` 은 건드리지 않는다.
//!   내장 provider 는 없다. 프리셋의 첫 프로필은 프리셋 id(`zai` 등)를 이름으로 쓴다.
//! - 키는 `auth.toml`(0600)에 `api_key_env` 이름으로 넣는다. 이름은 템플릿 행과 같은 id 면 그 행의 이름(`ZAI_API_KEY`),
//!   새 id 면 `<ID>_API_KEY`.
//! - 프리셋이 템플릿 행(`config::PRESET_ROWS`)을 바탕으로 하면 그 행의 설정(창 크기·thinking 방식 등)을 그대로 가져간다.
//! - CLI 프리셋(Claude 구독·OpenCode 무료)은 주소·키 없이 이름만 받아 행을 쓴다.

use std::path::Path;

use serde::{Deserialize, Serialize};
use toml::{Table, Value};

use crate::config::{self, PRESET_ROWS, ProviderSection};
use crate::remote_models;

/// 연결한 provider 를 두는 설정 층
pub const FILE: &str = "providers.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyNeed {
    Required,
    Optional,
    None,
}

#[derive(Debug, Clone, Copy)]
pub struct Preset {
    pub id: &'static str,
    pub name: &'static str,
    /// 설정을 물려받을 기본 provider 행
    pub base: Option<&'static str>,
    /// 빈 문자열이면 연결할 때 고른다 (custom)
    pub api: &'static str,
    /// 빈 문자열이면 연결할 때 적는다 (custom)
    pub base_url: &'static str,
    pub key: KeyNeed,
    /// 키를 받는 곳 안내
    pub key_hint: &'static str,
}

pub const PRESETS: &[Preset] = &[
    Preset {
        id: "litellm",
        name: "LiteLLM",
        base: None,
        api: "openai-chat",
        base_url: "http://localhost:4000/v1",
        key: KeyNeed::Optional,
        key_hint: "LiteLLM master/virtual key (Enter to skip)",
    },
    /* Ollama 키 (2026-12-10)
     * 변경 전 정책: 로컬 서버만 생각해 키가 필요 없는 프리셋(KeyNeed::None)이라, xita cli·웹·데스크탑 연결 화면에 키 칸이 없었다.
     * 변경 후 정책: 키는 선택(Optional)이다. 로컬은 비워 두고, Ollama Cloud(주소 https://ollama.com/v1)·인증을 건 원격 서버는
     *   키를 넣는다. 넣으면 `OLLAMA_API_KEY`(첫 프로필 기준, 이름이 다르면 `<ID>_API_KEY`)로 auth.toml 에 저장하고 Bearer 로 보낸다.
     * 변경 이유: Ollama Cloud API 키를 넣을 곳이 없었다 (소유자 2026-12-10).
     * 영향 범위: Ollama 프리셋의 연결 흐름(키 칸·안내 글). 키 없이 연결하면 전과 같이 api_key_env 없는 행을 쓴다. */
    Preset {
        id: "ollama",
        name: "Ollama",
        base: Some("ollama"),
        api: "openai-chat",
        base_url: "http://127.0.0.1:11434/v1",
        key: KeyNeed::Optional,
        key_hint: "Ollama Cloud: base URL https://ollama.com/v1, key from https://ollama.com/settings/keys (local: Enter to skip)",
    },
    Preset {
        id: "zai",
        name: "Z.ai Coding Plan",
        base: Some("zai"),
        api: "openai-chat",
        base_url: "https://api.z.ai/api/coding/paas/v4",
        key: KeyNeed::Required,
        key_hint: "https://z.ai/manage-apikey/apikey-list (Personal Coding Plan tab — Standard-tab keys fail with 1113)",
    },
    Preset {
        id: "alibaba",
        name: "Alibaba Token Plan",
        base: Some("alibaba"),
        api: "openai-chat",
        base_url: "https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1",
        key: KeyNeed::Required,
        key_hint: "Alibaba Cloud Model Studio → Token Plan API key",
    },
    Preset {
        id: "claude",
        name: "Anthropic API",
        base: Some("claude"),
        api: "anthropic-messages",
        base_url: "https://api.anthropic.com",
        key: KeyNeed::Required,
        key_hint: "https://console.anthropic.com/settings/keys",
    },
    Preset {
        id: "claude-sub",
        name: "Claude subscription (Claude Code login)",
        base: Some("claude-sub"),
        api: "claude-cli",
        base_url: "",
        key: KeyNeed::None,
        key_hint: "",
    },
    Preset {
        id: "gemini-sub",
        name: "Gemini subscription (Antigravity CLI login)",
        base: Some("gemini-sub"),
        api: "agy-cli",
        base_url: "",
        key: KeyNeed::None,
        key_hint: "",
    },
    Preset {
        id: "opencode-free",
        name: "OpenCode Zen free models",
        base: Some("opencode-free"),
        api: "opencode-cli",
        base_url: "",
        key: KeyNeed::None,
        key_hint: "",
    },
    Preset {
        id: "openai",
        name: "OpenAI",
        base: None,
        api: "openai-responses",
        base_url: "https://api.openai.com/v1",
        key: KeyNeed::Required,
        key_hint: "https://platform.openai.com/api-keys",
    },
    Preset {
        id: "openrouter",
        name: "OpenRouter",
        base: None,
        api: "openai-chat",
        base_url: "https://openrouter.ai/api/v1",
        key: KeyNeed::Required,
        key_hint: "https://openrouter.ai/keys",
    },
    Preset {
        id: "gemini",
        name: "Google Gemini",
        base: None,
        api: "openai-chat",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        key: KeyNeed::Required,
        key_hint: "https://aistudio.google.com/apikey",
    },
    Preset {
        id: "deepseek",
        name: "DeepSeek",
        base: None,
        api: "openai-chat",
        base_url: "https://api.deepseek.com",
        key: KeyNeed::Required,
        key_hint: "https://platform.deepseek.com/api_keys",
    },
    Preset {
        id: "exaone",
        name: "LG EXAONE API",
        base: Some("exaone"),
        api: "openai-chat",
        base_url: "https://api.exaone.ai/v1",
        key: KeyNeed::Required,
        key_hint: "EXAONE API Platform (docs.exaone.ai) → API Key 발급",
    },
    Preset {
        id: "xai",
        name: "xAI (Grok)",
        base: None,
        api: "openai-chat",
        base_url: "https://api.x.ai/v1",
        key: KeyNeed::Required,
        key_hint: "https://console.x.ai",
    },
    Preset {
        id: "mistral",
        name: "Mistral",
        base: None,
        api: "openai-chat",
        base_url: "https://api.mistral.ai/v1",
        key: KeyNeed::Required,
        key_hint: "https://console.mistral.ai/api-keys",
    },
    Preset {
        id: "groq",
        name: "Groq",
        base: None,
        api: "openai-chat",
        base_url: "https://api.groq.com/openai/v1",
        key: KeyNeed::Required,
        key_hint: "https://console.groq.com/keys",
    },
    Preset {
        id: "moonshot",
        name: "Moonshot (Kimi)",
        base: None,
        api: "openai-chat",
        base_url: "https://api.moonshot.ai/v1",
        key: KeyNeed::Required,
        key_hint: "https://platform.moonshot.ai/console/api-keys",
    },
    Preset {
        id: "minimax",
        name: "MiniMax",
        base: None,
        api: "anthropic-messages",
        base_url: "https://api.minimax.io/anthropic",
        key: KeyNeed::Required,
        key_hint: "https://platform.minimax.io",
    },
    Preset {
        id: "together",
        name: "Together AI",
        base: None,
        api: "openai-chat",
        base_url: "https://api.together.xyz/v1",
        key: KeyNeed::Required,
        key_hint: "https://api.together.ai/settings/api-keys",
    },
    Preset {
        id: "fireworks",
        name: "Fireworks AI",
        base: None,
        api: "openai-chat",
        base_url: "https://api.fireworks.ai/inference/v1",
        key: KeyNeed::Required,
        key_hint: "https://fireworks.ai/account/api-keys",
    },
    Preset {
        id: "cerebras",
        name: "Cerebras",
        base: None,
        api: "openai-chat",
        base_url: "https://api.cerebras.ai/v1",
        key: KeyNeed::Required,
        key_hint: "https://cloud.cerebras.ai",
    },
    Preset {
        id: "lmstudio",
        name: "LM Studio",
        base: None,
        api: "openai-chat",
        base_url: "http://localhost:1234/v1",
        key: KeyNeed::None,
        key_hint: "",
    },
    Preset {
        id: "vllm",
        name: "vLLM",
        base: None,
        api: "openai-chat",
        base_url: "http://localhost:8000/v1",
        key: KeyNeed::Optional,
        key_hint: "--api-key of vllm serve (Enter to skip)",
    },
    Preset {
        id: "custom",
        name: "Custom (OpenAI / Anthropic compatible)",
        base: None,
        api: "",
        base_url: "",
        key: KeyNeed::Optional,
        key_hint: "Enter to skip for local servers",
    },
];

/// custom 에서 고르는 wire 형식
pub const APIS: &[(&str, &str)] = &[
    ("openai-chat", "OpenAI Chat Completions ({base}/chat/completions)"),
    ("openai-responses", "OpenAI Responses ({base}/responses)"),
    ("anthropic-messages", "Anthropic Messages ({base}/v1/messages)"),
];

pub fn preset(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.id == id)
}

/// 화면에서 모은 연결 정보. `key` 가 없으면 이미 저장된 키(또는 키 없음)로 연결한다.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Draft {
    pub preset: String,
    pub id: String,
    pub api: String,
    pub base_url: String,
    #[serde(default)]
    pub key: Option<String>,
}

/// 연결 결과
#[derive(Debug, Clone)]
pub struct Connected {
    pub id: String,
    pub model: String,
    pub lines: Vec<String>,
}

/*
 * 변경 전 정책: 같은 이름으로 연결하면 그 행(연결해 둔 프로필이든 기본 provider 든)을 덮었다.
 * 변경 후 정책: 연결은 늘 새 프로필을 만든다. 이미 연결한 프로필 이름이면 거절한다.
 *   기본·config.toml provider 이름은 그 프리셋의 빈 자리(예: Z.ai 프리셋 → `zai`)일 때만 쓸 수 있고, 다른 이름은 거절.
 *   CLI provider(claude-sub 등)는 늘 거절.
 * 변경 이유: 같은 종류를 여러 프로필로 계속 추가하게 하고, 실수로 다른 프로필을 덮지 않게.
 * 영향 범위: `/connect`·`xita connect`·`xita auth set`(이름 없음). 바꾸려면 `/disconnect` 후 다시 연결.
 */
pub fn check_id(home: &Path, cfg: &config::Config, preset: &Preset, id: &str) -> Result<(), String> {
    check_name(id)?;
    if profiles(home).iter().any(|(p, _)| p == id) {
        return Err(format!("profile {id} already exists (choose another name, or /disconnect {id} first)"));
    }
    match cfg.providers.iter().find(|p| p.id == id) {
        Some(p) if config::is_cli_api(&p.api) => Err(format!("{id} is a CLI provider and can't be replaced")),
        Some(_) if preset.base != Some(id) => Err(format!("{id} is already a provider name")),
        _ => Ok(()),
    }
}

/// 프리셋의 기본 프로필 이름: 비어 있으면 프리셋 id, 아니면 `id-2`, `id-3` …
/// `taken` 은 지금 있는 provider id 전부, `connected` 는 그중 연결로 만든 것.
pub fn default_name(preset: &Preset, taken: &[String], connected: &[String]) -> String {
    let free = |c: &str| !taken.iter().any(|t| t == c);
    let base_slot = preset.base == Some(preset.id) && !connected.iter().any(|t| t == preset.id);
    if base_slot || free(preset.id) {
        return preset.id.to_string();
    }
    (2..).map(|n| format!("{}-{n}", preset.id)).find(|c| free(c)).unwrap_or_default()
}

/// 이름 모양만 본다 (화면에서 바로 알려 줄 때)
pub fn check_name(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > 40 {
        return Err("name must be 1-40 characters".into());
    }
    if !id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.')) {
        return Err("use lowercase letters, digits, - _ . only".into());
    }
    Ok(())
}

pub fn check_url(url: &str) -> Result<String, String> {
    let url = url.trim().trim_end_matches('/');
    if !(url.starts_with("http://") || url.starts_with("https://")) || url.len() <= "https://".len() {
        return Err("base URL must start with http:// or https://".into());
    }
    Ok(url.to_string())
}

/// 새 id 의 키 이름: `my-vllm` → `MY_VLLM_API_KEY`
pub fn key_env(id: &str) -> String {
    let up: String = id.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    format!("{up}_API_KEY")
}

fn default_row(id: &str) -> Option<Table> {
    let t: Table = PRESET_ROWS.parse().ok()?;
    t.get("providers")?.as_array()?.iter().filter_map(|r| r.as_table()).find(|r| r["id"].as_str() == Some(id)).cloned()
}

/*
 * 변경 전 정책: provider 는 config.toml 을 손으로 고쳐야 추가할 수 있었고, 키는 `xita auth set` 으로 따로 넣었다.
 * 변경 후 정책: `/connect`(TUI)·`xita connect` 로 고른 프리셋·이름·주소·키를 `GET /models` 로 확인한 뒤
 *   providers.toml 에 행을 쓰고 키를 auth.toml 에 넣는다. 키가 거절되면(401·403) 아무것도 쓰지 않는다.
 *   목록을 못 받아도 프리셋에 기본 모델이 있으면 경고만 하고 저장한다. 기본 모델도 없으면 저장하지 않는다.
 * 변경 이유: 대화 중에 provider 프로필을 추가·전환하게.
 * 영향 범위: providers.toml·auth.toml·모델 캐시(`cache/models/<id>.json`). 같은 id 의 기본·config.toml 행을 덮는다.
 */
pub async fn connect(home: &Path, cfg: &config::Config, d: &Draft) -> Result<Connected, String> {
    let preset = preset(&d.preset).ok_or_else(|| format!("unknown preset: {}", d.preset))?;
    let id = d.id.trim().to_string();
    check_id(home, cfg, preset, &id)?;
    if config::is_cli_api(preset.api) {
        return connect_cli(home, preset, id);
    }
    let base_url = check_url(&d.base_url)?;
    let api = if preset.api.is_empty() { d.api.as_str() } else { preset.api };
    if !APIS.iter().any(|(a, _)| *a == api) {
        return Err(format!("unknown api: {api}"));
    }

    let mut row = preset.base.and_then(default_row).unwrap_or_else(|| {
        let mut t = Table::new();
        t.insert("timeout_secs".into(), Value::Integer(if api == "anthropic-messages" { 600 } else { 180 }));
        t
    });
    let base_models: Vec<String> = row
        .get("models")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|m| m.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    row.insert("id".into(), Value::String(id.clone()));
    row.insert("preset".into(), Value::String(preset.id.into()));
    row.insert("api".into(), Value::String(api.into()));
    row.insert("base_url".into(), Value::String(base_url.clone()));

    // 키 이름: 기본 행과 같은 id 면 그 이름 그대로 (환경변수·이미 넣은 키가 계속 맞게)
    let env = match row.get("api_key_env").and_then(|v| v.as_str()) {
        Some(e) if preset.base == Some(id.as_str()) => e.to_string(),
        _ => key_env(&id),
    };
    // 확인 요청도 저장할 값과 같게: 붙여넣기 표시가 섞인 키는 헤더에 못 넣어 "builder error" 로 실패한다
    let new_key = d.key.as_deref().map(crate::secrets::clean).filter(|k| !k.is_empty());
    let key = new_key.clone().or_else(|| crate::secrets::lookup(home, &env).map(|(v, _)| v));
    match (&key, preset.key) {
        (None, KeyNeed::Required) => return Err(format!("API key is required ({})", preset.key_hint)),
        (None, _) => {
            row.remove("api_key_env");
        }
        (Some(_), _) => {
            row.insert("api_key_env".into(), Value::String(env.clone()));
        }
    }

    let mut probe_row = row.clone();
    probe_row.insert("models".into(), Value::Array(vec![Value::String("_".into())]));
    let probe: ProviderSection = Value::Table(probe_row).try_into().map_err(|e: toml::de::Error| e.to_string())?;
    let mut lines = Vec::new();
    let listed = match remote_models::fetch(&probe, key.as_deref()).await {
        Ok(m) => m,
        Err(e) if e.starts_with("HTTP 401") || e.starts_with("HTTP 403") => {
            return Err(format!("API key was rejected ({e})"));
        }
        Err(e) if !base_models.is_empty() => {
            lines.push(format!("! connected, but model list failed: {e} (using preset models)"));
            vec![]
        }
        Err(e) => return Err(format!("could not reach {base_url}: {e}")),
    };
    let models = if base_models.is_empty() { listed.iter().map(|m| m.id.clone()).collect() } else { base_models };
    let Some(model) = models.first().cloned() else {
        return Err(format!("{base_url} returned no chat models"));
    };
    row.insert("models".into(), Value::Array(models.iter().cloned().map(Value::String).collect()));

    if let Some(k) = &new_key {
        crate::secrets::store(home, &env, Some(k)).map_err(|e| format!("saving key: {e}"))?;
    }
    write_row(home, row).map_err(|e| format!("saving {FILE}: {e}"))?;
    if !listed.is_empty() {
        let _ = remote_models::save(home, &id, &listed);
    }
    lines.insert(
        0,
        format!(
            "connected {id} ({}) · {} models{}",
            preset.name,
            models.len().max(listed.len()),
            if new_key.is_some() { format!(" · key saved as {env}") } else { String::new() }
        ),
    );
    Ok(Connected { id, model, lines })
}

/// CLI 프리셋: 템플릿 행을 그 이름으로 쓴다 (주소·키·목록 확인 없음. 실행은 `claude`·`opencode` 가 맡는다)
fn connect_cli(home: &Path, preset: &Preset, id: String) -> Result<Connected, String> {
    let mut row = preset.base.and_then(default_row).ok_or_else(|| format!("no template for {}", preset.id))?;
    row.insert("id".into(), Value::String(id.clone()));
    row.insert("preset".into(), Value::String(preset.id.into()));
    let model = row
        .get("models")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|m| m.as_str())
        .unwrap_or_default()
        .to_string();
    write_row(home, row).map_err(|e| format!("saving {FILE}: {e}"))?;
    Ok(Connected { id: id.clone(), model, lines: vec![format!("connected {id} ({})", preset.name)] })
}

fn read_file(home: &Path) -> Table {
    std::fs::read_to_string(home.join(FILE)).ok().and_then(|t| t.parse().ok()).unwrap_or_default()
}

fn rows(t: &Table) -> Vec<Table> {
    t.get("providers")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|r| r.as_table().cloned()).collect())
        .unwrap_or_default()
}

fn write_rows(home: &Path, rows: Vec<Table>) -> std::io::Result<()> {
    let mut t = Table::new();
    // 빈 배열은 설정 층 규칙상 provider 전체를 비운다. 행이 없으면 키를 아예 쓰지 않는다.
    if !rows.is_empty() {
        t.insert("providers".into(), Value::Array(rows.into_iter().map(Value::Table).collect()));
    }
    let body = format!(
        "# xita connect 가 관리하는 provider 목록. config.toml 위에 얹힌다 (같은 id 는 이 행이 이긴다).\n{}",
        toml::to_string(&t).map_err(std::io::Error::other)?
    );
    std::fs::create_dir_all(home)?;
    let tmp = home.join(format!("{FILE}.tmp"));
    std::fs::write(&tmp, body)?;
    std::fs::rename(tmp, home.join(FILE))
}

/// 같은 id 행은 바꾸고, 없으면 뒤에 붙인다.
fn write_row(home: &Path, row: Table) -> std::io::Result<()> {
    let id = row.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let mut all = rows(&read_file(home));
    match all.iter_mut().find(|r| r.get("id").and_then(|v| v.as_str()) == Some(id.as_str())) {
        Some(r) => *r = row,
        None => all.push(row),
    }
    write_rows(home, all)
}

/// 연결로 만든 프로필: (id, 프리셋 id). 프리셋을 적지 않은 옛 행은 id 를 프리셋으로 본다.
pub fn profiles(home: &Path) -> Vec<(String, String)> {
    rows(&read_file(home))
        .into_iter()
        .filter_map(|r| {
            let id = r.get("id")?.as_str()?.to_string();
            let preset = r.get("preset").and_then(|v| v.as_str()).map_or_else(|| id.clone(), str::to_string);
            Some((id, preset))
        })
        .collect()
}

/// 연결해 둔 provider: (id, 주소)
pub fn connected(home: &Path) -> Vec<(String, String)> {
    rows(&read_file(home))
        .into_iter()
        .filter_map(|r| {
            let id = r.get("id")?.as_str()?.to_string();
            let url = r.get("base_url").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            Some((id, url))
        })
        .collect()
}

/// providers.toml 에서 행을 지우고, 그 키를 더 쓰는 provider 가 없으면 auth.toml 에서도 지운다.
pub fn disconnect(home: &Path, layers: &config::Layers, id: &str) -> Result<Vec<String>, String> {
    let mut all = rows(&read_file(home));
    let Some(pos) = all.iter().position(|r| r.get("id").and_then(|v| v.as_str()) == Some(id)) else {
        return Err(format!("{id} was not added with connect"));
    };
    let row = all.remove(pos);
    write_rows(home, all).map_err(|e| format!("saving {FILE}: {e}"))?;
    remote_models::forget(home, id);
    let mut lines = vec![format!("disconnected {id}")];
    if let Some(env) = row.get("api_key_env").and_then(|v| v.as_str()) {
        let still_used = config::load(layers)
            .map(|c| c.providers.iter().any(|p| p.api_key_env.as_deref() == Some(env)))
            .unwrap_or(true);
        if !still_used && crate::secrets::names(home).iter().any(|n| n == env) {
            crate::secrets::store(home, env, None).map_err(|e| format!("removing key: {e}"))?;
            lines.push(format!("removed key {env}"));
        }
    }
    if config::load(layers).is_ok_and(|c| c.providers.iter().any(|p| p.id == id)) {
        lines.push(format!("{id} is back to its built-in / config.toml settings"));
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_upsert_and_disconnect_cleans_unshared_key() {
        let home = config::test_home("connect");
        let layers = config::Layers { home: home.clone(), profile: None, patches: vec![] };

        let mut row = Table::new();
        row.insert("id".into(), Value::String("my-vllm".into()));
        row.insert("base_url".into(), Value::String("http://127.0.0.1:8000/v1".into()));
        row.insert("api_key_env".into(), Value::String(key_env("my-vllm")));
        row.insert("models".into(), Value::Array(vec![Value::String("a".into())]));
        row.insert("timeout_secs".into(), Value::Integer(180));
        write_row(&home, row.clone()).unwrap();
        row.insert("models".into(), Value::Array(vec![Value::String("b".into())]));
        write_row(&home, row).unwrap();
        crate::secrets::store(&home, "MY_VLLM_API_KEY", Some("k")).unwrap();

        let cfg = config::load(&layers).unwrap();
        let p = cfg.providers.iter().find(|p| p.id == "my-vllm").unwrap();
        assert_eq!(p.models, vec!["b"], "같은 id 는 바뀐다");
        assert_eq!(connected(&home).len(), 1);

        let lines = disconnect(&home, &layers, "my-vllm").unwrap();
        assert!(lines.iter().any(|l| l.contains("removed key MY_VLLM_API_KEY")), "{lines:?}");
        let after = config::load(&layers).unwrap();
        assert!(after.providers.iter().all(|p| p.id != "my-vllm"));
        assert!(after.providers.iter().any(|p| p.id == "lite"), "마지막 행을 지워도 config.toml provider 는 남는다");
        assert!(disconnect(&home, &layers, "my-vllm").is_err());
    }

    #[test]
    fn ids_urls_and_env_names() {
        let cfg =
            config::load(&config::Layers { home: config::test_home("connect-none"), profile: None, patches: vec![] })
                .unwrap();
        let home = std::env::temp_dir().join(format!("xita-connect-ids-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let (custom, zai) = (preset("custom").unwrap(), preset("zai").unwrap());
        assert!(check_id(&home, &cfg, custom, "my-vllm").is_ok());
        assert!(check_id(&home, &cfg, custom, "My VLLM").is_err());
        assert!(check_id(&home, &cfg, custom, "claude-sub").is_err(), "CLI provider 는 덮지 않는다");
        assert!(check_id(&home, &cfg, custom, "zai").is_err(), "다른 종류는 기본 provider 이름을 못 쓴다");
        assert!(check_id(&home, &cfg, zai, "zai").is_ok(), "Z.ai 프리셋은 비어 있는 zai 자리를 채운다");

        // 연결한 프로필 이름은 덮지 않는다 (새 이름으로 더한다)
        let mut row = Table::new();
        row.insert("id".into(), Value::String("zai".into()));
        row.insert("preset".into(), Value::String("zai".into()));
        row.insert("base_url".into(), Value::String("https://api.z.ai/api/coding/paas/v4".into()));
        row.insert("models".into(), Value::Array(vec![Value::String("glm".into())]));
        row.insert("timeout_secs".into(), Value::Integer(180));
        write_row(&home, row).unwrap();
        assert!(check_id(&home, &cfg, zai, "zai").unwrap_err().contains("already exists"));
        assert_eq!(profiles(&home), vec![("zai".to_string(), "zai".to_string())]);
        let taken: Vec<String> = cfg.providers.iter().map(|p| p.id.clone()).collect();
        assert_eq!(default_name(zai, &taken, &[]), "zai", "빈 기본 자리");
        assert_eq!(default_name(zai, &taken, &["zai".into()]), "zai-2", "이미 연결했으면 다음 번호");
        assert_eq!(default_name(preset("litellm").unwrap(), &taken, &[]), "litellm");
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(check_url("http://h:8000/v1/").unwrap(), "http://h:8000/v1");
        assert!(check_url("h:8000").is_err());
        assert_eq!(key_env("my-vllm.2"), "MY_VLLM_2_API_KEY");
        assert_eq!(default_row("zai").unwrap()["api_key_env"].as_str(), Some("ZAI_API_KEY"));
        assert_eq!(default_row("exaone").unwrap()["api_key_env"].as_str(), Some("EXAONE_API_KEY"));
        let exaone = default_row("exaone").unwrap();
        assert_eq!(exaone["context_window"].as_integer(), Some(1_048_576), "K-EXAONE 창 크기 (docs.exaone.ai)");
        assert_eq!(
            exaone["models"].as_array().map(|m| m[0].as_str()),
            Some(Some("k-exaone")),
            "12-07 이름 통합 뒤 모델 id"
        );
        assert_eq!(
            exaone["extra"]["chat_template_kwargs"]["preserve_thinking"].as_bool(),
            Some(true),
            "에이전트 용도 권장 — 이전 추론 유지"
        );
    }

    #[tokio::test]
    async fn cli_presets_connect_without_url_or_key() {
        let home = std::env::temp_dir().join(format!("xita-connect-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let layers = config::Layers { home: home.clone(), profile: None, patches: vec![] };
        let cfg = config::load(&layers).unwrap();
        assert!(cfg.providers.is_empty(), "설치 직후엔 provider 없음");
        let draft = Draft { preset: "claude-sub".into(), id: "claude-sub".into(), ..Default::default() };
        let done = connect(&home, &cfg, &draft).await.unwrap();
        assert_eq!(done.model, "claude-sonnet-5-5");
        let after = config::load(&layers).unwrap();
        let p = after.providers.iter().find(|p| p.id == "claude-sub").unwrap();
        assert_eq!(p.api, "claude-cli");
        assert_eq!(p.api_key_env, None);
        // Gemini 구독(agy)도 URL·키 없이 연결되고, 기본 모델은 강도 접미사를 떼고 나열한다 (강도는 xita 추론 설정)
        let draft = Draft { preset: "gemini-sub".into(), id: "gemini-sub".into(), ..Default::default() };
        let done = connect(&home, &after, &draft).await.unwrap();
        assert_eq!(done.model, "gemini-4-neon");
        let p = config::load(&layers).unwrap().providers.into_iter().find(|p| p.id == "gemini-sub").unwrap();
        assert_eq!((p.api.as_str(), p.api_key_env), ("agy-cli", None));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn rejects_missing_required_key_without_writing() {
        let home = std::env::temp_dir().join(format!("xita-connect-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let cfg = config::load(&config::Layers { home: home.clone(), profile: None, patches: vec![] }).unwrap();
        let d = Draft {
            preset: "openai".into(),
            id: "openai-test-7c1e".into(),
            api: String::new(),
            base_url: "https://api.openai.com/v1".into(),
            key: None,
        };
        assert!(connect(&home, &cfg, &d).await.unwrap_err().contains("required"));
        assert!(!home.join(FILE).exists());
    }

    /// Ollama 키는 선택: 로컬은 키 없이, Ollama Cloud·인증 원격은 키를 넣어 연결한다 (가짜 `/models` 서버로 확인)
    #[tokio::test]
    async fn ollama_key_is_optional_and_sent_when_given() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        assert_eq!(preset("ollama").unwrap().key, KeyNeed::Optional);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let auth = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                    .and_then(|l| l.split_once(':').map(|(_, v)| v.trim().to_string()))
                    .unwrap_or_default();
                log.lock().unwrap().push(auth);
                let body = r#"{"object":"list","data":[{"id":"m1","object":"model"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        let home = std::env::temp_dir().join(format!("xita-connect-ollama-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let layers = config::Layers { home: home.clone(), profile: None, patches: vec![] };
        let base_url = format!("http://{addr}/v1");

        let local =
            Draft { preset: "ollama".into(), id: "ollama-t1".into(), base_url: base_url.clone(), ..Default::default() };
        connect(&home, &config::load(&layers).unwrap(), &local).await.unwrap();
        let p = config::load(&layers).unwrap().providers.into_iter().find(|p| p.id == "ollama-t1").unwrap();
        assert_eq!(p.api_key_env, None, "키 없이 연결하면 키 이름도 없다");

        let cloud = Draft {
            preset: "ollama".into(),
            id: "ollama-t2".into(),
            base_url,
            key: Some("test-ollama-key".into()),
            ..Default::default()
        };
        connect(&home, &config::load(&layers).unwrap(), &cloud).await.unwrap();
        let p = config::load(&layers).unwrap().providers.into_iter().find(|p| p.id == "ollama-t2").unwrap();
        assert_eq!(p.api_key_env.as_deref(), Some("OLLAMA_T2_API_KEY"));
        assert_eq!(
            crate::secrets::lookup(&home, "OLLAMA_T2_API_KEY").map(|(v, _)| v).as_deref(),
            Some("test-ollama-key")
        );
        let auths = seen.lock().unwrap().clone();
        assert_eq!(auths.last().map(String::as_str), Some("Bearer test-ollama-key"), "{auths:?}");
        assert!(
            auths.first().is_some_and(|a| a.is_empty()),
            "키 없는 연결은 Authorization 을 보내지 않는다: {auths:?}"
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}
