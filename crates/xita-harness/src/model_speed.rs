//! 모델 속도표 — 사용자의 실제 세션 로그에서 잰 (provider, model) 별 "모델 스텝당 초" (새, 2026-11-25).
//!
//! explore 자식의 모델은 이름(flash)이나 출시일로 고르지 않는다 — 2026-11-25 실험에서 glm-5.3-flash 는 glm-5.3 보다 느렸다.
//! 이 사용자가 실제로 겪은 속도만 쓴다. `$XITA_HOME/sessions/**/session.v*.jsonl` (부모·자식 세션 모두) 를 **읽기만** 해
//! `assistant/message` 의 `ts_ms` 에서 바로 앞 비-assistant 이벤트의 `ts_ms` 를 뺀 값을 (provider, model) 별로 모은다.
//! 모델은 그 앞의 `request/header` 로 정한다.
//!
//! - 표본 범위: 0 초 이하 · 600 초(`MAX_SECS`) 초과는 버린다. 재시도 기록(`assistant/attempt`) 은 assistant 이벤트라 건너뛴다 —
//!   실패한 시도와 그 대기 시간도 사용자가 겪은 스텝 시간이다.
//! - 비용 상한: 수정 시각 최신 순으로 기본 40개, 합 64MiB 까지만 읽는다 ([`Budget`]).
//! - 결과는 `$XITA_HOME/cache/model-speed.json` ([`Table`]) 에 계산 시각과 함께 남고 한 시간 안쪽이면 다시 읽지 않는다 ([`load`]).
//! - 고르는 규칙([`fastest`]): 표본이 `min_samples` 개 이상인 후보 중 중앙값이 가장 작은 것 — 부모 모델 중앙값의 `ratio` 배
//!   이하일 때만. 부모 표본이 모자라거나 그런 후보가 없으면 부모 모델.
//! - 표본은 effort·맥락 크기를 가리지 않고 섞인다 (주 세션의 큰 요청과 explore 자식의 작은 요청이 같은 모델이면 한데 모인다).
//!   쓸 만한 척력은 "이 사용자가 이 모델에서 겪는 평균적인 스텝 시간"까지다.
//!
//! ## Model Experience
//! - What the model sees: 없음 — 자식 요청의 `model` 만 달라지고, 그 값은 자식 세션 `request/header` 에 그대로 남는다.
//!   속도표에는 모델 id 와 숫자만 들어가고 대화 내용은 어디에도 쓰지 않는다.
//! - Token effect: 없음.
//! - KV Cache effect: 없음 (이 모듈은 캐시를 건드리지 않는다. 모델이 바뀐 자식의 캐시 효과는 `subagent` 모듈 문서에 있다).

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::config::SubagentSection;

/// 속도표 캐시 수명 — 이 안쪽이면 세션 로그를 다시 읽지 않는다
const TTL_SECS: u64 = 60 * 60;
/// 한 번에 읽는 상한 (세션 파일 수 · 합 바이트)
const DEFAULT_BUDGET: Budget = Budget { files: 40, bytes: 64 * 1024 * 1024 };
/// 표본으로 인정하는 스텝 시간 상한 (초)
const MAX_SECS: f64 = 600.0;
/// `sessions/` 아래 탐색 깊이 (세션 → `agents/` 자식 정도)
const MAX_DEPTH: usize = 4;

/// `[subagent]` 의 모델 라우팅 설정 (`model_routing` · `model_min_samples` · `model_speed_ratio` · `explore_model`).
/// 검증은 `config::validate` 가 하므로 여기서는 값만 옮긴다. 기본값은 `DEFAULT_TOML` 과 같다.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// 속도표로 explore 자식의 모델을 자동 고른다. 기본은 꺼짐이다 — 속도만으로 고르면 조용히 틀리는 모델로 갈 수 있어서
    /// (`explore_model` 로 적은 고정값은 이 값과 상관없이 쓴다)
    pub routing: bool,
    /// 속도를 비교하는 데 필요한 최소 표본 수 (부모·후보 공통)
    pub min_samples: u32,
    /// 후보 중앙값이 부모 중앙값의 이 배율 이하여야 바꾼다
    pub ratio: f64,
    /// 비어 있지 않으면 explore light·normal 자식은 이 모델로 고정한다 (후보 검사 없이, `routing` 과 무관하게)
    pub explore_model: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self { routing: false, min_samples: 30, ratio: 0.85, explore_model: String::new() }
    }
}

