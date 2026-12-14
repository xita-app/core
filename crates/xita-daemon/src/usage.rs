//! `/v1/usage` — 연결된 provider 의 사용량(5시간·주간·월간 창)과 예상 소진 시각. xita 웹 'AI 사용량'·xita 데스크탑이 읽는다.
//!
//! - provider 목록·키는 모델 요청과 같은 경로로 읽는다: config 층(`providers.toml` 행 포함)과 그 행의 `api_key_env` 키
//!   (`auth.toml`·환경변수·키체인). Claude 구독(`claude-cli`)은 키체인의 Claude Code 로그인을 쓴다.
//!   Alibaba Token Plan 은 이 기기의 `bl` CLI(`bl usage token-plan`, bl 자체의 콘솔 로그인)로 조회한다.
//! - 조회 결과는 프로세스 메모리에 5분 두고(실패도 같다), 실패하면 마지막 성공 값을 그대로 주고 `state` 만 바꾼다.
//!   429 를 받으면 Retry-After 만큼 그 provider 는 다시 부르지 않는다('새로 고침'도 이 미룸은 넘지 않는다).
//! - 키·토큰은 요청 헤더로만 쓰고, 응답·로그·에러 문구 어디에도 넣지 않는다. 바깥 응답 본문도 그대로 싣지 않는다.
//!
//! What the model sees: 없음 — 모델 요청(프롬프트·도구 스키마·메시지)을 만들거나 바꾸지 않는다.
//! Token effect: 없음.
//! KV Cache effect: 없음 — 요청 prefix 에 변화를 주지 않는다.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use xita_harness::config::{self, Layers, ProviderSection};
use xita_harness::{connect, secrets};

use crate::Shared;

/// 조회 결과를 들고 있는 시간 (초)
const TTL_SECS: i64 = 300;
/// provider 하나를 기다리는 최대 시간
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// 429 에 Retry-After 가 없을 때 미루는 시간 (초)
const RATE_LIMIT_DEFAULT_SECS: u64 = 60;
/// 주간으로 볼 가장 긴 창 (분). 7일에 여유를 둔 8일
const WEEKLY_MAX_MINUTES: i64 = 11_520;

const ZAI_URL: &str = "https://api.z.ai/api/monitor/usage/quota/limit";
const ALIBABA_URL: &str = "https://modelstudio.console.alibabacloud.com/data/api.json?action=zeldaEasy.broadscope-bailian.codingPlan.queryCodingPlanInstanceInfoV2&product=broadscope-bailian&api=queryCodingPlanInstanceInfoV2&currentRegionId=ap-southeast-1";
const ALIBABA_BODY: &str = r#"{"queryCodingPlanInstanceInfoRequest":{"commodityCode":"sfm_codingplan_public_intl"}}"#;
const CLAUDE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// `bl usage token-plan` 을 기다리는 최대 시간 (bl 안쪽 요청 시간제한보다 길게)
const BL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// bl 안쪽 HTTP 요청의 시간제한 (초)
const BL_REQUEST_TIMEOUT: &str = "12";
/// `bl` 실행 파일 이름
const BL_BIN: &str = "bl";

const LOGIN_REQUIRED: &str = "Claude Code 로그인이 필요합니다";
const BL_LOGIN_REQUIRED: &str = "bl CLI 로그인이 필요합니다 (bl auth login --console)";
/// Alibaba Coding Plan: 응답은 받았지만 이 키로는 사용량을 얻을 수 없다 (401·403·빈 응답)
const NO_ACCESS: &str = "이 키로는 사용량을 조회할 수 없습니다";
/// Alibaba Token Plan: 이 기기에 `bl` CLI 가 없다
const NO_BL: &str = "이 기기에 bl CLI 가 없습니다";
/// Gemini 구독: 이 기기에 `agy` CLI 가 없다
const NO_AGY: &str = "이 기기에 agy CLI 가 없습니다";
/// Gemini 구독: `agy usage` 가 사용량을 주지 못했다 (로그인 만료·출력 모양 변경)
const AGY_FAILED: &str = "agy CLI 가 사용량을 가져오지 못했습니다";
/// Alibaba Token Plan: bl 이 종료 코드 0 으로 사용량을 주지 못했다
const BL_FAILED: &str = "bl CLI 가 사용량을 가져오지 못했습니다";
/// Alibaba Token Plan: bl 은 응답했지만 이 계정의 사용량 값이 없다
const NO_QUOTA_DATA: &str = "이 계정에서 Token Plan 사용량을 찾을 수 없습니다";
const UNSUPPORTED_KIND: &str = "이 provider 는 사용량을 조회할 수 없습니다";
const NOT_FETCHED: &str = "아직 조회하지 않았습니다";

/* AI 사용량 조회 (새, 2026-11-26)
 * 변경 전 정책: 연결된 provider 의 5시간·주간 사용량을 볼 방법이 없었다. 데몬은 provider 키로 모델 요청만 보냈다.
 * 변경 후 정책: `GET /v1/usage` (같은 맥에서만, `?refresh=1` 은 캐시를 건너뛴다) 가 provider 마다
 *   5시간·주간·월간 창의 사용률·초기화 시각·예상 소진(pace) 을 계약 모양으로 준다. 종류별 조회 — Z.AI Coding Plan 은 API 키,
 *   Alibaba Token Plan 은 이 기기의 `bl` CLI (2026-11-26: API 키로는 Token Plan 키의 사용량을 얻을 수 없었다),
 *   Alibaba Coding Plan 은 API 키, Claude 구독은 키체인의 Claude Code 로그인. 그 밖은 `unsupported` 로 목록에만 보인다.
 *   조회는 provider 들을 동시에 하고(하나당 10초, bl 은 15초), 결과는 프로세스 메모리에 5분 둔다. 실패하면 마지막 성공 값을 주고
 *   `state` 는 실패 뜻으로 바꾼다. 429 는 Retry-After 만큼 다시 부르지 않는다.
 * 변경 이유: 각 provider 의 사용량과 소진 예상 시간을 xita 웹·xita 데스크탑에서 보게 (소유자 2026-11-26).
 * 영향 범위: 읽기 전용 API 하나. 키는 조회 요청의 헤더로만 쓰이고 응답·로그·에러 문구에는 어떤 비밀 값도 들어가지 않는다.
 *   bl 은 최소 환경(PATH·HOME·LANG)으로 띄우고 stdout 만 읽는다 — bl 의 로그인 정보(쿠키·토큰)는 bl 이 스스로 쓰고 여기로 오지 않는다. */
pub fn routes() -> Router<Shared> {
    Router::new().route("/v1/usage", get(usage)).route("/v1/usage/trend", get(trend))
}

#[derive(Deserialize, Default)]
struct UsageQuery {
    #[serde(default)]
    refresh: Option<String>,
}

/// 어느 기기에서 온 요청이든 받는다 — `/v1/providers` 와 달리 키를 바꾸지 않고, 응답에는 사용률·시각만 실려 비밀값이 없다.
/// 데몬 토큰 인증은 전역 미들웨어가 한다. 다른 기기에서 연 xita 웹도 이 화면을 본다 (2026-11-26)
async fn usage(State(st): State<Shared>, Query(q): Query<UsageQuery>) -> Json<Value> {
    // `1`·`true` 면 캐시 수명을 건너뛰고 다시 조회한다 (429 로 미룬 것은 그대로)
    let refresh = q.refresh.as_deref().is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    Json(collect(&st.home, refresh, &Real, cache(), crate::portfolio::dates::now_secs() as i64).await)
}

#[derive(Deserialize, Default)]
struct TrendQuery {
    hours: Option<i64>,
}

/* 사용량 추이 (새, 2026-12-06)
 * 변경 전 정책: 없음 — provider 가 주는 건 지금 남은 % 스냅샷 한 장이라 시간별 추이를 볼 방법이 없었다.
 * 변경 후 정책: `/v1/usage` 를 부를 때마다 성공한 창의 사용률을 5분 간격으로 `cache/usage-history.json` 에 쌓고
 *   (7일을 넘은 샘플은 버린다), `GET /v1/usage/trend?hours=24` 로 그 샘플을 돌려준다.
 *   provider 가 추이를 주지 않는 만큼 xita 가 직접 쌓는다 — 샘플이 쌓인 시점부터의 추이만 볼 수 있다.
 * 변경 이유: 사용량 화면에서 창별 추이 그래프를 보게 (소유자 2026-12-06).
 * 영향 범위: 읽기 전용 API 하나와 캐시 파일 하나. 샘플에는 시각과 사용률뿐이라 비밀값은 없다. */
async fn trend(State(st): State<Shared>, Query(q): Query<TrendQuery>) -> Json<Value> {
    let hours = q.hours.unwrap_or(24).clamp(1, TREND_MAX_HOURS);
    let home = st.home.clone();
    let now = crate::portfolio::dates::now_secs() as i64;
    Json(tokio::task::spawn_blocking(move || trend_json(&home, hours, now)).await.unwrap_or_default())
}

/// 프로세스에 하나. provider id → 마지막 조회
type Cache = Mutex<HashMap<String, Entry>>;

fn cache() -> &'static Cache {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---- 사용량 추이 -----------------------------------------------------------------

/// 창 하나를 5분에 한 번 담는다 (사용량 화면이 60초마다 읽어도 샘플은 이 간격)
const SAMPLE_GAP_SECS: i64 = 300;
/// 7일이 지난 샘플은 버린다
const HISTORY_KEEP_SECS: i64 = 7 * 24 * 3600;
const TREND_MAX_HOURS: i64 = 168;

/// provider id → 창 라벨 → (시각, 사용률) 샘플
#[derive(Default)]
struct History {
    /// 처음 접근할 때 파일에서 한 번만 읽는다 (전역 값이라 home 을 모르므로)
    loaded: bool,
    providers: BTreeMap<String, BTreeMap<String, Vec<(i64, f64)>>>,
}

/* home 별로 따로 둔다 (정책, 2026-12-06)
 * 프로세스에 하나지만 키는 home — 프로덕션은 홈이 하나라 같고, 테스트는 임시 홈마다 격리된다.
 * 전역 하나를 여러 테스트가 나눠 쓰면 서로 다른 시각(실시간·고정값)을 쓰는 테스트의 prune 이
 * 남의 샘플을 지워버렸다 (trend 테스트 간헐 실패 실측). */
fn history(home: &Path) -> Arc<Mutex<History>> {
    static HISTORIES: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<History>>>>> = OnceLock::new();
    let map = HISTORIES.get_or_init(Default::default);
    let mut g = lock(map);
    g.entry(home.to_path_buf()).or_default().clone()
}

fn history_path(home: &Path) -> PathBuf {
    home.join("cache").join("usage-history.json")
}

fn load_history(home: &Path) -> History {
    let Ok(text) = std::fs::read_to_string(history_path(home)) else {
        return History { loaded: true, ..Default::default() };
    };
    History { loaded: true, providers: serde_json::from_str(&text).unwrap_or_default() }
}

/// 성공한 창의 사용률을 샘플로 쌓고 파일에 적는다. 실패해도 조용히 넘어간다 — 추이는 부가 그림이다
fn record_samples(home: &Path, samples: &[(String, Vec<(String, f64)>)], now: i64) {
    let hist = history(home);
    let mut h = lock(&hist);
    if !h.loaded {
        *h = load_history(home);
    }
    let mut changed = false;
    for (id, windows) in samples {
        let entry = h.providers.entry(id.clone()).or_default();
        for (label, pct) in windows {
            let pts = entry.entry(label.clone()).or_default();
            // 마지막 샘플에서 SAMPLE_GAP_SECS 가 지났을 때만 담는다
            if pts.last().is_some_and(|(t, _)| now - *t < SAMPLE_GAP_SECS) {
                continue;
            }
            pts.push((now, (pct * 10.0).round() / 10.0));
            changed = true;
        }
    }
    // 오래된 샘플은 버린다
    for windows in h.providers.values_mut() {
        for pts in windows.values_mut() {
            pts.retain(|(t, _)| now - *t <= HISTORY_KEEP_SECS);
        }
        windows.retain(|_, pts| !pts.is_empty());
    }
    h.providers.retain(|_, windows| !windows.is_empty());
    if !changed {
        return;
    }
    // 임시 파일에 쓰고 이름을 바꾼다 — 절반쯤 쓴 파일을 읽는 일이 없게
    let file = history_path(home);
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = file.with_extension("json.tmp");
    if std::fs::write(&tmp, serde_json::to_string(&h.providers).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, &file);
    }
}

