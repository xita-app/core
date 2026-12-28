//! 모델별 최대 컨텍스트 (models.dev `api.json` 의 `limit.context`).
//!
//! 1시간마다 뒤에서 받아 `$XITA_HOME/cache/models/` 에 줄여 둔다.
//! - `models-dev-limits.json`: 모델 id → provider id → 컨텍스트 토큰 (`api.json` 의 `limit.context`)
//! - `models-dev-facts.json`: 모델 id → provider id → `status`·`tool_call` (폐기되지 않고 도구를 부를 수 있는 모델을 가리는 데 쓴다)
//!
//! 설정을 읽을 때 모델마다 창 크기를 그 모델의 최대값으로 둔다 (고르는 순서는 [`lookup`]).
//! `/context-window` 로 정한 값은 그 뒤에 덮는다.
//! 받아오지 못하면 마지막 캐시, 그것도 없으면 설정 값 그대로다. API 키는 어디에도 보내지 않는다.
//!
//! ## Model Experience
//! - What the model sees: 없음 (자동 압축 기준과 화면의 창 크기, 그리고 explore 자식의 후보 모델 목록만 바뀐다).
//! - Token effect: 없음. 창이 커지면 압축이 늦게 일어난다.
//! - KV Cache effect: 없음 (압축이 줄어 prefix 가 더 오래 유지된다).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;

/// 모델 id → provider id → 컨텍스트 토큰
pub type Limits = BTreeMap<String, BTreeMap<String, u64>>;

// 12시간 → 1시간 (소유자 결정 2026-12-07): models.dev 의 모델·한도 변경이 더 빨리 따라가게
const TTL_SECS: u64 = 60 * 60;

#[derive(Serialize, Deserialize)]
struct Cached<T> {
    fetched_at: u64,
    value: T,
}

