//! 보고함(`monitor/desk.json`) 도메인 코어.
//!
//! /* 보고함 도메인 분리 (새, 2026-12-20)
//!  * 변경 전 정책: 보고함 상태(`Desk`·`Entry`·`Step`·`apply`·`overview`·`ack`·`make_todo`)는 `xita-daemon/src/desk.rs` 안에만
//!  *   있어, 에이전트 세션(워커·단독 CLI 포함)에서 보고함을 조회하거나 완료·기각·할 일 전환·보류 처리를 할 수 없었다.
//!  * 변경 후 정책: 파일 기반 보고함 상태 관리 코어를 `xita-domain::desk` 로 옮기고, 프로세스 간 파일 잠금(`monitor/.desk.lock`)으로
//!  *   직렬화한다. 재시작 복구(`recover_stale`)는 데몬 프로세스에서만 명시적으로 실행해, 워커·CLI 가 실행 중인 `queued`·`processing`
//!  *   카드를 잘못 멈춤 처리하지 않는다.
//!  * 변경 이유: 채팅·CLI 에이전트가 보고함 카드를 직접 조회하고 완료·기각·할 일·보류·확인 처리할 수 있게 (소유자 2026-12-20).
//!  * 영향 범위: `monitor/desk.json`·`monitor/state.json` 읽기/쓰기. 데몬 `/v1/desk*` API 응답·상태 전이 규칙은 기존과 동일. */

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::store::{Lock, Workspace, atomic_write, iso_from_millis, now_iso};

/// 데몬이 다시 떠 멈춘 처리의 보고 문구
pub const RESTART_TEXT: &str = "xitad 가 다시 시작돼 처리가 멈췄습니다. 다시 처리하거나 대화에서 이어 가세요.";
/// 사용자가 멈춘 처리의 보고 문구
pub const STOPPED_TEXT: &str = "사용자가 멈춤";
/// 삭제 이유
pub const REASONS: &[&str] = &["unneeded", "already", "wrong"];
/// 보고에 보일 자동 정리 기록: 최근 며칠·최대 몇 개
const RECORD_DAYS: u64 = 14;
const RECORD_MAX: usize = 60;
/// 지난 결정 최대 수
const PAST_MAX: usize = 50;
/// 분석에 넘길 지운 제안 최대 수
const DECLINED_MAX: usize = 40;
/// '나중에' 기본 기한 (일)
const LATER_DAYS: i64 = 7;
/// 확인 표시를 들고 있는 날수 (보이는 기록은 14일 안이라 넉넉히)
const ACK_KEEP_DAYS: u64 = 30;

/// 결정할 것에 한 번에 보이는 새 앱 수 (나머지는 `backlog`)
const DECIDE_MAX: usize = 5;

/// 제안 종류. marketing·store·pricing 은 성장 담당이 낸다
const KINDS: &[&str] = &["revenue", "marketing", "store", "pricing", "feature", "error", "release", "work"];
const IMPACTS: &[&str] = &["high", "medium", "low"];

// ---- 날짜 유틸 (외부 크레이트 없이) --------------------------------------------------

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn today_local() -> i64 {
    (now_secs() as i64 + local_offset_secs()).div_euclid(86_400)
}

fn local_offset_secs() -> i64 {
    static OFFSET: OnceLock<i64> = OnceLock::new();
    *OFFSET.get_or_init(|| {
        std::process::Command::new("date")
            .arg("+%z")
            .output()
            .ok()
            .and_then(|o| parse_offset(String::from_utf8_lossy(&o.stdout).trim()))
            .unwrap_or(0)
    })
}

fn parse_offset(s: &str) -> Option<i64> {
    let (sign, rest) = match s.as_bytes().first()? {
        b'+' => (1, &s[1..]),
        b'-' => (-1, &s[1..]),
        _ => return None,
    };
    if rest.len() != 4 || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let h: i64 = rest[..2].parse().ok()?;
    let m: i64 = rest[2..].parse().ok()?;
    Some(sign * (h * 3600 + m * 60))
}

fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = i64::from((m + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn ymd(days: i64) -> String {
    let (y, m, d) = civil(days);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn parse_day(s: &str) -> Option<i64> {
    let s = s.trim();
    let mut it = s.get(..10)?.split('-');
    let y = it.next()?.parse().ok()?;
    let m = it.next()?.parse().ok()?;
    let d = it.next()?.parse().ok()?;
    ((1..=12).contains(&m) && (1..=31).contains(&d)).then(|| days_from_civil(y, m, d))
}

/// `2026-11-13T09:00:00.000Z` → 초 (UTC)
pub fn iso_secs(iso: &str) -> Option<u64> {
    let day = u64::try_from(parse_day(iso)?).ok()?;
    let t = iso.get(11..19).unwrap_or("00:00:00");
    let mut it = t.split(':').map(|x| x.parse::<u64>().unwrap_or(0));
    let (h, m, s) = (it.next().unwrap_or(0), it.next().unwrap_or(0), it.next().unwrap_or(0));
    Some(day * 86_400 + h * 3600 + m * 60 + s)
}

// ---- 조언 파일·식별자 ----------------------------------------------------------------

pub fn monitor_dir(root: &Path) -> PathBuf {
    root.join("monitor")
}

pub fn path(root: &Path) -> PathBuf {
    monitor_dir(root).join("desk.json")
}

/// FNV-1a 64 → 12자 (같은 제품·제목이면 같은 id)
pub fn advice_id(product: Option<&str>, title: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in product.unwrap_or_default().bytes().chain([0u8]).chain(title.bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")[..12].to_string()
}

pub fn normalize_advice(a: &Value) -> Value {
    let product = a["product"].as_str().or_else(|| a["project"].as_str());
    let title = a["title"].as_str().unwrap_or_default();
    json!({
        "id": a["id"].as_str().map(str::to_string).unwrap_or_else(|| advice_id(product, title)),
        "product": product,
        "kind": a["kind"].as_str().filter(|k| KINDS.contains(k)).unwrap_or("work"),
        "impact": a["impact"].as_str().filter(|i| IMPACTS.contains(i)).unwrap_or("medium"),
        "title": title,
        "why": a["why"].as_str().unwrap_or_default(),
        "action": a["action"].as_str().unwrap_or_default(),
    })
}

pub fn raw_latest(root: &Path) -> Option<Value> {
    std::fs::read_to_string(monitor_dir(root).join("latest.json")).ok().and_then(|t| serde_json::from_str(&t).ok())
}

pub fn load_state(root: &Path) -> Value {
    let mut s = std::fs::read_to_string(monitor_dir(root).join("state.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}));
    if !s["dismissed"].is_object() {
        s["dismissed"] = json!({});
    }
    s
}

pub fn save_state(root: &Path, s: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(s).map_err(|e| e.to_string())? + "\n";
    atomic_write(&monitor_dir(root).join("state.json"), &text).map_err(|e| e.to_string())
}

/// 옛 숨기기(`state.json` 의 `dismissed`)에 넣거나 뺀다
pub fn set_dismissed(root: &Path, id: &str, on: bool) {
    let mut s = load_state(root);
    if on {
        s["dismissed"][id] = json!(now_iso());
    } else if s["dismissed"].as_object_mut().and_then(|m| m.remove(id)).is_none() {
        return;
    }
    let _ = save_state(root, &s);
}

// ---- 저장 (`monitor/desk.json`) ----------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Desk {
    /// 조언 id → 결정
    pub advice: BTreeMap<String, Entry>,
    /// 확인한 자동 정리 기록 열쇠 → 확인 시각
    pub acked: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Entry {
    /// discussing | queued | processing | reported | done | todo | later | deleted
    pub status: String,
    /// 첫 동작 때 보고서에서 떠 둔 조언 (다음 분석으로 보고서가 바뀌어도 남는다)
    pub item: Value,
    pub session: Option<String>,
    /// 즉시 처리를 푸시·스토어 반영·배포까지 승인했다 (맡길 때마다 새로 정한다)
    pub ship: bool,
    /// 처리는 끝났지만 아직 내보내지 않은 것 (푸시·스토어 문구·배포와 출시 노트). 같은 제품끼리 모아 한 번에 내보내고 비운다
    pub pending: Option<Value>,
    /// 함께 처리하는 같은 제품의 제안 id. 카드·보고는 이 제안 하나로 보인다
    pub with: Vec<String>,
    /// 이 제안을 함께 처리하는 대표 제안 id. 대표가 있으면 따로 보이지 않고 상태를 따라간다
    pub lead: Option<String>,
    /// 삭제 이유: unneeded | already | wrong
    pub reason: Option<String>,
    pub note: String,
    /// '나중에' 기한 (YYYY-MM-DD)
    pub until: Option<String>,
    /// 할 일(change) 또는 메모(workbench) id
    pub change: Option<String>,
    pub report: Option<Report>,
    pub created: String,
    pub updated: String,
    pub history: Vec<Hist>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Report {
    pub at: String,
    /// 마지막 어시스턴트 답 전문 (markdown)
    pub text: String,
    pub ok: bool,
    pub session: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Hist {
    pub at: String,
    pub status: String,
    /// owner | xita
    pub by: String,
}

impl Entry {
    pub fn set(&mut self, status: &str, by: &str, at: &str) {
        self.status = status.to_string();
        self.updated = at.to_string();
        self.history.push(Hist { at: at.to_string(), status: status.to_string(), by: by.to_string() });
    }

    /// 처리 줄에 있다 (queued·processing)
    pub fn working(&self) -> bool {
        matches!(self.status.as_str(), "queued" | "processing")
    }

    /// '나중에' 기한이 됐다 (기한을 읽지 못하면 된 것으로 본다)
    pub fn due(&self, today: i64) -> bool {
        self.until.as_deref().and_then(parse_day).is_none_or(|u| today >= u)
    }

    /// 처리를 맡긴 시각 (처리 줄 순서)
    pub fn queued_at(&self) -> &str {
        self.history.iter().rev().find(|h| h.status == "queued").map_or(self.updated.as_str(), |h| h.at.as_str())
    }
}

#[derive(Debug)]
pub struct Fail {
    pub code: &'static str,
    pub message: String,
}

impl Fail {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}

/// 프로세스 안 직렬화 (같은 프로세스 스레드 경합 시 파일 잠금 sleep 을 줄인다)
static FILE: Mutex<()> = Mutex::new(());

pub fn read_file(root: &Path) -> Result<Desk, String> {
    match std::fs::read_to_string(path(root)) {
        Ok(t) => serde_json::from_str(&t).map_err(|e| format!("desk.json 을 읽지 못했습니다: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Desk::default()),
        Err(e) => Err(format!("desk.json 을 읽지 못했습니다: {e}")),
    }
}

pub fn write_file(root: &Path, d: &Desk) -> Result<(), String> {
    let text = serde_json::to_string_pretty(d).map_err(|e| e.to_string())? + "\n";
    atomic_write(&path(root), &text).map_err(|e| e.to_string())
}

fn lock_path(root: &Path) -> PathBuf {
    monitor_dir(root).join(".desk.lock")
}

/// 재시작 복구 없이 그대로 읽는다 (읽지 못하면 빈 것). 워커·CLI 도구용.
pub fn load_raw(root: &Path) -> Desk {
    let _g = FILE.lock().unwrap_or_else(PoisonError::into_inner);
    read_file(root).unwrap_or_default()
}

/// 프로세스 안팎 잠금 안에서 읽고 고쳐 쓴다 (재시작 복구 없음). `f` 가 실패하면 쓰지 않는다.
pub fn update_raw<R>(root: &Path, f: impl FnOnce(&mut Desk) -> Result<R, Fail>) -> Result<R, Fail> {
    let _g = FILE.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = monitor_dir(root);
    std::fs::create_dir_all(&dir).map_err(|e| Fail::new("DESK_FILE", e.to_string()))?;
    let _fl = Lock::acquire(&lock_path(root));
    let mut d = read_file(root).map_err(|e| Fail::new("DESK_FILE", e))?;
    let r = f(&mut d)?;
    write_file(root, &d).map_err(|e| Fail::new("DESK_FILE", e))?;
    Ok(r)
}

/// 데몬 시작 직후 한 번 호출: `queued`·`processing` 으로 남은 제안을 `reported`(ok:false) 로 복구한다.
pub fn recover_stale(root: &Path) -> Result<bool, String> {
    let _g = FILE.lock().unwrap_or_else(PoisonError::into_inner);
    let mut d = read_file(root)?;
    let at = now_iso();
    let mut changed = false;
    for e in d.advice.values_mut().filter(|e| e.working()) {
        // 함께 처리하던 제안은 대표의 보고로 보이므로 전에 받은 보고를 지우지 않는다
        if e.lead.is_none() {
            e.report =
                Some(Report { at: at.clone(), text: RESTART_TEXT.into(), ok: false, session: e.session.clone() });
        }
        e.set("reported", "xita", &at);
        changed = true;
    }
    if changed {
        let dir = monitor_dir(root);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let _fl = Lock::acquire(&lock_path(root));
        write_file(root, &d)?;
    }
    Ok(changed)
}

// ---- 상태 바꾸기 ---------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum Step {
    Discuss { session: String },
    Queue,
    Processing,
    Finish { ok: bool, text: String, session: Option<String> },
    Todo { change: String },
    Later { until: String },
    Delete { reason: String, note: String },
    Done,
    Reopen,
    Cancel,
}

pub fn busy() -> Fail {
    Fail::new("DESK_BUSY", "처리 중인 제안입니다 — 먼저 멈추세요")
}

fn wrong_state(status: &str) -> Fail {
    let s = if status.is_empty() { "new" } else { status };
    Fail::new("DESK_STATE", format!("지금 상태({s})에서는 할 수 없습니다"))
}

/// 상태 하나 바꾸기 (순수). `item` 은 보고함에 아직 없을 때 떠 둘 보고서 조언. 모든 바뀜에 history 한 줄
pub fn apply(d: &mut Desk, id: &str, item: Option<&Value>, step: Step, by: &str, at: &str) -> Result<(), Fail> {
    if let Step::Delete { reason, .. } = &step
        && !REASONS.contains(&reason.as_str())
    {
        return Err(Fail::new("DESK_REASON", "삭제 이유(unneeded·already·wrong)가 필요합니다"));
    }
    if !d.advice.contains_key(id) {
        match step {
            Step::Reopen => return Ok(()),
            Step::Processing | Step::Finish { .. } | Step::Cancel => return Err(wrong_state("")),
            _ => {}
        }
        let item = item.ok_or_else(|| Fail::new("DESK_UNKNOWN", format!("모르는 제안입니다: {id}")))?;
        let e = Entry { item: item.clone(), created: at.to_string(), updated: at.to_string(), ..Entry::default() };
        d.advice.insert(id.to_string(), e);
    }
    let Some(e) = d.advice.get_mut(id) else {
        return Err(Fail::new("DESK_UNKNOWN", format!("모르는 제안입니다: {id}")));
    };
    let free = |e: &Entry| if e.working() { Err(busy()) } else { Ok(()) };
    let mut remove = false;
    match step {
        Step::Discuss { session } => {
            free(e)?;
            e.session = Some(session);
            e.set("discussing", by, at);
        }
        Step::Queue => {
            free(e)?;
            e.set("queued", by, at);
        }
        Step::Processing => {
            if e.status != "queued" {
                return Err(wrong_state(&e.status));
            }
            e.set("processing", by, at);
        }
        Step::Finish { ok, text, session } => {
            if e.status != "processing" {
                return Err(wrong_state(&e.status));
            }
            if session.is_some() {
                e.session = session;
            }
            e.report = Some(Report { at: at.to_string(), text, ok, session: e.session.clone() });
            e.set("reported", by, at);
        }
        Step::Todo { change } => {
            free(e)?;
            e.change = Some(change);
            e.set("todo", by, at);
        }
        Step::Later { until } => {
            free(e)?;
            e.until = Some(until);
            e.set("later", by, at);
        }
        Step::Delete { reason, note } => {
            free(e)?;
            e.reason = Some(reason);
            e.note = note;
            e.set("deleted", by, at);
        }
        Step::Done => match e.status.as_str() {
            "done" => {}
            "new" | "" | "discussing" | "later" | "reported" => e.set("done", by, at),
            "queued" | "processing" => return Err(busy()),
            s => return Err(wrong_state(s)),
        },
        Step::Reopen => {
            free(e)?;
            remove = true;
        }
        Step::Cancel => match e.status.as_str() {
            "queued" => {
                let prev = e
                    .history
                    .iter()
                    .rev()
                    .skip_while(|h| h.status != "queued")
                    .nth(1)
                    .map(|h| h.status.clone())
                    .filter(|s| !matches!(s.as_str(), "queued" | "processing"));
                match prev {
                    Some(s) => e.set(&s, by, at),
                    None => remove = true,
                }
            }
            "processing" => {
                e.report = Some(Report {
                    at: at.to_string(),
                    text: STOPPED_TEXT.into(),
                    ok: false,
                    session: e.session.clone(),
                });
                e.set("reported", by, at);
            }
            s => return Err(wrong_state(s)),
        },
    }
    // 함께 처리하는 제안은 대표의 상태를 따라간다
    let with = e.with.clone();
    let state = (e.status.clone(), e.reason.clone(), e.note.clone(), e.until.clone());
    if remove {
        d.advice.remove(id);
    }
    for m in &with {
        if remove {
            d.advice.remove(m);
        } else if let Some(x) = d.advice.get_mut(m) {
            (x.reason, x.note, x.until) = (state.1.clone(), state.2.clone(), state.3.clone());
            if x.status != state.0 {
                x.set(&state.0, by, at);
            }
        }
    }
    Ok(())
}

/* 같은 제품의 제안을 한 처리로 모으기 (새, 2026-12-23)
 * 변경 전 정책: 제안마다 세션·커밋·배포·보고가 따로였다. 한 앱의 제안 여럿을 승인하면 빌드가 여러 번 제출되고 보고도 그만큼 쌓였다.
 * 변경 후 정책: 처리를 시작할 때 같은 제품에서 같은 범위(ship)로 맡긴 제안을 모두 이 제안에 모은다. 끝까지 승인한 처리면 아직 답하지
 *   않은 그 제품의 승인 보고도 함께 모아, 앱마다 처리 하나·보고 하나가 되게 한다. 모인 제안은 대표의 상태를 따라간다.
 * 변경 이유: 여러 사항이면 묶어서 처리하고 묶어서 보고한다 (사용자 요청 2026-12-23).
 * 영향 범위: 보고함 처리의 시작. 제품 없는 제안과 하나만 맡긴 제안은 전과 같다.
 *
 * (변경, 2026-12-24) 맡긴 제안만 모으기
 * 변경 전 정책: 끝까지 승인한 처리면 같은 제품의 아직 답하지 않은 승인 보고(reported)까지 모아, 이미 처리된 제안이 새 처리
 *   프롬프트에 다시 들어갔다.
 * 변경 후 정책: 줄에 선(queued) 제안만 모은다. 이미 보고된 제안은 자기 보고로 남는다.
 * 변경 이유: 고른 것만 처리해야 한다 — 고르지 않은 제안이 함께 처리되는 것으로 보였다 (사용자 요청 2026-12-24).
 * 영향 범위: ship 처리의 시작. 같은 제품의 reported 카드는 더 이상 묶이지 않고 '확인할 보고'에 그대로 남는다. */
pub fn gather(d: &mut Desk, id: &str) {
    let product = |e: &Entry| e.item["product"].as_str().unwrap_or_default().to_string();
    let Some((name, ship)) = d.advice.get(id).map(|e| (product(e), e.ship)) else { return };
    if name.is_empty() {
        return;
    }
    let found: Vec<String> = d
        .advice
        .iter()
        .filter(|(k, e)| k.as_str() != id && e.lead.is_none() && e.ship == ship && product(e) == name)
        .filter(|(_, e)| e.status == "queued")
        .map(|(k, _)| k.clone())
        .collect();
    let mut with = d.advice.get(id).map(|e| e.with.clone()).unwrap_or_default();
    for k in found {
        // 그 제안이 전에 모았던 것까지 옮긴다
        let inner = d.advice.get_mut(&k).map(|e| std::mem::take(&mut e.with)).unwrap_or_default();
        with.push(k);
        with.extend(inner);
    }
    with.retain(|k| d.advice.contains_key(k));
    with.sort();
    with.dedup();
    for k in &with {
        if let Some(e) = d.advice.get_mut(k) {
            e.lead = Some(id.to_string());
            e.ship = ship;
            // 내보낼 것은 이번 처리가 합쳐서 새로 정한다
            e.pending = None;
        }
    }
    if let Some(e) = d.advice.get_mut(id) {
        e.with = with;
    }
}

/// 대표 제안의 카드에 합쳐져 따로 보이지 않는다
fn merged(d: &Desk, e: &Entry) -> bool {
    e.lead.as_ref().is_some_and(|l| d.advice.contains_key(l))
}

/// 함께 처리하는 제안까지 실은 카드
pub fn card_of(d: &Desk, id: &str, e: &Entry) -> Value {
    let mut v = card(id, &e.item, Some(e));
    let with: Vec<Value> = e
        .with
        .iter()
        .filter_map(|k| d.advice.get(k).map(|x| (k, x)))
        .map(|(k, x)| {
            json!({"id": k, "title": x.item["title"], "why": x.item["why"], "action": x.item["action"],
                   "report": x.report.as_ref().map(|r| r.text.clone())})
        })
        .collect();
    v["with"] = json!(with);
    v
}

// ---- 보기 (`overview`) --------------------------------------------------------------

pub fn card(id: &str, item: &Value, e: Option<&Entry>) -> Value {
    let f = |k: &str| item.get(k).cloned().unwrap_or(Value::Null);
    json!({
        "type": "advice", "id": id,
        "product": f("product"), "kind": f("kind"), "impact": f("impact"),
        "title": f("title"), "why": f("why"), "action": f("action"),
        "expected": f("expected"), "metric": f("metric"),
        "status": e.map_or("new", |e| e.status.as_str()),
        "session": e.and_then(|e| e.session.clone()),
        "reason": e.and_then(|e| e.reason.clone()),
        "note": e.map(|e| e.note.clone()).unwrap_or_default(),
        "until": e.and_then(|e| e.until.clone()),
        "change": e.and_then(|e| e.change.clone()),
        "report": e.and_then(|e| e.report.clone()),
        "pending": e.is_some_and(|e| e.pending.is_some()),
        "ship": e.is_some_and(|e| e.ship),
        "updated": e.map(|e| e.updated.clone()),
    })
}

/* 새 제품 제안의 상세 내용 (새, 2026-12-28)
 * 변경 전 정책: 새 제품 제안 카드에는 문제 문장을 160자로 자른 근거만 실렸다. 우리 각도·수익 모델·지금인 이유·출처는 메모에만 있어
 *   카드에서 상세를 눌러도 더 나오는 것이 없었다.
 * 변경 후 정책: 제품 없는 제안에 이어진 제품 아이디어 메모가 있으면 그 본문을 카드의 `detail`(markdown)로 싣는다. 보여 줄 때마다
 *   메모에서 읽고 desk.json 에는 저장하지 않는다. 메모가 없으면 싣지 않는다.
 * 변경 이유: 보고함에서 새 제품 제안의 내용을 다 읽고 정하게 (사용자 요청 2026-12-28).
 * 영향 범위: `/v1/desk*` 가 돌려주는 카드의 새 칸 `detail`. 이미 미루거나 논의 중인 새 제품 제안에도 붙는다. 제품이 있는 제안은 그대로다. */
pub fn idea_detail(ws: &Workspace, item: &Value) -> Option<String> {
    if item["product"].as_str().is_some_and(|p| !p.is_empty()) {
        return None;
    }
    // 새 제안 카드에는 `change` 가 없다. 아이디어 메모의 id 는 제목으로 정해진다
    let by_title = item["title"].as_str().map(|t| format!("idea-{}", advice_id(None, t)));
    let doc = item["change"]
        .as_str()
        .map(str::to_string)
        .into_iter()
        .chain(by_title)
        .filter_map(|id| ws.read("workbench", &id).ok().flatten())
        .find(|d| d.get_str("kind") == Some("product-idea"))?;
    // 첫 제목은 카드 제목과 같아 뺀다
    let body = doc.body.trim();
    let body = if body.starts_with("# ") { body.split_once('\n').map_or("", |(_, rest)| rest) } else { body };
    Some(body.trim().to_string()).filter(|b| !b.is_empty())
}

/// 카드에 상세 내용을 붙인다 (있을 때만)
pub fn with_detail(ws: &Workspace, mut card: Value) -> Value {
    if let Some(text) = idea_detail(ws, &card) {
        card["detail"] = json!(text);
    }
    card
}

/// 자동 정리 기록의 안정된 열쇠 (at·kind·target·name)
pub fn record_key(r: &Value) -> String {
    let f = |k: &str| match &r[k] {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        v => v.to_string(),
    };
    advice_id(None, &[f("at"), f("kind"), f("target"), f("name")].join("\u{1f}"))
}

fn record(r: &Value) -> Value {
    let f = |k: &str| r.get(k).cloned().unwrap_or(Value::Null);
    json!({
        "type": "record", "key": record_key(r), "at": f("at"), "kind": f("kind"), "product": f("product"),
        "target": f("target"), "name": f("name"), "from": f("from"), "to": f("to"), "reason": f("reason"),
        "by": f("by"), "op_id": f("op_id"),
    })
}

/// 되돌리지 않은 최근 자동 정리 기록 원본 (새것부터)
fn recent_rows(root: &Path, now_secs: u64) -> Vec<Value> {
    let text = std::fs::read_to_string(monitor_dir(root).join("autopilot.jsonl")).unwrap_or_default();
    let rows: Vec<Value> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let undone: HashSet<String> =
        rows.iter().filter(|r| r["kind"] == "undo").filter_map(|r| r["op_id"].as_str().map(str::to_string)).collect();
    let since = now_secs.saturating_sub(RECORD_DAYS * 86_400);
    rows.into_iter()
        .rev()
        .filter(|r| r["kind"] != "undo")
        .filter(|r| r["op_id"].as_str().is_none_or(|op| !undone.contains(op)))
        .filter(|r| r["at"].as_str().and_then(iso_secs).is_some_and(|t| t >= since))
        .collect()
}

/// 소유자가 할지 말지 정해야 하는 기록: 조사·조언·리뷰·크래시에서 나온 새 할 일과 새 제품 아이디어
fn is_proposal(r: &Value) -> bool {
    r["kind"] == "idea" || (r["kind"] == "new" && r["by"].as_str().is_some_and(|b| b.starts_with("autopilot:")))
}

/// 알릴 것이 없는 기록: 바뀐 것 없는 할 일 판정, 결함 없는 코드 리뷰
fn is_quiet(r: &Value) -> bool {
    let why = r["reason"].as_str().unwrap_or_default();
    match r["kind"].as_str() {
        Some("judge") => why.contains("끝남 0 · 불필요 0 ·"),
        Some("review") => why.ends_with("결함 높음 0 · 중간 0 · 낮음 0"),
        _ => false,
    }
}

/* 내용 보고와 결정할 제안 나누기 (변경, 2026-12-22)
 * 변경 전 정책: 확인 안 한 자동 정리 기록을 종류와 상관없이 전부 '확인할 보고'에 한 줄씩 올리고 한 건씩 셌다. 조사가 찾은
 *   제안도 '새 할 일' 기록으로만 보여 결정할 것에 없었고, 바뀐 것 없는 판정·결함 없는 코드 리뷰도 매번 쌓였다.
 * 변경 후 정책: 자동 조사가 만든 제안(is_proposal)은 '결정할 것'의 제안 카드로 올린다(이미 만든 할 일에 이어진다).
 *   알릴 것이 없는 기록(is_quiet)은 보이지 않는다. 나머지 기록은 내용 보고로, 화면이 한 묶음 글로 보이고 숫자도 묶음 하나로 센다.
 * 변경 이유: 내용만 알리는 보고는 한 번에 확인하고, 실제 진행이 필요한 것만 결정하게 (사용자 요청 2026-12-22).
 * 영향 범위: `/v1/desk` 의 decide·reports·counts 와 '모두 확인' 대상. 기록 파일(autopilot.jsonl)과 응답 모양은 그대로다.
 *
 * (변경, 2026-12-22) 확인을 요구하지 않는 기록
 * 변경 전 정책: 내용 보고를 한 묶음으로 모았지만 여전히 reports 에 넣어, 정할 것이 없어도 '확인'을 눌러야 숫자가 사라졌다.
 * 변경 후 정책: 자동 기록은 reports 에 넣지 않고 세지도 않는다. 응답의 `log` 로만 주고, 확인 없이 14일 뒤 저절로 빠진다.
 * 변경 이유: 정할 것이 없는 보고 때문에 확인만 누르게 하지 않는다 (사용자 요청 2026-12-22).
 * 영향 범위: `/v1/desk` 의 reports·counts.reports(처리 보고만)와 새 칸 `log`. 되돌리기·기록 삭제는 그대로 된다. */
fn log_records(root: &Path, now_secs: u64) -> Vec<Value> {
    recent_rows(root, now_secs)
        .iter()
        .filter(|r| !is_proposal(r) && !is_quiet(r))
        .take(RECORD_MAX)
        .map(record)
        .collect()
}

/* 처리 보고에 소유자가 정할 것이 있나 (새, 2026-12-22)
 * 변경 전 정책: 즉시 처리가 끝나면 결과와 상관없이 늘 '확인할 보고'에 남아 확인을 눌러야 닫혔다.
 * 변경 후 정책: 성공했고 보고의 '남은 일' 칸이 비었거나 '없음'이면 정할 것이 없는 것으로 본다(부른 쪽이 스스로 닫는다).
 *   '남은 일' 칸이 아예 없으면 판단할 수 없으므로 있는 것으로 본다. 실패한 처리는 여기서 보지 않는다(늘 남긴다).
 * 변경 이유: 정할 것이 없는 보고는 확인을 요구하지 않는다 (사용자 요청 2026-12-22).
 * 영향 범위: 보고함 즉시 처리의 끝 상태(reported 대신 done). 보고 전문은 '지난 것'에 그대로 남는다. */
pub fn needs_owner(report: &str) -> bool {
    let lines: Vec<&str> = report.lines().map(str::trim).collect();
    let Some(at) = lines.iter().rposition(|l| l.starts_with('#') && l.contains("남은 일")) else { return true };
    let body: Vec<&str> = lines[at + 1..].iter().take_while(|l| !l.starts_with('#')).copied().collect();
    let Some(first) = body.iter().map(|l| l.trim_start_matches(['-', '*', '+', ' '])).find(|l| !l.is_empty()) else {
        return false;
    };
    let bare: String = first.chars().filter(|c| c.is_alphanumeric()).collect();
    let none = matches!(bare.as_str(), "없음" | "없습니다" | "해당없음" | "none" | "None");
    !(none && body.iter().filter(|l| !l.is_empty()).count() == 1)
}

/// 소유자가 정할 만한 제안인가: 진행 관리·낮은 영향의 배포 안내와, 할 일 없이 들여다보라는 제안은 올리지 않는다
fn worth_deciding(a: &Value) -> bool {
    let title = a["title"].as_str().unwrap_or_default().trim_end();
    if ["점검", "확인", "모니터링"].iter().any(|w| title.ends_with(w)) {
        return false;
    }
    match a["kind"].as_str().unwrap_or("work") {
        "work" => a["impact"] == "high",
        "release" => a["impact"] != "low",
        _ => true,
    }
}

/// 매출에 가까운 제안부터: 종류 + 영향 + 예상 효과를 적었는지
fn score(a: &Value) -> u32 {
    let kind = match a["kind"].as_str().unwrap_or("work") {
        "revenue" | "marketing" | "store" | "pricing" => 40,
        "error" => 30,
        "feature" => 25,
        "release" => 20,
        _ => 5,
    };
    let impact = match a["impact"].as_str().unwrap_or("medium") {
        "high" => 30,
        "low" => 0,
        _ => 15,
    };
    kind + impact + if a["expected"].as_str().is_some_and(|s| !s.trim().is_empty()) { 10 } else { 0 }
}

/* 결정할 것 추리기 (새, 2026-12-22)
 * 변경 전 정책: 조언과 자동 조사 제안을 온 순서대로 모두 보였다. 배포 안내·진행 관리가 매출 제안과 같은 무게로 섞였다.
 * 변경 후 정책: 대화 중·기한이 된 '나중에'는 늘 보인다. 새 제안은 score 가 높은 것부터 DECIDE_MAX 개까지, 한 제품은
 *   DECIDE_PER_PRODUCT 개(종류마다 하나)까지만 보이고 나머지는 `backlog` 로 준다. worth_deciding 이 아닌 것은 어디에도 올리지 않는다.
 * 변경 이유: 실제 성장에 도움이 되는 제안을 먼저 정하게 (사용자 요청 2026-12-22).
 * 영향 범위: `/v1/desk` 의 decide 순서·개수, counts.decide(보이는 수), 새 칸 `backlog`. */
/* 앱마다 최종 보고 하나 (변경, 2026-12-23)
 * 변경 전 정책: 새 제안을 5개, 한 제품은 2개(종류마다 하나)까지만 보였다. 한 앱의 제안이 셋이면 결정할 것과 다음 제안으로 갈라져
 *   따로 승인·배포됐고, 여러 조사원이 낸 제안을 취합한 글이 없었다.
 * 변경 후 정책: 제안을 앱별로 모두 모으고, 정리 담당이 만든 최종 보고(`briefs.json`)의 순서·합침·뺌을 입힌다. 새 앱은 매출 효과가
 *   큰 순서로 DECIDE_MAX 개까지 `decide` 에, 나머지 앱은 `backlog` 에 준다. 대화 중인 제안이 있는 앱은 늘 보인다.
 *   최종 보고가 없거나 그 뒤에 온 제안은 효과순으로 뒤에 붙는다(빠지지 않는다). 숫자는 앱(제품 없는 제안은 한 장) 단위로 센다.
 * 변경 이유: 조사 결과를 취합해 앱마다 하나로 보고하고 한 번에 정하게 (사용자 요청 2026-12-23).
 * 영향 범위: `/v1/desk` 의 decide·backlog 구성과 순서, counts.decide, 새 칸 `apps`. */
/// (보이는 카드, 다음 카드, 앱별 최종 보고, 정할 것 수)
fn arrange(open: Vec<Value>, fresh: Vec<Value>, briefs: &Value) -> (Vec<Value>, Vec<Value>, Vec<Value>, usize) {
    struct Group {
        product: Option<String>,
        open: bool,
        cards: Vec<Value>,
    }
    let mut groups: Vec<Group> = Vec::new();
    let fresh = fresh.into_iter().filter(worth_deciding).map(|c| (false, c));
    for (open, c) in open.into_iter().map(|c| (true, c)).chain(fresh) {
        let product = c["product"].as_str().filter(|p| !p.is_empty()).map(str::to_string);
        match groups.iter_mut().find(|g| product.is_some() && g.product == product) {
            Some(g) => {
                g.open |= open;
                g.cards.push(c);
            }
            None => groups.push(Group { product, open, cards: vec![c] }),
        }
    }
    for g in &mut groups {
        g.cards.sort_by_key(|c| std::cmp::Reverse(score(c)));
    }
    groups.sort_by_key(|g| (!g.open, std::cmp::Reverse(g.cards.first().map_or(0, score))));
    let (mut decide, mut backlog, mut apps, mut waiting, mut new) = (Vec::new(), Vec::new(), Vec::new(), 0, 0);
    for g in groups {
        let (app, cards) = match &g.product {
            Some(p) => match compose(p, g.cards, &briefs[p.as_str()]) {
                Some((app, cards)) => (Some(app), cards),
                None => continue,
            },
            None => (None, g.cards),
        };
        let shown = g.open || new < DECIDE_MAX;
        if shown {
            waiting += 1;
            new += usize::from(!g.open);
            decide.extend(cards);
        } else {
            backlog.extend(cards);
        }
        if let Some(mut app) = app {
            app["shown"] = json!(shown);
            apps.push(app);
        }
    }
    (decide, backlog, apps, waiting)
}

/// 앱 하나의 최종 보고를 지금 남은 제안에 입힌다. 정할 항목이 없으면 None (정리 담당이 뺀 것만 남았다)
fn compose(product: &str, cards: Vec<Value>, brief: &Value) -> Option<(Value, Vec<Value>)> {
    let find = |id: &str| cards.iter().find(|c| c["id"] == id);
    let rows = |k: &str| brief[k].as_array().cloned().unwrap_or_default();
    let mut used: HashSet<String> = HashSet::new();
    let (mut items, mut dropped) = (Vec::new(), Vec::new());
    for x in rows("dropped") {
        // 소유자가 이미 손댄 제안은 빼지 않는다
        if let Some(c) = x["id"].as_str().and_then(find).filter(|c| c["status"] == "new") {
            used.insert(c["id"].as_str().unwrap_or_default().to_string());
            dropped.push(json!({"id": c["id"], "title": c["title"], "reason": x["reason"]}));
        }
    }
    // 결론·설명은 그때 고른 항목이 모두 남아 있을 때만 맞다
    let mut whole = !rows("items").is_empty();
    for x in rows("items") {
        let id = x["id"].as_str().unwrap_or_default();
        if find(id).is_none() || !used.insert(id.to_string()) {
            whole = false;
            continue;
        }
        let also: Vec<String> = x["also"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|m| find(m).is_some() && used.insert(m.to_string()))
            .map(str::to_string)
            .collect();
        items.push(json!({"id": id, "note": x["note"], "also": also}));
    }
    for c in &cards {
        let id = c["id"].as_str().unwrap_or_default();
        if used.insert(id.to_string()) {
            items.push(json!({"id": id, "note": null, "also": []}));
        }
    }
    if items.is_empty() {
        return None;
    }
    let mut ordered = Vec::new();
    for it in &items {
        let also = it["also"].as_array().into_iter().flatten();
        ordered.extend(std::iter::once(&it["id"]).chain(also).filter_map(Value::as_str).filter_map(find).cloned());
    }
    let say = |k: &str| if whole { brief[k].clone() } else { Value::Null };
    let app = json!({"product": product, "headline": say("headline"), "summary": say("summary"), "at": say("at"),
        "by": say("by"), "items": items, "dropped": dropped});
    Some((app, ordered))
}

/// 정리 담당이 만든 앱별 최종 보고: 제품 id → {hash, at, by, headline, summary, items: [{id, note, also}], dropped: [{id, reason}]}
pub fn load_briefs(root: &Path) -> Value {
    std::fs::read_to_string(monitor_dir(root).join("briefs.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}))
}

pub fn save_briefs(root: &Path, v: &Value) -> Result<(), String> {
    let dir = monitor_dir(root);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let text = serde_json::to_string_pretty(v).map_err(|e| e.to_string())? + "\n";
    atomic_write(&dir.join("briefs.json"), &text).map_err(|e| e.to_string())
}

/// 소유자가 정해야 하는 제안 전부 (정리 담당이 취합할 것)
pub fn open_proposals(root: &Path) -> Vec<Value> {
    let (_, open, fresh) = undecided(root, &load_raw(root), today_local(), now_secs());
    open.into_iter().chain(fresh.into_iter().filter(worth_deciding)).collect()
}

/// 기록 하나를 제안 내용으로. 이어진 할 일이 아이디어 단계가 아니면(이미 시작·취소·삭제) None
fn proposal_item(ws: &Workspace, d: &Desk, r: &Value) -> Option<Value> {
    let target = r["target"].as_str()?;
    let idea = r["kind"] == "idea";
    let doc = ws.read(if idea { "workbench" } else { "change" }, target).ok()??;
    if !idea && !doc.get_str("status").unwrap_or("IDEA").eq_ignore_ascii_case("IDEA") {
        return None;
    }
    // 조언에서 온 것은 그 조언의 종류·영향을 그대로 쓴다
    let origin = d.advice.values().find(|e| e.change.as_deref() == Some(target)).map(|e| &e.item);
    let (kind, impact) = match r["by"].as_str().unwrap_or_default() {
        "autopilot:quality" => ("error", "high"),
        "autopilot:issues" | "autopilot:advice" => ("work", "medium"),
        _ => ("feature", "medium"),
    };
    // 조사원이 할 일에 적어 둔 종류·영향이 먼저다
    let own = |k: &str, allowed: &[&str]| doc.get_str(k).filter(|v| allowed.contains(v)).map(str::to_string);
    let from = |k: &str, or: &str| origin.and_then(|o| o[k].as_str()).unwrap_or(or).to_string();
    Some(json!({
        "id": record_key(r), "product": r["product"],
        "kind": own("proposal_kind", KINDS).unwrap_or_else(|| from("kind", kind)),
        "impact": own("proposal_impact", IMPACTS).unwrap_or_else(|| from("impact", impact)),
        "title": r["name"], "why": r["reason"], "action": doc.get_str("goal").unwrap_or_default(), "change": target,
        "expected": doc.get_str("expected"), "metric": doc.get_str("metric"),
    }))
}

/// 자동 조사가 만든, 아직 확인하지 않은 제안 (새것부터)
fn proposals(root: &Path, d: &Desk, now_secs: u64) -> Vec<Value> {
    let ws = Workspace::open(root);
    recent_rows(root, now_secs)
        .iter()
        .filter(|r| is_proposal(r) && !d.acked.contains_key(&record_key(r)))
        .filter_map(|r| proposal_item(&ws, d, r))
        .collect()
}

pub fn report_advice(root: &Path) -> (Value, Vec<Value>) {
    let Some(r) = raw_latest(root) else {
        return (json!({"at": null, "source": null, "errors": []}), Vec::new());
    };
    let errors = if r["errors"].is_array() { r["errors"].clone() } else { json!([]) };
    let list = r["advice"].as_array().into_iter().flatten().map(normalize_advice).collect();
    (json!({"at": r["at"], "source": r["source"], "errors": errors}), list)
}

pub fn find_in_report(root: &Path, id: &str) -> Option<Value> {
    report_advice(root)
        .1
        .into_iter()
        .find(|a| a["id"] == id)
        .or_else(|| proposals(root, &load_raw(root), now_secs()).into_iter().find(|a| a["id"] == id))
}

fn in_decide(e: &Entry, today: i64) -> bool {
    e.status == "discussing" || (e.status == "later" && e.due(today))
}

/// 아직 정하지 않은 제안: (마지막 분석, 소유자가 손댄 것, 새 제안)
fn undecided(root: &Path, d: &Desk, today: i64, now_secs: u64) -> (Value, Vec<Value>, Vec<Value>) {
    let (analysis, list) = report_advice(root);
    let state = load_state(root);
    let dismissed = |id: &str| state["dismissed"].get(id).is_some();
    // open = 소유자가 이미 손댄 것(대화 중·기한이 된 '나중에'), fresh = 새 제안
    let (mut open, mut fresh) = (Vec::new(), Vec::new());
    let mut seen: HashSet<String> = HashSet::new();
    for a in &list {
        let Some(id) = a["id"].as_str() else { continue };
        if !seen.insert(id.to_string()) || dismissed(id) {
            continue;
        }
        match d.advice.get(id) {
            None => fresh.push(card(id, a, None)),
            Some(e) if in_decide(e, today) && !merged(d, e) => open.push(card_of(d, id, e)),
            Some(_) => {}
        }
    }
    for a in proposals(root, d, now_secs) {
        let Some(id) = a["id"].as_str() else { continue };
        // 이미 정한 것은 아래에서 상태대로 나간다
        if !dismissed(id) && !d.advice.contains_key(id) && seen.insert(id.to_string()) {
            fresh.push(card(id, &a, None));
        }
    }
    let mut rest: Vec<(&String, &Entry)> = d
        .advice
        .iter()
        .filter(|(id, e)| !seen.contains(id.as_str()) && !dismissed(id) && in_decide(e, today) && !merged(d, e))
        .collect();
    rest.sort_by(|a, b| b.1.updated.cmp(&a.1.updated));
    open.extend(rest.into_iter().map(|(id, e)| card_of(d, id, e)));
    (analysis, open, fresh)
}

/// 이미 로드한 `Desk` 로 보고함 보기 생성
pub fn overview_from(root: &Path, d: &Desk, today: i64, now_secs: u64) -> Value {
    let (analysis, open, fresh) = undecided(root, d, today, now_secs);
    let (decide, backlog, apps, waiting) = arrange(open, fresh, &load_briefs(root));

    let mut working: Vec<(&String, &Entry)> = d.advice.iter().filter(|(_, e)| e.working() && !merged(d, e)).collect();
    working.sort_by(|a, b| a.1.queued_at().cmp(b.1.queued_at()));
    let working: Vec<Value> = working.into_iter().map(|(id, e)| card_of(d, id, e)).collect();

    let mut reports: Vec<(String, Value)> = d
        .advice
        .iter()
        .filter(|(_, e)| e.status == "reported" && !merged(d, e))
        .map(|(id, e)| {
            let at = e.report.as_ref().map_or(e.updated.clone(), |r| r.at.clone());
            (at, card_of(d, id, e))
        })
        .collect();
    reports.sort_by(|a, b| b.0.cmp(&a.0));
    let reports: Vec<Value> = reports.into_iter().map(|(_, v)| v).collect();

    let mut past: Vec<(&String, &Entry)> = d
        .advice
        .iter()
        .filter(|(_, e)| {
            matches!(e.status.as_str(), "done" | "todo" | "deleted") || (e.status == "later" && !e.due(today))
        })
        .filter(|(_, e)| !merged(d, e))
        .collect();
    past.sort_by(|a, b| b.1.updated.cmp(&a.1.updated));
    let past: Vec<Value> = past.into_iter().take(PAST_MAX).map(|(id, e)| card_of(d, id, e)).collect();

    let ws = Workspace::open(root);
    let detailed = |list: Vec<Value>| -> Vec<Value> { list.into_iter().map(|c| with_detail(&ws, c)).collect() };
    let (decide, backlog) = (detailed(decide), detailed(backlog));
    let (working, reports, past) = (detailed(working), detailed(reports), detailed(past));

    json!({
        "ok": true,
        "counts": {"decide": waiting, "working": working.len(), "reports": reports.len()},
        "decide": decide, "backlog": backlog, "apps": apps, "working": working, "reports": reports, "past": past,
        "log": log_records(root, now_secs),
        "analysis": analysis,
    })
}

pub fn overview_raw(root: &Path, today: i64, now_secs: u64) -> Value {
    let d = load_raw(root);
    overview_from(root, &d, today, now_secs)
}

/// 현재 세션 id 에 연결된 보고함 카드 (가장 최근 갱신된 것 우선)
pub fn find_by_session(root: &Path, sid: &str) -> Option<(String, Entry)> {
    let d = load_raw(root);
    d.advice.into_iter().filter(|(_, e)| e.session.as_deref() == Some(sid)).max_by(|a, b| a.1.updated.cmp(&b.1.updated))
}

pub fn hidden_from(d: &Desk, today: i64) -> HashSet<String> {
    d.advice
        .iter()
        .filter(|(_, e)| match e.status.as_str() {
            "queued" | "processing" | "reported" | "done" | "todo" | "deleted" => true,
            "later" => !e.due(today),
            _ => false,
        })
        .map(|(id, _)| id.clone())
        .collect()
}

fn of_product(e: &Entry, product: Option<&str>) -> bool {
    product.is_none_or(|p| e.item["product"] == p)
}

pub fn declined_from(d: &Desk, product: Option<&str>) -> Vec<Value> {
    let mut v: Vec<&Entry> = d.advice.values().filter(|e| e.status == "deleted" && of_product(e, product)).collect();
    v.sort_by(|a, b| b.updated.cmp(&a.updated));
    v.into_iter()
        .take(DECLINED_MAX)
        .map(|e| json!({"title": e.item["title"], "product": e.item["product"], "reason": e.reason, "note": e.note}))
        .collect()
}

pub fn in_progress_from(d: &Desk, product: Option<&str>) -> Vec<String> {
    d.advice
        .values()
        .filter(|e| matches!(e.status.as_str(), "discussing" | "queued" | "processing" | "reported" | "todo"))
        .filter(|e| of_product(e, product))
        .filter_map(|e| e.item["title"].as_str().map(str::to_string))
        .collect()
}

/// '나중에' 기한: 준 날짜(YYYY-MM-DD) 또는 오늘+7일
pub fn later_until(until: Option<&str>, today: i64) -> Result<String, Fail> {
    match until.map(str::trim).filter(|u| !u.is_empty()) {
        Some(u) => parse_day(u).map(ymd).ok_or_else(|| Fail::new("DESK_UNTIL", "until 은 YYYY-MM-DD 여야 합니다")),
        None => Ok(ymd(today + LATER_DAYS)),
    }
}

/* 자동 조사 제안의 할 일 맞추기 (새, 2026-12-22)
 * 변경 전 정책: 없음. 자동 조사가 만든 할 일은 보고함 카드가 아니어서 삭제·되살리기가 할 일에 닿지 않았다.
 * 변경 후 정책: 이미 만든 할 일이 있는 제안을 지우면 아이디어 단계인 그 할 일을 취소하고, 되살리면 취소한 것을 아이디어로 돌린다.
 * 변경 이유: 지운 제안이 할 일로 남거나, 되살린 제안이 카드로 돌아오지 않는 일을 막는다 (사용자 요청 2026-12-22).
 * 영향 범위: 제안 내용에 `change` 가 있는 카드의 할 일 하나. 이미 시작한 할 일과 제품 아이디어 메모는 건드리지 않는다. */
pub fn follow_change(ws: &Workspace, item: &Value, deleted: bool) {
    let Some(cid) = item["change"].as_str() else { return };
    let Ok(Some(mut d)) = ws.read("change", cid) else { return };
    let status = d.get_str("status").unwrap_or("IDEA").to_ascii_uppercase();
    if deleted && status == "IDEA" {
        let _ = crate::work::move_change(ws, cid, "CANCELLED", Some("보고함에서 제안을 지웠습니다"));
    } else if !deleted && status == "CANCELLED" {
        d.set("status", "IDEA");
        d.set("stage", "idea");
        d.set("last_note", "보고함에서 제안을 다시 꺼냈습니다");
        if ws.journal("change", cid, "보고함 제안 되살리기").is_ok() {
            let _ = ws.upsert("change", cid, d);
        }
    }
}

/// 자동 조사가 이미 만든 할 일(제품 아이디어는 메모)을 소유자 것으로 올린다. 문서가 없으면 None
fn adopt_existing(ws: &Workspace, item: &Value) -> Option<String> {
    let target = item["change"].as_str()?;
    let (kind, mut d) =
        ["change", "workbench"].into_iter().find_map(|k| ws.read(k, target).ok().flatten().map(|d| (k, d)))?;
    if d.get_str("origin") != Some("owner") {
        d.set("origin", "owner");
        ws.journal(kind, target, "보고함 제안을 할 일로").ok()?;
        ws.upsert(kind, target, d).ok()?;
    }
    Some(target.to_string())
}

/// 제안을 할 일(IDEA) 또는 메모함(제품 없음)으로 만든다. 자동 조사가 이미 만들어 둔 것이 있으면 그것을 쓴다
pub fn make_todo(ws: &Workspace, id: &str, item: &Value) -> Result<String, Fail> {
    if let Some(existing) = adopt_existing(ws, item) {
        return Ok(existing);
    }
    let s = |k: &str| item[k].as_str().unwrap_or_default().trim().to_string();
    let (title, why, action) = (s("title"), s("why"), s("action"));
    if title.is_empty() {
        return Err(Fail::new("DESK_TODO", "제목이 없는 제안입니다"));
    }
    let memo = [why.as_str(), action.as_str()].iter().filter(|x| !x.is_empty()).copied().collect::<Vec<_>>().join("\n");
    let key = format!("advice:{id}");
    let product = item["product"].as_str().filter(|p| ws.read("product", p).ok().flatten().is_some());
    let Some(pid) = product else {
        let w = crate::records::add_memo(ws, &title, Some(&memo), None)
            .map_err(|e| Fail::new("DESK_TODO", format!("메모함에 담지 못했습니다: {e}")))?;
        return Ok(w.doc.id().to_string());
    };
    let changes = ws.list("change").unwrap_or_default();
    if let Some(c) = changes.iter().find(|c| c.get_str("source_key").is_some_and(|k| k == key || k == id)) {
        return Ok(c.id().to_string());
    }
    let w = crate::work::create_change(
        ws,
        crate::work::NewChange {
            product: pid,
            title: &title,
            status: None,
            priority: None,
            note: (!memo.is_empty()).then_some(memo.as_str()),
            milestone: None,
            origin: None,
        },
    )
    .map_err(|e| Fail::new("DESK_TODO", format!("할 일을 만들지 못했습니다: {e}")))?;
    let cid = w.doc.id().to_string();
    if let Ok(Some(mut d)) = ws.read("change", &cid) {
        d.set("intent", why.as_str());
        d.set("goal", action.as_str());
        d.set("source", "advice");
        d.set("source_key", key.as_str());
        let _ = ws.upsert("change", &cid, d);
    }
    Ok(cid)
}

/// 확인(ack). `keys` 는 제안 기록 열쇠(확인하면 결정할 것에서 빠진다), `all` 은 처리 보고 전부를 확인(done)
pub fn ack_raw(root: &Path, keys: &[String], all: bool, now_secs: u64) -> Result<(), Fail> {
    let keys: Vec<String> = keys.iter().map(|k| k.trim().to_string()).filter(|k| !k.is_empty()).collect();
    let at = iso_from_millis(now_secs.saturating_mul(1000));
    update_raw(root, |d| {
        for k in keys {
            d.acked.insert(k, at.clone());
        }
        if all {
            let ids: Vec<String> =
                d.advice.iter().filter(|(_, e)| e.status == "reported").map(|(id, _)| id.clone()).collect();
            for id in ids {
                apply(d, &id, None, Step::Done, "owner", &at)?;
            }
        }
        let keep = now_secs.saturating_sub(ACK_KEEP_DAYS * 86_400);
        d.acked.retain(|_, t| iso_secs(t).is_none_or(|s| s >= keep));
        Ok(())
    })
}

/// 파일만으로 가능한 보고함 동작 실행 (`done`·`delete`·`todo`·`later`·`reopen`).
pub fn act_local(
    ws: &Workspace,
    id: &str,
    action: &str,
    reason: Option<&str>,
    note: Option<&str>,
    until: Option<&str>,
    by: &str,
) -> Result<Value, Fail> {
    let root = ws.root();
    let at = now_iso();
    let cur = load_raw(root).advice.get(id).cloned();
    let item = match &cur {
        Some(e) => e.item.clone(),
        None => {
            find_in_report(root, id).ok_or_else(|| Fail::new("DESK_UNKNOWN", format!("모르는 제안입니다: {id}")))?
        }
    };
    if cur.as_ref().is_some_and(Entry::working) {
        return Err(busy());
    }
    let step = |s: Step| update_raw(root, |d| apply(d, id, Some(&item), s, by, &at));
    match action.trim() {
        "todo" => {
            if cur.as_ref().is_none_or(|e| e.status != "todo" || e.change.is_none()) {
                let change = make_todo(ws, id, &item)?;
                step(Step::Todo { change })?;
            }
        }
        "later" => {
            let until = later_until(until, today_local())?;
            step(Step::Later { until })?;
        }
        "delete" => {
            let reason = reason.map(str::trim).unwrap_or_default().to_string();
            let note = note.map(str::trim).unwrap_or_default().to_string();
            step(Step::Delete { reason, note })?;
            set_dismissed(root, id, true);
            follow_change(ws, &item, true);
        }
        "done" => step(Step::Done)?,
        "reopen" => {
            step(Step::Reopen)?;
            set_dismissed(root, id, false);
            follow_change(ws, &item, false);
        }
        other => return Err(Fail::new("DESK_ACTION", format!("로컬에서 지원하지 않는 동작입니다: {other}"))),
    }
    let d = load_raw(root);
    let c = match d.advice.get(id) {
        Some(e) => card(id, &e.item, Some(e)),
        None => card(id, &item, None),
    };
    let c = with_detail(ws, c);
    Ok(json!({"ok": true, "session": c["session"], "change": c["change"], "card": c}))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 새 제품 제안은 메모 본문을 상세로 싣고, 미룬 뒤에도 남으며, 메모가 없으면 싣지 않는다
    #[test]
    fn product_ideas_carry_the_whole_memo() {
        let root = std::env::temp_dir().join(format!("xita-desk-detail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("monitor")).unwrap();
        let ws = Workspace::open(&root);
        let memo = format!("idea-{}", advice_id(None, "새 앱"));
        let mut d = crate::doc::Doc::default();
        d.set("name", "새 앱");
        d.set("kind", "product-idea");
        d.body = "# 새 앱\n\n**문제**: 불편하다\n\n**우리 각도**: 쉽게 한다\n".into();
        ws.upsert("workbench", &memo, d).unwrap();
        let row = |target: &str, name: &str| json!({"at": now_iso(), "kind": "idea", "target": target, "name": name, "reason": "불편하…", "by": "m"});
        std::fs::write(root.join("monitor/autopilot.jsonl"), format!("{}\n", row(&memo, "새 앱"))).unwrap();

        let v = overview_raw(&root, today_local(), now_secs());
        let want = "**문제**: 불편하다\n\n**우리 각도**: 쉽게 한다";
        assert_eq!(v["decide"][0]["detail"], want, "{v}");

        let id = v["decide"][0]["id"].as_str().unwrap().to_string();
        let out = act_local(&ws, &id, "later", None, None, None, "owner").unwrap();
        assert_eq!(out["card"]["detail"], want, "동작 뒤 카드에도 남는다");
        assert_eq!(overview_raw(&root, today_local(), now_secs())["past"][0]["detail"], want);
        assert!(
            !std::fs::read_to_string(root.join("monitor/desk.json")).unwrap().contains("우리 각도"),
            "사본은 두지 않는다"
        );

        assert_eq!(idea_detail(&ws, &json!({"title": "메모 없는 앱"})), None);
        assert_eq!(idea_detail(&ws, &json!({"title": "새 앱", "product": "app"})), None, "제품이 있는 제안은 그대로");
        let _ = std::fs::remove_dir_all(&root);
    }
}