impl Settings {
    pub fn from_config(s: &SubagentSection) -> Self {
        Self {
            routing: s.model_routing,
            min_samples: s.model_min_samples,
            ratio: s.model_speed_ratio,
            explore_model: s.explore_model.trim().to_string(),
        }
    }
}

/// 모델 하나의 속도
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Speed {
    /// 표본 수 (모델 스텝 수)
    pub samples: u32,
    /// 스텝당 초의 중앙값
    pub median_s: f64,
}

/// 속도표 — `$XITA_HOME/cache/model-speed.json` 에 그대로 남는 모양
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Table {
    /// 계산 시각 (unix 초)
    pub computed_at: u64,
    /// 읽은 세션 파일 수
    pub files: u32,
    /// `provider/model` → 속도
    pub models: BTreeMap<String, Speed>,
}

/// 한 번의 집계에서 읽는 상한
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// 수정 시각 최신 순으로 읽는 세션 파일 수
    pub files: usize,
    /// 읽는 바이트 합계
    pub bytes: u64,
}

/// `(provider/model)` → 스텝 초 표본
pub type Samples = BTreeMap<String, Vec<f64>>;

/// 속도표의 키
pub fn key(provider: &str, model: &str) -> String {
    format!("{provider}/{model}")
}

/// 세션 로그 한 줄에서 속도를 재는 데 필요한 것만 (나머지 필드는 훑기만 한다)
#[derive(Deserialize)]
struct Line<'a> {
    ts_ms: u64,
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(default)]
    provider: &'a str,
    #[serde(default)]
    model: &'a str,
}

/// 세션 로그 하나분에서 (provider, model) 별 스텝 초를 모은다. `assistant/message` 의 `ts_ms` 에서 바로 앞 비-assistant
/// 이벤트의 `ts_ms` 를 뺀다 (`assistant/attempt` 도 assistant 라 건너뛴다). 0 초 이하 · [`MAX_SECS`] 초 초과는 버린다.
/// 헤더를 아직 못 본 스텝은 모델을 모르므로 세지 않는다. 깨진 줄은 건너뛰고 그 다음 스텝은 잰 적이 없는 것으로 둔다.
/// 줄 단위로 넘어온 텍스트의 마지막 조각이 줄바꿈으로 끝나지 않으면(쓰는 중이거나 바이트 상한에 잘린 줄) 읽지 않는다.
pub fn scan_log(text: &str, out: &mut Samples) {
    let mut model: Option<String> = None;
    let mut since: Option<u64> = None;
    for line in text.split_inclusive('\n') {
        if !line.ends_with('\n') {
            break;
        }
        let Ok(l) = serde_json::from_str::<Line>(line) else {
            since = None;
            continue;
        };
        match l.kind {
            "request/header" => {
                model = (!l.provider.is_empty() && !l.model.is_empty()).then(|| key(l.provider, l.model));
                since = Some(l.ts_ms);
            }
            "assistant/message" => {
                if let (Some(k), Some(t)) = (model.as_deref(), since) {
                    let secs = l.ts_ms.saturating_sub(t) as f64 / 1000.0;
                    if secs > 0.0 && secs <= MAX_SECS {
                        out.entry(k.to_string()).or_default().push(secs);
                    }
                }
            }
            k if k.starts_with("assistant/") => {}
            _ => since = Some(l.ts_ms),
        }
    }
}