fn trend_json(home: &Path, hours: i64, now: i64) -> Value {
    let hist = history(home);
    let mut h = lock(&hist);
    if !h.loaded {
        *h = load_history(home);
    }
    let from = now - hours.min(TREND_MAX_HOURS) * 3600;
    let providers: Vec<Value> = h
        .providers
        .iter()
        .map(|(id, windows)| {
            json!({
                "id": id,
                "windows": windows.iter().map(|(label, pts)| json!({
                    "label": label,
                    "points": pts.iter().filter(|(t, _)| *t >= from).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({ "hours": hours, "from": from, "to": now, "providers": providers })
}

// ---- 조회 모임 -----------------------------------------------------------------

/* 조회 모임 (새 함수)
 * 변경 전 정책: 없음.
 * 변경 후 정책: 설정의 provider 를 모두 나열하고, 캐시가 살아 있는 것은 다시 부르지 않으며 나머지는 동시에 조회해
 *   캐시에 적은 뒤 계약 모양으로 묶는다. `fetched_at` 은 이 응답을 만든 시각, 창마다의 예상 소진은 그 시각으로 계산한다.
 * 변경 이유: 여러 화면이 60초마다 읽어도 provider 에 요청이 쌓이지 않게.
 * 영향 범위: `GET /v1/usage` 의 응답. 바깥 조회(`wire`)·캐시·시각은 호출자가 정한다 (테스트는 가짜를 끼운다). */
async fn collect(home: &Path, refresh: bool, wire: &dyn Wire, cache: &Cache, now: i64) -> Value {
    // 키 찾기가 키체인을 볼 수 있어 설정 읽기는 다른 스레드에서
    let targets = {
        let home: PathBuf = home.to_path_buf();
        tokio::task::spawn_blocking(move || targets(&home)).await.unwrap_or_default()
    };
    // 잠금은 await 중에 쥐지 않는다. 429 로 미룬 것은 새로 고침으로도 다시 부르지 않는다
    let due: Vec<&Target> = {
        let map = lock(cache);
        targets
            .iter()
            // 응답 머리 값은 파일을 읽기만 하므로 5분 캐시를 건너뛰고 늘 새로 읽는다
            .filter(|t| {
                t.fetchable()
                    && (t.kind == Kind::Headers
                        || !map.get(&t.id).is_some_and(|e| e.deferred(now) || (!refresh && e.fresh(now))))
            })
            .collect()
    };
    let fetched = futures::future::join_all(due.iter().map(|t| async move { (t, fetch(t, wire, now).await) })).await;
    let (providers, samples) = {
        let mut map = lock(cache);
        for (t, result) in fetched {
            map.entry(t.id.clone()).or_default().record(result, now);
        }
        let providers: Vec<Value> = targets.iter().map(|t| provider_json(t, map.get(&t.id), now)).collect();
        // 추이 샘플: 성공한 창의 사용률을 5분 간격으로 쌓는다
        let samples: Vec<(String, Vec<(String, f64)>)> = targets
            .iter()
            .filter_map(|t| {
                let ok = map.get(&t.id)?.ok.as_ref()?;
                let windows: Vec<(String, f64)> =
                    ok.windows.iter().filter_map(|w| w.used_percent.map(|p| (w.label.to_string(), p))).collect();
                (!windows.is_empty()).then(|| (t.id.clone(), windows))
            })
            .collect();
        (providers, samples)
    };
    // 파일 쓰기는 잠금 밖 다른 스레드에서
    if !samples.is_empty() {
        let home = home.to_path_buf();
        let _ = tokio::task::spawn_blocking(move || record_samples(&home, &samples, now)).await;
    }
    json!({ "fetched_at": now, "providers": providers })
}

/// provider 의 마지막 조회
#[derive(Debug, Clone, Default, PartialEq)]
struct Entry {
    /// 마지막으로 바깥을 조회한 시각 (성공·실패 모두)
    checked_at: i64,
    /// 마지막으로 성공한 값. 뒤의 조회가 실패해도 지우지 않는다
    ok: Option<Snapshot>,
    /// 마지막 조회가 실패한 까닭 (성공했으면 None)
    failed: Option<Failure>,
    /// 429 뒤 이 시각까지는 다시 조회하지 않는다
    retry_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
struct Snapshot {
    updated_at: i64,
    windows: Vec<Window>,
}

/* 캐시 항목 (새 타입)
 * 변경 전 정책: 없음.
 * 변경 후 정책: 조회한 시각부터 5분은 다시 부르지 않는다(실패도 같다). 실패해도 앞서 성공한 값은 남겨 두고,
 *   429 는 Retry-After 만큼 더 미룬다. `refresh` 는 5분 수명만 건너뛴다.
 * 변경 이유: 사용량은 자주 바뀌지 않고, 창이 열려 있으면 60초마다 읽힌다.
 * 영향 범위: 프로세스 메모리뿐 — 데몬을 다시 띄우면 비어 있다. */
impl Entry {
    /// 429 로 미룬 중인가 — 새로 고침으로도 넘지 않는다
    fn deferred(&self, now: i64) -> bool {
        self.retry_at.is_some_and(|t| now < t)
    }

    /// 다시 조회하지 않아도 되는가: 미룬 중이거나 5분 안에 조회했다
    fn fresh(&self, now: i64) -> bool {
        self.deferred(now) || now.saturating_sub(self.checked_at) < TTL_SECS
    }

    fn record(&mut self, result: Result<Vec<Window>, Failure>, now: i64) {
        self.checked_at = now;
        self.retry_at = None;
        match result {
            Ok(windows) => {
                self.ok = Some(Snapshot { updated_at: now, windows });
                self.failed = None;
            }
            Err(Failure::RateLimited(secs)) => {
                self.retry_at = Some(now.saturating_add(secs as i64));
                self.failed = Some(Failure::RateLimited(secs));
            }
            Err(f) => self.failed = Some(f),
        }
    }
}

// ---- 설정 → 조회 대상 ----------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Zai,
    Gemini,
    Alibaba,
    Claude,
    /// 조회 API 없이 모델 응답 머리로 한도를 알려 주는 HTTP provider (EXAONE 등) — 마지막 응답 값을 보인다
    Headers,
    Unsupported,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Zai => "zai",
            Self::Gemini => "gemini",
            Self::Alibaba => "alibaba",
            Self::Claude => "claude",
            Self::Headers => "headers",
            Self::Unsupported => "unsupported",
        }
    }

    /// 사용량을 조회하는 방법이 있는 종류인가
    fn fetchable(self) -> bool {
        self != Self::Unsupported
    }
}

/// 조회 대상: 설정의 provider 행 하나
struct Target {
    id: String,
    name: String,
    kind: Kind,
    /// 조회에 쓰는 API 키. Claude 구독·Alibaba Token Plan 은 없다 (각각 키체인의 로그인, bl 의 로그인을 쓴다)
    key: Option<String>,
    /// Alibaba 를 `bl` CLI 로 조회하는가 (Token Plan). Coding Plan 은 API 로 조회한다
    token_plan: bool,
    /// `Headers`: 이 provider 의 마지막 모델 응답 머리 (하네스가 `cache/rate-limits.json` 에 남긴 것)
    headers: Option<xita_harness::ratelimits::Snapshot>,
}

// 머리 값에 키가 들어가므로 Debug 는 키가 있는지만 보인다 (로그에 새지 않게)
impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Target")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("key", &self.key.is_some())
            .field("token_plan", &self.token_plan)
            .field("headers", &self.headers.is_some())
            .finish()
    }
}

impl Target {
    fn fetchable(&self) -> bool {
        self.kind.fetchable()
    }
}

/// 설정의 provider 들. 설정을 읽지 못하면 빈 목록 (데몬은 설정이 깨지면 애초에 뜨지 않는다)
fn targets(home: &Path) -> Vec<Target> {
    let layers = Layers { home: home.to_path_buf(), profile: None, patches: vec![] };
    let Ok(cfg) = config::load(&layers) else { return vec![] };
    let recorded = xita_harness::ratelimits::load(&xita_harness::ratelimits::path(home));
    cfg.providers.iter().map(|p| target(p, home, &recorded)).collect()
}

/* 응답 머리로 보는 사용량 (새, 2026-12-11)
 * 변경 전 정책: 전용 조회 방법(Z.AI·Alibaba·Claude·Gemini)이 없는 provider 는 모두 '지원 안 함'이었다.
 * 변경 후 정책: 그런 HTTP provider 라도 하네스가 모델 응답 머리의 한도를 남겨 둔 적이 있으면 종류 `headers` 로 그 값을 보인다.
 *   남긴 적이 없으면(머리를 주지 않는 provider·아직 안 쓴 provider) 전처럼 '지원 안 함'이다. CLI 형식은 머리가 없어 해당 없다.
 * 변경 이유: EXAONE 은 조회 API 없이 응답 머리로만 일·분·초 호출 한도를 준다 (사용자 2026-12-11).
 * 영향 범위: 전용 조회 방법이 없는 HTTP provider 의 사용량 항목. 바깥 요청은 늘지 않는다(파일만 읽는다). */
fn target(p: &ProviderSection, home: &Path, recorded: &BTreeMap<String, xita_harness::ratelimits::Snapshot>) -> Target {
    // 프리셋을 적지 않은 손으로 쓴 행은 id 가 프리셋 이름이면 그 프리셋으로 본다 (`connect::profiles` 와 같다)
    let preset = p.preset.as_deref().or(Some(p.id.as_str())).filter(|id| connect::preset(id).is_some());
    let name = preset.and_then(connect::preset).map_or_else(|| p.id.clone(), |ps| ps.name.to_string());
    let headers = (kind_of(p) == Kind::Unsupported && !config::is_cli_api(&p.api))
        .then(|| recorded.get(&p.id).cloned())
        .flatten();
    Target {
        id: p.id.clone(),
        name,
        kind: if headers.is_some() { Kind::Headers } else { kind_of(p) },
        key: p.api_key_env.as_deref().and_then(|env| secrets::lookup(home, env)).map(|(k, _)| k),
        token_plan: kind_of(p) == Kind::Alibaba && token_plan(p),
        headers,
    }
}

/* Alibaba 조회 방법 가르기 (새 함수, 2026-11-26)
 * 변경 전 정책: 없음 — Alibaba 는 모두 API 키로 조회했다.
 * 변경 후 정책: 주소 호스트가 `token-plan.…` 이면 Token Plan(bl CLI), 그 밖의 `*.aliyuncs.com` 은 Coding Plan(API 키).
 *   주소가 둘 다 아니면 프리셋 `alibaba`(Alibaba Token Plan) 여부로 정한다.
 * 변경 이유: Token Plan 키로는 Coding Plan quota API 에서 사용량을 얻을 수 없었다 — Token Plan 은 bl 로만 조회된다.
 * 영향 범위: kind `alibaba` 인 provider 의 조회 경로. 응답 계약(kind·state·windows)은 그대로다. */
fn token_plan(p: &ProviderSection) -> bool {
    let h = host(&p.base_url);
    if h.starts_with("token-plan.") {
        return true;
    }
    if h.ends_with(".aliyuncs.com") {
        return false;
    }
    p.preset.as_deref() == Some("alibaba")
}

/// 조회 방식: `claude-cli` 는 Claude 구독. 그 밖은 프리셋, 프리셋이 없으면 주소의 호스트로 종류를 정한다
fn kind_of(p: &ProviderSection) -> Kind {
    if p.api == "claude-cli" {
        return Kind::Claude;
    }
    if p.api == "agy-cli" {
        return Kind::Gemini;
    }
    match p.preset.as_deref().unwrap_or_default() {
        "zai" => Kind::Zai,
        "alibaba" => Kind::Alibaba,
        _ => match host(&p.base_url).as_str() {
            "api.z.ai" => Kind::Zai,
            h if h.ends_with(".aliyuncs.com") => Kind::Alibaba,
            _ => Kind::Unsupported,
        },
    }
}

/// `https://api.z.ai/api/…` → `api.z.ai` (소문자)
fn host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split(['/', '?', '#']).next().unwrap_or_default().to_ascii_lowercase()
}

fn provider_json(t: &Target, entry: Option<&Entry>, now: i64) -> Value {
    let (state, error, updated_at, windows): (&str, Option<String>, Option<i64>, &[Window]) = if !t.fetchable() {
        ("unsupported", Some(UNSUPPORTED_KIND.into()), None, &[])
    } else {
        match entry {
            // 조회가 끝난 적이 없다 — 일어나면 안 되지만 실패로 답한다
            None => ("error", Some(NOT_FETCHED.into()), None, &[]),
            Some(e) => {
                let snapshot = e.ok.as_ref().map(|s| (s.updated_at, s.windows.as_slice()));
                match &e.failed {
                    None => ("ok", None, snapshot.map(|(at, _)| at), snapshot.map_or(&[], |(_, w)| w)),
                    Some(f) => (
                        f.state(),
                        Some(f.message(e, now)),
                        snapshot.map(|(at, _)| at),
                        snapshot.map_or(&[], |(_, w)| w),
                    ),
                }
            }
        }
    };
    // 응답 머리 값의 시각은 조회한 때가 아니라 그 응답을 받은 때다
    let updated_at = match &t.headers {
        Some(s) if t.kind == Kind::Headers => Some(s.at),
        _ => updated_at,
    };
    json!({
        "id": t.id,
        "name": t.name,
        "kind": t.kind.as_str(),
        "state": state,
        "error": error,
        "updated_at": updated_at,
        "windows": windows.iter().map(|w| w.value(now)).collect::<Vec<_>>(),
    })
}

/// 조회 실패의 까닭. 사람이 읽을 설명은 [`Failure::message`] 가 만든다 — 비밀 값과 바깥 응답 본문은 넣지 않는다
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    NoKey,
    /// 로그인이 필요하다 (Claude Code·bl CLI)
    Login(&'static str),
    Unsupported(&'static str),
    /// `bl` 이 사용량을 주지 못했다 (출력에 로그인 안내는 없다)
    BlFailed,
    /// `agy usage` 가 사용량을 주지 못했다
    AgyFailed,
    /// Retry-After 초 (없었으면 기본값)
    RateLimited(u64),
    Http(u16),
    Timeout,
    Unreachable,
    BadResponse,
}

impl Failure {
    fn state(&self) -> &'static str {
        match self {
            Self::Login(_) => "login_required",
            Self::Unsupported(_) => "unsupported",
            _ => "error",
        }
    }

    fn message(&self, entry: &Entry, now: i64) -> String {
        match self {
            Self::NoKey => "API 키가 없습니다".into(),
            Self::Login(m) => (*m).into(),
            Self::Unsupported(m) => (*m).into(),
            Self::BlFailed => BL_FAILED.into(),
            Self::AgyFailed => AGY_FAILED.into(),
            Self::RateLimited(_) => {
                format!("요청이 많아 {}초 뒤에 다시 조회합니다", entry.retry_at.map_or(1, |t| (t - now).max(1)))
            }
            Self::Http(code) => format!("사용량 서버가 요청을 거절했습니다 (HTTP {code})"),
            Self::Timeout => "사용량 서버 응답이 시간을 넘겼습니다".into(),
            Self::Unreachable => "사용량 서버에 연결하지 못했습니다".into(),
            Self::BadResponse => "사용량 서버의 응답을 읽을 수 없습니다".into(),
        }
    }
}

// ---- 바깥 조회 -----------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    Get,
    Post,
}

/// 바깥으로 보내는 요청. 머리 값에 키가 들어가므로 Debug 를 붙이지 않는다 (로그에 새지 않게)
#[derive(Clone, PartialEq, Eq)]
struct Request {
    method: Method,
    url: String,
    headers: Vec<(&'static str, String)>,
    body: Option<String>,
}

impl Request {
    fn get(url: &str) -> Self {
        Self { method: Method::Get, url: url.to_string(), headers: vec![], body: None }
    }

    fn post(url: &str, body: &str) -> Self {
        Self { method: Method::Post, url: url.to_string(), headers: vec![], body: Some(body.to_string()) }
    }

    fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    fn bearer(self, secret: &str) -> Self {
        self.header("Authorization", format!("Bearer {secret}"))
    }

    /// 머리 값 (테스트가 보낸 요청을 확인할 때만 쓴다)
    #[cfg(test)]
    fn header_value(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| *k == name).map(|(_, v)| v.as_str())
    }
}

/// 바깥 요청이 실패한 모양. 응답 본문은 담지 않는다
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpError {
    Status(u16),
    RateLimited(Option<u64>),
    Timeout,
    Transport,
}

impl HttpError {
    fn failure(self, kind: Kind) -> Failure {
        match self {
            Self::RateLimited(secs) => Failure::RateLimited(secs.unwrap_or(RATE_LIMIT_DEFAULT_SECS)),
            Self::Status(401 | 403) if kind == Kind::Claude => Failure::Login(LOGIN_REQUIRED),
            Self::Status(401 | 403) if kind == Kind::Alibaba => Failure::Unsupported(NO_ACCESS),
            Self::Status(code) => Failure::Http(code),
            Self::Timeout => Failure::Timeout,
            Self::Transport => Failure::Unreachable,
        }
    }
}

/// `bl usage token-plan` 이 실패한 모양. bl 의 출력(로그인 정보가 섞일 수 있다)은 담지 않는다
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlError {
    /// 이 기기에 `bl` 실행 파일이 없다
    Missing,
    /// bl 에 콘솔 로그인이 없다(또는 로그인이 지났다)
    Login,
    /// 그 밖: 0 이 아닌 종료 코드, 또는 0 인데 사용량 JSON 이 아니다
    Failed,
    Timeout,
}

impl BlError {
    fn failure(self) -> Failure {
        match self {
            Self::Missing => Failure::Unsupported(NO_BL),
            Self::Login => Failure::Login(BL_LOGIN_REQUIRED),
            Self::Failed => Failure::BlFailed,
            Self::Timeout => Failure::Timeout,
        }
    }
}

/// `bl` 실행의 결과: stdout (사용량 JSON) 또는 실패 모양
type BlReply = Result<String, BlError>;

/// 바깥 요청의 결과: 2xx 응답 본문 또는 실패 모양
type Reply = Result<String, HttpError>;

/// 바깥 조회 (HTTP·키체인·`bl` CLI). 테스트가 가짜로 바꾼다
trait Wire: Send + Sync {
    /// 요청을 보내고 2xx 응답 본문을 돌려준다
    fn send(&self, r: Request) -> BoxFuture<'_, Reply>;
    /// Claude Code 로그인 토큰 (키체인). 없으면 None
    fn claude_token(&self) -> BoxFuture<'_, Option<String>>;
    /// `bl usage token-plan --output json` 의 stdout (사용량 JSON)
    fn bl_token_plan(&self) -> BoxFuture<'_, BlReply>;
    /// `agy usage` 의 stdout (탭 네 칸 줄)
    fn agy_usage(&self) -> BoxFuture<'_, AgyReply>;
}

/// `agy usage` 실패
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgyError {
    /// 이 기기에 agy 가 없다
    Missing,
    /// 종료 코드가 0 이 아니거나 stdout 이 비었다
    Failed,
    Timeout,
}

impl AgyError {
    fn failure(self) -> Failure {
        match self {
            Self::Missing => Failure::Unsupported(NO_AGY),
            Self::Failed => Failure::AgyFailed,
            Self::Timeout => Failure::Timeout,
        }
    }
}

type AgyReply = Result<String, AgyError>;

/// 실제 조회: reqwest (요청 하나에 10초), macOS 키체인, `bl` CLI
struct Real;

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| reqwest::Client::builder().timeout(TIMEOUT).build().expect("reqwest client"))
}

