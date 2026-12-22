//! 화면·사용 설정 (`$XITA_HOME/settings.toml`). xita 가 쓰는 파일이라 손으로 쓴 config.toml 을 건드리지 않는다.
//!
//! - `language`: 화면 언어 (`ko` | `en`)
//! - `[context_windows]`: `"provider/model" = 토큰 수`. 설정·받아 온 목록보다 우선한다 (`/context-window`).
//! - `suggest`: 턴이 끝나면 다음 말을 제안한다 (빈 입력창에서 → 로 채운다). 기본 켜짐, `false` 면 끈다.
//! - `provider`·`model`·`effort`: 마지막에 고른 모델·추론 강도. 새 세션의 기본값이 된다 (config 의 default_provider·effort 보다 우선).
//! - `fallback`: 모델 대체 순서 (`"provider/model"` 목록). 있으면 config 의 `[fallback] chain` 대신 쓴다. 빈 목록은 끔 (`/fallback`).
//! - `tailscale`: 데몬이 이 맥의 Tailscale 주소(100.x)에도 붙을지. 기본 켬, `false` 면 127.0.0.1 만.
//! - `web`: xita 웹(데몬 `/app`)과 그 사이드바 API(`/v1/dev`, 터미널 포함)를 열지. 기본 켬, `false` 면 데몬이 막는다.
//! - `[web_brand]`: xita 웹 이름·아이콘 방식 (아이콘 바이트는 `$XITA_HOME/web-icon*` 파일, 데몬 `/v1/web/brand`).
//! - `[portfolio.models]`: 자가 관리 섹션별 모델 (`code_review`, `research`, `discover` …). `[portfolio.aside]`: 웹 조사용 Aside.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::Config;

pub const FILE: &str = "settings.toml";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 마지막에 쓴 추론 강도. 새 세션의 기본값이 된다 (`/effort default` 면 지운다)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// 모델 대체 순서. `None` 이면 config 의 `[fallback] chain`, 빈 목록이면 끔
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub context_windows: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggest: Option<bool>,
    /// ask 모드에서 "항상 허용"으로 저장한 종류 (`shell:cargo`, `files`, 도구 이름)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    /// 터미널이 뒤에 있을 때 턴이 끝나거나 승인을 기다리면 알림 (기본 켬)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify: Option<bool>,
    /// xita 웹을 열지 (기본 켬). xita 데스크탑 설정에서 바꾼다
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web: Option<bool>,
    /// xita 웹 이름·아이콘. xita 웹·데스크탑 설정이 데몬 `PUT /v1/web/brand` 로 바꾼다
    #[serde(default, skip_serializing_if = "WebBrand::is_empty")]
    pub web_brand: WebBrand,
    /// 이 맥의 Tailscale 주소에도 데몬을 붙일지 (기본 켬, `false` 면 127.0.0.1 만)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale: Option<bool>,
    /// 업데이트 채널 (`beta`·`stable`). 없으면 깔린 버전의 채널을 따른다. `xita update --beta/--stable`·설정 화면이 바꾼다
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_channel: Option<String>,
    /// 앱 현황 수집에 쓰는 키 파일 경로와 AI 분석 모델 (이 컴퓨터 전용, 키 내용은 담지 않는다)
    #[serde(default, skip_serializing_if = "PortfolioSettings::is_empty")]
    pub portfolio: PortfolioSettings,
    /// 이 버전이 모르는 키 (더 새 버전이 쓴 값). 그대로 다시 적는다 — 아래 `Unknown` 참고
    #[serde(flatten)]
    pub extra: Unknown,
}

/* 모르는 키 보존 (새)
 * 변경 전 정책: settings.toml 을 읽어 구조체로 바꾼 뒤 통째로 다시 썼다. 이 버전이 모르는 키는 저장할 때마다 사라졌다.
 * 변경 후 정책: 모르는 키는 `extra` 에 담았다가 저장할 때 그대로 다시 적는다 (최상위·[portfolio]·[portfolio.aside]).
 * 변경 이유: 업데이트 전에 띄워 둔 옛 xita cli 가 /models 등으로 설정을 저장하면, 새 버전이 적은 `auto_research = false` 가
 *   지워져 자동 조사가 꺼지지 않았다 (소유자 2026-11-04 "자동조사 스위치 안꺼짐").
 * 영향 범위: settings.toml 을 쓰는 모든 곳. 이 버전부터 보존하므로, 이미 떠 있는 옛 프로세스는 다시 띄워야 한다. */