/// 중앙값 (짝수 개면 가운데 둘의 평균)
pub fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 }
}

/// 표본을 모델별 속도로 줄인다. 중앙값은 밀리초 단위까지 적는다
pub fn medians(samples: Samples) -> BTreeMap<String, Speed> {
    samples
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, mut v)| (k, Speed { samples: v.len() as u32, median_s: (median(&mut v) * 1000.0).round() / 1000.0 }))
        .collect()
}

/*
 * 변경 전 정책: "빠른 모델" 의 기준이 없었다 — explore 자식은 언제나 세션 모델을 썼다.
 * 변경 후 정책: 표본이 min_samples 개 이상인 후보 중 스텝당 초 중앙값이 가장 작은 것을 고르고, 그 값이 부모 모델 중앙값의 ratio 배
 *   이하일 때만 돌려준다. 부모 표본이 모자라거나(부모 키가 없거나 min_samples 미만) 그런 후보가 없으면 None — 부모 모델을 쓴다.
 *   같은 중앙값이면 앞에 적은 후보(설정의 모델 순서)를 고른다. 부모와 같은 모델은 후보여도 고르지 않는다.
 * 변경 이유: 이름(flash)·출시일로 고르면 느린 모델을 골랐다 — glm-5.3-flash 가 glm-5.3 보다 느렸다 (실험 2026-11-25).
 *   ratio 가 1 보다 작으면 아주 조금만 빠른 모델로는 옮기지 않는다 — 모델이 바뀐 자식의 첫 요청은 캐시를 못 쓰는 만큼,
 *   그 비용을 덮을 만큼 확실히 빠를 때만 바꾼다.
 * 영향 범위: explore light·normal 자식의 모델. 표는 모델 id 와 숫자만 담는다. 읽기·쓰기에 실패하면 빈 표(= 부모 모델)다.
 */
/// `candidates` (같은 provider 의 모델 id) 중 가장 빠른 모델. 없으면 `None` — 부모 모델
pub fn fastest<'a>(
    table: &Table,
    provider: &str,
    parent: &str,
    candidates: &[&'a str],
    min_samples: u32,
    ratio: f64,
) -> Option<&'a str> {
    let enough = |m: &str| table.models.get(&key(provider, m)).filter(|s| s.samples >= min_samples);
    let base = enough(parent)?;
    let mut best: Option<(&str, f64)> = None;
    for c in candidates.iter().copied().filter(|c| *c != parent) {
        if let Some(s) = enough(c)
            && best.is_none_or(|(_, m)| s.median_s < m)
        {
            best = Some((c, s.median_s));
        }
    }
    let (c, m) = best?;
    (m <= base.median_s * ratio).then_some(c)
}

/// 계산 시각이 한 시간 지났는가 (지났으면 다시 잰다)
pub fn stale(computed_at: u64, now: u64) -> bool {
    now.saturating_sub(computed_at) >= TTL_SECS
}

fn now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn path(home: &Path) -> PathBuf {
    home.join("cache").join("model-speed.json")
}

/// 마지막으로 남긴 속도표 (날이 들었는지는 보지 않는다)
pub fn read_cache(home: &Path) -> Option<Table> {
    serde_json::from_str(&std::fs::read_to_string(path(home)).ok()?).ok()
}

fn write(home: &Path, table: &Table) {
    let file = path(home);
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string(table) {
        let _ = std::fs::write(file, text);
    }
}

/// 세션 파일 이름의 버전 (`session.v1.jsonl` → 1). 세션 로그가 아니면 `None`
fn session_version(name: &str) -> Option<u32> {
    name.strip_prefix("session.v")?.strip_suffix(".jsonl")?.parse().ok()
}

/// 폴더마다 가장 높은 버전의 세션 파일 (버전, 수정 시각, 경로)
type Latest = BTreeMap<PathBuf, (u32, SystemTime, PathBuf)>;