/// 키체인 읽기 허락. macOS 가 허용 창을 보이면 한 읽기가 오래 멈출 수 있어 한 번에 하나만 하게 한다
fn keychain_gate() -> &'static tokio::sync::Semaphore {
    static GATE: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    GATE.get_or_init(|| tokio::sync::Semaphore::new(1))
}

impl Wire for Real {
    fn send(&self, r: Request) -> BoxFuture<'_, Reply> {
        Box::pin(async move {
            let mut rb = if r.method == Method::Get { client().get(&r.url) } else { client().post(&r.url) };
            for (name, value) in &r.headers {
                rb = rb.header(*name, value.as_str());
            }
            if let Some(body) = &r.body {
                rb = rb.header(reqwest::header::CONTENT_TYPE, "application/json").body(body.clone());
            }
            let resp =
                rb.send().await.map_err(|e| if e.is_timeout() { HttpError::Timeout } else { HttpError::Transport })?;
            let status = resp.status().as_u16();
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<f64>().ok())
                .filter(|s| s.is_finite() && *s > 0.0)
                .map(|s| (s.ceil() as u64).clamp(1, 86_400));
            if status == 429 {
                return Err(HttpError::RateLimited(retry_after));
            }
            if !(200..300).contains(&status) {
                return Err(HttpError::Status(status));
            }
            resp.text().await.map_err(|e| if e.is_timeout() { HttpError::Timeout } else { HttpError::Transport })
        })
    }

    fn claude_token(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(async move {
            // 10초를 넘기면 로그인 필요로 본다. 허락은 읽기가 끝날 때까지 쥐어, 허용 창을 기다리는 읽기 위에 다른 읽기가 쌓이지 않게 한다
            tokio::time::timeout(TIMEOUT, async move {
                let permit = keychain_gate().acquire().await.ok()?;
                tokio::task::spawn_blocking(move || {
                    let _held = permit;
                    keychain_token()
                })
                .await
                .ok()
                .flatten()
            })
            .await
            .ok()
            .flatten()
        })
    }

    fn bl_token_plan(&self) -> BoxFuture<'_, BlReply> {
        Box::pin(async move {
            // 찾기는 파일 몇 개를 보는 일이라 그냥 한다 (bl 을 나중에 설치해도 다음 조회에서 보이게)
            let bl = tokio::task::spawn_blocking(find_bl).await.ok().flatten().ok_or(BlError::Missing)?;
            let mut cmd = bl_command(&bl);
            let out = tokio::time::timeout(BL_TIMEOUT, cmd.output()).await.map_err(|_| BlError::Timeout)?;
            let out =
                out.map_err(
                    |e| if e.kind() == std::io::ErrorKind::TimedOut { BlError::Timeout } else { BlError::Failed },
                )?;
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            if !out.status.success() {
                // stderr 는 로그인 안내가 있는지 보는 데만 쓰고 남기지 않는다
                return Err(bl_error(&format!("{stdout}\n{}", String::from_utf8_lossy(&out.stderr))));
            }
            Ok(stdout)
        })
    }

    fn agy_usage(&self) -> BoxFuture<'_, AgyReply> {
        Box::pin(async move {
            // 찾기는 파일 몇 개를 보는 일이라 그냥 한다 (agy 를 나중에 설치해도 다음 조회에서 보이게)
            let agy = tokio::task::spawn_blocking(find_agy).await.ok().flatten().ok_or(AgyError::Missing)?;
            let out = tokio::time::timeout(BL_TIMEOUT, agy_command(&agy).output())
                .await
                .map_err(|_| AgyError::Timeout)?
                .map_err(|_| AgyError::Failed)?;
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            if !out.status.success() || stdout.trim().is_empty() {
                return Err(AgyError::Failed);
            }
            Ok(stdout)
        })
    }
}

/* `agy` 찾기·실행 (새, 2026-12-05)
 * 변경 전 정책: 없음 — Gemini 구독 사용량은 조회하지 않았다.
 * 변경 후 정책: `agy` 는 ①데몬의 PATH ②`~/.local/bin`(공식 설치 위치) ③`/opt/homebrew/bin` 순으로 찾는다.
 *   `agy usage` 를 15초 한도로 실행하고 stdout 만 결과로 쓴다. 환경은 PATH(agy 칸을 앞에)·HOME·LANG 세 가지만 넘긴다.
 * 변경 이유: Gemini 구독 사용량은 agy CLI 로만 조회된다 (`agy usage` 실측 2026-12-05: 모델군별 5시간·주간 남은 비율).
 *   agy 는 launchd 의 좁은 PATH 에 없는 `~/.local/bin` 에 설치된다.
 * 영향 범위: kind `gemini` 인 provider 의 조회. 다른 provider 와 응답 계약은 그대로다. */