pub type Unknown = BTreeMap<String, toml::Value>;

/// `[portfolio]` — 화면(xita 데스크탑·웹)이 고치는 값. 경로는 `~` 허용
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PortfolioSettings {
    /// Google Play 서비스 계정 키 파일
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub play_key: String,
    /// AdMob OAuth 클라이언트 파일 (`{"client_id","client_secret"}` 또는 Google 이 주는 `installed`/`web` 형식)
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub admob_client: String,
    /// 동의 후 데몬이 쓰는 토큰 파일. 비면 `$XITA_HOME/admob-token.json`
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub admob_token: String,
    /// Play 판매 보고서 버킷 (Play Console › 보고서 다운로드 › Cloud Storage URI, `gs://pubsite_prod_rev_…`)
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub play_sales_bucket: String,
    /// AI 분석에 쓸 provider·model. 비면 기본 선택
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub advice_provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub advice_model: String,
    /// 자동 조사(자가 관리의 섹션들) 전체. `None` = 켬. 끄면 스토어 기준 출시·버전 맞추기만 한다
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_research: Option<bool>,
    /// 꺼 둔 자가 관리 섹션 (`code_review`, `issues` …)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections_off: Vec<String>,
    /// 자가 관리 섹션별 모델 (`code_review = "provider/model"` …). 없는 섹션은 위 분석 모델을 따른다
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, String>,
    /// 자가 관리 섹션별 생각 깊이 (`growth = "medium"` …). 없는 섹션은 마지막에 쓴 값 → provider 기본
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub efforts: BTreeMap<String, String>,
    /// 웹 조사에 쓰는 Aside 브라우저 에이전트 (`aside` CLI)
    #[serde(default, skip_serializing_if = "AsideSettings::is_empty")]
    pub aside: AsideSettings,
    #[serde(flatten)]
    pub extra: Unknown,
}

/// `[portfolio.aside]` — 경쟁 앱·새 제품 웹 조사를 Aside 에 맡길지와 그 모델
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AsideSettings {
    /// 끔이면 쓰지 않는다. 없으면 `aside` 가 설치돼 있을 때 쓴다
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Aside 모델 (`openai/gpt-5.6-sol` 처럼). 비면 Aside 설정의 기본
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// 생각 깊이 (`low`…`max`, `ultrabrowse`). 비면 Aside 기본
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub effort: String,
    #[serde(flatten)]
    pub extra: Unknown,
}