fn collect(dir: &Path, depth: usize, out: &mut Latest) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            if depth < MAX_DEPTH {
                collect(&entry.path(), depth + 1, out);
            }
        } else if kind.is_file() {
            let name = entry.file_name();
            let Some(version) = name.to_str().and_then(session_version) else { continue };
            let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else { continue };
            let slot = out.entry(dir.to_path_buf()).or_insert((0, modified, entry.path()));
            if version > slot.0 {
                *slot = (version, modified, entry.path());
            }
        }
    }
}

/*
 * 변경 전 정책: xita 는 사용자가 겪는 모델 속도를 잰 적이 없었다.
 * 변경 후 정책: 세션 폴더의 로그를 수정 시각 최신 순으로 Budget 만큼만 읽어 (provider, model) 별 스텝 초 중앙값을 만든다.
 *   읽기만 한다 — 로그를 고치거나 지우지 않고, 내용은 속도표에 남기지 않는다. 폴더마다 가장 높은 버전의 파일만 본다
 *   (옮긴 뒤 남은 옛 버전은 같은 기록의 앞부분이다). 심볼릭 링크는 따라가지 않는다.
 * 변경 이유: explore 자식의 모델을 이름이 아닌 실측 속도로 고르게 (소유자 실험 2026-11-25).
 * 영향 범위: `$XITA_HOME/cache/model-speed.json` 하나. 세션 로그·다른 캐시는 건드리지 않는다.
 */
/// `root` (`sessions/`) 아래 세션 로그를 읽어 속도표를 만든다. 폴더가 없거나 읽지 못하면 빈 표
pub fn scan(root: &Path, at: u64, budget: Budget) -> Table {
    let mut latest = Latest::new();
    collect(root, 0, &mut latest);
    let mut files: Vec<(SystemTime, PathBuf)> = latest.into_values().map(|(_, m, p)| (m, p)).collect();
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut left = budget.bytes;
    let mut samples = Samples::new();
    let mut files_read = 0;
    for (_, file) in files.into_iter().take(budget.files) {
        if left == 0 {
            break;
        }
        let mut buf = Vec::new();
        if std::fs::File::open(&file).and_then(|f| f.take(left).read_to_end(&mut buf)).is_err() {
            continue;
        }
        left -= buf.len() as u64;
        scan_log(&String::from_utf8_lossy(&buf), &mut samples);
        files_read += 1;
    }
    Table { computed_at: at, files: files_read, models: medians(samples) }
}

/// 속도표. 캐시가 한 시간 안쪽이면 그대로 돌려주고, 아니면 세션 로그를 다시 읽어 캐시에 적는다. 읽기·쓰기에 실패하면 빈 표
pub fn load(home: &Path) -> Table {
    let at = now();
    if let Some(t) = read_cache(home).filter(|t| !stale(t.computed_at, at)) {
        return t;
    }
    let t = scan(&home.join("sessions"), at, DEFAULT_BUDGET);
    write(home, &t);
    t
}

/*
 * 변경 전 정책: explore 자식의 모델은 세션 모델로 고정이었다.
 * 변경 후 정책: `explore_model` 이 적혀 있으면 그 모델을 그대로 돌려준다 (실험·명시 지정 — 후보 검사·`model_routing` 과 무관하게). 비어 있고
 *   `model_routing` 이 꺼져 있으면(기본) None — explore 자식도 세션 모델을 쓴다. 켜져 있으면 속도표에서 후보 중 가장 빠른 모델을 고른다.
 * 변경 이유: 모델을 속도로 자동 고르되, 실험과 명시 지정의 길을 남기게 (소유자 2026-11-25). 자동 선택의 기본은 끈다 — 속도만 보고 고르면
 *   조용히 틀리는 모델로 갈 수 있다(2026-11-25 실험: glm-5.3-flash 는 어려운 8문항에서 0/8, 보고는 "검토 완료 — 이상 없음").
 * 영향 범위: explore light·normal 자식의 모델. `None` 이면 부모 모델이다.
 */