fn find_agy() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).filter(|d| !d.as_os_str().is_empty()).collect())
        .unwrap_or_default();
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        dirs.push(home.join(".local").join("bin"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.into_iter().map(|d| d.join("agy")).find(|p| p.is_file())
}

/// `agy usage` 명령. 환경은 PATH(agy 칸을 앞에)·HOME·LANG 만
fn agy_command(agy: &Path) -> tokio::process::Command {
    use std::process::Stdio;
    let mut path = agy.parent().map(Path::to_path_buf).unwrap_or_default().into_os_string();
    if let Some(p) = std::env::var_os("PATH") {
        path.push(":");
        path.push(&p);
    }
    let mut cmd = tokio::process::Command::new(agy);
    cmd.arg("usage")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("PATH", path)
        .env("HOME", std::env::var_os("HOME").unwrap_or_default())
        .env("LANG", "en_US.UTF-8");
    // 15초를 넘겨 명령이 버려지면 agy 도 함께 멈춘다
    cmd.kill_on_drop(true);
    cmd
}

/* `bl` 실행 (새 함수, 2026-11-26)
 * 변경 전 정책: 없음 — Alibaba 사용량은 API 키로만 조회했다.
 * 변경 후 정책: `bl` 은 ①데몬의 PATH ②fnm 기본 alias(`<fnm 홈>/aliases/default/bin`) ③fnm node 버전별 설치 칸(버전 높은 순)
 *   ④`~/.local/bin` 순으로 찾는다. bl 은 `#!/usr/bin/env node` 라 찾은 칸을 PATH 앞에 두고, 환경은 PATH·HOME·LANG 세 가지만
 *   넘긴다. stdout 만 결과로 쓰고 15초를 넘기면 멈춘다. stderr 와 종료 코드는 실패 분류(로그인 안내 유무)에만 쓰고 어디에도 남기지 않는다.
 * 변경 이유: Token Plan 사용량은 bl 로만 조회된다 (소유자 2026-11-26). bl 은 fnm 으로 설치돼 세션별 PATH 에만 있어
 *   데몬(launchd 의 좁은 PATH) 은 PATH 로는 못 찾는다.
 * 영향 범위: kind `alibaba`·Token Plan 인 provider 의 조회. 다른 provider 와 응답 계약은 그대로다. */
fn find_bl() -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).filter(|d| !d.as_os_str().is_empty()).collect())
        .unwrap_or_default();
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    for root in fnm_roots(&home) {
        roots.push(root.join("aliases").join("default").join("bin"));
        let mut versions: Vec<(Vec<u64>, PathBuf)> = std::fs::read_dir(root.join("node-versions"))
            .map(|rd| {
                rd.filter_map(Result::ok)
                    .map(|e| {
                        let nums: Vec<u64> = e
                            .file_name()
                            .to_string_lossy()
                            .trim_start_matches('v')
                            .split('.')
                            .map(|n| n.parse().unwrap_or(0))
                            .collect();
                        (nums, e.path().join("installation").join("bin"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        versions.sort_by(|a, b| b.0.cmp(&a.0));
        roots.extend(versions.into_iter().map(|(_, p)| p));
    }
    roots.push(home.join(".local").join("bin"));
    bl_in(roots)
}

/// fnm 홈 후보: `$FNM_DIR` → `$XDG_DATA_HOME/fnm` → macOS 기본 → `~/.local/share/fnm` → `~/.fnm`
fn fnm_roots(home: &Path) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = std::env::var_os("FNM_DIR").map(|x| vec![PathBuf::from(x)]).unwrap_or_default();
    if let Some(x) = std::env::var_os("XDG_DATA_HOME") {
        roots.push(PathBuf::from(x).join("fnm"));
    }
    roots.push(home.join("Library").join("Application Support").join("fnm"));
    roots.push(home.join(".local").join("share").join("fnm"));
    roots.push(home.join(".fnm"));
    roots
}

/// 칸들 중 `bl` 파일이 있는 첫 칸
fn bl_in(dirs: Vec<PathBuf>) -> Option<PathBuf> {
    dirs.into_iter().map(|d| d.join(BL_BIN)).find(|p| p.is_file())
}

/// `bl usage token-plan` 명령. 환경은 PATH(bl 칸을 앞에)·HOME·LANG 만
fn bl_command(bl: &Path) -> tokio::process::Command {
    use std::process::Stdio;
    // bl 은 `#!/usr/bin/env node` 라 같은 칸의 node 가 먼저 걸리게 bl 칸을 PATH 앞에 둔다
    let mut path = bl.parent().map(Path::to_path_buf).unwrap_or_default().into_os_string();
    if let Some(p) = std::env::var_os("PATH") {
        path.push(":");
        path.push(&p);
    }
    let mut cmd = tokio::process::Command::new(bl);
    cmd.args(["usage", "token-plan", "--output", "json", "--timeout", BL_REQUEST_TIMEOUT])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("PATH", path)
        .env("HOME", std::env::var_os("HOME").unwrap_or_default())
        // 오류 문구를 영어로 고정한다 (로그인 안내를 글자로 구분한다)
        .env("LANG", "en_US.UTF-8");
    // 15초를 넘겨 명령이 버려지면 bl 도 함께 멈춘다
    cmd.kill_on_drop(true);
    cmd
}

/// 실패한 bl 출력의 분류. `text` 는 stdout·stderr 를 합친 것으로 여기서만 쓰인다 — 로그인 안내가 있으면 로그인 필요
fn bl_error(text: &str) -> BlError {
    let t = text.to_ascii_lowercase();
    if ["auth login", "not logged in", "logined", "access token"].iter().any(|k| t.contains(k)) {
        BlError::Login
    } else {
        BlError::Failed
    }
}

/// macOS 키체인의 Claude Code 로그인. 출력 전체가 토큰이라 어디에도 남기지 않는다
#[cfg(target_os = "macos")]
fn keychain_token() -> Option<String> {
    use std::process::{Command, Stdio};
    let out = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", "Claude Code-credentials", "-w"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    let token = v["claudeAiOauth"]["accessToken"].as_str()?.trim();
    (!token.is_empty()).then(|| token.to_string())
}

#[cfg(not(target_os = "macos"))]
fn keychain_token() -> Option<String> {
    None
}

/* provider 하나 조회 (새 함수)
 * 변경 전 정책: 없음.
 * 변경 후 정책: 종류별 주소·머리로 요청 한 번을 보내 응답을 창으로 바꾼다. 키가 없으면 보내지 않는다('API 키 없음').
 *   Claude 구독은 키체인의 Claude Code 로그인 토큰을 쓰고 못 얻으면 '로그인 필요'. 401·403 은 Claude 는 로그인 필요,
 *   Alibaba Coding Plan 은 '이 키로는 조회할 수 없음'(이 키로 되는지 확인되지 않은 조회라 성공 값을 추측해 만들지 않는다), 그 밖은 HTTP 오류.
 *   Alibaba Token Plan 은 API 키를 쓰지 않고 `bl` CLI 로 조회한다 — bl 이 없으면 'bl 없음', 로그인 안내가 있으면 '로그인 필요'.
 * 변경 이유: 종류마다 응답 모양·인증이 다르다. Token Plan 키로는 quota API 에서 사용량을 얻을 수 없었다 (소유자 2026-11-26).
 * 영향 범위: Z.AI·Alibaba·Claude 의 조회 요청과 실패 분류. 키·토큰은 여기서 만든 요청의 머리에만 들어간다. */
async fn fetch(t: &Target, wire: &dyn Wire, now: i64) -> Result<Vec<Window>, Failure> {
    let kind = t.kind;
    match kind {
        Kind::Unsupported => return Err(Failure::Unsupported(UNSUPPORTED_KIND)),
        Kind::Headers => return Ok(t.headers.as_ref().map(|s| header_windows(s, now)).unwrap_or_default()),
        Kind::Claude => {
            let token = wire.claude_token().await.filter(|t| !t.is_empty()).ok_or(Failure::Login(LOGIN_REQUIRED))?;
            let req = Request::get(CLAUDE_URL)
                .bearer(&token)
                .header("anthropic-beta", "oauth-2025-04-20")
                .header("User-Agent", "claude-cli/1.0 (external, cli)");
            return parse_claude(&wire.send(req).await.map_err(|e| e.failure(kind))?);
        }
        Kind::Alibaba if t.token_plan => {
            return parse_bl_token_plan(&wire.bl_token_plan().await.map_err(|e| e.failure())?);
        }
        Kind::Gemini => {
            return parse_agy(&wire.agy_usage().await.map_err(|e| e.failure())?);
        }
        _ => {}
    }
    let key = t.key.as_deref().filter(|k| !k.is_empty()).ok_or(Failure::NoKey)?;
    let req = match kind {
        Kind::Zai => Request::get(ZAI_URL).bearer(key),
        _ => Request::post(ALIBABA_URL, ALIBABA_BODY)
            .bearer(key)
            .header("x-api-key", key)
            .header("X-DashScope-API-Key", key),
    };
    let body = wire.send(req).await.map_err(|e| e.failure(kind))?;
    match kind {
        Kind::Zai => parse_zai(&body),
        _ => parse_alibaba(&body),
    }
}

// ---- 응답 → 창 -----------------------------------------------------------------

/// agy usage 줄의 창 이름 조각: (줄에서 찾을 조각, kind, Gemini 라벨, Claude·GPT 라벨, 창 길이 분)
const AGY_WINDOWS: [(&str, &str, &str, &str, Option<i64>); 2] = [
    ("Five Hour", "session", "5시간", "5시간(Claude·GPT)", Some(300)),
    ("Weekly", "weekly", "주간", "주간(Claude·GPT)", Some(10_080)),
];

/* agy usage 출력 → 창 (새, 2026-12-05)
 * 변경 전 정책: 없음 — Gemini 구독 사용량은 조회하지 않았다.
 * 변경 후 정책: `family\t창 이름\tNN%\t초기화 시각` 줄마다 창을 하나 만든다. 남은 비율을 쓴 비율로 뒤집고(100−remaining),
 *   초기화 시각이 1970(값 없음)이면 초기화 시각을 비운다. 알지 못하는 창 이름은 만들지 않는다.
 *   provider 가 알려 주는 창을 그대로 보인다는 사용량 화면 원칙을 따른다.
 * 변경 이유: Gemini 구독 사용량은 `agy usage` 로만 얻어진다. 모델군(Gemini / Claude·GPT)은 라벨에 넣어 구분한다.
 * 영향 범위: kind `gemini` 인 provider 의 창. 읽을 줄이 하나도 없으면 '사용량을 가져오지 못함'. */
fn parse_agy(stdout: &str) -> Result<Vec<Window>, Failure> {
    let mut windows = Vec::new();
    for line in stdout.lines() {
        let mut col = line.split('\t');
        let (Some(family), Some(name), Some(pct), Some(reset)) = (col.next(), col.next(), col.next(), col.next())
        else {
            continue;
        };
        let Some(remaining) = pct.trim().strip_suffix('%').and_then(|s| s.trim().parse::<f64>().ok()) else {
            continue;
        };
        let Some((_, kind, gemini_label, other_label, minutes)) =
            AGY_WINDOWS.iter().find(|(frag, ..)| name.contains(frag))
        else {
            continue;
        };
        let gpt = family.contains("Claude") || family.contains("GPT");
        windows.push(Window {
            kind,
            label: if gpt { other_label } else { gemini_label },
            used_percent: Some((100.0 - remaining).clamp(0.0, 100.0)),
            used: None,
            total: None,
            resets_at: iso_secs(reset.trim()).filter(|t| *t > 0),
            window_minutes: *minutes,
        });
    }
    if windows.is_empty() {
        return Err(Failure::AgyFailed);
    }
    Ok(windows)
}

/// 사용량 창 하나 (계약의 `windows[]`). 예상 소진은 응답을 만들 때 시각에 맞춰 계산한다
#[derive(Debug, Clone, PartialEq)]
struct Window {
    kind: &'static str,
    label: &'static str,
    used_percent: Option<f64>,
    used: Option<f64>,
    total: Option<f64>,
    resets_at: Option<i64>,
    window_minutes: Option<i64>,
}

impl Window {
    fn value(&self, now: i64) -> Value {
        let pace = match (self.used_percent, self.resets_at, self.window_minutes) {
            (Some(actual), Some(resets_at), Some(minutes)) if minutes > 0 => {
                Some(pace(now, actual, resets_at, minutes))
            }
            _ => None,
        };
        json!({
            "kind": self.kind,
            "label": self.label,
            "used_percent": self.used_percent.map(round1),
            "used": self.used.map(number),
            "total": self.total.map(number),
            "resets_at": self.resets_at,
            "window_minutes": self.window_minutes,
            "pace": pace.map(|p| p.value()),
        })
    }
}

/* 예상 소진 (새 함수)
 * 변경 전 정책: 없음.
 * 변경 후 정책: 창 시작 = 초기화 시각 − 창 길이. 흐름 기댓값 = 경과 / 창 길이 × 100. 소진 예상 = 지금 + (100 − 실제) / (실제 / 경과 초)
 *   (실제가 0 이거나 경과가 0 이하면 없음). 소진 예상이 없거나 초기화 시각 이후면 '초기화까지 충분'.
 *   실제 − 기댓값 차이가 2 이하 `on_track`, 6 이하 `slightly_ahead`·`slightly_behind`, 12 이하 `ahead`·`behind`, 그 밖 `far`.
 * 변경 이유: 남은 사용량만 보면 초기화 전에 바닥날지 알 수 없다.
 * 영향 범위: 응답의 `pace` 필드만. 사용률 자체는 바꾸지 않는다. */
#[derive(Debug, Clone, PartialEq)]
struct Pace {
    expected_percent: f64,
    eta_at: Option<i64>,
    lasts_to_reset: bool,
    stage: &'static str,
}

impl Pace {
    fn value(&self) -> Value {
        json!({
            "expected_percent": self.expected_percent,
            "eta_at": self.eta_at,
            "lasts_to_reset": self.lasts_to_reset,
            "stage": self.stage,
        })
    }
}

fn pace(now: i64, actual: f64, resets_at: i64, window_minutes: i64) -> Pace {
    let length = window_minutes * 60;
    let elapsed = now - (resets_at - length);
    let expected = (elapsed as f64 / length as f64 * 100.0).clamp(0.0, 100.0);
    // 실제가 100 을 넘으면(한도 초과) 지금 소진된 것으로 본다
    let eta_at = (actual > 0.0 && elapsed > 0)
        .then(|| now + ((100.0 - actual).max(0.0) / (actual / elapsed as f64)).round() as i64);
    Pace {
        expected_percent: round1(expected),
        eta_at,
        lasts_to_reset: eta_at.is_none_or(|eta| eta >= resets_at),
        stage: stage(actual - expected),
    }
}

fn stage(diff: f64) -> &'static str {
    let (gap, ahead) = (diff.abs(), diff >= 0.0);
    if gap <= 2.0 {
        "on_track"
    } else if gap <= 6.0 {
        if ahead { "slightly_ahead" } else { "slightly_behind" }
    } else if gap <= 12.0 {
        if ahead { "ahead" } else { "behind" }
    } else {
        "far"
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

/// 소수 없는 값은 정수로 (계약의 `used`·`total`)
fn number(v: f64) -> Value {
    if v.fract() == 0.0 && v.abs() < 9.0e15 { json!(v as i64) } else { json!(v) }
}

/// JSON 숫자 (글자로 온 숫자도). 유한한 값만
fn num(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.trim().parse::<f64>().ok()).filter(|n| n.is_finite())
}

/* 응답 머리 한도 → 사용량 창 (새, 2026-12-11)
 * 변경 전 정책: 없음.
 * 변경 후 정책: 하네스가 남긴 마지막 응답 머리의 한도를 창으로 바꾼다. 호출 수 창은 분당·시간당·일일(초당은 너무 짧아 뺀다),
 *   OpenAI 꼴은 요청·토큰 한도. 사용량 = 한도 − 남은 값. 초기화 시각은 머리가 알려 줄 때만(받은 시각 + 남은 초) 둔다.
 *   창 길이(또는 초기화 시각)가 받은 뒤로 이미 지났으면 그 값은 지난 값이라 뺀다 — 일일 값은 하루, 분당 값은 1분만 보인다.
 * 변경 이유: EXAONE 은 일일 100회처럼 호출 수로만 한도를 준다 (사용자 2026-12-11).
 * 영향 범위: 종류 `headers` 의 창 목록. 다른 종류는 그대로다. */
fn header_windows(s: &xita_harness::ratelimits::Snapshot, now: i64) -> Vec<Window> {
    s.limits
        .iter()
        .filter_map(|l| {
            let (kind, label, minutes): (&'static str, &'static str, Option<i64>) = match l.window.as_str() {
                "minute" => ("minute", "분당 호출", Some(1)),
                "hour" => ("hourly", "시간당 호출", Some(60)),
                "day" => ("daily", "일일 호출", Some(1_440)),
                "requests" => ("requests", "요청 한도", None),
                "tokens" => ("tokens", "토큰 한도", None),
                _ => return None,
            };
            let resets_at = l.reset_secs.map(|r| s.at.saturating_add(r as i64));
            let ends = resets_at.or_else(|| minutes.map(|m| s.at.saturating_add(m * 60)));
            if ends.is_some_and(|e| now >= e) {
                return None;
            }
            let (used, total) = (Some(l.limit.saturating_sub(l.remaining) as f64), Some(l.limit as f64));
            Some(Window {
                kind,
                label,
                used_percent: percent(used, total),
                used,
                total,
                resets_at,
                window_minutes: minutes,
            })
        })
        .collect()
}

/// 비율(%). 전체량이 0 이하면 없음. 0~100
fn percent(used: Option<f64>, total: Option<f64>) -> Option<f64> {
    Some((used?, total?)).and_then(|(u, t)| (t > 0.0).then(|| (u / t * 100.0).clamp(0.0, 100.0)))
}

/// unix 초. 숫자(글자로 온 숫자도)는 밀리초면 나누고, 날짜 글자는 ISO 8601 로 푼다
fn epoch(v: &Value) -> Option<i64> {
    if v.is_number() || v.as_str().is_some_and(|s| s.trim().parse::<f64>().is_ok()) {
        let n = num(v)?;
        return Some(if n >= 1e11 { (n / 1000.0) as i64 } else { n as i64 });
    }
    iso_secs(v.as_str()?)
}

/// `2026-07-03T00:30:00.282668+00:00` (Z·오프셋·소수 초, 날짜만도) → unix 초
fn iso_secs(s: &str) -> Option<i64> {
    let s = s.trim();
    let b = s.as_bytes();
    let digits = |from: usize, n: usize| -> Option<i64> { s.get(from..from + n)?.parse::<i64>().ok() };
    if b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') {
        return None;
    }
    let (y, m, d) = (digits(0, 4)?, digits(5, 2)? as u32, digits(8, 2)? as u32);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let day = crate::portfolio::dates::days_from_civil(y, m, d) * 86_400;
    let (h, mi, sec) =
        if matches!(b.get(10), Some(b'T' | b't' | b' ')) && b.get(13) == Some(&b':') && b.get(16) == Some(&b':') {
            (digits(11, 2)?, digits(14, 2)?, digits(17, 2)?)
        } else {
            (0, 0, 0)
        };
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    let offset = match b.get(i) {
        None | Some(b'Z') => 0,
        Some(sign @ (b'+' | b'-')) if b.get(i + 3) == Some(&b':') => {
            let (h, m) = (digits(i + 1, 2)?, digits(i + 4, 2)?);
            if *sign == b'+' { h * 3600 + m * 60 } else { -(h * 3600 + m * 60) }
        }
        _ => return None,
    };
    Some(day + h * 3600 + mi * 60 + sec - offset)
}

/* Z.AI 응답 → 창 (새 함수)
 * 변경 전 정책: 없음.
 * 변경 후 정책: `data.limits[]` 한 줄이 창 하나다. 창 길이 = number × 단위(일 1440·시간 60·분 1·주 10080 분).
 *   사용량은 `currentValue`(없으면 `usage`), 전체량은 `total`(없으면 사용량 + `remaining`), 사용률은 `percentage`(없으면 사용량/전체량).
 * 변경 이유: Z.AI 사용량 조회의 응답 모양.
 * 영향 범위: kind `zai` 인 provider 의 창 값. */
fn parse_zai(body: &str) -> Result<Vec<Window>, Failure> {
    let v: Value = serde_json::from_str(body).map_err(|_| Failure::BadResponse)?;
    let limits = v["data"]["limits"].as_array().ok_or(Failure::BadResponse)?;
    let mut windows: Vec<Window> = limits
        .iter()
        .map(|l| {
            let used = num(&l["currentValue"]).or_else(|| num(&l["usage"]));
            let total = num(&l["total"]).or_else(|| match (used, num(&l["remaining"])) {
                (Some(u), Some(r)) => Some(u + r),
                _ => None,
            });
            let used_percent = num(&l["percentage"]).map(|p| p.clamp(0.0, 100.0)).or_else(|| percent(used, total));
            Window {
                kind: "",
                label: "",
                used_percent,
                used,
                total,
                resets_at: epoch(&l["nextResetTime"]),
                window_minutes: unit_minutes(&l["unit"], &l["number"]),
            }
        })
        .collect();
    name_windows(&mut windows);
    Ok(windows)
}

/// Z.AI `unit` (1 일·3 시간·5 분·6 주) × `number` → 분. 모르는 단위는 없음
fn unit_minutes(unit: &Value, number: &Value) -> Option<i64> {
    let per = match num(unit)? as i64 {
        1 => 1440,
        3 => 60,
        5 => 1,
        6 => 10_080,
        _ => return None,
    };
    Some((num(number)? as i64).max(0) * per)
}

/* 창 이름 붙이기 (새 함수)
 * 변경 전 정책: 없음.
 * 변경 후 정책: 300분 창은 '5시간'(session), 5시간을 넘고 8일 이하인 창 가운데 가장 긴 것은 '주간'(weekly), 나머지는 '월간'(monthly).
 *   줄 순서는 5시간 → 주간 → 월간.
 * 변경 이유: Z.AI 는 창 종류를 알려 주지 않아 길이로 정한다. 30일 창이 '주간' 으로 읽히지 않게 주간에는 상한을 둔다.
 * 영향 범위: Z.AI 응답의 창 분류·순서만. */
fn name_windows(windows: &mut [Window]) {
    let weekly = windows
        .iter()
        .enumerate()
        .filter(|(_, w)| matches!(w.window_minutes, Some(m) if m > 300 && m <= WEEKLY_MAX_MINUTES))
        .max_by_key(|(_, w)| w.window_minutes.unwrap_or(0))
        .map(|(i, _)| i);
    for (i, w) in windows.iter_mut().enumerate() {
        (w.kind, w.label) = match w.window_minutes {
            Some(300) => ("session", "5시간"),
            Some(_) if Some(i) == weekly => ("weekly", "주간"),
            _ => ("monthly", "월간"),
        };
    }
    windows.sort_by_key(|w| match w.kind {
        "session" => 0,
        "weekly" => 1,
        "monthly" => 2,
        _ => 3,
    });
}

/// Alibaba 창 하나를 읽는 데 쓰는 키들. 이름은 두 가지 모양이 있어 둘 다 받는다
struct AlibabaWindow {
    kind: &'static str,
    label: &'static str,
    /// 창 길이 (분). 월간은 길이가 고정이 아니라 없음
    minutes: Option<i64>,
    used: &'static [&'static str],
    total: &'static [&'static str],
    reset: &'static [&'static str],
}