impl AsideSettings {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// `[web_brand]` — xita 웹 탭·사이드바·홈 화면 이름과 아이콘. 다 비면 'Xita' 와 내장 아이콘
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct WebBrand {
    /// 이름. 비면 'Xita'
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// 아이콘 방식 `image`·`text`. 비면 내장 기본 아이콘
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub icon: String,
    /// `image` 원본 파일 확장자 (`svg`·`png`·`jpg`)
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub image: String,
    /// `text` 아이콘의 글자(1~2자·이모지)와 배경색 `#RRGGBB`
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub color: String,
    /// 아이콘이 바뀔 때마다 커진다 (주소 `?v=` 로 브라우저 캐시를 깬다)
    #[serde(default, skip_serializing_if = "is_zero")]
    pub version: u64,
    #[serde(flatten)]
    pub extra: Unknown,
}

impl WebBrand {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Settings {
    /// xita 웹을 열어 두는가 (적지 않았으면 켬)
    pub fn web_enabled(&self) -> bool {
        self.web != Some(false)
    }
}

impl PortfolioSettings {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

pub fn path(home: &Path) -> PathBuf {
    home.join(FILE)
}

/// 없거나 깨졌으면 기본값 (화면 설정 때문에 실행을 막지 않는다)
pub fn load(home: &Path) -> Settings {
    std::fs::read_to_string(path(home)).ok().and_then(|s| toml::from_str(&s).ok()).unwrap_or_default()
}

pub fn save(home: &Path, s: &Settings) -> Result<(), String> {
    let text = toml::to_string_pretty(s).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(home).map_err(|e| e.to_string())?;
    let head = "# xita 가 관리하는 화면·사용 설정 (/language, /models, /context-window, /fallback)\n";
    std::fs::write(path(home), format!("{head}{text}")).map_err(|e| e.to_string())
}

/// 하나만 바꿔 저장
pub fn update(home: &Path, f: impl FnOnce(&mut Settings)) -> Result<Settings, String> {
    let mut s = load(home);
    f(&mut s);
    save(home, &s)?;
    Ok(s)
}

/*
 * 변경 전 정책(기본 모델): 새 세션은 config 의 default_provider(내장 기본 lite)로 시작했다.
 * 변경 후 정책(기본 모델): `/models` 로 고른 provider·model 을 settings.toml 에 남기고 새 세션의 기본값으로 쓴다.
 *   내장 기본은 비어 있어 아무것도 고르지 않았으면 "선택된 모델 없음"으로 시작한다.
 * 변경 이유: 설치 직후 특정 provider(키가 필요한 특정 서버)를 강제하지 않고, 사용자가 고른 모델을 이어 쓰게.
 * 영향 범위: 새 세션(TUI·`xita run`·데몬·앱)의 기본 provider·model. `-p`·`-m` 을 주거나 이어가는 세션은 그대로.
 */
/*
 * 변경 전 정책: 모델 창 크기는 config(기본값·config.toml·providers.toml)와 provider 가 준 목록 메타데이터로만 정해졌다.
 * 변경 후 정책: settings.toml 의 `[context_windows]` 가 있으면 그 값이 마지막에 덮는다.
 * 변경 이유: `/context-window` 로 설정 파일을 고치지 않고 모델별 창 크기를 바꾸게.
 * 영향 범위: `ProviderSection.context_windows` → 압축 기준·/context-usage·선택기 표시. 없는 provider·모델 키는 무시.
 */
pub fn apply(cfg: &mut Config, home: &Path) {
    let s = load(home);
    // 마지막으로 고른 모델이 아직 있으면 새 세션의 기본값으로 (provider 가 사라졌으면 무시)
    if let Some(pid) = s.provider.filter(|pid| cfg.providers.iter().any(|p| &p.id == pid)) {
        cfg.default_provider = pid;
        cfg.default_model = s.model;
    }
    cfg.last_effort = s.effort;
    for (key, n) in s.context_windows {
        let Some((pid, model)) = key.split_once('/') else { continue };
        if let Some(p) = cfg.providers.iter_mut().find(|p| p.id == pid) {
            p.context_windows.insert(model.to_string(), n);
        }
    }
}

/*
 * 변경 전 정책: 모델 대체 순서는 config.toml `[fallback] chain` 을 손으로 고쳐야 정할 수 있었다 (기본 빈 목록 = 끔).
 * 변경 후 정책: settings.toml `fallback` 이 있으면 그 목록을 쓰고(빈 목록이면 끔), 없으면 config 값을 쓴다.
 *   `/fallback`·xita 데스크탑 설정·xita 웹 설정이 이 값을 고친다. 매 실패마다 파일을 다시 읽어 떠 있는 세션에도 바로 반영된다.
 * 변경 이유: 대체 순서를 사용자가 화면에서 지정하게 (소유자 요청 2026-11-02).
 * 영향 범위: 턴 단위 모델 대체(`Runner::fall_back`)와 기획 위저드의 대체 순서. 형식이 틀린 항목(`/` 없음)은 건너뛴다.
 */
/// 지금 쓰는 대체 순서 (`provider`, `model`)
pub fn fallback_chain(cfg: &Config, home: &Path) -> Vec<(String, String)> {
    let chain = load(home).fallback.unwrap_or_else(|| cfg.fallback.chain.clone());
    chain
        .iter()
        .filter_map(|e| e.split_once('/'))
        .filter(|(p, m)| !p.is_empty() && !m.is_empty())
        .map(|(p, m)| (p.to_string(), m.to_string()))
        .collect()
}

/*
 * 변경 전 정책: 최근 사용 모델 기록이 없었다. 폴백 제안은 설정된 chain 순서만 썼다.
 * 변경 후 정책: 폴백 시점에 최근 세션들의 마지막 요청 헤더에서 최근 사용 모델을 모은다(최신순, 중복 제거).
 *   매 턴 설정을 쓰지 않는다(워커 동시 실행에서 settings.toml 손상 방지) — 읽기 전용이라 안전하다.
 * 변경 이유: 폴백 제안을 최근에 사용했던 모델 기준으로 (소유자 2026-12-04).
 * 영향 범위: 폴백 카드 제안 목록. 폴백은 드물어 최근 세션 몇 개의 로그를 읽는 비용은 허용.
 */
/// 최근 사용 모델 목록 (최신이 앞, 중복 없음). 최근 세션의 마지막 요청 헤더에서 모은다. 폴백 제안에 쓴다.
pub fn recent_used_models(home: &Path) -> Vec<(String, String)> {
    let sessions = home.join("sessions");
    let mut logs: Vec<(std::time::SystemTime, std::path::PathBuf)> = std::fs::read_dir(&sessions)
        .map(|it| {
            it.filter_map(|e| {
                let log = e.ok()?.path().join("session.v1.jsonl");
                let m = std::fs::metadata(&log).ok()?.modified().ok()?;
                Some((m, log))
            })
            .collect()
        })
        .unwrap_or_default();
    logs.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
    let mut out: Vec<(String, String)> = Vec::new();
    for (_, log) in logs.into_iter().take(12) {
        let Ok(txt) = std::fs::read_to_string(&log) else { continue };
        let mut last: Option<(String, String)> = None;
        for line in txt.lines() {
            if !line.contains("request/header") {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line)
                && let (Some(p), Some(m)) = (v["provider"].as_str(), v["model"].as_str())
                && !p.is_empty()
                && !m.is_empty()
            {
                last = Some((p.to_string(), m.to_string()));
            }
        }
        if let Some(pm) = last
            && !out.contains(&pm)
        {
            out.push(pm);
        }
        if out.len() >= 8 {
            break;
        }
    }
    out
}

/// `200k`, `1m`, `1.5M`, `131072` → 토큰 수
pub fn parse_tokens(s: &str) -> Option<u64> {
    let t = s.trim().to_lowercase().replace([',', '_'], "");
    let (num, mul) = match t.chars().last()? {
        'k' => (&t[..t.len() - 1], 1_000.0),
        'm' => (&t[..t.len() - 1], 1_000_000.0),
        _ => (t.as_str(), 1.0),
    };
    let v: f64 = num.parse().ok()?;
    let n = (v * mul).round();
    (1_000.0..=100_000_000.0).contains(&n).then_some(n as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_used_models_reads_session_headers_newest_first() {
        let home = std::env::temp_dir().join(format!("xita-recent-models-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let sessions = home.join("sessions");
        let base = std::time::SystemTime::now();
        for (id, pm, age) in [("s-old", "alibaba/deepseek", 300u64), ("s-new", "zai/glm", 10)] {
            let dir = sessions.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            let (p, m) = pm.split_once('/').unwrap();
            let log = dir.join("session.v1.jsonl");
            std::fs::write(&log, format!("{{\"type\":\"request/header\",\"provider\":\"{p}\",\"model\":\"{m}\"}}\n"))
                .unwrap();
            let t = base - std::time::Duration::from_secs(age);
            std::fs::File::options().write(true).open(&log).unwrap().set_modified(t).unwrap();
        }
        let got = recent_used_models(&home);
        assert_eq!(
            got,
            vec![("zai".to_string(), "glm".to_string()), ("alibaba".to_string(), "deepseek".to_string())],
            "최신 세션의 모델이 앞"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn unknown_keys_survive_a_save() {
        let home = std::env::temp_dir().join(format!("xita-settings-extra-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            path(&home),
            "future = 1\n[portfolio]\nplay_key = \"k\"\nfuture_flag = false\n[portfolio.aside]\nfuture = \"x\"\n[future_table]\na = 2\n",
        )
        .unwrap();
        update(&home, |s| s.model = Some("m".into())).unwrap();
        let back: toml::Value = toml::from_str(&std::fs::read_to_string(path(&home)).unwrap()).unwrap();
        assert_eq!(back["future"].as_integer(), Some(1));
        assert_eq!(back["future_table"]["a"].as_integer(), Some(2));
        assert_eq!(back["portfolio"]["future_flag"].as_bool(), Some(false));
        assert_eq!(back["portfolio"]["play_key"].as_str(), Some("k"));
        assert_eq!(back["portfolio"]["aside"]["future"].as_str(), Some("x"));
        assert_eq!(back["model"].as_str(), Some("m"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn parses_token_sizes() {
        assert_eq!(parse_tokens("200k"), Some(200_000));
        assert_eq!(parse_tokens("1.5M"), Some(1_500_000));
        assert_eq!(parse_tokens("131,072"), Some(131_072));
        assert_eq!(parse_tokens("12"), None, "너무 작음");
        assert_eq!(parse_tokens("abc"), None);
    }

    #[test]
    fn portfolio_table_roundtrips() {
        let home = crate::config::test_home("settings-portfolio");
        update(&home, |s| {
            s.portfolio.play_key = "~/keys/play.json".into();
            s.portfolio.advice_model = "glm-5.3".into();
        })
        .unwrap();
        let text = std::fs::read_to_string(path(&home)).unwrap();
        assert!(text.contains("[portfolio]"), "{text}");
        let back = load(&home);
        assert_eq!(back.portfolio.play_key, "~/keys/play.json");
        assert_eq!(back.portfolio.admob_client, "");
        update(&home, |s| {
            s.portfolio.models.insert("code_review".into(), "claude/claude-opus-5-5".into());
            s.portfolio.aside.effort = "high".into();
            s.portfolio.auto_research = Some(false);
            s.portfolio.sections_off = vec!["issues".into()];
        })
        .unwrap();
        let text = std::fs::read_to_string(path(&home)).unwrap();
        assert!(text.contains("[portfolio.models]") && text.contains("[portfolio.aside]"), "{text}");
        assert_eq!(load(&home).portfolio.models["code_review"], "claude/claude-opus-5-5");
        let back = load(&home).portfolio;
        assert_eq!((back.auto_research, back.sections_off), (Some(false), vec!["issues".to_string()]));
        update(&home, |s| s.portfolio = PortfolioSettings::default()).unwrap();
        assert!(!std::fs::read_to_string(path(&home)).unwrap().contains("[portfolio]"), "비면 표를 쓰지 않는다");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn fallback_override_replaces_the_config_chain() {
        let home = crate::config::test_home("settings-fallback");
        let layers = crate::config::Layers { home: home.clone(), profile: None, patches: vec![] };
        let mut cfg = crate::config::load(&layers).unwrap();
        cfg.fallback.chain = vec!["zai/glm-5.3".into()];
        assert_eq!(fallback_chain(&cfg, &home), vec![("zai".into(), "glm-5.3".into())], "없으면 config 값");
        update(&home, |s| s.fallback = Some(vec!["claude/claude-opus-5-5".into(), "bad".into(), "m5/vendor/x".into()]))
            .unwrap();
        assert_eq!(
            fallback_chain(&cfg, &home),
            vec![("claude".into(), "claude-opus-5-5".into()), ("m5".into(), "vendor/x".into())]
        );
        update(&home, |s| s.fallback = Some(vec![])).unwrap();
        assert!(fallback_chain(&cfg, &home).is_empty(), "빈 목록은 끔");
        assert!(std::fs::read_to_string(path(&home)).unwrap().contains("fallback = []"));
        update(&home, |s| s.fallback = None).unwrap();
        assert_eq!(fallback_chain(&cfg, &home).len(), 1, "지우면 config 값으로");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn roundtrip_and_apply_override() {
        let home = crate::config::test_home("settings");
        assert_eq!(load(&home), Settings::default(), "없으면 기본값");
        update(&home, |s| {
            s.language = Some("en".into());
            s.context_windows.insert("zai/glm-5.3".into(), 64_000);
            s.context_windows.insert("nope/x".into(), 1_000);
        })
        .unwrap();
        assert_eq!(load(&home).language.as_deref(), Some("en"));
        let layers = crate::config::Layers { home: home.clone(), profile: None, patches: vec![] };
        let mut cfg = crate::config::load(&layers).unwrap();
        apply(&mut cfg, &home);
        let zai = cfg.providers.iter().find(|p| p.id == "zai").unwrap();
        assert_eq!(zai.window_for("glm-5.3"), 64_000);
        let _ = std::fs::remove_dir_all(&home);
    }
}
