//! OpenCode Zen 무료 모델 목록 (실행은 opencode CLI).
//!
//! 1. Zen 카탈로그 `https://opencode.ai/zen/v1/models` (모델 id 만, 10분 캐시)
//! 2. models.dev `api.json` 의 `opencode` 항목 (이름·컨텍스트 한도·`deprecated`·서빙 protocol, 1시간 캐시)
//! 3. 무료 판정 (fail-closed, `UNKNOWN != FREE`):
//!    제외 목록·폐기·스트리밍 불가 protocol → 제외 / 유료 강제 → 유료 / 가격 > 0 → 유료 / 가격 전부 0 → 무료 /
//!    공식 무료 목록 → 무료 / 무료 강제(big-pickle) → 무료 / id 가 `-free` → 무료 / 그 밖은 모름 → 제외
//! 4. 컨텍스트 창: 카탈로그 값 → models.dev `limit.context` → 내장 표 → 128K (그 모델의 최대값 그대로).
//!
//! 받아오지 못하면 마지막 캐시, 그것도 없으면 설정 파일의 기본 목록을 쓴다. API 키는 어디에도 보내지 않는다.
//!
//! ## Model Experience
//! - What the model sees: 없음 (모델 선택지와 압축 기준만 바뀐다).
//! - Token effect: 없음.
//! - KV Cache effect: 없음.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;

pub const CATALOG: &str = "opencode-free";
pub const ZEN_MODELS_URL: &str = "https://opencode.ai/zen/v1/models";
pub const MODELS_DEV_URL: &str = "https://models.dev/api.json";
const CATALOG_TTL_SECS: u64 = 10 * 60;
// 12시간 → 1시간 (소유자 결정 2026-12-07): models.dev 메타데이터 변경이 더 빨리 따라가게
const METADATA_TTL_SECS: u64 = 60 * 60;
const USER_AGENT: &str = concat!("xita/", env!("CARGO_PKG_VERSION"));