fn path(home: &Path) -> PathBuf {
    home.join("cache").join("models").join("models-dev-limits.json")
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn read<T: for<'de> Deserialize<'de>>(file: &Path) -> Option<Cached<T>> {
    serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()
}

fn read_limits(home: &Path) -> Option<Cached<Limits>> {
    read(&path(home))
}

/// models.dev 의 모델 id 로 표를 찾을 키: id 그대로와, `vendor/model` 이면 마지막 조각도
fn model_keys(mid: &str) -> Vec<&str> {
    match mid.rsplit_once('/') {
        Some((_, last)) => vec![mid, last],
        None => vec![mid],
    }
}

/// models.dev 전체 → 모델별 provider 컨텍스트. 키는 모델 id 그대로와, `vendor/model` 이면 마지막 조각도 넣는다 ([`model_keys`])
pub fn parse(v: &Value) -> Limits {
    let mut out = Limits::new();
    for (pid, p) in v.as_object().into_iter().flatten() {
        for (mid, m) in p["models"].as_object().into_iter().flatten() {
            let Some(n) = m["limit"]["context"].as_u64().filter(|n| *n > 0) else { continue };
            for k in model_keys(mid) {
                let e = out.entry(k.to_string()).or_default().entry(pid.clone()).or_insert(0);
                *e = (*e).max(n);
            }
        }
    }
    out
}

/// 이름이 이어지는 provider 인가 (`alibaba` ↔ `alibaba-token-plan`, `opencode-free` ↔ `opencode`)
fn related(k: &str, provider: &str) -> bool {
    k.strip_prefix(provider).is_some_and(|r| r.starts_with('-'))
        || provider.strip_prefix(k).is_some_and(|r| r.starts_with('-'))
}

/// 이 provider 에서 이 모델의 최대 컨텍스트.
/// 1. 같은 provider id 2. 이름이 이어지는 provider (`alibaba` ↔ `alibaba-token-plan`, `opencode-free` ↔ `opencode`) 중 가장 큰 값
/// 3. 그 밖이면 가장 많은 곳이 적은 값 (과반일 때만 — 중개 서비스의 반올림·`auto` 같은 별칭을 거른다)
pub fn lookup(limits: &Limits, provider: &str, model: &str) -> Option<u64> {
    let by = limits.get(model).or_else(|| model.rsplit_once('/').and_then(|(_, last)| limits.get(last)))?;
    if let Some(n) = by.get(provider) {
        return Some(*n);
    }
    if let Some(n) = by.iter().filter(|(k, _)| related(k, provider)).map(|(_, n)| *n).max() {
        return Some(n);
    }
    let mut count: BTreeMap<u64, usize> = BTreeMap::new();
    for n in by.values() {
        *count.entry(*n).or_default() += 1;
    }
    let (n, c) = count.into_iter().max_by_key(|(n, c)| (*c, *n))?;
    (c * 2 > by.len()).then_some(n)
}

/*
 * 변경 전 정책: 모델별 창 크기는 설정의 `context_windows`, provider 목록(`/models`)이 알려 준 값, opencode 무료 카탈로그(256K 로 자름)뿐이었고,
 *   나머지 모델은 provider 공통 `context_window` 하나를 썼다 (claude-sub 의 모든 모델 200K, alibaba 의 모든 모델 256K 등).
 * 변경 후 정책: models.dev 에 그 모델이 있고 그 값이 지금 창(모델별 값, 없으면 provider 공통값)보다 크면 그 모델의 최대 컨텍스트로 올린다.
 *   고르는 순서는 같은 provider id → 이름이 이어지는 provider → 과반이 적은 값. 낮추지는 않는다. 로컬 서버 provider(127.0.0.1·localhost)는
 *   서버가 창을 정하므로 건드리지 않는다. 작게 정하고 싶으면 `/context-window` 로 정한 값이 마지막에 덮는다.
 * 변경 이유: 모델을 고르면 그 모델의 가장 큰 컨텍스트로 쓰게 (소유자 요청 2026-11-02).
 * 영향 범위: 모든 provider 의 `context_windows` → 자동 압축 기준·/context-usage·모델 선택기 표시. 카탈로그에 없는 모델은 전과 같다.
 */
pub fn apply(cfg: &mut Config, home: &Path) {
    let Some(c) = read_limits(home) else { return };
    // 로컬 서버(ollama·LM Studio 등)는 창 크기를 서버가 정하므로 설정 값을 그대로 둔다
    for p in cfg.providers.iter_mut().filter(|p| !local_server(&p.base_url)) {
        for m in p.models.clone() {
            // 지금 쓰는 값(모델별 값, 없으면 provider 공통값)보다 클 때만 올린다
            if let Some(n) = lookup(&c.value, &p.id, &m)
                && p.window_for(&m) < n
            {
                p.context_windows.insert(m, n);
            }
        }
    }
}

/*
 * Claude 모델 목록 (새, 2026-11-14)
 * 변경 전 정책: Claude 구독 provider(api = "claude-cli", `claude -p`)는 목록 API 가 없어 설정의 `models` 만 썼다. 연결할 때 저장한
 *   목록(sonnet·opus·haiku 5.5)에 없는 모델(Fable 등)은 고를 수 없었고, 새 모델이 나와도 목록이 그대로였다.
 * 변경 후 정책: models.dev 를 받을 때 `anthropic` 항목의 모델 id 도 함께 둔다(`models-dev-claude.json`: 쓸 수 있는 것은 새 모델부터,
 *   deprecated·retired 는 따로. 날짜 붙은 스냅샷은 별칭이 따로 있어 뺀다). Claude 목록 = 받은 목록 + 내장 목록(CLAUDE_MODELS, 2026-11-14
 *   공식 문서 기준) 중 폐기로 표시되지 않은 것. claude-cli provider 는 설정 목록 뒤에 이 목록을 (중복 없이) 붙인다 —
 *   설정 목록이 앞이라 기본 모델·순서는 그대로다 (remote_models::apply). Mythos 는 인증 기관 전용이라 넣지 않는다.
 * 변경 이유: xita 에서 Claude 모델을 전부 쓰게 — Fable 이 안 보이던 문제 (소유자 2026-11-14).
 * 영향 범위: claude-cli provider 의 `models` (모델 고르기·자동완성·/models). 그 모델들의 창 크기는 apply 가 같은 규칙으로 올린다.
 */
/// models.dev 를 받기 전이나 받지 못했을 때의 Claude 목록 (공식 Models overview, 2026-12-28 · 새 모델부터)
pub const CLAUDE_MODELS: &[&str] = &[
    "claude-opus-5-6",
    "claude-sonnet-5-6",
    "claude-fable-5-2",
    "claude-opus-5-5",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
    "claude-fable-5-1",
    "claude-opus-5",
    "claude-sonnet-5",
    "claude-fable-5",
    "claude-opus-4-8",
    "claude-opus-4-7",
    "claude-sonnet-4-6",
    "claude-opus-4-6",
    "claude-opus-4-5",
    "claude-haiku-4-5",
];

#[derive(Serialize, Deserialize)]
struct ClaudeCached {
    fetched_at: u64,
    /// 쓸 수 있는 모델 (새 모델부터)
    models: Vec<String>,
    /// deprecated·retired 로 표시된 모델
    #[serde(default)]
    retired: Vec<String>,
}

fn claude_path(home: &Path) -> PathBuf {
    home.join("cache").join("models").join("models-dev-claude.json")
}

fn read_claude(home: &Path) -> Option<ClaudeCached> {
    serde_json::from_str(&std::fs::read_to_string(claude_path(home)).ok()?).ok()
}

/// `claude-opus-4-5-20251101` 처럼 날짜가 붙은 스냅샷 (같은 모델의 별칭이 따로 있다)
fn snapshot(id: &str) -> bool {
    id.rsplit_once('-').is_some_and(|(_, d)| d.len() == 8 && d.bytes().all(|b| b.is_ascii_digit()))
}

/// models.dev 의 `anthropic` → (쓸 수 있는 모델 새 것부터, deprecated·retired 모델)
pub fn parse_claude(v: &Value) -> (Vec<String>, Vec<String>) {
    let mut active: Vec<(String, String)> = Vec::new();
    let mut retired = Vec::new();
    for (id, m) in v["anthropic"]["models"].as_object().into_iter().flatten() {
        if !id.starts_with("claude-") || snapshot(id) {
            continue;
        }
        if matches!(m["status"].as_str(), Some("deprecated" | "retired")) {
            retired.push(id.clone());
        } else {
            active.push((m["release_date"].as_str().unwrap_or_default().to_string(), id.clone()));
        }
    }
    active.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    retired.sort();
    (active.into_iter().map(|(_, id)| id).collect(), retired)
}

/// claude-cli provider 에 붙일 Claude 목록: 받은 목록 + 내장 목록 중 폐기로 표시되지 않은 것 (위 정책 주석)
pub fn claude_models(home: &Path) -> Vec<String> {
    let (mut out, retired) = read_claude(home).map(|c| (c.models, c.retired)).unwrap_or_default();
    for m in CLAUDE_MODELS {
        if !out.iter().any(|x| x == m) && !retired.iter().any(|x| x == m) {
            out.push((*m).to_string());
        }
    }
    out
}

fn local_server(base_url: &str) -> bool {
    let host = base_url.split("://").nth(1).unwrap_or(base_url);
    host.starts_with("127.")
        || host.starts_with("localhost")
        || host.starts_with("[::1]")
        || host.starts_with("0.0.0.0")
}

/// 받은 지 1시간이 지났거나 없으면 다시 받는다 (창 크기·Claude 목록·상태표 셋 다). 실패하면 조용히 마지막 캐시를 쓴다
pub async fn refresh_stale(home: &Path) {
    let fresh = |at: u64| now().saturating_sub(at) < TTL_SECS;
    if read_limits(home).is_some_and(|c| fresh(c.fetched_at))
        && read_claude(home).is_some_and(|c| fresh(c.fetched_at))
        && read_facts(home).is_some_and(|c| fresh(c.fetched_at))
    {
        return;
    }
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(concat!("xita/", env!("CARGO_PKG_VERSION")))
        .build()
    else {
        return;
    };
    let Ok(r) = client.get(crate::opencode_free::MODELS_DEV_URL).send().await else { return };
    if !r.status().is_success() {
        return;
    }
    let Ok(v) = r.json::<Value>().await else { return };
    let _ = std::fs::create_dir_all(home.join("cache").join("models"));
    let (models, retired) = parse_claude(&v);
    if !models.is_empty()
        && let Ok(text) = serde_json::to_string(&ClaudeCached { fetched_at: now(), models, retired })
    {
        let _ = std::fs::write(claude_path(home), text);
    }
    let value = parse(&v);
    if !value.is_empty()
        && let Ok(text) = serde_json::to_string(&Cached { fetched_at: now(), value })
    {
        let _ = std::fs::write(path(home), text);
    }
    let value = parse_facts(&v);
    if !value.is_empty()
        && let Ok(text) = serde_json::to_string(&Cached { fetched_at: now(), value })
    {
        let _ = std::fs::write(facts_path(home), text);
    }
}

fn facts_path(home: &Path) -> PathBuf {
    home.join("cache").join("models").join("models-dev-facts.json")
}

fn read_facts(home: &Path) -> Option<Cached<Facts>> {
    read(&facts_path(home))
}

/*
 * 변경 전 정책: models.dev 에서 컨텍스트 한도와 Claude 목록만 남겼다 — 모델이 폐기됐는지, 도구 호출을 지원하는지는 받아 온 뒤 버렸다.
 * 변경 후 정책: 같은 응답에서 모델별 provider 의 status·tool_call 도 `models-dev-facts.json` 에 남긴다 (같은 1시간 주기).
 *   [`usable`] 은 이 표로 "이 provider 에서 이 모델을 explore 자식 후보로 쓸 수 있나"를 판단한다. provider 를 찾는 순서는 lookup 과 같다
 *   (같은 id → 이름이 이어지는 provider → 그 모델을 싣는 모든 provider). 자기 provider 항목이 있으면 그것만 본다. 없으면 이름이
 *   이어지는 provider 들 — 어느 쪽에 붙었는지 모르니 전부 폐기되지 않았고 전부 도구 호출을 지원해야 한다. 그것도 없으면 그 모델을 싣는
 *   provider 들의 과반이 살아 있고 과반이 도구를 지원해야 한다. models.dev 에 없는 모델·tool_call 을 모르는 모델은 후보가 아니다
 *   — 확인된 것만 자동으로 고른다.
 * 변경 이유: explore 자식의 모델을 속도로 자동 고를 때 폐기된 모델과 도구를 못 부르는 모델은 처음부터 빼야 한다 (2026-11-25).
 * 영향 범위: 캐시 파일 하나가 늘고(`cache/models/models-dev-facts.json`), 이미 캐시가 찬 설치는 다음 시작에서 한 번 더 받는다.
 *   창 크기·Claude 목록·받는 주기는 그대로다.
 */
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Fact {
    /// `deprecated` · `retired` · `beta` · `alpha` (없으면 보통 모델)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call: Option<bool>,
}

/// 모델 id → provider id → 상태·도구 호출 지원
pub type Facts = BTreeMap<String, BTreeMap<String, Fact>>;

/// models.dev 전체 → 모델별 provider 상태·tool_call. 키는 [`parse`] 와 같다 ([`model_keys`]). 아는 것이 없는 모델은 남기지 않는다
pub fn parse_facts(v: &Value) -> Facts {
    let mut out = Facts::new();
    for (pid, p) in v.as_object().into_iter().flatten() {
        for (mid, m) in p["models"].as_object().into_iter().flatten() {
            let fact = Fact { status: m["status"].as_str().map(str::to_string), tool_call: m["tool_call"].as_bool() };
            if fact == Fact::default() {
                continue;
            }
            for k in model_keys(mid) {
                out.entry(k.to_string()).or_default().insert(pid.clone(), fact.clone());
            }
        }
    }
    out
}

/// 이 provider 에서 이 모델을 explore 자식 후보로 쓸 수 있나 — 폐기되지 않았고 도구 호출을 지원한다 (규칙은 위 주석). 모르면 false
pub fn usable(facts: &Facts, provider: &str, model: &str) -> bool {
    let Some(by) = facts.get(model).or_else(|| model.rsplit_once('/').and_then(|(_, last)| facts.get(last))) else {
        return false;
    };
    let dead = |f: &Fact| matches!(f.status.as_deref(), Some("deprecated" | "retired"));
    let tools = |f: &Fact| f.tool_call == Some(true);
    // (본 항목, 엄격한가) — 자기 provider 나 이름이 이어지는 provider 는 전부 괜찮아야 한다
    let (own, strict) = match by.get(provider) {
        Some(one) => (vec![one], true),
        None => {
            let near: Vec<&Fact> = by.iter().filter(|(k, _)| related(k, provider)).map(|(_, f)| f).collect();
            if near.is_empty() { (by.values().collect(), false) } else { (near, true) }
        }
    };
    if strict {
        return own.iter().all(|f| !dead(f) && tools(f));
    }
    let gone = own.iter().filter(|f| dead(f)).count();
    let known = own.iter().filter(|f| f.tool_call.is_some()).count();
    let yes = own.iter().filter(|f| tools(f)).count();
    gone * 2 <= own.len() && known > 0 && yes * 2 > known
}

/// `models` 중 이 provider 에서 쓸 수 있는 모델 (models.dev 캐시가 없으면 빈 목록 — 확인된 것만 고른다)
pub fn usable_models(home: &Path, provider: &str, models: &[&str]) -> Vec<String> {
    let Some(c) = read_facts(home) else { return vec![] };
    models.iter().filter(|m| usable(&c.value, provider, m)).map(|m| m.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn same_provider_then_related_then_majority() {
        let v = json!({
            "zai": {"models": {"glm-5.3": {"limit": {"context": 1_000_000}}, "glm-5.1": {"limit": {"context": 200_000}}}},
            "openrouter": {"models": {"z-ai/glm-5.3": {"limit": {"context": 1_048_576}}, "x/no-limit": {}, "auto": {"limit": {"context": 2_000_000}}}},
            "llmgateway": {"models": {"auto": {"limit": {"context": 128_000}}, "glm-5.3": {"limit": {"context": 1_000_000}}}},
            "morph": {"models": {"auto": {"limit": {"context": 32_000}}}},
            "alibaba-token-plan": {"models": {"deepseek-v4.1-flash": {"limit": {"context": 1_000_000}}}},
            "edenai": {"models": {"deepseek-v4.1-flash": {"limit": {"context": 1_050_000}}}},
            "opencode": {"models": {"big-pickle": {"limit": {"context": 200_000}}}},
            "anthropic": {"models": {"claude-opus-5-5": {"limit": {"context": 1_000_000}}}},
        });
        let l = parse(&v);
        assert_eq!(lookup(&l, "zai", "glm-5.3"), Some(1_000_000), "the provider's own limit");
        assert_eq!(
            lookup(&l, "alibaba", "deepseek-v4.1-flash"),
            Some(1_000_000),
            "related provider id beats a reseller"
        );
        assert_eq!(lookup(&l, "opencode-free", "big-pickle"), Some(200_000), "opencode-free ↔ opencode");
        assert_eq!(lookup(&l, "alibaba", "glm-5.3"), Some(1_000_000), "majority value");
        assert_eq!(lookup(&l, "alibaba", "auto"), None, "no majority: keep the provider-wide value");
        assert_eq!(lookup(&l, "claude-sub", "claude-opus-5-5"), Some(1_000_000));
        assert_eq!(lookup(&l, "m5", "vendor/glm-5.1"), Some(200_000), "vendor prefix falls back to the last segment");
        assert_eq!(lookup(&l, "zai", "no-limit"), None);
        assert_eq!(lookup(&l, "zai", "unknown"), None);
    }

    /// 후보는 "폐기되지 않고 도구를 부를 수 있는" 모델 — 모르는 것은 후보가 아니다 (2026-11-25)
    #[test]
    fn a_model_is_usable_only_when_it_is_alive_and_calls_tools() {
        let v = json!({
            "alibaba": {"models": {
                "glm-5.3": {"tool_call": true, "limit": {"context": 131_072}},
                "qwen-old": {"tool_call": true, "status": "retired"},
                "no-tools": {"tool_call": false},
                "glm-5.3-prime": {"tool_call": true},
                "no-facts": {"limit": {"context": 131_072}},
            }},
            "alibaba-token-plan": {"models": {
                "deepseek-v4.1-flash": {"tool_call": true},
                "gone-model": {"tool_call": true, "status": "deprecated"},
                "split-model": {"tool_call": false},
            }},
            "alibaba-coding-plan": {"models": {"split-model": {"tool_call": true}}},
            "anthropic": {"models": {
                "claude-haiku-5-5": {"tool_call": true},
                "claude-old": {"tool_call": true, "status": "deprecated"},
                "claude-weak": {"tool_call": false},
            }},
            "reseller-a": {"models": {
                "claude-haiku-5-5": {"tool_call": true},
                "claude-old": {"tool_call": true, "status": "deprecated"},
                "claude-weak": {"tool_call": false},
            }},
            "reseller-b": {"models": {
                "claude-haiku-5-5": {"tool_call": false},
                "claude-old": {"tool_call": true},
                "claude-weak": {"tool_call": true},
            }},
            "opencode": {"models": {
                "glm-5.3-flash-free": {"tool_call": true, "status": "deprecated"},
                "big-pickle": {"tool_call": true},
                "z-ai/glm-5.3": {"tool_call": false},
            }},
        });
        let f = parse_facts(&v);
        assert_eq!(
            f["glm-5.3"].len(),
            2,
            "limit 만 있는 모델은 상태표에 없다 · `vendor/model` 은 마지막 조각으로도 찾는다"
        );
        // 같은 provider id 의 항목만 본다
        assert!(usable(&f, "alibaba", "glm-5.3"));
        assert!(!usable(&f, "alibaba", "qwen-old"), "retired");
        assert!(!usable(&f, "alibaba", "no-tools"), "tool_call 이 false");
        assert!(!usable(&f, "alibaba", "no-facts"), "tool_call 을 모르면 후보가 아니다");
        assert!(!usable(&f, "alibaba", "never-heard-of-it"), "models.dev 에 없는 모델");
        // 자기 항목이 없으면 이름이 이어지는 provider — 전부 괜찮아야 한다
        assert!(usable(&f, "alibaba", "deepseek-v4.1-flash"));
        assert!(!usable(&f, "alibaba", "gone-model"), "이어지는 provider 에서 폐기");
        assert!(!usable(&f, "alibaba", "split-model"), "이어지는 두 provider 의 한쪽이 도구를 못 부르면 모른다");
        assert!(!usable(&f, "opencode-free", "glm-5.3-flash-free"), "opencode-free ↔ opencode");
        assert!(usable(&f, "opencode-free", "big-pickle"));
        // provider 를 특정할 수 없으면 그 모델을 싣는 곳의 과반
        assert!(usable(&f, "claude-sub", "claude-haiku-5-5"), "3곳 중 2곳이 도구를 지원");
        assert!(!usable(&f, "claude-sub", "claude-old"), "3곳 중 2곳이 폐기");
        assert!(!usable(&f, "claude-sub", "claude-weak"), "3곳 중 2곳이 도구를 못 부른다");

        // 캐시가 있어야 후보를 거른다 — 없으면 빈 목록 (확인된 것만 자동으로 고른다)
        let home = crate::config::test_home("model-facts");
        let all = ["glm-5.3", "qwen-old", "no-tools"];
        assert!(usable_models(&home, "alibaba", &all).is_empty());
        std::fs::create_dir_all(facts_path(&home).parent().unwrap()).unwrap();
        std::fs::write(facts_path(&home), serde_json::to_string(&Cached { fetched_at: now(), value: f }).unwrap())
            .unwrap();
        assert_eq!(usable_models(&home, "alibaba", &all), ["glm-5.3"], "순서는 받은 그대로");
    }

    #[test]
    fn claude_subscription_lists_every_usable_claude_model() {
        let v = json!({
            "anthropic": {"models": {
                "claude-fable-5-2": {"release_date": "2026-11-09"},
                "claude-opus-5-5": {"release_date": "2026-09-22"},
                "claude-opus-4-5-20251101": {"release_date": "2025-11-24"},
                "claude-sonnet-4-5": {"release_date": "2025-09-29", "status": "deprecated"},
                "claude-next-6": {"release_date": "2027-01-01"},
                "not-claude": {"release_date": "2027-02-01"},
            }},
            "openrouter": {"models": {"claude-elsewhere": {}}},
        });
        let (active, retired) = parse_claude(&v);
        assert_eq!(
            active,
            ["claude-next-6", "claude-fable-5-2", "claude-opus-5-5"],
            "새 모델부터, 스냅샷·Claude 아닌 것 빼고"
        );
        assert_eq!(retired, ["claude-sonnet-4-5"]);

        let home = crate::config::test_home("claude-list");
        let load = || {
            crate::config::load(&crate::config::Layers { home: home.clone(), profile: None, patches: vec![] }).unwrap()
        };
        let models = |cfg: &Config, id: &str| cfg.providers.iter().find(|p| p.id == id).unwrap().models.clone();
        let before = models(&load(), "claude-sub");
        assert_eq!(
            before[..4],
            ["claude-sonnet-5-6", "claude-opus-5-6", "claude-haiku-5-5", "claude-fable-5-2"],
            "설정 목록이 앞 (기본 모델 그대로)"
        );
        for m in CLAUDE_MODELS {
            assert_eq!(before.iter().filter(|x| x == m).count(), 1, "받기 전에도 내장 목록 전부, 한 번씩: {m}");
        }
        // 받은 목록이 있으면 새 모델이 붙고, 폐기로 표시된 내장 모델은 빠진다. 다시 읽어도 겹치지 않는다
        let c = ClaudeCached {
            fetched_at: now(),
            models: vec!["claude-next-6".into()],
            retired: vec!["claude-haiku-4-5".into()],
        };
        std::fs::create_dir_all(claude_path(&home).parent().unwrap()).unwrap();
        std::fs::write(claude_path(&home), serde_json::to_string(&c).unwrap()).unwrap();
        let mut cfg = load();
        crate::remote_models::apply(&mut cfg, &home);
        let after = models(&cfg, "claude-sub");
        assert_eq!(after.iter().filter(|m| *m == "claude-next-6").count(), 1);
        assert!(after.iter().any(|m| m == "claude-fable-5-1") && !after.iter().any(|m| m == "claude-haiku-4-5"));
        assert!(!models(&cfg, "claude").iter().any(|m| m == "claude-next-6"), "API provider 는 /models 목록을 쓴다");
        assert!(
            !models(&cfg, "opencode-free").iter().any(|m| m.starts_with("claude-")),
            "다른 CLI provider 에는 붙지 않는다"
        );
    }

    #[test]
    fn raises_windows_and_keeps_overrides_last() {
        let home = crate::config::test_home("limits");
        let load = || {
            crate::config::load(&crate::config::Layers { home: home.clone(), profile: None, patches: vec![] }).unwrap()
        };
        let before = load();
        let claude = before.providers.iter().find(|p| p.id == "claude").unwrap();
        let model = claude.models[0].clone();
        let mut value = Limits::new();
        value.entry(model.clone()).or_default().insert("anthropic".into(), 2_000_000);
        value.entry("qwen3.8-flash".into()).or_default().insert("alibaba".into(), 1_000_000);
        value.entry("glm-5.3".into()).or_default().insert("alibaba".into(), 131_072);
        value.entry("glm-5.1".into()).or_default().insert("zai".into(), 100_000);
        let p = path(&home);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, serde_json::to_string(&Cached { fetched_at: now(), value }).unwrap()).unwrap();
        let cfg = load();
        let claude = cfg.providers.iter().find(|p| p.id == "claude").unwrap();
        assert_eq!(claude.window_for(&model), 2_000_000, "raised to the model's largest");
        let ali = cfg.providers.iter().find(|p| p.id == "alibaba").unwrap();
        assert_eq!(ali.window_for("qwen3.8-flash"), 1_000_000, "the model's max instead of the provider-wide 256K");
        assert_eq!(ali.window_for("glm-5.3"), 262_144, "never lowered below the provider-wide value");
        assert_eq!(ali.window_for("deepseek-v4.1-flash"), 262_144, "not in the catalog: provider-wide value");
        let zai = cfg.providers.iter().find(|p| p.id == "zai").unwrap();
        assert_eq!(zai.window_for("glm-5.1"), 200_000, "a per-model value in the config is only raised");
        assert!(local_server("http://127.0.0.1:11434/v1") && local_server("http://localhost:1234/v1"));
        assert!(!local_server("https://api.z.ai/api/coding/paas/v4"));
        // /context-window 로 정한 값이 마지막에 덮는다
        let mut s = crate::settings::load(&home);
        s.context_windows.insert(format!("claude/{model}"), 64_000);
        crate::settings::save(&home, &s).unwrap();
        let cfg = load();
        assert_eq!(cfg.providers.iter().find(|p| p.id == "claude").unwrap().window_for(&model), 64_000);
    }
}