const ALIBABA_WINDOWS: [AlibabaWindow; 3] = [
    AlibabaWindow {
        kind: "session",
        label: "5시간",
        minutes: Some(300),
        used: &["per5HourUsedQuota", "perFiveHourUsedQuota"],
        total: &["per5HourTotalQuota", "perFiveHourTotalQuota"],
        reset: &["per5HourQuotaNextRefreshTime", "perFiveHourQuotaNextRefreshTime"],
    },
    AlibabaWindow {
        kind: "weekly",
        label: "주간",
        minutes: Some(10_080),
        used: &["perWeekUsedQuota"],
        total: &["perWeekTotalQuota"],
        reset: &["perWeekQuotaNextRefreshTime"],
    },
    AlibabaWindow {
        kind: "monthly",
        label: "월간",
        minutes: None,
        used: &["perBillMonthUsedQuota", "perMonthUsedQuota"],
        total: &["perBillMonthTotalQuota", "perMonthTotalQuota"],
        reset: &["perBillMonthQuotaNextRefreshTime", "perMonthQuotaNextRefreshTime"],
    },
];

/* Alibaba 응답 → 창 (새 함수)
 * 변경 전 정책: 없음.
 * 변경 후 정책: 응답 어디에든(안쪽 객체·JSON 글자로 들어 있는 값 포함) 창 키를 가진 객체가 있으면 그것을 읽는다.
 *   없거나 JSON 이 아니면 '이 키로는 조회할 수 없음' — 이 조회가 Token Plan 키로 되는지 확인되지 않았다.
 * 변경 이유: Alibaba 콘솔 조회 응답의 겉모양이 확실하지 않아 추측으로 성공 값을 만들지 않는다.
 * 영향 범위: kind `alibaba` 인 provider 의 state·창. */
fn parse_alibaba(body: &str) -> Result<Vec<Window>, Failure> {
    let v: Value = serde_json::from_str(body).map_err(|_| Failure::Unsupported(NO_ACCESS))?;
    let keys: Vec<&str> = ALIBABA_WINDOWS.iter().flat_map(|w| w.used.iter().copied()).collect();
    let quota = find_object(&v, &keys).ok_or(Failure::Unsupported(NO_ACCESS))?;
    let first = |keys: &[&str]| keys.iter().find_map(|k| quota.get(*k));
    Ok(ALIBABA_WINDOWS
        .iter()
        .filter_map(|w| {
            let (used, total) = (first(w.used).and_then(num), first(w.total).and_then(num));
            (used.is_some() || total.is_some()).then(|| Window {
                kind: w.kind,
                label: w.label,
                used_percent: percent(used, total),
                used,
                total,
                resets_at: first(w.reset).and_then(epoch),
                window_minutes: w.minutes,
            })
        })
        .collect())
}

/// `keys` 중 하나를 가진 첫 번째 객체 (깊이 우선). JSON 글자로 들어 있는 값도 연다
fn find_object(v: &Value, keys: &[&str]) -> Option<Value> {
    let expanded = v.as_str().and_then(|s| serde_json::from_str::<Value>(s.trim()).ok());
    let v = expanded.as_ref().unwrap_or(v);
    match v {
        Value::Object(m) if keys.iter().any(|k| m.contains_key(*k)) => Some(v.clone()),
        Value::Object(m) => m.values().find_map(|x| find_object(x, keys)),
        Value::Array(a) => a.iter().find_map(|x| find_object(x, keys)),
        _ => None,
    }
}

/// `bl usage token-plan --output json` 의 창: (이름 조각, 종류, 라벨, 창 길이 분 — 월간은 초기화 시각에서 계산한다)
const BL_WINDOWS: [(&str, &str, &str, Option<i64>); 3] = [
    ("hour", "session", "5시간", Some(300)),
    ("week", "weekly", "주간", Some(10_080)),
    ("month", "monthly", "월간", None),
];

/* bl Token Plan 출력 → 창 (새 함수, 2026-11-26 / 비율 교정 2026-11-29)
 * 변경 전 정책: 없음 — Alibaba 는 quota API 응답만 읽었다.
 * 변경 후 정책: bl 의 JSON 은 `<창>Percentage`·`<창>ResetTime`(밀리초)·`hasQuotaData` 다. `…Percentage` 로 끝나는
 *   숫자 키마다 창을 하나 만들고, 같은 앞부분의 `…ResetTime` 을 초기화 시각으로 읽는다. 창 종류는 앞부분에서
 *   `per5Hour`/`perFiveHour` → 5시간(300분), `perWeek` → 주간(10080분), `per1Month`/`perMonth` → 월간(길이는 초기화 시각 기준
 *   '지난달 같은 날'까지) 으로 정한다. 사용량·전체량은 bl 이 주지 않아 없음. `hasQuotaData` 가 false 면 사용량 없음,
 *   알고 있는 창이 하나도 없으면 응답을 읽을 수 없음.
 * 변경 이유(2026-11-29): `…Percentage` 는 이름과 달리 0~100 퍼센트가 아니라 0~1 비율이다(bl 2.14 실측:
 *   per1MonthPercentage 0.4325635 ↔ bl 사람 읽는 출력 "43.3% used"). 옛 코드는 이 값을 퍼센트로 그대로 읽어
 *   실제 43.3%를 0.43%로 보였다 → 사용량·예상 소진(pace)이 100배 작게 나왔다. ×100 해 퍼센트로 바꾼다.
 * 영향 범위: kind `alibaba`·Token Plan 인 provider 의 창 값(used_percent)과 그로부터 계산되는 pace. 응답 계약 모양은 그대로. */
fn parse_bl_token_plan(body: &str) -> Result<Vec<Window>, Failure> {
    let v: Value = serde_json::from_str(body.trim()).map_err(|_| Failure::BadResponse)?;
    if !v.is_object() {
        return Err(Failure::BadResponse);
    }
    if v.get("hasQuotaData") == Some(&Value::Bool(false)) {
        return Err(Failure::Unsupported(NO_QUOTA_DATA));
    }
    let windows: Vec<Window> = BL_WINDOWS
        .iter()
        .filter_map(|&(needle, kind, label, minutes)| {
            let (key, pct) = v.as_object()?.iter().find(|(k, x)| {
                k.ends_with("Percentage") && k.to_ascii_lowercase().contains(needle) && num(x).is_some()
            })?;
            let resets_at = v.get(format!("{}ResetTime", key.trim_end_matches("Percentage"))).and_then(epoch);
            Some(Window {
                kind,
                label,
                // bl 의 `…Percentage` 는 0~1 비율이다(이름과 달리 퍼센트가 아님) → ×100 해 0~100 퍼센트로
                used_percent: num(pct).map(|p| (p * 100.0).clamp(0.0, 100.0)),
                used: None,
                total: None,
                resets_at,
                window_minutes: match minutes {
                    Some(m) => Some(m),
                    None => resets_at.and_then(month_minutes),
                },
            })
        })
        .collect();
    if windows.is_empty() {
        return Err(Failure::BadResponse);
    }
    Ok(windows)
}

/// 월간 창 길이 (분): 초기화 시각이 속한 달의 이전 달 길이. Token Plan 월간은 매달 같은 날에 초기화돼 그렇게 본다
/// (그래서 28~31일). 초기화가 1일 0시 근처면 하루 정도 어긋날 수 있다
fn month_minutes(resets_at: i64) -> Option<i64> {
    let (y, m, _) = crate::portfolio::dates::civil(resets_at.div_euclid(86_400));
    let (py, pm) = if m == 1 { (y - 1, 12) } else { (y, m - 1) };
    let days = crate::portfolio::dates::days_from_civil(y, m, 1) - crate::portfolio::dates::days_from_civil(py, pm, 1);
    (days > 0).then(|| days * 1440)
}

/// Claude 사용량 응답의 창: (응답 키, 종류, 라벨, 창 길이 분)
const CLAUDE_WINDOWS: [(&str, &str, &str, i64); 4] = [
    ("five_hour", "session", "5시간", 300),
    ("seven_day", "weekly", "주간", 10_080),
    ("seven_day_opus", "weekly", "주간 Opus", 10_080),
    ("seven_day_sonnet", "weekly", "주간 Sonnet", 10_080),
];

/* Claude 응답 → 창 (새 함수)
 * 변경 전 정책: 없음.
 * 변경 후 정책: `five_hour`·`seven_day`(·`seven_day_opus`·`seven_day_sonnet` 가 있으면) 의 `utilization`(0~100) 과
 *   `resets_at`(ISO 8601) 을 창으로 만든다. 알고 있는 창이 하나도 없으면 응답을 읽을 수 없음.
 * 변경 이유: Claude 구독 사용량 조회의 응답 모양.
 * 영향 범위: kind `claude` 인 provider 의 창 값. */