/// explore light·normal 자식이 쓸 모델. `None` 이면 부모 모델. `candidates` 는 세션 provider 의 다른 모델 id (후보 검사를 마친 것)
pub fn pick(home: &Path, provider: &str, parent: &str, candidates: &[String], settings: &Settings) -> Option<String> {
    if !settings.explore_model.is_empty() {
        return Some(settings.explore_model.clone());
    }
    if !settings.routing {
        return None;
    }
    let table = load(home);
    let names: Vec<&str> = candidates.iter().map(String::as_str).collect();
    fastest(&table, provider, parent, &names, settings.min_samples, settings.ratio).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 세션 로그 한 줄 (`seq` 는 내용과 무관하니 0)
    fn line(ts_ms: u64, v: serde_json::Value) -> String {
        let mut v = v;
        v["ts_ms"] = json!(ts_ms);
        format!("{v}\n")
    }

    fn header(provider: &str, model: &str) -> serde_json::Value {
        json!({"type": "request/header", "provider": provider, "model": model, "tools": []})
    }

    fn speed(samples: u32, median_s: f64) -> Speed {
        Speed { samples, median_s }
    }

    #[test]
    fn a_step_is_measured_from_the_event_right_before_the_assistant_message() {
        let mut log = String::new();
        // 헤더 전 스텝은 모델을 모른다
        log.push_str(&line(500, json!({"type": "step/start"})));
        log.push_str(&line(900, json!({"type": "assistant/message", "text": "early"})));
        log.push_str(&line(1_000, header("alibaba", "glm-5.3")));
        log.push_str(&line(1_100, json!({"type": "user/message", "text": "hi"})));
        log.push_str(&line(1_200, json!({"type": "turn/start", "turn": 1})));
        log.push_str(&line(1_300, json!({"type": "step/start", "turn": 1, "step": 1})));
        // 1,300 → 6,300 = 5초
        log.push_str(&line(
            6_300,
            json!({"type": "assistant/message", "text": "", "effort": "low",
            "tool_calls": [{"id": "c1", "name": "read_file", "arguments": "{\"path\":\"a.txt\"}"}]}),
        ));
        log.push_str(&line(
            6_400,
            json!({"type": "tool/result", "call_id": "c1", "name": "read_file", "content": "x", "outcome": "OK"}),
        ));
        log.push_str(&line(6_410, json!({"type": "step/end", "turn": 1, "step": 1})));
        log.push_str(&line(6_420, json!({"type": "step/start", "turn": 1, "step": 2})));
        // 재시도 기록은 assistant 라 건너뛴다 — 6,420 부터 잰다: 6,420 → 12,100 = 5.68초
        log.push_str(&line(9_000, json!({"type": "assistant/attempt", "attempt": 1, "failure": "RATE_LIMIT"})));
        log.push_str(&line(12_100, json!({"type": "assistant/message", "text": "done"})));
        // 시계가 거꾸로 간 스텝·600 초를 넘긴 스텝은 버린다
        log.push_str(&line(12_200, json!({"type": "step/start"})));
        log.push_str(&line(12_100, json!({"type": "assistant/message", "text": "backwards"})));
        log.push_str(&line(12_300, json!({"type": "step/start"})));
        log.push_str(&line(612_301, json!({"type": "assistant/message", "text": "way too long"})));
        // 모델을 바꾸면 그 뒤 스텝은 다른 열쇠로 센다 (provider/model 마지막 조각도 아니고 그대로)
        log.push_str(&line(700_000, header("zai", "glm-5.4")));
        log.push_str(&line(700_100, json!({"type": "step/start"})));
        log.push_str(&line(700_500, json!({"type": "assistant/message", "text": "ok"})));
        // 깨진 줄 뒤의 첫 스텝은 잰 적이 없다
        log.push_str("{\"type\": \"step/start\"\n");
        log.push_str(&line(701_000, json!({"type": "assistant/message", "text": "after a broken line"})));
        log.push_str(&line(702_000, json!({"type": "step/start"})));
        log.push_str(&line(702_250, json!({"type": "assistant/message", "text": "fine"})));
        // 줄바꿈 없이 끝난 조각(쓰는 중·바이트 상한에 잘린 줄)은 읽지 않는다
        log.push_str("{\"ts_ms\":999999,\"type\":\"assistant/message\",\"text\":\"cut");

        let mut out = Samples::new();
        scan_log(&log, &mut out);
        assert_eq!(out[&key("alibaba", "glm-5.3")], [5.0, 5.68], "헤더 뒤 스텝만, 재시도 전 구간은 세지 않는다");
        assert_eq!(out[&key("zai", "glm-5.4")], [0.4, 0.25], "깨진 줄 다음 첫 스텝은 빼고 그 뒤는 잰다");
        let table = Table { computed_at: 7, files: 1, models: medians(out) };
        assert_eq!(table.models[&key("zai", "glm-5.4")], speed(2, 0.325), "짝수 개는 가운데 둘의 평균");
        assert!(read_cache(Path::new("/nonexistent/xita-model-speed")).is_none());
    }

    #[test]
    fn median_sorts_and_rounds_to_milliseconds() {
        assert_eq!(median(&mut [5.0, 1.0, 3.0]), 3.0);
        assert_eq!(median(&mut [4.0, 1.0, 3.0, 2.0]), 2.5);
        let s = medians(BTreeMap::from([(k(), vec![1.23456, 9.0, 1.0]), (String::from("x/none"), vec![])]));
        assert_eq!(s[&k()], speed(3, 1.235), "밀리초 단위까지 · 빈 표본은 남기지 않는다");
        assert!(!s.contains_key("x/none"));
    }

    fn k() -> String {
        key("alibaba", "big")
    }

    fn table(models: &[(&str, Speed)]) -> Table {
        Table { computed_at: now(), files: 0, models: models.iter().map(|(m, s)| (key("alibaba", m), *s)).collect() }
    }

    #[test]
    fn the_fastest_model_needs_enough_samples_and_a_clear_margin() {
        let t = table(&[
            ("big", speed(100, 10.0)),
            ("quick", speed(40, 5.0)),
            ("twin", speed(40, 8.5)),
            ("near", speed(40, 8.6)),
        ]);
        let names = ["quick", "twin", "near", "few", "parent-only", "big"];
        assert_eq!(
            fastest(&t, "alibaba", "big", &names, 30, 0.85),
            Some("quick"),
            "가장 작은 중앙값 · 표본 없는 이름은 보지 않는다"
        );
        let tied = ["near", "twin", "quick-x"];
        let t_tied = table(&[("big", speed(100, 10.0)), ("near", speed(40, 5.0)), ("twin", speed(40, 5.0))]);
        assert_eq!(fastest(&t_tied, "alibaba", "big", &tied, 30, 0.85), Some("near"), "같은 값이면 앞에 적은 후보");
        // 비율 문턱: 세션 모델(10초) 의 절반 이하여야 바꾼다
        let t2 = table(&[("big", speed(100, 10.0)), ("near", speed(40, 5.1)), ("half", speed(40, 5.0))]);
        assert_eq!(fastest(&t2, "alibaba", "big", &["half"], 30, 0.5), Some("half"));
        assert_eq!(
            fastest(&t2, "alibaba", "big", &["near"], 30, 0.5),
            None,
            "가장 빠른 후보가 문턱을 넘으면 부모 모델"
        );
        // 표본 부족: 후보가 모자라면 · 부모가 모자라면 · 부모 표본이 없으면
        let t3 = table(&[("big", speed(100, 10.0)), ("few", speed(29, 1.0)), ("quick", speed(40, 5.0))]);
        assert_eq!(
            fastest(&t3, "alibaba", "big", &["few", "quick"], 30, 0.85),
            Some("quick"),
            "표본이 모자란 후보는 보지 않는다"
        );
        assert_eq!(fastest(&t3, "alibaba", "big", &["few"], 30, 0.85), None);
        assert_eq!(fastest(&t3, "alibaba", "few", &["quick"], 30, 0.85), None, "부모 표본이 모자라면 바꾸지 않는다");
        assert_eq!(fastest(&t3, "alibaba", "untested", &["quick"], 30, 0.85), None, "부모 표본이 없으면 바꾸지 않는다");
        // 부모와 같은 모델은 후보여도 고르지 않는다 · 후보가 없으면 없음
        assert_eq!(fastest(&t3, "alibaba", "quick", &["quick", "few"], 30, 0.85), None);
        assert_eq!(fastest(&t3, "alibaba", "big", &[], 30, 0.85), None);
    }

    #[test]
    fn a_table_is_stale_after_an_hour() {
        assert!(!stale(1_000, 1_000 + TTL_SECS - 1));
        assert!(stale(1_000, 1_000 + TTL_SECS));
        assert!(!stale(1_000, 900), "시계가 거꾸로 간 것(계산 시각이 미래)은 새 것으로 본다");
    }

    /// `home/sessions/<id>/session.v1.jsonl` 한 개. 스텝 하나가 `secs` 초 걸린다
    fn session(home: &Path, id: &str, provider: &str, model: &str, secs: u64) -> PathBuf {
        let dir = home.join("sessions").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("session.v1.jsonl");
        std::fs::write(
            &file,
            format!(
                "{}{}{}",
                line(1_000, header(provider, model)),
                line(2_000, json!({"type": "step/start"})),
                line(2_000 + secs * 1_000, json!({"type": "assistant/message", "text": "ok"})),
            ),
        )
        .unwrap();
        file
    }

    #[test]
    fn load_reuses_a_fresh_cache_and_rescans_a_stale_one() {
        let home = std::env::temp_dir().join(format!("xita-model-speed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        // 캐시도 세션도 없다 — 빈 표
        let empty = load(&home);
        assert_eq!((empty.files, empty.models.len()), (0, 0));
        assert_eq!(read_cache(&home), Some(empty), "빈 표도 캐시에 남아 다음 한 시간은 다시 읽지 않는다");
        // 자식 세션(agents/) 도 읽는다 · 옛 버전 파일은 같은 폴더의 가장 높은 버전에 가려진다 · 세션 로그가 아닌 파일은 보지 않는다
        session(&home, "parent", "alibaba", "big", 10);
        let child = session(&home, "parent/agents/child-1", "alibaba", "quick", 4);
        std::fs::write(child.with_file_name("session.v0.jsonl"), line(1_000, header("alibaba", "old-only"))).unwrap();
        std::fs::write(child.with_file_name("notes.jsonl"), line(1_000, header("alibaba", "decoy"))).unwrap();
        std::fs::create_dir_all(home.join("sessions/not-a-session")).unwrap();
        // 캐시가 낡았다 → 다시 읽는다
        write(&home, &Table { computed_at: now() - TTL_SECS, files: 99, models: BTreeMap::new() });
        let t = load(&home);
        assert_eq!((t.files, t.models.len()), (2, 2), "부모·자식 각 1개, 옛 버전·다른 파일은 세지 않는다: {t:?}");
        assert_eq!(t.models[&key("alibaba", "quick")], speed(1, 4.0));
        assert_eq!(read_cache(&home), Some(t.clone()), "결과는 캐시에 그대로 남는다");
        // 캐시가 신선한 사이에 새 세션이 생겨도 다시 읽지 않는다
        session(&home, "newer", "alibaba", "newcomer", 1);
        assert_eq!(load(&home), t);
        // 캐시 시각을 거슬러 적어 한 시간이 지났으면 다시 읽어 새 모델이 들어온다
        let mut aged = t.clone();
        aged.computed_at -= TTL_SECS;
        write(&home, &aged);
        let t2 = load(&home);
        assert_eq!((t2.files, t2.models.len()), (3, 3), "{t2:?}");
        assert!(t2.models.contains_key(&key("alibaba", "newcomer")));
        assert!(!stale(t2.computed_at, now()), "다시 잰 표는 신선하다");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn only_the_newest_files_are_read_up_to_the_byte_cap() {
        let home = std::env::temp_dir().join(format!("xita-model-speed-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let base = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        for n in 0..6 {
            let file = session(&home, &format!("s{n}"), "p", &format!("m{n}"), 1);
            std::fs::File::open(&file).unwrap().set_modified(base + std::time::Duration::from_secs(n)).unwrap();
        }
        let root = home.join("sessions");
        // 최신 3개 (m5·m4·m3) 만
        let t = scan(&root, 5, Budget { files: 3, bytes: 1 << 20 });
        assert_eq!((t.files, t.computed_at), (3, 5));
        assert_eq!(t.models.keys().cloned().collect::<Vec<_>>(), ["p/m3", "p/m4", "p/m5"]);
        // 바이트 상한: 파일 하나 분이면 최신 파일(m5) 만 온전히 읽는다. 한 바이트 모자라면 마지막 줄이 잘려 그 스텝은 세지 않는다
        let one = std::fs::metadata(home.join("sessions/s5/session.v1.jsonl")).unwrap().len();
        let t = scan(&root, 5, Budget { files: 40, bytes: one });
        assert_eq!((t.files, t.models.len()), (1, 1), "최신 파일만: {t:?}");
        assert_eq!(t.models["p/m5"], speed(1, 1.0));
        let t = scan(&root, 5, Budget { files: 40, bytes: one - 1 });
        assert_eq!((t.files, t.models.len()), (1, 0), "{t:?}");
        assert_eq!(DEFAULT_BUDGET, Budget { files: 40, bytes: 64 * 1024 * 1024 });
        assert_eq!(
            scan(&home.join("nowhere"), 9, DEFAULT_BUDGET),
            Table { computed_at: 9, files: 0, models: BTreeMap::new() }
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn pick_honours_the_switch_the_pin_and_the_table() {
        let home = std::env::temp_dir().join(format!("xita-model-speed-pick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        session(&home, "a", "alibaba", "big", 10);
        for n in 0..3 {
            session(&home, &format!("c{n}"), "alibaba", "quick", 4);
        }
        let big = String::from("big");
        let candidates = [String::from("quick"), String::from("other")];
        let auto = Settings { routing: true, ..Settings::default() };
        // 표본이 모자라면(3 < 30) 세션 모델. 캐시에 충분한 표본이 있다고 적히면 그 모델을 고른다
        assert_eq!(pick(&home, "alibaba", &big, &candidates, &auto), None);
        write(&home, &table(&[("big", speed(100, 10.0)), ("quick", speed(40, 5.0)), ("other", speed(40, 9.0))]));
        assert_eq!(pick(&home, "alibaba", &big, &candidates, &auto).as_deref(), Some("quick"));
        assert_eq!(pick(&home, "alibaba", &big, &[], &auto), None, "후보가 없으면 세션 모델");
        assert_eq!(
            pick(&home, "alibaba", &big, &candidates, &Settings::default()),
            None,
            "기본(꺼짐)은 속도표를 보지 않는다"
        );
        let off = Settings { routing: false, explore_model: "other".into(), ..Settings::default() };
        assert_eq!(
            pick(&home, "alibaba", &big, &candidates, &off).as_deref(),
            Some("other"),
            "꺼져 있어도 고정값은 쓴다 — 사용자가 명시한 값을 다른 스위치가 덮지 않는다"
        );
        let pinned = Settings { explore_model: "other".into(), ..Settings::default() };
        assert_eq!(
            pick(&home, "alibaba", &big, &[], &pinned).as_deref(),
            Some("other"),
            "고정값은 후보 검사 없이 그대로"
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}