/// 가격이 없어도 무료인 모델 (공식 무료)
const FORCE_FREE: [&str; 1] = ["big-pickle"];
const FORCE_PAID: [&str; 0] = [];
const OFFICIAL_FREE: [&str; 0] = [];
/// 폐기됐거나 chat 으로 쓸 수 없는 모델 (models.dev 동기화가 안 될 때의 대비)
const EXCLUDED: [&str; 8] = [
    "deepseek-v4-flash-free",
    "exo-free",
    "hy3-free",
    "laguna-s-2.1-free",
    "ling-3.0-flash-fin-free",
    "mimo-v2.5-free",
    "muse-spark-1.2-contributor-free",
    "jev-1.13-free",
];
/// 내장 컨텍스트 표 (접두어, 토큰). models.dev 가 없을 때만 쓴다.
const CONTEXT_TABLE: [(&str, u64); 7] = [
    ("muse-spark-1.3-contributor-free", 1_000_000),
    ("nemotron-3.5-lightning-free", 1_000_000),
    ("nemotron-3-ultra-free", 262_144),
    ("deepseek-v4.1-flash-free", 200_000),
    ("glm-5.3-flash-free", 200_000),
    ("mimo-", 200_000),
    ("big-pickle", 200_000),
];
const DEFAULT_CONTEXT: u64 = 131_072;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Pricing {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub pricing: Option<Pricing>,
    pub context: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Upstream {
    pub deprecated: bool,
    pub name: Option<String>,
    pub context: Option<u64>,
    /// System One·Gemini 처럼 chat 으로 스트리밍할 수 없는 protocol
    pub unsupported: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FreeModel {
    pub id: String,
    pub name: String,
    pub context_window: u64,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Free(&'static str),
    Dropped(&'static str),
}

#[derive(Serialize, Deserialize)]
struct Cached<T> {
    fetched_at: u64,
    value: T,
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn dir(home: &Path) -> PathBuf {
    home.join("cache").join("opencode-free")
}

fn read_cache<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<Cached<T>> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn write_cache<T: Serialize>(path: &Path, value: &T) {
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Ok(text) = serde_json::to_string(&Cached { fetched_at: now(), value }) {
        let _ = std::fs::write(path, text);
    }
}

/// OpenAI 형식 `{data: [{id, ...}]}`. 깨진 항목은 건너뛴다.
pub fn parse_catalog(v: &Value) -> Result<Vec<Entry>, String> {
    let data = v["data"].as_array().ok_or("catalog response was not an OpenAI-style list")?;
    let entries: Vec<Entry> = data
        .iter()
        .filter_map(|e| {
            let id = e["id"].as_str().filter(|s| !s.is_empty())?.to_string();
            Some(Entry { id, pricing: parse_pricing(e), context: parse_context(e) })
        })
        .collect();
    if entries.is_empty() {
        return Err("catalog contained no valid models".into());
    }
    Ok(entries)
}

fn parse_context(e: &Value) -> Option<u64> {
    let read = |v: &Value| -> Option<u64> {
        v.as_u64()
            .filter(|n| *n > 0)
            .or_else(|| ["length", "tokens", "value", "max"].iter().find_map(|k| v[*k].as_u64()).filter(|n| *n > 0))
    };
    ["context_window", "context_length", "contextWindow", "context"]
        .iter()
        .find_map(|k| read(&e[*k]))
        .or_else(|| e["metadata"].is_object().then(|| read(&e["metadata"])).flatten())
}

fn parse_pricing(e: &Value) -> Option<Pricing> {
    let raw = [&e["cost"], &e["pricing"], &e["price"]].into_iter().find(|v| v.is_object())?;
    let p = Pricing {
        input: raw["input"].as_f64(),
        output: raw["output"].as_f64(),
        cache_read: raw["cache_read"].as_f64().or_else(|| raw["cache"]["read"].as_f64()),
        cache_write: raw["cache_write"].as_f64().or_else(|| raw["cache"]["write"].as_f64()),
    };
    [p.input, p.output, p.cache_read, p.cache_write].iter().any(Option::is_some).then_some(p)
}

/// models.dev 전체에서 `opencode`(Zen) 항목만 남긴다.
pub fn parse_models_dev(v: &Value) -> Result<BTreeMap<String, Upstream>, String> {
    let provider = &v["opencode"];
    let models = provider["models"].as_object().ok_or("models.dev response contained no OpenCode models")?;
    let (npm, api) = (provider["npm"].as_str(), provider["api"].as_str());
    let out: BTreeMap<String, Upstream> = models
        .iter()
        .filter(|(_, e)| e.is_object())
        .map(|(id, e)| {
            let npm = e["provider"]["npm"].as_str().or(npm).unwrap_or_default();
            let api = e["provider"]["api"].as_str().or(api).unwrap_or_default();
            let unsupported = api.contains("/systemone/") || api.contains("/google/") || npm == "@ai-sdk/google";
            let name = e["name"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            let up = Upstream {
                deprecated: e["status"] == "deprecated",
                name,
                context: e["limit"]["context"].as_u64().filter(|n| *n > 0),
                unsupported,
            };
            (id.clone(), up)
        })
        .collect();
    if out.is_empty() {
        return Err("models.dev response contained no OpenCode models".into());
    }
    Ok(out)
}

/// Zen 무료 모델 판정 우선순위
pub fn evaluate(e: &Entry, up: Option<&Upstream>) -> Verdict {
    let id = e.id.as_str();
    if EXCLUDED.contains(&id) {
        return Verdict::Dropped("manual-exclude-override");
    }
    if up.is_some_and(|u| u.deprecated) {
        return Verdict::Dropped("upstream-deprecated");
    }
    if up.is_some_and(|u| u.unsupported) {
        return Verdict::Dropped("unsupported-protocol");
    }
    if FORCE_PAID.contains(&id) {
        return Verdict::Dropped("manual-paid-override");
    }
    let prices: Vec<f64> =
        e.pricing.iter().flat_map(|p| [p.input, p.output, p.cache_read, p.cache_write]).flatten().collect();
    if prices.iter().any(|p| *p > 0.0) {
        return Verdict::Dropped("explicit-paid-pricing");
    }
    // 없는 가격은 0 이 아니다: 적힌 값이 있고 전부 0 일 때만
    if !prices.is_empty() {
        return Verdict::Free("explicit-zero-pricing");
    }
    if OFFICIAL_FREE.contains(&id) {
        return Verdict::Free("official-free-list");
    }
    if FORCE_FREE.contains(&id) {
        return Verdict::Free("manual-free-override");
    }
    if id.ends_with("-free") || id.contains("-free-") {
        return Verdict::Free("explicit-free-model-id");
    }
    Verdict::Dropped("insufficient-metadata")
}

/*
 * 변경 전 정책: 무료 모델의 창은 그 모델의 최대값을 256K 예산으로 잘랐다.
 * 변경 후 정책: 자르지 않고 그 모델의 최대값을 쓴다.
 * 변경 이유: 모델을 고르면 그 모델의 가장 큰 컨텍스트로 쓰게 (소유자 요청 2026-11-02, `model_limits` 와 같은 규칙).
 * 영향 범위: opencode-free provider 모델의 창 크기 (자동 압축이 늦어진다). 작게 쓰려면 `/context-window`.
 */
pub fn context_for(e: &Entry, up: Option<&Upstream>) -> u64 {
    e.context
        .or_else(|| up.and_then(|u| u.context))
        .or_else(|| CONTEXT_TABLE.iter().find(|(p, _)| e.id.starts_with(p)).map(|(_, n)| *n))
        .unwrap_or(DEFAULT_CONTEXT)
}

fn name_for(e: &Entry, up: Option<&Upstream>) -> String {
    let synced = up.and_then(|u| u.name.as_deref()).map(|n| {
        let t = n.trim();
        t.strip_suffix(" Free").or_else(|| t.strip_suffix(" free")).unwrap_or(t).trim().to_string()
    });
    format!("{} (Zen Free)", synced.filter(|s| !s.is_empty()).unwrap_or_else(|| e.id.clone()))
}

/// 무료 모델과 빠진 모델(사유)
pub fn resolve(entries: &[Entry], meta: &BTreeMap<String, Upstream>) -> (Vec<FreeModel>, Vec<(String, &'static str)>) {
    let mut free = Vec::new();
    let mut dropped = Vec::new();
    for e in entries {
        let up = meta.get(&e.id);
        match evaluate(e, up) {
            Verdict::Free(reason) => free.push(FreeModel {
                id: e.id.clone(),
                name: name_for(e, up),
                context_window: context_for(e, up),
                reason: reason.into(),
            }),
            Verdict::Dropped(reason) => dropped.push((e.id.clone(), reason)),
        }
    }
    (free, dropped)
}

#[derive(Debug, Default)]
pub struct Report {
    pub models: Vec<FreeModel>,
    pub dropped: Vec<(String, &'static str)>,
    /// 받아오다 실패한 것 (캐시로 대신했으면 그 사실도)
    pub warnings: Vec<String>,
}

async fn fetch_json(url: &str) -> Result<Value, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| e.to_string())?;
    let r = client.get(url).header("accept", "application/json").send().await.map_err(|e| e.to_string())?;
    if !r.status().is_success() {
        return Err(format!("{url}: HTTP {}", r.status()));
    }
    r.json::<Value>().await.map_err(|e| e.to_string())
}

/// 캐시가 오래됐거나 `force` 면 다시 받아 무료 목록을 만든다. 실패하면 마지막 캐시로.
pub async fn refresh(home: &Path, force: bool) -> Report {
    let d = dir(home);
    let mut report = Report::default();
    let catalog_path = d.join("zen-models.json");
    let cached_catalog = read_cache::<Vec<Entry>>(&catalog_path);
    let entries = match cached_catalog {
        Some(c) if !force && now().saturating_sub(c.fetched_at) < CATALOG_TTL_SECS => Some(c.value),
        cached => match fetch_json(ZEN_MODELS_URL).await.and_then(|v| parse_catalog(&v)) {
            Ok(fresh) => {
                write_cache(&catalog_path, &fresh);
                Some(fresh)
            }
            Err(e) => {
                report.warnings.push(crate::tr!("Zen 카탈로그: {e}", "Zen catalog: {e}"));
                cached.map(|c| c.value)
            }
        },
    };
    let meta_path = d.join("models-dev-metadata.json");
    let cached_meta = read_cache::<BTreeMap<String, Upstream>>(&meta_path);
    let meta = match cached_meta {
        Some(c) if !force && now().saturating_sub(c.fetched_at) < METADATA_TTL_SECS => c.value,
        cached => match fetch_json(MODELS_DEV_URL).await.and_then(|v| parse_models_dev(&v)) {
            Ok(fresh) => {
                write_cache(&meta_path, &fresh);
                fresh
            }
            Err(e) => {
                report.warnings.push(format!("models.dev: {e}"));
                cached.map(|c| c.value).unwrap_or_default()
            }
        },
    };
    let merged_path = d.join("merged-free-models.json");
    match entries {
        Some(entries) => {
            let (models, dropped) = resolve(&entries, &meta);
            if !models.is_empty() {
                write_cache(&merged_path, &models);
            }
            report.models = models;
            report.dropped = dropped;
        }
        None => report.models = cached(home).unwrap_or_default(),
    }
    report
}

/// 마지막으로 만든 무료 목록 (네트워크 없이)
pub fn cached(home: &Path) -> Option<Vec<FreeModel>> {
    read_cache::<Vec<FreeModel>>(&dir(home).join("merged-free-models.json")).map(|c| c.value)
}

/// `catalog = "opencode-free"` provider 의 모델 목록·창을 캐시된 무료 목록으로 바꾼다.
/// 캐시가 없으면 설정 파일의 목록을 그대로 쓴다.
pub fn apply(cfg: &mut Config, home: &Path) {
    let Some(models) = cached(home).filter(|m| !m.is_empty()) else { return };
    for p in cfg.providers.iter_mut().filter(|p| p.catalog.as_deref() == Some(CATALOG)) {
        p.models = models.iter().map(|m| m.id.clone()).collect();
        for m in &models {
            p.context_windows.insert(m.id.clone(), m.context_window);
        }
    }
}

/// 설정에 무료 카탈로그 provider 가 있으면 오래된 캐시를 갱신한다 (실패해도 조용히 캐시를 쓴다).
pub async fn refresh_if_needed(cfg: &Config, home: &Path, force: bool) -> Option<Report> {
    if !cfg.providers.iter().any(|p| p.catalog.as_deref() == Some(CATALOG)) {
        return None;
    }
    Some(refresh(home, force).await)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn entry(id: &str) -> Entry {
        Entry { id: id.into(), pricing: None, context: None }
    }

    #[test]
    fn free_rules_follow_priority_order() {
        let meta = parse_models_dev(&json!({"opencode": {"npm": "@ai-sdk/openai-compatible", "models": {
            "glm-5.3-flash-free": {"name": "GLM-5.3-Flash Free", "limit": {"context": 200000}},
            "old-free": {"status": "deprecated"},
            "jev-2-free": {"provider": {"api": "https://opencode.ai/zen/v1/systemone/"}},
            "gem-free": {"provider": {"npm": "@ai-sdk/google"}},
        }}}))
        .unwrap();
        let mut paid = entry("pricey-free");
        paid.pricing = Some(Pricing { input: Some(1.0), ..Default::default() });
        let mut zero = entry("zero-model");
        zero.pricing = Some(Pricing { input: Some(0.0), output: Some(0.0), ..Default::default() });
        let entries = vec![
            entry("glm-5.3-flash-free"),
            entry("big-pickle"),
            entry("claude-opus-5-5"),
            entry("old-free"),
            entry("jev-2-free"),
            entry("gem-free"),
            entry("jev-1.13-free"),
            paid,
            zero,
        ];
        let (free, dropped) = resolve(&entries, &meta);
        let ids: Vec<&str> = free.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["glm-5.3-flash-free", "big-pickle", "zero-model"]);
        assert_eq!(free[0].name, "GLM-5.3-Flash (Zen Free)");
        assert_eq!(free[0].context_window, 200_000);
        let why: BTreeMap<&str, &str> = dropped.iter().map(|(i, r)| (i.as_str(), *r)).collect();
        assert_eq!(why["claude-opus-5-5"], "insufficient-metadata", "모르면 무료가 아니다");
        assert_eq!(why["old-free"], "upstream-deprecated");
        assert_eq!(why["jev-2-free"], "unsupported-protocol");
        assert_eq!(why["gem-free"], "unsupported-protocol");
        assert_eq!(why["jev-1.13-free"], "manual-exclude-override");
        assert_eq!(why["pricey-free"], "explicit-paid-pricing", "가격이 id 보다 우선");
    }

    #[test]
    fn context_prefers_catalog_then_metadata_then_table_without_a_cap() {
        let up = Upstream { context: Some(300_000), ..Default::default() };
        let mut e = entry("nemotron-3.5-lightning-free");
        assert_eq!(context_for(&e, None), 1_000_000, "the model's max, not cut to 256K");
        assert_eq!(context_for(&entry("mimo-v2.6-flash-free"), None), 200_000);
        assert_eq!(context_for(&entry("unknown-free"), None), DEFAULT_CONTEXT);
        e.context = Some(64_000);
        assert_eq!(context_for(&e, Some(&up)), 64_000);
        assert_eq!(context_for(&entry("unknown-free"), Some(&up)), 300_000);
    }

    #[test]
    fn catalog_parse_skips_bad_entries_and_reads_pricing() {
        let v =
            json!({"data": [{"id": "a-free"}, {"nope": 1}, {"id": "b", "cost": {"input": 0, "cache": {"read": 0}}}]});
        let e = parse_catalog(&v).unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e[1].pricing.as_ref().unwrap().cache_read, Some(0.0));
        assert!(parse_catalog(&json!({"data": []})).is_err());
    }
}