fn parse_claude(body: &str) -> Result<Vec<Window>, Failure> {
    let v: Value = serde_json::from_str(body).map_err(|_| Failure::BadResponse)?;
    if !v.is_object() {
        return Err(Failure::BadResponse);
    }
    let windows: Vec<Window> = CLAUDE_WINDOWS
        .iter()
        .filter_map(|&(key, kind, label, minutes)| {
            let o = v.get(key)?.as_object()?;
            Some(Window {
                kind,
                label,
                used_percent: num(&o["utilization"]).map(|p| p.clamp(0.0, 100.0)),
                used: None,
                total: None,
                resets_at: o.get("resets_at").and_then(epoch),
                window_minutes: Some(minutes),
            })
        })
        .collect();
    if windows.is_empty() {
        return Err(Failure::BadResponse);
    }
    Ok(windows)
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use super::*;

    fn home() -> PathBuf {
        let h = std::env::temp_dir().join(format!("xita-usage-{}", xita_domain::store::uniq_suffix()));
        let _ = std::fs::remove_dir_all(&h);
        std::fs::create_dir_all(&h).unwrap();
        h
    }

    /// `providers.toml` 에 행들을 쓴다: (id, 프리셋, api, 키 이름)
    fn rows(home: &Path, rows: &[(&str, Option<&str>, &str, Option<&str>)]) {
        let mut text = String::new();
        for (id, preset, api, key) in rows {
            let base = if *api == "claude-cli" {
                String::new()
            } else {
                "base_url = \"https://example.invalid/v1\"\n".to_string()
            };
            let key = key.map(|k| format!("api_key_env = \"{k}\"\n")).unwrap_or_default();
            let preset = preset.map(|p| format!("preset = \"{p}\"\n")).unwrap_or_default();
            text.push_str(&format!(
                "[[providers]]\nid = \"{id}\"\n{preset}api = \"{api}\"\n{base}{key}models = [\"m\"]\ntimeout_secs = 30\n\n"
            ));
        }
        std::fs::write(home.join(connect::FILE), text).unwrap();
    }

    const ZAI_BODY: &str = r#"{"code":200,"msg":"success","data":{"limits":[
      {"type":"TOKENS_LIMIT","unit":3,"number":5,"usage":9000000,"currentValue":759539,"remaining":8240461,"percentage":8.44,"nextResetTime":1768953600000},
      {"type":"TOKENS_LIMIT","unit":6,"number":1,"usage":50000000,"currentValue":1050000,"remaining":48950000,"percentage":2.1,"nextResetTime":1769510400000},
      {"type":"TOKENS_LIMIT","unit":1,"number":30,"currentValue":100,"remaining":900}
    ]}}"#;
    const ALIBABA_REPLY: &str = r#"{"code":"200","successResponse":true,"data":{"DataV2":{"data":{"success":true,"data":{
      "codingPlanQuotaInfo":{"per5HourUsedQuota":320,"per5HourTotalQuota":524,"per5HourQuotaNextRefreshTime":1732620000000,
        "perWeekUsedQuota":1200,"perWeekTotalQuota":6000,"perWeekQuotaNextRefreshTime":"2026-11-29T15:00:00.000Z",
        "perBillMonthUsedQuota":40,"perBillMonthTotalQuota":200}}
    }}}}"#;
    const CLAUDE_BODY: &str = r#"{"five_hour":{"utilization":61,"resets_at":"2026-07-03T00:30:00.282668+00:00"},
      "seven_day":{"utilization":30,"resets_at":"2025-12-31T00:00:00.000Z"},"seven_day_opus":{"utilization":12.5}}"#;

    /// `bl usage token-plan --output json` 의 실제 출력 모양 (비밀 값 없음). `per1MonthPercentage` 는 0~1 비율이다
    const BL_BODY: &str =
        "{\"per1MonthPercentage\":0.1243171336718225,\"per1MonthResetTime\":1797782400000,\"hasQuotaData\":true}";
    /// 손으로 쓴 Coding Plan 행 (프리셋 없이 `dashscope.aliyuncs.com` 주소) — API 키로 조회하는 쪽
    const CODING_ROW: &str = "[[providers]]\nid = \"coding\"\nbase_url = \"https://dashscope-intl.aliyuncs.com/compatible-mode/v1\"\napi_key_env = \"ALIBABA_CODING_API_KEY\"\nmodels = [\"q\"]\ntimeout_secs = 30\n\n";

    /// 바깥 조회 가짜: 주소에 든 `mark` 별 응답, 받은 요청 기록, Claude 토큰, bl 결과(부른 횟수 포함)
    #[derive(Clone, Default)]
    struct Fake {
        replies: Arc<Mutex<Vec<(&'static str, Reply)>>>,
        calls: Arc<Mutex<Vec<Request>>>,
        token: Arc<Mutex<Option<String>>>,
        bl: Arc<Mutex<(usize, Option<BlReply>)>>,
        agy: Arc<Mutex<Option<AgyReply>>>,
    }

    impl Fake {
        fn with(replies: Vec<(&'static str, Reply)>) -> Self {
            Self { replies: Arc::new(Mutex::new(replies)), ..Default::default() }
        }

        fn reply(&self, mark: &'static str, r: Reply) {
            let mut list = lock(&self.replies);
            list.retain(|(m, _)| *m != mark);
            list.push((mark, r));
        }

        fn calls(&self) -> Vec<Request> {
            lock(&self.calls).clone()
        }

        /// bl 이 불린 횟수
        fn bl_calls(&self) -> usize {
            lock(&self.bl).0
        }

        fn agy(&self, r: AgyReply) {
            *lock(&self.agy) = Some(r);
        }
    }

    impl Wire for Fake {
        fn send(&self, r: Request) -> BoxFuture<'_, Reply> {
            Box::pin(async move {
                lock(&self.calls).push(r.clone());
                lock(&self.replies)
                    .iter()
                    .find(|(mark, _)| r.url.contains(mark))
                    .map(|(_, res)| res.clone())
                    .unwrap_or(Err(HttpError::Status(500)))
            })
        }

        fn claude_token(&self) -> BoxFuture<'_, Option<String>> {
            Box::pin(async move { lock(&self.token).clone() })
        }

        fn bl_token_plan(&self) -> BoxFuture<'_, BlReply> {
            Box::pin(async move {
                let mut bl = lock(&self.bl);
                bl.0 += 1;
                // 정한 값이 없으면 bl 이 없는 것
                bl.1.clone().unwrap_or(Err(BlError::Missing))
            })
        }

        fn agy_usage(&self) -> BoxFuture<'_, AgyReply> {
            Box::pin(async move { lock(&self.agy).clone().unwrap_or(Err(AgyError::Missing)) })
        }
    }

    #[test]
    fn parses_zai_limits_and_names_windows_by_length() {
        let w = parse_zai(ZAI_BODY).unwrap();
        let shape: Vec<(&str, &str)> = w.iter().map(|w| (w.kind, w.label)).collect();
        assert_eq!(
            shape,
            [("session", "5시간"), ("weekly", "주간"), ("monthly", "월간")],
            "5시간 → 가장 긴(주간) → 나머지"
        );
        let (s, wk, mo) = (&w[0], &w[1], &w[2]);
        assert_eq!(s.used_percent, Some(8.44));
        assert_eq!((s.used, s.total), (Some(759_539.0), Some(9_000_000.0)), "사용량·사용량+남은양");
        assert_eq!((s.resets_at, s.window_minutes), (Some(1_768_953_600), Some(300)));
        assert_eq!((wk.window_minutes, mo.window_minutes), (Some(10_080), Some(43_200)), "30일 창은 월간");
        assert_eq!(mo.used_percent, Some(10.0), "percentage 가 없으면 사용량/전체량");
        assert_eq!(parse_zai("{}").unwrap_err(), Failure::BadResponse);
        assert!(parse_zai(r#"{"data":{"limits":[]}}"#).unwrap().is_empty(), "창이 없으면 빈 목록");
        // 단위: 1 일·3 시간·5 분·6 주 (모르는 단위는 창 길이를 모른다)
        let minutes = |unit: i64, number: i64| unit_minutes(&json!(unit), &json!(number));
        assert_eq!(
            (minutes(1, 2), minutes(3, 5), minutes(5, 30), minutes(6, 1), minutes(9, 1)),
            (Some(2_880), Some(300), Some(30), Some(10_080), None)
        );
        // percentage 가 없고 total 만 있을 때
        let one = parse_zai(
            r#"{"data":{"limits":[{"type":"TOKENS_LIMIT","unit":3,"number":5,"usage":2,"total":8,"remaining":6}]}}"#,
        )
        .unwrap();
        assert_eq!((one[0].used_percent, one[0].used, one[0].total), (Some(25.0), Some(2.0), Some(8.0)));
    }

    #[test]
    fn parses_alibaba_quota_wherever_it_is_and_rejects_error_payloads() {
        let w = parse_alibaba(ALIBABA_REPLY).unwrap();
        let shape: Vec<String> = w
            .iter()
            .map(|w| format!("{}|{:?}|{:?}|{:?}", w.label, w.used_percent.map(round1), w.resets_at, w.window_minutes))
            .collect();
        assert_eq!(
            shape,
            [
                "5시간|Some(61.1)|Some(1732620000)|Some(300)",
                "주간|Some(20.0)|Some(1795964400)|Some(10080)",
                "월간|Some(20.0)|None|None"
            ]
        );
        assert_eq!((w[0].used, w[0].total), (Some(320.0), Some(524.0)));
        // JSON 글자로 들어 와도 읽는다
        let one_line: String = ALIBABA_REPLY.chars().filter(|c| !c.is_whitespace()).collect();
        let embedded = format!(r#"{{"data":"{}"}}"#, one_line.replace('"', "\\\""));
        assert_eq!(parse_alibaba(&embedded).unwrap().len(), 3, "JSON 글자로 싸인 응답");
        assert_eq!(
            parse_alibaba(r#"{"code":"403","successResponse":false}"#).unwrap_err(),
            Failure::Unsupported(NO_ACCESS)
        );
        assert_eq!(
            parse_alibaba("<html>login</html>").unwrap_err(),
            Failure::Unsupported(NO_ACCESS),
            "JSON 이 아니면 조회 불가"
        );
        assert_eq!(parse_alibaba("").unwrap_err(), Failure::Unsupported(NO_ACCESS), "빈 응답");
    }

    /// `agy usage` 실측 출력 (2026-12-05). Claude·GPT 는 기록이 없어 초기화 시각이 1970 으로 온다
    const AGY_BODY: &str = "Gemini Models\tWeekly Limit Remaining\t96%\t2026-12-12T13:36:48Z\n\
       Gemini Models\tFive Hour Limit Remaining\t89%\t2026-12-05T18:36:48Z\n\
       Claude and GPT models\tWeekly Limit Remaining\t100%\t1970-01-01T00:00:00Z\n\
       Claude and GPT models\tFive Hour Limit Remaining\t100%\t1970-01-01T00:00:00Z\n";

    #[test]
    fn parses_agy_usage_and_flips_remaining_to_used() {
        let w = parse_agy(AGY_BODY).unwrap();
        assert_eq!(w.len(), 4, "모델군 둘 × 창 둘");
        assert_eq!(
            (w[0].kind, w[0].label, w[0].used_percent, w[0].window_minutes),
            ("weekly", "주간", Some(4.0), Some(10_080)),
            "남은 96% 는 쓴 4%"
        );
        assert_eq!((w[1].kind, w[1].label, w[1].used_percent), ("session", "5시간", Some(11.0)));
        assert_eq!(
            (w[2].label, w[2].used_percent, w[2].resets_at),
            ("주간(Claude·GPT)", Some(0.0), None),
            "1970 은 초기화 시각 없음으로 본다"
        );
        assert_eq!(w[3].label, "5시간(Claude·GPT)");
        assert_eq!(parse_agy("Fetching available models...\n").unwrap_err(), Failure::AgyFailed);
        assert_eq!(parse_agy("").unwrap_err(), Failure::AgyFailed, "빈 출력");
    }

    #[tokio::test]
    async fn gemini_usage_reads_the_agy_cli() {
        let h = home();
        rows(&h, &[("gem", Some("gemini-sub"), "agy-cli", None)]);
        let fake = Fake::with(vec![]);
        fake.agy(Ok(AGY_BODY.into()));
        let cache = Cache::default();
        let v = collect(&h, false, &fake, &cache, 1_760_000_000).await;
        let gem = provider(&v, "gem");
        assert_eq!(
            (gem["kind"].as_str(), gem["state"].as_str(), gem["error"].as_str()),
            (Some("gemini"), Some("ok"), None),
            "api 가 agy-cli 면 조회 방법이 있다"
        );
        assert_eq!(gem["name"].as_str(), Some("Gemini subscription (Antigravity CLI login)"));
        assert_eq!(gem["windows"].as_array().unwrap().len(), 4);
        // agy 가 실패하면 error, 없으면 unsupported
        fake.agy(Err(AgyError::Failed));
        let v = collect(&h, true, &fake, &cache, 1_760_000_030).await;
        let gem = provider(&v, "gem");
        assert_eq!((gem["state"].as_str(), gem["error"].as_str()), (Some("error"), Some(AGY_FAILED)));
        fake.agy(Err(AgyError::Missing));
        let v = collect(&h, true, &fake, &cache, 1_760_000_060).await;
        let gem = provider(&v, "gem");
        assert_eq!((gem["state"].as_str(), gem["error"].as_str()), (Some("unsupported"), Some(NO_AGY)));
        let _ = std::fs::remove_dir_all(&h);
    }

    #[tokio::test]
    async fn trend_samples_are_recorded_with_gap_and_read_back() {
        let h = home();
        // 리셋은 이 홈의 기록만 비운다 — 다른 홈(다른 테스트)과 격리
        *lock(&history(&h)) = History { loaded: true, providers: Default::default() };
        rows(&h, &[("gem", Some("gemini-sub"), "agy-cli", None)]);
        let fake = Fake::with(vec![]);
        fake.agy(Ok(AGY_BODY.into()));
        let cache = Cache::default();
        let now = 1_760_000_000;
        let weekly_points = |h: &Path, at: i64| {
            let v = trend_json(h, 24, at);
            let gem = v["providers"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == "gem")
                .unwrap_or_else(|| panic!("providers={:?}", v["providers"]))
                .clone();
            let w = gem["windows"].as_array().unwrap().iter().find(|w| w["label"] == "주간").unwrap().clone();
            w["points"].as_array().unwrap().clone()
        };
        // 첫 모임: 샘플 하나, 파일에도 남는다
        collect(&h, false, &fake, &cache, now).await;
        let pts = weekly_points(&h, now + 60);
        assert_eq!(pts.len(), 1, "{pts:?}");
        assert_eq!(pts[0][1].as_f64(), Some(4.0), "남은 96% 는 쓴 4%");
        assert!(std::fs::read_to_string(history_path(&h)).unwrap().contains("주간"));
        // 5분 안에 다시 모아도 점이 늘지 않는다
        collect(&h, false, &fake, &cache, now + 60).await;
        assert_eq!(weekly_points(&h, now + 120).len(), 1);
        // 5분 뒤 모임에서는 점이 늘어난다
        collect(&h, false, &fake, &cache, now + SAMPLE_GAP_SECS).await;
        let pts = weekly_points(&h, now + SAMPLE_GAP_SECS + 60);
        if pts.len() != 2 {
            let all = trend_json(&h, TREND_MAX_HOURS, now + SAMPLE_GAP_SECS + 60);
            panic!("pts={pts:?} 전체={all}");
        }
        assert_eq!(pts.len(), 2, "{pts:?}");
        // 24시간 범위 밖의 점은 응답에서 빠진다
        let far = now + HISTORY_KEEP_SECS;
        record_samples(&h, &[("gem".into(), vec![("주간".into(), 50.0)])], far);
        let pts = weekly_points(&h, far + 60);
        assert_eq!(pts.len(), 1, "7일 전 샘플은 범위에서 빠진다: {pts:?}");
        assert_eq!(pts[0][1].as_f64(), Some(50.0));
        *lock(&history(&h)) = History { loaded: true, providers: Default::default() };
        let _ = std::fs::remove_dir_all(&h);
    }

    #[test]
    fn parses_bl_token_plan_output_into_windows() {
        let w = parse_bl_token_plan(BL_BODY).unwrap();
        assert_eq!(w.len(), 1, "bl 2.9 는 월간 창만 준다");
        let m = &w[0];
        assert_eq!((m.kind, m.label), ("monthly", "월간"));
        assert_eq!(m.used_percent, Some(12.43171336718225), "bl 비율(0~1)×100 → 퍼센트(0~100)");
        assert_eq!((m.used, m.total), (None, None), "bl 은 사용량·전체량을 주지 않는다");
        assert_eq!(m.resets_at, Some(1_797_782_400), "밀리초 → 초");
        assert_eq!(m.window_minutes, Some(43_200), "12월 20일 초기화 → 이전 달(11월) 30일");

        // 회귀(소유자 2026-11-29): bl 2.14 실측 출력 — per1MonthPercentage 0.4325635 는 43.3% used 다.
        // 옛 코드는 이걸 0.43%로 읽어 사용량이 100배 작게 나왔다.
        let real = parse_bl_token_plan(
            r#"{"per1MonthPercentage":0.4325635002300475,"per1MonthResetTime":1797782400000,"hasQuotaData":true}"#,
        )
        .unwrap();
        assert_eq!(real[0].used_percent, Some(43.25635002300475), "0.4325635 비율 → 43.26%");

        // 창이 더 있으면(새 bl) 같은 규칙으로 읽는다: 5시간·주간 (값은 모두 0~1 비율)
        let more = parse_bl_token_plan(
            r#"{"per5HourPercentage":0.4,"per5HourResetTime":1797777600000,"perWeekPercentage":0.125,"perWeekResetTime":1798000000000,
                "per1MonthPercentage":0.03,"per1MonthResetTime":1797782400000,"hasQuotaData":true}"#,
        )
        .unwrap();
        let shape: Vec<(&str, &str, Option<f64>, Option<i64>)> =
            more.iter().map(|w| (w.kind, w.label, w.used_percent, w.window_minutes)).collect();
        assert_eq!(
            shape,
            [
                ("session", "5시간", Some(40.0), Some(300)),
                ("weekly", "주간", Some(12.5), Some(10_080)),
                ("monthly", "월간", Some(3.0), Some(43_200))
            ]
        );
        // 사용량 값이 없다·읽을 수 없다
        assert_eq!(
            parse_bl_token_plan(r#"{"per1MonthPercentage":1,"hasQuotaData":false}"#).unwrap_err(),
            Failure::Unsupported(NO_QUOTA_DATA)
        );
        assert_eq!(parse_bl_token_plan("{}").unwrap_err(), Failure::BadResponse, "아는 창이 없다");
        assert_eq!(
            parse_bl_token_plan(r#"{"per1MonthResetTime":1797782400000,"hasQuotaData":true}"#).unwrap_err(),
            Failure::BadResponse
        );
        assert_eq!(parse_bl_token_plan("[]").unwrap_err(), Failure::BadResponse);
        assert_eq!(parse_bl_token_plan("").unwrap_err(), Failure::BadResponse);
        assert_eq!(parse_bl_token_plan("<html>login</html>").unwrap_err(), Failure::BadResponse);

        // 월간 창 길이: 초기화 시각이 속한 달의 이전 달 (28·29·30·31일)
        let mins = |ymd: &str| month_minutes(iso_secs(&format!("{ymd}T16:00:00Z")).unwrap());
        assert_eq!(
            (mins("2026-12-20"), mins("2027-01-20"), mins("2025-03-01"), mins("2024-03-01")),
            (Some(43_200), Some(44_640), Some(40_320), Some(41_760))
        );
        assert_eq!(month_minutes(0), Some(44_640), "1970-01 → 1969-12");
    }

    #[test]
    fn bl_failures_classify_and_the_command_gets_a_minimal_environment() {
        // 로그인 안내가 있으면 로그인 필요 (bl 2.9.0 미로그인 실제 모양)
        assert_eq!(
            bl_error(
                "\n{\"error\":{\"code\":3,\"message\":\"No console access token found.\",\"hint\":\"Run `bl auth login --console`.\"}}"
            ),
            BlError::Login
        );
        assert_eq!(bl_error("Console session is not logged in or has expired."), BlError::Login);
        assert_eq!(bl_error("Error: Cannot resolve a supported CLI token region."), BlError::Failed, "그 밖의 오류");
        assert_eq!(bl_error(""), BlError::Failed);
        assert_eq!(
            (
                BlError::Missing.failure(),
                BlError::Login.failure(),
                BlError::Failed.failure(),
                BlError::Timeout.failure()
            ),
            (Failure::Unsupported(NO_BL), Failure::Login(BL_LOGIN_REQUIRED), Failure::BlFailed, Failure::Timeout)
        );
        let e = Entry::default();
        assert_eq!(BlError::Missing.failure().state(), "unsupported");
        assert_eq!(BlError::Login.failure().state(), "login_required");
        assert_eq!(
            (BlError::Failed.failure().state(), BlError::Failed.failure().message(&e, 0)),
            ("error", BL_FAILED.to_string())
        );
        assert_eq!(NO_BL, "이 기기에 bl CLI 가 없습니다");

        // 명령: 인자·최소 환경
        let cmd = bl_command(Path::new("/tools/bin/bl"));
        let std = cmd.as_std();
        let args: Vec<String> = std.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, ["usage", "token-plan", "--output", "json", "--timeout", "12"]);
        let mut names: Vec<String> = std.get_envs().map(|(k, _)| k.to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["HOME", "LANG", "PATH"], "비밀·설정 변수는 넘기지 않는다");
        let path = std.get_envs().find(|(k, _)| *k == "PATH").unwrap().1.unwrap().to_string_lossy().into_owned();
        assert!(path.starts_with("/tools/bin:"), "bl 칸이 PATH 앞 (같은 칸의 node 로 돈다): {path}");
        assert_eq!(std.get_envs().find(|(k, _)| *k == "LANG").unwrap().1.unwrap(), "en_US.UTF-8");

        // 찾기: 비어 있지 않은 칸들 중 첫 bl
        let dir = home();
        std::fs::create_dir_all(dir.join("a").join("bin")).unwrap();
        std::fs::write(dir.join("a").join("bin").join("bl"), "#!/usr/bin/env node").unwrap();
        assert_eq!(
            bl_in(vec![dir.join("nope"), dir.join("a").join("bin")]),
            Some(dir.join("a").join("bin").join(BL_BIN))
        );
        assert_eq!(bl_in(vec![PathBuf::from("")]), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_claude_windows_with_iso_resets() {
        let w = parse_claude(CLAUDE_BODY).unwrap();
        assert_eq!(w.len(), 3);
        let shape: Vec<(&str, &str, Option<f64>, Option<i64>)> =
            w.iter().map(|w| (w.kind, w.label, w.used_percent, w.resets_at)).collect();
        assert_eq!(
            shape,
            [
                ("session", "5시간", Some(61.0), Some(1_783_038_600)),
                ("weekly", "주간", Some(30.0), Some(1_767_139_200)),
                ("weekly", "주간 Opus", Some(12.5), None)
            ]
        );
        assert_eq!(parse_claude("{}").unwrap_err(), Failure::BadResponse);
        assert_eq!(parse_claude("[]").unwrap_err(), Failure::BadResponse);
    }

    #[test]
    fn epoch_accepts_seconds_millis_and_iso_dates() {
        assert_eq!(epoch(&json!(1_768_953_600)), Some(1_768_953_600));
        assert_eq!(epoch(&json!(1_768_953_600_000u64)), Some(1_768_953_600));
        assert_eq!(epoch(&json!("1768953600")), Some(1_768_953_600));
        assert_eq!(iso_secs("2026-01-01T09:00:00+09:00"), Some(1_767_225_600), "오프셋");
        assert_eq!(iso_secs("2026-07-03"), Some(1_783_036_800), "날짜만");
        assert_eq!(iso_secs("2026-07-03 00:30:00Z"), Some(1_783_038_600), "공백 구분");
        assert_eq!(iso_secs("2026-13-03T00:00:00Z"), None);
        assert_eq!(iso_secs("어제"), None);
        assert_eq!(epoch(&json!(null)), None);
    }

    #[test]
    fn pace_compares_actual_with_elapsed_share() {
        // 창 300분: 4_000 에 시작해 22_000 에 초기화, 지금 10_000 (33.3% 지남)
        let p = pace(10_000, 33.0, 22_000, 300);
        assert_eq!((p.expected_percent, p.stage), (33.3, "on_track"));
        assert_eq!((p.eta_at, p.lasts_to_reset), (Some(22_182), true), "초기화 전에 안 바닥남");
        let p = pace(10_000, 60.0, 22_000, 300);
        assert_eq!((p.eta_at, p.lasts_to_reset, p.stage), (Some(14_000), false, "far"));
        assert_eq!(
            (pace(10_000, 36.0, 22_000, 300).stage, pace(10_000, 30.0, 22_000, 300).stage),
            ("slightly_ahead", "slightly_behind")
        );
        assert_eq!((pace(10_000, 40.0, 22_000, 300).stage, pace(10_000, 27.0, 22_000, 300).stage), ("ahead", "behind"));
        assert_eq!((pace(10_000, 46.0, 22_000, 300).stage, pace(10_000, 21.0, 22_000, 300).stage), ("far", "far"));
        // 쓴 것이 없으면 소진 예상이 없다 → 초기화까지 충분
        assert_eq!(
            (pace(10_000, 0.0, 22_000, 300).eta_at, pace(10_000, 0.0, 22_000, 300).lasts_to_reset),
            (None, true)
        );
        // 한도를 다 썼으면 지금 소진, 초기화 시각이 지났는데 값이 남아 있으면 기댓값은 100
        assert_eq!(pace(10_000, 100.0, 22_000, 300).eta_at, Some(10_000));
        assert_eq!(pace(30_000, 50.0, 22_000, 300).expected_percent, 100.0);
        // 창이 시작 전(시계 어긋남)이면 경과가 없어 소진 예상만 없다
        assert_eq!(pace(3_000, 10.0, 22_000, 300).eta_at, None);
    }

    fn kinds_and_states(v: &Value) -> Vec<(&str, &str)> {
        v["providers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p["id"].as_str().unwrap(), p["state"].as_str().unwrap()))
            .collect()
    }

    /// provider 하나 (id) 의 JSON
    fn provider<'a>(v: &'a Value, id: &str) -> &'a Value {
        v["providers"].as_array().unwrap().iter().find(|p| p["id"] == id).unwrap()
    }

    /// 2026-12-11 EXAONE: 조회 API 가 없는 provider 는 하네스가 남긴 마지막 응답 머리로 보인다 (바깥 요청 없음)
    #[tokio::test]
    async fn providers_with_recorded_headers_show_call_windows_from_the_last_reply() {
        use xita_harness::ratelimits::{self as rl, Limit, Snapshot};
        let h = home();
        rows(&h, &[("exaone", Some("exaone"), "openai-chat", None), ("lite", None, "openai-chat", None)]);
        let at = 1_797_000_000;
        let limit =
            |window: &str, limit, remaining, reset_secs| Limit { window: window.into(), limit, remaining, reset_secs };
        let snap = |remaining| Snapshot {
            at,
            limits: vec![
                limit("second", 1, 0, None),
                limit("minute", 60, 57, None),
                limit("day", 100, remaining, None),
                limit("requests", 500, 499, Some(30)),
            ],
        };
        rl::save(&rl::path(&h), "exaone", snap(94)).unwrap();
        let (fake, cache) = (Fake::default(), Cache::default());

        // 받은 지 20초: 초당은 빼고 분당·일일·요청 한도
        let v = collect(&h, false, &fake, &cache, at + 20).await;
        let ex = provider(&v, "exaone");
        assert_eq!((ex["kind"].as_str(), ex["state"].as_str()), (Some("headers"), Some("ok")));
        assert_eq!(ex["updated_at"].as_i64(), Some(at), "업데이트 시각은 응답을 받은 때");
        let labels: Vec<&str> =
            ex["windows"].as_array().unwrap().iter().map(|w| w["label"].as_str().unwrap()).collect();
        assert_eq!(labels, ["분당 호출", "일일 호출", "요청 한도"]);
        let day = &ex["windows"][1];
        assert_eq!(
            (day["used"].as_i64(), day["total"].as_i64(), day["used_percent"].as_f64()),
            (Some(6), Some(100), Some(6.0))
        );
        assert_eq!(
            (day["window_minutes"].as_i64(), day["resets_at"].as_i64()),
            (Some(1_440), None),
            "초기화 시각은 머리가 없어 모른다"
        );
        assert_eq!(ex["windows"][2]["resets_at"].as_i64(), Some(at + 30), "OpenAI 꼴은 초기화 시각이 있다");
        assert_eq!(provider(&v, "lite")["state"].as_str(), Some("unsupported"), "남긴 적 없으면 전처럼");
        assert!(fake.calls().is_empty(), "사용량을 보려고 바깥에 묻지 않는다");

        // 5분 캐시와 상관없이 새 응답 값을 바로 읽는다 · 분당 창과 초기화가 지난 요청 한도는 지난 값이라 뺀다
        rl::save(&rl::path(&h), "exaone", snap(90)).unwrap();
        let v = collect(&h, false, &fake, &cache, at + 90).await;
        let ex = provider(&v, "exaone");
        let labels: Vec<&str> =
            ex["windows"].as_array().unwrap().iter().map(|w| w["label"].as_str().unwrap()).collect();
        assert_eq!(labels, ["일일 호출"]);
        assert_eq!(ex["windows"][0]["used"].as_i64(), Some(10));
        // 하루가 지나면 일일 값도 지난 값
        let v = collect(&h, false, &fake, &cache, at + 86_400).await;
        assert!(provider(&v, "exaone")["windows"].as_array().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&h);
    }

    #[tokio::test]
    async fn collect_reads_every_kind_at_once_and_keeps_secrets_out_of_the_response() {
        let h = home();
        rows(
            &h,
            &[
                ("zai", Some("zai"), "openai-chat", Some("ZAI_API_KEY")),
                ("ali", Some("alibaba"), "openai-chat", Some("ALIBABA_TOKEN_PLAN_API_KEY")),
                ("sub", Some("claude-sub"), "claude-cli", None),
                ("claude", Some("claude"), "anthropic-messages", Some("ANTHROPIC_API_KEY")),
            ],
        );
        // Coding Plan 행 (프리셋 없이 aliyuncs 주소) — API 키로 조회하는 쪽
        std::fs::write(h.join("config.toml"), CODING_ROW).unwrap();
        secrets::store(&h, "ZAI_API_KEY", Some("sk-zai-FAKE-0001")).unwrap();
        secrets::store(&h, "ALIBABA_CODING_API_KEY", Some("sk-ali-FAKE-0002")).unwrap();
        secrets::store(&h, "ANTHROPIC_API_KEY", Some("sk-ant-FAKE-0003")).unwrap();
        let fake = Fake::with(vec![
            ("api.z.ai", Ok(ZAI_BODY.into())),
            ("alibabacloud", Ok(ALIBABA_REPLY.into())),
            ("anthropic.com", Ok(CLAUDE_BODY.into())),
        ]);
        *lock(&fake.token) = Some("tok-claude-FAKE-0004".into());
        lock(&fake.bl).1 = Some(Ok(BL_BODY.into()));
        let cache = Cache::default();
        let now = 1_732_600_000;

        let v = collect(&h, false, &fake, &cache, now).await;
        assert_eq!(v["fetched_at"], now);
        assert_eq!(
            kinds_and_states(&v),
            [("coding", "ok"), ("zai", "ok"), ("ali", "ok"), ("sub", "ok"), ("claude", "unsupported")],
            "프로필마다 한 줄(config.toml 층 먼저), 조회 방법이 없는 종류는 unsupported"
        );
        let zai = provider(&v, "zai");
        assert_eq!((zai["kind"].as_str(), zai["name"].as_str()), (Some("zai"), Some("Z.ai Coding Plan")));
        assert_eq!((zai["error"].as_str(), zai["updated_at"].as_i64()), (None, Some(now)));
        assert_eq!(zai["windows"][0]["used_percent"], 8.4, "소수 한 자리");
        assert_eq!(
            (zai["windows"][0]["used"].as_i64(), zai["windows"][0]["total"].as_i64()),
            (Some(759_539), Some(9_000_000))
        );
        assert!(zai["windows"][0]["pace"].is_object(), "시각·길이가 있으면 예상 소진");
        let sub = provider(&v, "sub");
        assert_eq!(
            (sub["kind"].as_str(), sub["name"].as_str()),
            (Some("claude"), Some("Claude subscription (Claude Code login)"))
        );
        let unsupported = provider(&v, "claude");
        assert_eq!(
            (unsupported["state"].as_str(), unsupported["error"].as_str()),
            (Some("unsupported"), Some(UNSUPPORTED_KIND))
        );
        assert!(unsupported["windows"].as_array().unwrap().is_empty());

        // 요청: 종류별 주소·머리. 키는 머리에만
        let calls = fake.calls();
        assert_eq!(calls.len(), 3, "조회 방법이 있는 provider 만, 동시에");
        let (coding, zai, claude) = (&calls[0], &calls[1], &calls[2]);
        assert_eq!(zai.method, Method::Get);
        assert_eq!(zai.header_value("Authorization"), Some("Bearer sk-zai-FAKE-0001"));
        assert_eq!(coding.method, Method::Post);
        assert_eq!(
            (
                coding.header_value("Authorization"),
                coding.header_value("x-api-key"),
                coding.header_value("X-DashScope-API-Key"),
                coding.body.as_deref()
            ),
            (Some("Bearer sk-ali-FAKE-0002"), Some("sk-ali-FAKE-0002"), Some("sk-ali-FAKE-0002"), Some(ALIBABA_BODY)),
            "Coding Plan 은 API 키로"
        );
        assert_eq!(
            (
                claude.header_value("Authorization"),
                claude.header_value("anthropic-beta"),
                claude.header_value("User-Agent")
            ),
            (Some("Bearer tok-claude-FAKE-0004"), Some("oauth-2025-04-20"), Some("claude-cli/1.0 (external, cli)"))
        );
        assert!(zai.url.starts_with("https://api.z.ai/api/monitor/usage/quota/limit"));
        assert!(coding.url.starts_with("https://modelstudio.console.alibabacloud.com/data/api.json?action=zeldaEasy.broadscope-bailian.codingPlan.queryCodingPlanInstanceInfoV2"));
        assert_eq!(claude.url, CLAUDE_URL);

        // Token Plan: HTTP 를 보내지 않고 bl 한 번. 키는 쓰지 않는다
        assert_eq!(fake.bl_calls(), 1, "Token Plan 은 bl 로 조회");
        let ali = provider(&v, "ali");
        assert_eq!(
            (ali["kind"].as_str(), ali["state"].as_str(), ali["error"].clone()),
            (Some("alibaba"), Some("ok"), Value::Null)
        );
        let windows = ali["windows"].as_array().unwrap();
        assert_eq!(windows.len(), 1);
        let m0 = &windows[0];
        assert_eq!(
            (
                m0["kind"].as_str(),
                m0["label"].as_str(),
                m0["used_percent"].as_f64(),
                m0["resets_at"].as_i64(),
                m0["window_minutes"].as_i64()
            ),
            (Some("monthly"), Some("월간"), Some(12.4), Some(1_797_782_400), Some(43_200))
        );
        assert!(m0["used"].is_null() && m0["total"].is_null(), "bl 은 사용량·전체량을 주지 않는다");
        assert_eq!(m0["pace"]["stage"], "far", "창이 시작 전(기댓값 0)인데 사용량 12.4% → 기댓값보다 훨씬 앞섬");
        assert!(m0["pace"]["eta_at"].is_null() && m0["pace"]["lasts_to_reset"] == true);

        // 응답 어디에도 키·토큰이 없다
        let text = v.to_string();
        for secret in ["sk-zai-FAKE-0001", "sk-ali-FAKE-0002", "sk-ant-FAKE-0003", "tok-claude-FAKE-0004", "Bearer"] {
            assert!(!text.contains(secret), "응답에 비밀 값이 있다: {secret}");
        }
        let _ = std::fs::remove_dir_all(&h);
    }

    #[tokio::test]
    async fn cache_skips_fresh_providers_and_keeps_the_last_success_on_failure() {
        let h = home();
        rows(&h, &[("zai", Some("zai"), "openai-chat", Some("ZAI_API_KEY"))]);
        secrets::store(&h, "ZAI_API_KEY", Some("sk-zai-FAKE-0001")).unwrap();
        let fake = Fake::with(vec![("api.z.ai", Ok(ZAI_BODY.into()))]);
        let cache = Cache::default();
        let now = 1_732_600_000;

        collect(&h, false, &fake, &cache, now).await;
        assert_eq!(fake.calls().len(), 1);
        collect(&h, false, &fake, &cache, now + 299).await;
        assert_eq!(fake.calls().len(), 1, "5분 안에는 다시 부르지 않는다");
        collect(&h, true, &fake, &cache, now + 300).await;
        assert_eq!(fake.calls().len(), 2, "수명이 지났다");
        collect(&h, true, &fake, &cache, now + 301).await;
        assert_eq!(fake.calls().len(), 3, "새로 고침은 수명을 건너뛴다");

        // 실패: 마지막 성공 값은 그대로, state 만 error
        fake.reply("api.z.ai", Err(HttpError::Status(500)));
        let v = collect(&h, true, &fake, &cache, now + 302).await;
        let zai = provider(&v, "zai");
        assert_eq!(
            (zai["state"].as_str(), zai["error"].as_str()),
            (Some("error"), Some("사용량 서버가 요청을 거절했습니다 (HTTP 500)"))
        );
        assert_eq!(
            (zai["updated_at"].as_i64(), zai["windows"].as_array().unwrap().len()),
            (Some(now + 301), 3),
            "스냅샷은 마지막 성공 시각"
        );
        collect(&h, false, &fake, &cache, now + 303).await;
        assert_eq!(fake.calls().len(), 4, "실패도 5분은 다시 부르지 않는다");

        // 429: Retry-After 만큼 새로 고침으로도 다시 부르지 않는다
        fake.reply("api.z.ai", Err(HttpError::RateLimited(Some(600))));
        let v = collect(&h, true, &fake, &cache, now + 304).await;
        assert_eq!(provider(&v, "zai")["error"].as_str(), Some("요청이 많아 600초 뒤에 다시 조회합니다"));
        assert_eq!(fake.calls().len(), 5);
        collect(&h, true, &fake, &cache, now + 903).await;
        assert_eq!(fake.calls().len(), 5, "미룬 동안은 새로 고침도 넘지 않는다");
        fake.reply("api.z.ai", Ok(ZAI_BODY.into()));
        let v = collect(&h, false, &fake, &cache, now + 904).await;
        assert_eq!(fake.calls().len(), 6);
        assert_eq!(provider(&v, "zai")["state"].as_str(), Some("ok"));
        assert_eq!(provider(&v, "zai")["updated_at"].as_i64(), Some(now + 904), "다시 성공한 시각");
        let _ = std::fs::remove_dir_all(&h);
    }

    #[tokio::test]
    async fn failures_map_to_states_without_calling_when_there_is_no_key_or_login() {
        let h = home();
        rows(
            &h,
            &[
                ("zai", Some("zai"), "openai-chat", None),
                ("nokey", Some("zai"), "openai-chat", Some("XITA_TEST_USAGE_NO_SUCH_KEY_7c1e")),
                ("sub", Some("claude-sub"), "claude-cli", None),
                ("ali", Some("alibaba"), "openai-chat", None),
            ],
        );
        std::fs::write(h.join("config.toml"), CODING_ROW).unwrap();
        secrets::store(&h, "ALIBABA_CODING_API_KEY", Some("sk-ali-FAKE-0002")).unwrap();
        let fake = Fake::with(vec![("alibabacloud", Err(HttpError::Status(403)))]);
        let cache = Cache::default();
        let now = 1_732_600_000;

        let v = collect(&h, false, &fake, &cache, now).await;
        assert_eq!(provider(&v, "zai")["error"].as_str(), Some("API 키가 없습니다"), "키가 없으면");
        assert_eq!(provider(&v, "nokey")["error"].as_str(), Some("API 키가 없습니다"), "키 이름은 있는데 값이 없으면");
        assert_eq!(
            (provider(&v, "sub")["state"].as_str(), provider(&v, "sub")["error"].as_str()),
            (Some("login_required"), Some(LOGIN_REQUIRED)),
            "키체인에 Claude Code 로그인이 없으면"
        );
        let coding = provider(&v, "coding");
        assert_eq!(
            (coding["state"].as_str(), coding["error"].as_str(), coding["kind"].as_str()),
            (Some("unsupported"), Some(NO_ACCESS), Some("alibaba")),
            "Coding Plan 403"
        );
        assert_eq!(fake.calls().len(), 1, "키·로그인이 없으면 요청을 보내지 않는다");
        // Token Plan (키 없어도 됨): bl 이 없으면 bl 없음
        let ali = provider(&v, "ali");
        assert_eq!(
            (ali["state"].as_str(), ali["error"].as_str(), ali["kind"].as_str()),
            (Some("unsupported"), Some(NO_BL), Some("alibaba")),
            "이 기기에 bl 이 없다"
        );
        assert!(ali["windows"].as_array().unwrap().is_empty());

        // bl: 로그인 안내 → 로그인 필요, 그 밖 → 오류, 성공 → 값 + 나중 실패에도 마지막 성공 값 유지
        for (i, (result, state, error)) in [
            (Err(BlError::Login), "login_required", BL_LOGIN_REQUIRED),
            (Err(BlError::Failed), "error", BL_FAILED),
            (Err(BlError::Timeout), "error", "사용량 서버 응답이 시간을 넘겼습니다"),
            (Ok(BL_BODY.to_string()), "ok", ""),
        ]
        .into_iter()
        .enumerate()
        {
            lock(&fake.bl).1 = Some(result);
            let v = collect(&h, true, &fake, &cache, now + 1 + i as i64).await;
            let ali = provider(&v, "ali");
            assert_eq!(
                (ali["state"].as_str(), ali["error"].as_str()),
                (Some(state), (!error.is_empty()).then_some(error))
            );
        }
        lock(&fake.bl).1 = Some(Ok("{\"hasQuotaData\":false}".into()));
        let v = collect(&h, true, &fake, &cache, now + 6).await;
        assert_eq!(
            (
                provider(&v, "ali")["state"].as_str(),
                provider(&v, "ali")["error"].as_str(),
                provider(&v, "ali")["windows"].as_array().unwrap().len()
            ),
            (Some("unsupported"), Some(NO_QUOTA_DATA), 1),
            "실패해도 마지막 성공 값은 남는다"
        );
        assert_eq!(fake.bl_calls(), 6, "조회마다 bl 한 번");
        assert!(
            fake.calls().iter().all(|c| c.url.contains("alibabacloud") && c.method == Method::Post),
            "HTTP 는 Coding Plan 조회만 — Token Plan 은 HTTP 를 보내지 않는다"
        );

        // Claude: 토큰은 있는데 401 → 로그인 필요
        *lock(&fake.token) = Some("tok-claude-FAKE-0004".into());
        fake.reply("anthropic.com", Err(HttpError::Status(401)));
        let v = collect(&h, true, &fake, &cache, now + 1).await;
        assert_eq!(provider(&v, "sub")["state"].as_str(), Some("login_required"));
        assert_eq!(
            HttpError::Timeout.failure(Kind::Zai).message(&Entry::default(), now),
            "사용량 서버 응답이 시간을 넘겼습니다"
        );
        assert_eq!(
            HttpError::Transport.failure(Kind::Zai).message(&Entry::default(), now),
            "사용량 서버에 연결하지 못했습니다"
        );
        assert_eq!(
            HttpError::Status(401).failure(Kind::Zai).message(&Entry::default(), now),
            "사용량 서버가 요청을 거절했습니다 (HTTP 401)"
        );
        assert!(!v.to_string().contains("tok-claude-FAKE-0004") && !v.to_string().contains("sk-ali-FAKE-0002"));
        let _ = std::fs::remove_dir_all(&h);
    }

    #[test]
    fn targets_get_kind_and_name_from_preset_or_host() {
        let h = home();
        rows(
            &h,
            &[("zai-2", Some("zai"), "openai-chat", Some("ZAI_2_API_KEY")), ("claude-sub", None, "claude-cli", None)],
        );
        std::fs::write(
            h.join("config.toml"),
            "[[providers]]\nid = \"hand\"\nbase_url = \"https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1\"\nmodels = [\"q\"]\ntimeout_secs = 30\n\n[[providers]]\nid = \"coding\"\nbase_url = \"https://dashscope-intl.aliyuncs.com/compatible-mode/v1\"\nmodels = [\"q\"]\ntimeout_secs = 30\n\n[[providers]]\nid = \"ali-2\"\npreset = \"alibaba\"\nbase_url = \"https://example.invalid/v1\"\napi = \"openai-chat\"\nmodels = [\"q\"]\ntimeout_secs = 30\n\n[[providers]]\nid = \"mine\"\napi = \"anthropic-messages\"\nbase_url = \"https://api.z.ai/v1\"\nmodels = [\"c\"]\ntimeout_secs = 30\n\n[[providers]]\nid = \"other\"\nbase_url = \"https://api.openai.com/v1\"\nmodels = [\"g\"]\ntimeout_secs = 30\n",
        )
        .unwrap();
        let name = |t: &Target| (t.id.clone(), t.name.clone(), t.kind, t.token_plan);
        let list: Vec<_> = targets(&h).iter().map(name).collect();
        assert_eq!(
            list,
            [
                ("hand".to_string(), "hand".to_string(), Kind::Alibaba, true),
                ("coding".to_string(), "coding".to_string(), Kind::Alibaba, false),
                ("ali-2".to_string(), "Alibaba Token Plan".to_string(), Kind::Alibaba, true),
                ("mine".to_string(), "mine".to_string(), Kind::Zai, false),
                ("other".to_string(), "other".to_string(), Kind::Unsupported, false),
                ("zai-2".to_string(), "Z.ai Coding Plan".to_string(), Kind::Zai, false),
                ("claude-sub".to_string(), "Claude subscription (Claude Code login)".to_string(), Kind::Claude, false),
            ],
            "프리셋이 없는 손으로 쓴 행은 id 가 프리셋 이름이면 그 이름을 쓰고, 아니면 주소의 호스트로 종류를 정한다. \
             Alibaba 는 호스트가 token-plan. 이면 bl(Token Plan), 그 밖 aliyuncs 는 API(Coding Plan), 둘 다 아니면 프리셋으로 정한다"
        );
        assert!(targets(&home()).is_empty(), "provider 가 없으면 빈 목록");
        assert_eq!(host("https://API.Z.AI/x?y"), "api.z.ai");
        let _ = std::fs::remove_dir_all(&h);
    }

    /// 실제 라우터: 토큰·계약 모양·키가 응답에 없는지. 바깥 조회는 일어나지 않게 키 있는 provider 는 캐시에 먼저 넣는다
    #[tokio::test]
    async fn route_answers_the_contract_shape_without_leaking_keys() {
        let h = home();
        rows(
            &h,
            &[
                ("usage-nokey", Some("zai"), "openai-chat", None),
                ("usage-cached", Some("zai"), "openai-chat", Some("USAGE_CACHED_API_KEY")),
                ("usage-claude", Some("claude"), "anthropic-messages", Some("USAGE_CLAUDE_API_KEY")),
            ],
        );
        let secret = "sk-route-FAKE-0009";
        secrets::store(&h, "USAGE_CACHED_API_KEY", Some(secret)).unwrap();
        secrets::store(&h, "USAGE_CLAUDE_API_KEY", Some(secret)).unwrap();
        let now = crate::portfolio::dates::now_secs() as i64;
        lock(cache()).insert(
            "usage-cached".into(),
            Entry {
                checked_at: now,
                ok: Some(Snapshot { updated_at: now, windows: parse_zai(ZAI_BODY).unwrap() }),
                failed: None,
                retry_at: None,
            },
        );
        std::fs::create_dir_all(h.join("ws")).unwrap();
        let st: Shared = Arc::new(crate::AppState {
            home: h.clone(),
            token: "tok".into(),
            ws: xita_domain::Workspace::open(h.join("ws")),
            live: Default::default(),
            portfolio: Default::default(),
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let app = crate::router(st);
        tokio::spawn(async move {
            let _ = axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>()).await;
        });
        let c = reqwest::Client::new();
        let url = format!("{base}/v1/usage");
        assert_eq!(c.get(&url).send().await.unwrap().status(), 401, "토큰 필요");
        let res = c.get(&url).bearer_auth("tok").send().await.unwrap();
        assert_eq!(res.status(), 200);
        let text = res.text().await.unwrap();
        assert!(!text.contains(secret), "응답에 키 값이 있다");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert!(v["fetched_at"].as_i64().unwrap().abs_diff(now) <= 5);
        let keys: Vec<&str> = v["providers"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
        assert_eq!(keys, ["usage-nokey", "usage-cached", "usage-claude"]);
        for p in v["providers"].as_array().unwrap() {
            for field in ["id", "name", "kind", "state", "error", "updated_at", "windows"] {
                assert!(p.get(field).is_some(), "계약 필드 {field} 이 없다: {p}");
            }
            assert!(["ok", "error", "unsupported", "login_required"].contains(&p["state"].as_str().unwrap()));
        }
        let cached = provider(&v, "usage-cached");
        assert_eq!(
            (cached["state"].as_str(), cached["kind"].as_str(), cached["name"].as_str()),
            (Some("ok"), Some("zai"), Some("Z.ai Coding Plan"))
        );
        let w = &cached["windows"][0];
        for field in ["kind", "label", "used_percent", "used", "total", "resets_at", "window_minutes", "pace"] {
            assert!(w.get(field).is_some(), "창 필드 {field} 이 없다: {w}");
        }
        assert_eq!(
            (w["kind"].as_str(), w["label"].as_str(), w["window_minutes"].as_i64()),
            (Some("session"), Some("5시간"), Some(300))
        );
        for field in ["expected_percent", "eta_at", "lasts_to_reset", "stage"] {
            assert!(w["pace"].get(field).is_some(), "예상 소진 필드 {field} 이 없다: {}", w["pace"]);
        }
        let nokey = provider(&v, "usage-nokey");
        assert_eq!(
            (nokey["state"].as_str(), nokey["error"].as_str(), nokey["updated_at"].clone()),
            (Some("error"), Some("API 키가 없습니다"), Value::Null)
        );
        let claude = provider(&v, "usage-claude");
        assert_eq!(
            (claude["kind"].as_str(), claude["state"].as_str()),
            (Some("unsupported"), Some("unsupported")),
            "API 키 Claude 는 조회 방법 없음"
        );
        lock(cache()).clear();
        let _ = std::fs::remove_dir_all(&h);
    }
}
