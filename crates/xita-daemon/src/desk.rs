//! `/v1/desk` — 보고함. AI 의 제안(조언)에 소유자가 결정하고, AI 가 처리·정리한 보고를 확인하고 닫는다.
//!
//! /* 보고함 (새)
//!  * 변경 전 정책: 제안(조언)은 숨기기(`dismiss`)와 xita 데스크탑의 '할 일로' 뿐이었다. 왜 숨겼는지 남지 않아 다음 분석이 같은
//!  *   제안을 다시 했고, 제안을 AI 에게 맡겨 처리하거나 자동 정리 기록을 확인하고 닫을 곳이 없었다.
//!  * 변경 후 정책: 제안마다 소유자의 결정을 `<workspace>/monitor/desk.json` 에 남긴다.
//!  *   - 대화로 묻기(discuss): 제품 저장소에서 세션을 열고 논의 첫 턴을 뒤에서 돌린다. 화면은 그 세션을 열어 이어 본다.
//!  *   - 즉시 처리(process): 제품마다 한 번에 하나(제품 없는 제안은 공용 한 줄) 무인 처리 턴을 돌려 마지막 답을 보고로 남긴다.
//!  *     바깥에 영향을 주는 일(push·배포·업로드)은 막고 보고의 '남은 일' 에 적게 한다.
//!  *   - 할 일로(todo)·나중에(later, 기한)·삭제(delete, 이유)·확인(done)·되살리기(reopen)·멈추기(cancel).
//!  *   보고(처리 결과·확인 안 한 자동 정리 기록)는 확인하면 닫힌다. 분석은 지운 제안·진행 중 제안을 다시 내지 않는다.
//!  * 변경 이유: 제안을 대화로 묻거나 AI 에게 맡기고, 결과 보고만 확인하고 닫게 (소유자 2026-11-13).
//!  * 영향 범위: 새 경로 `/v1/desk*`, 새 파일 `monitor/desk.json`. 옛 `GET /v1/portfolio/advice` 와 자가 관리의 조언→할 일은
//!  *   보고함에서 정했거나 처리 중인 제안을 뺀다. 삭제는 `state.json` 의 `dismissed` 에도 넣어 옛 화면에서도 사라진다. */

mod exec;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use axum::extract::{Path as UrlPath, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use xita_domain::Workspace;

use crate::Shared;
use crate::portfolio::{advice, autopilot, dates};

/// 데몬이 다시 떠 멈춘 처리의 보고 문구
pub const RESTART_TEXT: &str = "xitad 가 다시 시작돼 처리가 멈췄습니다. 다시 처리하거나 대화에서 이어 가세요.";
/// 사용자가 멈춘 처리의 보고 문구
pub const STOPPED_TEXT: &str = "사용자가 멈춤";
/// 삭제 이유
const REASONS: &[&str] = &["unneeded", "already", "wrong"];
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
    fn set(&mut self, status: &str, by: &str, at: &str) {
        self.status = status.to_string();
        self.updated = at.to_string();
        self.history.push(Hist { at: at.to_string(), status: status.to_string(), by: by.to_string() });
    }

    /// 처리 줄에 있다 (queued·processing)
    fn working(&self) -> bool {
        matches!(self.status.as_str(), "queued" | "processing")
    }

    /// '나중에' 기한이 됐다 (기한을 읽지 못하면 된 것으로 본다)
    fn due(&self, today: i64) -> bool {
        self.until.as_deref().and_then(dates::parse_day).is_none_or(|u| today >= u)
    }

    /// 처리를 맡긴 시각 (처리 줄 순서)
    fn queued_at(&self) -> &str {
        self.history.iter().rev().find(|h| h.status == "queued").map_or(self.updated.as_str(), |h| h.at.as_str())
    }
}

/// 실패 응답 (`/v1/portfolio` 의 `fail` 과 같은 모양)
#[derive(Debug)]
pub struct Fail {
    pub code: &'static str,
    pub message: String,
}

impl Fail {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    fn json(&self) -> Json<Value> {
        Json(json!({"ok": false, "code": self.code, "message": self.message, "recoverable": true}))
    }
}

fn now() -> String {
    xita_domain::store::now_iso()
}

pub fn path(root: &Path) -> PathBuf {
    advice::dir(root).join("desk.json")
}

/// 읽기·쓰기를 한 줄로 (데몬 안의 load-modify-save 를 직렬화)
static FILE: Mutex<()> = Mutex::new(());
/// 이 프로세스에서 이미 재시작 복구를 한 workspace
static RECOVERED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// 없으면 빈 것. 깨진 파일은 오류 (덮어쓰지 않게)
fn read(root: &Path) -> Result<Desk, String> {
    match std::fs::read_to_string(path(root)) {
        Ok(t) => serde_json::from_str(&t).map_err(|e| format!("desk.json 을 읽지 못했습니다: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Desk::default()),
        Err(e) => Err(format!("desk.json 을 읽지 못했습니다: {e}")),
    }
}

fn write(root: &Path, d: &Desk) -> Result<(), String> {
    let text = serde_json::to_string_pretty(d).map_err(|e| e.to_string())? + "\n";
    xita_domain::store::atomic_write(&path(root), &text).map_err(|e| e.to_string())
}

/* 재시작 복구 (새)
 * 변경 전 정책: 없음 (새 파일).
 * 변경 후 정책: 이 프로세스가 desk.json 을 처음 읽을 때 queued·processing 으로 남은 제안은 reported(ok:false,
 *   '다시 시작돼 멈췄다') 로 바꾼다. 처리 줄은 메모리에만 있어 데몬이 다시 뜨면 이어 갈 수 없기 때문이다.
 * 변경 이유: 처리 중으로 영원히 멈춰 보이지 않게 (소유자 2026-11-13).
 * 영향 범위: 데몬 시작 뒤 첫 읽기 한 번. 처리 결과 대신 다시 처리하거나 대화에서 이어 가라는 보고가 남는다.
 */
fn recover(d: &mut Desk, at: &str) -> bool {
    let mut changed = false;
    for e in d.advice.values_mut().filter(|e| e.working()) {
        e.report =
            Some(Report { at: at.to_string(), text: RESTART_TEXT.into(), ok: false, session: e.session.clone() });
        e.set("reported", "xita", at);
        changed = true;
    }
    changed
}

/// 잠금 안에서 읽는다. 이 workspace 를 처음 읽으면 재시작 복구
fn load_locked(root: &Path) -> Result<Desk, String> {
    let mut d = read(root)?;
    let first = {
        let mut seen = RECOVERED.lock().unwrap_or_else(PoisonError::into_inner);
        let new = !seen.iter().any(|p| p == root);
        if new {
            seen.push(root.to_path_buf());
        }
        new
    };
    if first && recover(&mut d, &now()) {
        write(root, &d)?;
    }
    Ok(d)
}

/// 지금 보고함 (읽지 못하면 빈 것)
pub fn load(root: &Path) -> Desk {
    let _g = FILE.lock().unwrap_or_else(PoisonError::into_inner);
    load_locked(root).unwrap_or_default()
}

/// 잠금 안에서 읽고 고쳐 쓴다. `f` 가 실패하면 쓰지 않는다. `f` 안에서 `load`·`update` 를 부르지 말 것 (같은 잠금)
pub fn update<R>(root: &Path, f: impl FnOnce(&mut Desk) -> Result<R, Fail>) -> Result<R, Fail> {
    let _g = FILE.lock().unwrap_or_else(PoisonError::into_inner);
    let mut d = load_locked(root).map_err(|e| Fail::new("DESK_FILE", e))?;
    let r = f(&mut d)?;
    write(root, &d).map_err(|e| Fail::new("DESK_FILE", e))?;
    Ok(r)
}

// ---- 상태 바꾸기 ---------------------------------------------------------------------

/// 한 번의 상태 바꿈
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

fn busy() -> Fail {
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
        /*
         * 보고함 항목 바로 완료 (정책 변경, 2026-12-09)
         * 변경 전 정책: 완료(done)는 처리 보고를 받은 제안(reported)에서만 됐다. 결정할 것(새 제안·논의 중·기한 된 나중에)은
         *   할 일로·삭제·즉시 처리 → 확인을 거쳐야만 목록에서 빠졌다.
         * 변경 후 정책: 새 제안·논의 중·나중에·보고됨에서 버튼 하나로 완료로 간다. 보고함에 아직 없는 새 제안은
         *   보고서 조언으로 항목을 만들고 바로 완료로 둔다. 맡겨서 도는 중(queued·processing)은 실행기를 멈춰야 해서
         *   지금처럼 거부(busy)하고, 할 일로·삭제된 것은 되돌리기(다시 꺼내기) 뒤에 완료한다.
         * 변경 이유: 보고함에 있는 것들을 확인 절차 없이 바로 완료 처리하게 (소유자 2026-12-09).
         * 영향 범위: POST /v1/desk/advice/{id} {action:"done"} — 앱·웹 결정할 것 카드의 '완료' 버튼. 완료한 제안은
         *   지난 것 탭으로 가고 같은 id 로 다시 와도 결정할 것에 뜨지 않는다(기존 done 과 같다).
         */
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
            // 맡기기 전 상태로 (논의 중이었으면 논의, 처음이었으면 새 것)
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
    if remove {
        d.advice.remove(id);
    }
    Ok(())
}

/// 처리 세션을 열자마자 카드에 보이게
fn attach_session(root: &Path, id: &str, sid: &str) {
    let _ = update(root, |d| {
        if let Some(e) = d.advice.get_mut(id) {
            e.session = Some(sid.to_string());
        }
        Ok(())
    });
}

// ---- 보기 (GET /v1/desk) ----------------------------------------------------------

fn card(id: &str, item: &Value, e: Option<&Entry>) -> Value {
    let f = |k: &str| item.get(k).cloned().unwrap_or(Value::Null);
    json!({
        "type": "advice", "id": id,
        "product": f("product"), "kind": f("kind"), "impact": f("impact"),
        "title": f("title"), "why": f("why"), "action": f("action"),
        "status": e.map_or("new", |e| e.status.as_str()),
        "session": e.and_then(|e| e.session.clone()),
        "reason": e.and_then(|e| e.reason.clone()),
        "note": e.map(|e| e.note.clone()).unwrap_or_default(),
        "until": e.and_then(|e| e.until.clone()),
        "change": e.and_then(|e| e.change.clone()),
        "report": e.and_then(|e| e.report.clone()),
        "updated": e.map(|e| e.updated.clone()),
    })
}

/// `2026-11-13T09:00:00.000Z` → 초 (UTC)
fn iso_secs(iso: &str) -> Option<u64> {
    let day = u64::try_from(dates::parse_day(iso)?).ok()?;
    let t = iso.get(11..19).unwrap_or("00:00:00");
    let mut it = t.split(':').map(|x| x.parse::<u64>().unwrap_or(0));
    let (h, m, s) = (it.next().unwrap_or(0), it.next().unwrap_or(0), it.next().unwrap_or(0));
    Some(day * 86_400 + h * 3600 + m * 60 + s)
}

/// 자동 정리 기록의 안정된 열쇠 (at·kind·target·name)
pub fn record_key(r: &Value) -> String {
    let f = |k: &str| match &r[k] {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        v => v.to_string(),
    };
    advice::advice_id(None, &[f("at"), f("kind"), f("target"), f("name")].join("\u{1f}"))
}

fn record(r: &Value) -> Value {
    let f = |k: &str| r.get(k).cloned().unwrap_or(Value::Null);
    json!({
        "type": "record", "key": record_key(r), "at": f("at"), "kind": f("kind"), "product": f("product"),
        "target": f("target"), "name": f("name"), "from": f("from"), "to": f("to"), "reason": f("reason"),
        "by": f("by"), "op_id": f("op_id"),
    })
}

/// 확인 안 한 자동 정리 기록. 최근 14일·최대 60개, 되돌리기 기록과 이미 되돌린 기록은 뺀다. 새것부터
fn open_records(root: &Path, d: &Desk, now_secs: u64) -> Vec<Value> {
    let text = std::fs::read_to_string(autopilot::log_path(root)).unwrap_or_default();
    let rows: Vec<Value> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let undone: HashSet<&str> =
        rows.iter().filter(|r| r["kind"] == "undo").filter_map(|r| r["op_id"].as_str()).collect();
    let since = now_secs.saturating_sub(RECORD_DAYS * 86_400);
    rows.iter()
        .rev()
        .filter(|r| r["kind"] != "undo")
        .filter(|r| r["op_id"].as_str().is_none_or(|op| !undone.contains(op)))
        .filter(|r| r["at"].as_str().and_then(iso_secs).is_some_and(|t| t >= since))
        .filter(|r| !d.acked.contains_key(&record_key(r)))
        .take(RECORD_MAX)
        .map(record)
        .collect()
}

/// 최신 보고서의 분석 요약과 조언 (옛 TS 보고서도 같은 모양으로)
fn report_advice(root: &Path) -> (Value, Vec<Value>) {
    let Some(r) = advice::raw_latest(root) else {
        return (json!({"at": null, "source": null, "errors": []}), Vec::new());
    };
    let errors = if r["errors"].is_array() { r["errors"].clone() } else { json!([]) };
    let list = r["advice"].as_array().into_iter().flatten().map(advice::normalize).collect();
    (json!({"at": r["at"], "source": r["source"], "errors": errors}), list)
}

fn find_in_report(root: &Path, id: &str) -> Option<Value> {
    report_advice(root).1.into_iter().find(|a| a["id"] == id)
}

/// 고를 칸에 남는 결정: 논의 중, 기한이 된 '나중에'
fn in_decide(e: &Entry, today: i64) -> bool {
    e.status == "discussing" || (e.status == "later" && e.due(today))
}

/* 보고함 보기 (새)
 * 변경 전 정책: 없음 (새 경로).
 * 변경 후 정책: decide = 최신 보고서의 새 조언·기한이 된 '나중에'·논의 중 (옛 숨기기 `dismissed` 는 뺀다),
 *   working = 처리 줄(맡긴 순), reports = 처리 보고 + 확인 안 한 자동 정리 기록(새것부터), past = 확인·할 일·삭제·기한 전 '나중에'
 *   (최근 바뀐 순 50개). 보고서에서 빠진 논의·'나중에' 는 떠 둔 조언으로 계속 보인다.
 * 변경 이유: 보고함 화면 (소유자 2026-11-13).
 * 영향 범위: `GET /v1/desk`·`POST /v1/desk/ack` 응답. 파일만 읽는다 (보고서·desk.json·state.json·autopilot.jsonl).
 */
pub fn overview(root: &Path, today: i64, now_secs: u64) -> Value {
    let d = load(root);
    let (analysis, list) = report_advice(root);
    let state = advice::load_state(root);
    let dismissed = |id: &str| state["dismissed"].get(id).is_some();
    let mut decide = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for a in &list {
        let Some(id) = a["id"].as_str() else { continue };
        if !seen.insert(id.to_string()) || dismissed(id) {
            continue;
        }
        match d.advice.get(id) {
            None => decide.push(card(id, a, None)),
            Some(e) if in_decide(e, today) => decide.push(card(id, &e.item, Some(e))),
            Some(_) => {}
        }
    }
    let mut rest: Vec<(&String, &Entry)> = d
        .advice
        .iter()
        .filter(|(id, e)| !seen.contains(id.as_str()) && !dismissed(id) && in_decide(e, today))
        .collect();
    rest.sort_by(|a, b| b.1.updated.cmp(&a.1.updated));
    decide.extend(rest.into_iter().map(|(id, e)| card(id, &e.item, Some(e))));

    let mut working: Vec<(&String, &Entry)> = d.advice.iter().filter(|(_, e)| e.working()).collect();
    working.sort_by(|a, b| a.1.queued_at().cmp(b.1.queued_at()));
    let working: Vec<Value> = working.into_iter().map(|(id, e)| card(id, &e.item, Some(e))).collect();

    let mut reports: Vec<(String, Value)> = d
        .advice
        .iter()
        .filter(|(_, e)| e.status == "reported")
        .map(|(id, e)| {
            let at = e.report.as_ref().map_or(e.updated.clone(), |r| r.at.clone());
            (at, card(id, &e.item, Some(e)))
        })
        .collect();
    reports.extend(
        open_records(root, &d, now_secs).into_iter().map(|r| (r["at"].as_str().unwrap_or_default().to_string(), r)),
    );
    reports.sort_by(|a, b| b.0.cmp(&a.0));
    let reports: Vec<Value> = reports.into_iter().map(|(_, v)| v).collect();

    let mut past: Vec<(&String, &Entry)> = d
        .advice
        .iter()
        .filter(|(_, e)| {
            matches!(e.status.as_str(), "done" | "todo" | "deleted") || (e.status == "later" && !e.due(today))
        })
        .collect();
    past.sort_by(|a, b| b.1.updated.cmp(&a.1.updated));
    let past: Vec<Value> = past.into_iter().take(PAST_MAX).map(|(id, e)| card(id, &e.item, Some(e))).collect();

    json!({
        "ok": true,
        "counts": {"decide": decide.len(), "working": working.len(), "reports": reports.len()},
        "decide": decide, "working": working, "reports": reports, "past": past,
        "analysis": analysis,
    })
}

// ---- 다른 곳에서 쓰는 것 (분석·옛 조언 목록·자가 관리) ---------------------------------

/// 옛 조언 목록·자가 관리에서 뺄 제안: 처리 줄·보고·확인·할 일·삭제·기한 전 '나중에'
pub fn hidden(root: &Path, today: i64) -> HashSet<String> {
    load(root)
        .advice
        .into_iter()
        .filter(|(_, e)| match e.status.as_str() {
            "queued" | "processing" | "reported" | "done" | "todo" | "deleted" => true,
            "later" => !e.due(today),
            _ => false,
        })
        .map(|(id, _)| id)
        .collect()
}

fn of_product(e: &Entry, product: Option<&str>) -> bool {
    product.is_none_or(|p| e.item["product"] == p)
}

/// 분석에 넘길 지운 제안 (최근 40개): title·product·reason·note
pub fn declined(root: &Path, product: Option<&str>) -> Vec<Value> {
    let d = load(root);
    let mut v: Vec<&Entry> = d.advice.values().filter(|e| e.status == "deleted" && of_product(e, product)).collect();
    v.sort_by(|a, b| b.updated.cmp(&a.updated));
    v.into_iter()
        .take(DECLINED_MAX)
        .map(|e| json!({"title": e.item["title"], "product": e.item["product"], "reason": e.reason, "note": e.note}))
        .collect()
}

/// 분석에 넘길 진행 중 제안의 제목: 논의·처리 줄·보고·할 일
pub fn in_progress(root: &Path, product: Option<&str>) -> Vec<String> {
    load(root)
        .advice
        .values()
        .filter(|e| matches!(e.status.as_str(), "discussing" | "queued" | "processing" | "reported" | "todo"))
        .filter(|e| of_product(e, product))
        .filter_map(|e| e.item["title"].as_str().map(str::to_string))
        .collect()
}

/// 자가 관리가 조언으로 할 일을 만들었다: 보고함에 할 일로 남겨 같은 조언이 다시 할 일이 되지 않게 한다.
/// `fallback` 은 보고서에서 그 조언을 못 찾을 때 떠 둘 내용. 처리 줄에 있는 제안은 그대로 둔다
pub fn record_auto_todo(root: &Path, advice_id: &str, change: &str, fallback: &Value) {
    let item = find_in_report(root, advice_id).unwrap_or_else(|| fallback.clone());
    let res = update(root, |d| {
        if d.advice.get(advice_id).is_some_and(Entry::working) {
            return Ok(());
        }
        apply(d, advice_id, Some(&item), Step::Todo { change: change.to_string() }, "xita", &now())
    });
    if let Err(e) = res {
        eprintln!("xitad desk: {}", e.message);
    }
}

// ---- 동작 (POST /v1/desk/advice/{id}) -----------------------------------------------

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/v1/desk", get(get_desk))
        .route("/v1/desk/advice/{id}", post(post_advice))
        .route("/v1/desk/ack", post(post_ack))
        .route("/v1/desk/record/delete", post(post_record_delete))
}

async fn get_desk(State(st): State<Shared>) -> Json<Value> {
    Json(overview(st.ws.root(), dates::today(), dates::now_secs()))
}

#[derive(Deserialize, Default)]
pub struct ActReq {
    #[serde(default)]
    pub action: String,
    pub reason: Option<String>,
    pub note: Option<String>,
    pub until: Option<String>,
    /// 논의(discuss) 때 소유자가 먼저 적는 의견·지시 (예: "확인만 해줘", "이미 처리됐으니 정리해줘")
    pub message: Option<String>,
}

/// 동작은 한 번에 하나 (같은 제안에 두 번 눌러도 세션이 둘 생기지 않게)
fn actions() -> &'static tokio::sync::Mutex<()> {
    static A: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    A.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// 데몬의 처리 실행기 (데몬 하나에 하나)
fn executor(st: &Shared) -> Arc<exec::Exec> {
    static EXEC: OnceLock<Arc<exec::Exec>> = OnceLock::new();
    EXEC.get_or_init(|| exec::Exec::new(st.ws.root().to_path_buf(), exec::session_job(st.clone()))).clone()
}

async fn post_advice(
    State(st): State<Shared>,
    UrlPath(id): UrlPath<String>,
    body: Option<Json<ActReq>>,
) -> Json<Value> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let _g = actions().lock().await;
    match act(&st, &id, &req).await {
        Ok(v) => Json(v),
        Err(f) => f.json(),
    }
}

fn respond(root: &Path, id: &str, item: &Value) -> Value {
    let d = load(root);
    let c = match d.advice.get(id) {
        Some(e) => card(id, &e.item, Some(e)),
        None => card(id, item, None),
    };
    json!({"ok": true, "session": c["session"], "change": c["change"], "card": c})
}

/// '나중에' 기한: 준 날짜(YYYY-MM-DD) 또는 오늘+7일
fn later_until(until: Option<&str>, today: i64) -> Result<String, Fail> {
    match until.map(str::trim).filter(|u| !u.is_empty()) {
        Some(u) => dates::parse_day(u)
            .map(dates::ymd)
            .ok_or_else(|| Fail::new("DESK_UNTIL", "until 은 YYYY-MM-DD 여야 합니다")),
        None => Ok(dates::ymd(today + LATER_DAYS)),
    }
}

/// 옛 숨기기(`state.json` 의 `dismissed`)에 넣거나 뺀다
fn set_dismissed(root: &Path, id: &str, on: bool) {
    let mut s = advice::load_state(root);
    if on {
        s["dismissed"][id] = json!(now());
    } else if s["dismissed"].as_object_mut().and_then(|m| m.remove(id)).is_none() {
        return;
    }
    if let Err(e) = advice::save_state(root, &s) {
        eprintln!("xitad desk: {e}");
    }
}

/* 제안을 할 일로 (새)
 * 변경 전 정책: 제안을 할 일로 만드는 건 xita 데스크탑(`adoptAdvice`)과 자가 관리(효과 큰 조언)뿐이었다.
 * 변경 후 정책: 제품이 있으면 그 제품의 할 일(IDEA)을 만든다 — 제목=제안 제목, intent=why, goal=action, 메모에 why·action,
 *   source='advice', source_key='advice:<조언 id>' (자가 관리와 같은 열쇠라 서로 중복을 막는다). 같은 열쇠의 할 일이 이미
 *   있으면 그것을 쓴다. 제품이 없거나 없는 제품이면 메모함에 담는다 (데스크탑 `adoptAdvice` 와 같은 결과).
 * 변경 이유: 보고함의 '할 일로' (소유자 2026-11-13).
 * 영향 범위: workspace 의 change·workbench 문서 하나 (journal 에 남아 되돌릴 수 있다).
 */
fn make_todo(ws: &Workspace, id: &str, item: &Value) -> Result<String, Fail> {
    let s = |k: &str| item[k].as_str().unwrap_or_default().trim().to_string();
    let (title, why, action) = (s("title"), s("why"), s("action"));
    if title.is_empty() {
        return Err(Fail::new("DESK_TODO", "제목이 없는 제안입니다"));
    }
    let memo = [why.as_str(), action.as_str()].iter().filter(|x| !x.is_empty()).copied().collect::<Vec<_>>().join("\n");
    let key = format!("advice:{id}");
    let product = item["product"].as_str().filter(|p| ws.read("product", p).ok().flatten().is_some());
    let Some(pid) = product else {
        // 보고함에서 사용자가 '할 일로' 옮긴 것이라 사람 몫 (출처 없음 = owner)
        let w = xita_domain::records::add_memo(ws, &title, Some(&memo), None)
            .map_err(|e| Fail::new("DESK_TODO", format!("메모함에 담지 못했습니다: {e}")))?;
        return Ok(w.doc.id().to_string());
    };
    let changes = ws.list("change").unwrap_or_default();
    if let Some(c) = changes.iter().find(|c| c.get_str("source_key").is_some_and(|k| k == key || k == id)) {
        return Ok(c.id().to_string());
    }
    let w = xita_domain::work::create_change(
        ws,
        xita_domain::work::NewChange {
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

/// 동작 하나. 세션·할 일·처리 줄 같은 바깥 일을 하고 desk.json 을 바꾼다
pub async fn act(st: &Shared, id: &str, req: &ActReq) -> Result<Value, Fail> {
    let root = st.ws.root().to_path_buf();
    let at = now();
    let cur = load(&root).advice.get(id).cloned();
    let item = match &cur {
        Some(e) => e.item.clone(),
        None => {
            find_in_report(&root, id).ok_or_else(|| Fail::new("DESK_UNKNOWN", format!("모르는 제안입니다: {id}")))?
        }
    };
    let action = req.action.trim();
    if action != "cancel" && cur.as_ref().is_some_and(Entry::working) {
        return Err(busy());
    }
    let step = |s: Step| update(&root, |d| apply(d, id, Some(&item), s, "owner", &at));
    match action {
        "discuss" => match cur.as_ref().and_then(|e| e.session.clone()) {
            // 이미 세션이 있으면 그대로 (새 턴 없음)
            Some(sid) => {
                if cur.as_ref().is_none_or(|e| e.status != "discussing") {
                    step(Step::Discuss { session: sid })?;
                }
            }
            None => {
                let (sid, live) = exec::open_session(st, &item).map_err(|e| Fail::new("DESK_SESSION", e))?;
                step(Step::Discuss { session: sid.clone() })?;
                exec::start_discussion(st, sid, live, &item, req.message.as_deref());
            }
        },
        "process" => {
            step(Step::Queue)?;
            executor(st).enqueue(&exec::lane(&item), id);
        }
        "todo" => {
            if cur.as_ref().is_none_or(|e| e.status != "todo" || e.change.is_none()) {
                let change = make_todo(&st.ws, id, &item)?;
                step(Step::Todo { change })?;
            }
        }
        "later" => {
            let until = later_until(req.until.as_deref(), dates::today())?;
            step(Step::Later { until })?;
        }
        "delete" => {
            let reason = req.reason.as_deref().map(str::trim).unwrap_or_default().to_string();
            let note = req.note.as_deref().map(str::trim).unwrap_or_default().to_string();
            step(Step::Delete { reason, note })?;
            set_dismissed(&root, id, true);
        }
        "done" => step(Step::Done)?,
        "reopen" => {
            step(Step::Reopen)?;
            set_dismissed(&root, id, false);
        }
        "cancel" => {
            step(Step::Cancel)?;
            executor(st).cancel(id);
        }
        other => return Err(Fail::new("DESK_ACTION", format!("모르는 동작입니다: {other}"))),
    }
    Ok(respond(&root, id, &item))
}

// ---- 확인 (POST /v1/desk/ack) -------------------------------------------------------

#[derive(Deserialize, Default)]
struct AckReq {
    #[serde(default)]
    keys: Vec<String>,
    #[serde(default)]
    all: bool,
}

/// 기록을 확인한다. `all` 은 보이는 기록 전부와 처리 보고 전부를 확인(done)
/* 확인 시각은 인자 시계로 찍는다 (변경, 2026-11-25)
 * 변경 전 정책: 확인 표시의 시각(at) 은 실제 시계(now_iso)로 찍고, 30일이 지난 표시를 지우는 기준(keep) 은 인자 now_secs 로 계산했다.
 * 변경 후 정책: 둘 다 인자 now_secs 를 쓴다 — 함수가 받은 시계 하나로 일관된다. 시각은 초 단위로 남는다.
 * 변경 이유: 두 시계가 다르면(테스트처럼 기준 시각을 고정해 넘길 때) 실제 시계로 찍은 시각이 지우는 기준보다 뒤로 가서 30일이 지난 표시가
 *   남았다. 테스트 ack_closes_records_and_reports 가 실제 날짜가 2026-11-23 을 지나며 깨졌다(릴리스의 cargo test 를 막음).
 * 영향 범위: desk.json 의 acked 시각과 `all` 확인 때 처리 보고 이력에 남는 시각. 실제 요청(post_ack) 은 두 값이 같은 시계라
 *   결과가 같다. 시각을 못 읽는 표시는 그대로 남긴다(전과 같다). */
pub fn ack(root: &Path, keys: &[String], all: bool, now_secs: u64) -> Result<(), Fail> {
    let mut keys: Vec<String> = keys.iter().map(|k| k.trim().to_string()).filter(|k| !k.is_empty()).collect();
    if all {
        let d = load(root);
        keys.extend(open_records(root, &d, now_secs).iter().filter_map(|r| r["key"].as_str().map(str::to_string)));
    }
    let at = xita_domain::store::iso_from_millis(now_secs.saturating_mul(1000));
    update(root, |d| {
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

async fn post_ack(State(st): State<Shared>, body: Option<Json<AckReq>>) -> Json<Value> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let _g = actions().lock().await;
    let root = st.ws.root();
    match ack(root, &req.keys, req.all, dates::now_secs()) {
        Ok(()) => Json(overview(root, dates::today(), dates::now_secs())),
        Err(f) => f.json(),
    }
}

/* 자동 정리 기록 삭제 (새, 2026-11-20)
 * 변경 전 정책: 기록은 확인(ack)으로 목록에서 숨기기만 했고 감시 로그에는 그대로 남았다. 기록 자체를 지울 길이 없었다.
 * 변경 후 정책: 열쇠로 그 기록을 감시 로그에서 실제로 지운다(영구 삭제). 확인은 숨김(기록 보존), 삭제는 기록 제거로 뜻이 갈린다.
 *   작업을 되돌리는 저널(agent-ops.jsonl)은 건드리지 않으므로 xita_undo·저널 되돌리기는 계속 된다.
 * 변경 이유: 보고함 기록도 우클릭으로 삭제하고 싶다는 요청 (사용자 처리메모 4, 2026-11-20). 앱·웹 같이 적용.
 * 영향 범위: monitor/autopilot.jsonl 에서 열쇠가 맞는 줄만. 제안 카드·다른 기록·저널은 그대로. */
/// 열쇠에 맞는 자동 정리 기록을 지운다. 지운 개수
pub fn delete_records(root: &Path, keys: &[String]) -> Result<usize, Fail> {
    let keys: HashSet<String> = keys.iter().map(|k| k.trim().to_string()).filter(|k| !k.is_empty()).collect();
    if keys.is_empty() {
        return Err(Fail::new("DESK_KEY", "지울 기록을 고르지 않았습니다"));
    }
    autopilot::delete_log_entries(root, |r| !keys.contains(&record_key(r))).map_err(|e| Fail::new("DESK_FILE", e))
}

#[derive(Deserialize, Default)]
struct RecordDeleteReq {
    #[serde(default)]
    key: String,
    #[serde(default)]
    keys: Vec<String>,
}

/// 기록 하나(또는 여러 개)를 지우고 새 보고함을 돌려준다 (`deleted` = 지운 개수)
async fn post_record_delete(State(st): State<Shared>, body: Option<Json<RecordDeleteReq>>) -> Json<Value> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let mut keys = req.keys;
    if !req.key.trim().is_empty() {
        keys.push(req.key);
    }
    let _g = actions().lock().await;
    let root = st.ws.root();
    match delete_records(root, &keys) {
        Ok(n) => {
            let mut v = overview(root, dates::today(), dates::now_secs());
            v["deleted"] = json!(n);
            Json(v)
        }
        Err(f) => f.json(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};

    use tokio::sync::Notify;

    use super::*;

    const AT: &str = "2026-11-13T00:00:00.000Z";

    fn tmp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("xita-desk-{name}-{}", xita_domain::store::uniq_suffix()))
    }

    fn item(id: &str, product: Option<&str>) -> Value {
        json!({"id": id, "product": product, "kind": "revenue", "impact": "high", "title": format!("제안 {id}"),
            "why": format!("근거 {id}"), "action": format!("할 일 {id}")})
    }

    fn entry(id: &str, status: &str, updated: &str) -> Entry {
        Entry {
            status: status.into(),
            item: item(id, Some("app")),
            created: updated.into(),
            updated: updated.into(),
            history: vec![Hist { at: updated.into(), status: status.into(), by: "owner".into() }],
            ..Entry::default()
        }
    }

    fn ids(v: &Value) -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().or_else(|| c["kind"].as_str()).unwrap().to_string())
            .collect()
    }

    fn statuses(e: &Entry) -> Vec<&str> {
        e.history.iter().map(|h| h.status.as_str()).collect()
    }

    #[test]
    fn transitions_follow_the_contract() {
        let mut d = Desk::default();
        let step = |d: &mut Desk, id: &str, s: Step| apply(d, id, Some(&item(id, Some("app"))), s, "owner", AT);
        // 논의 → 맡김 → 멈춤 = 다시 논의 (세션은 그대로)
        step(&mut d, "a", Step::Discuss { session: "s1".into() }).unwrap();
        assert_eq!(d.advice["a"].status, "discussing");
        step(&mut d, "a", Step::Queue).unwrap();
        for s in [
            Step::Discuss { session: "x".into() },
            Step::Queue,
            Step::Todo { change: "c".into() },
            Step::Later { until: "2026-12-01".into() },
            Step::Delete { reason: "wrong".into(), note: String::new() },
            Step::Reopen,
        ] {
            assert_eq!(step(&mut d, "a", s).unwrap_err().code, "DESK_BUSY", "처리 줄에 있으면 멈추기만");
        }
        step(&mut d, "a", Step::Cancel).unwrap();
        assert_eq!(d.advice["a"].status, "discussing");
        assert_eq!(d.advice["a"].session.as_deref(), Some("s1"));
        // 새 것을 맡겼다 멈추면 다시 새 것 (보고함에서 빠진다)
        step(&mut d, "b", Step::Queue).unwrap();
        step(&mut d, "b", Step::Cancel).unwrap();
        assert!(!d.advice.contains_key("b"));
        // 처리 → 보고 → 확인
        step(&mut d, "a", Step::Queue).unwrap();
        let early = Step::Finish { ok: true, text: "x".into(), session: None };
        assert_eq!(step(&mut d, "a", early).unwrap_err().code, "DESK_STATE", "처리 전에는 끝낼 수 없다");
        step(&mut d, "a", Step::Processing).unwrap();
        assert_eq!(step(&mut d, "a", Step::Processing).unwrap_err().code, "DESK_STATE");
        step(&mut d, "a", Step::Finish { ok: true, text: "## 결과\n됨".into(), session: Some("s2".into()) }).unwrap();
        let e = &d.advice["a"];
        assert_eq!(e.status, "reported");
        let r = e.report.as_ref().unwrap();
        assert!(r.ok && r.text == "## 결과\n됨" && r.session.as_deref() == Some("s2"));
        assert_eq!(e.session.as_deref(), Some("s2"));
        step(&mut d, "a", Step::Done).unwrap();
        step(&mut d, "a", Step::Done).unwrap();
        assert_eq!(
            statuses(&d.advice["a"]),
            ["discussing", "queued", "discussing", "queued", "processing", "reported", "done"]
        );
        assert!(d.advice["a"].history.iter().all(|h| h.by == "owner" && h.at == AT));
        // 도는 처리를 멈추면 보고(실패, 소유자가 멈춤)
        step(&mut d, "c", Step::Queue).unwrap();
        step(&mut d, "c", Step::Processing).unwrap();
        step(&mut d, "c", Step::Cancel).unwrap();
        let c = &d.advice["c"];
        assert_eq!(c.status, "reported");
        assert!(!c.report.as_ref().unwrap().ok && c.report.as_ref().unwrap().text == STOPPED_TEXT);
        // 할 일·나중에·삭제·되살리기
        step(&mut d, "t", Step::Todo { change: "app-x".into() }).unwrap();
        assert_eq!((d.advice["t"].status.as_str(), d.advice["t"].change.as_deref()), ("todo", Some("app-x")));
        step(&mut d, "l", Step::Later { until: "2026-11-20".into() }).unwrap();
        assert_eq!(d.advice["l"].until.as_deref(), Some("2026-11-20"));
        let bad = Step::Delete { reason: "nope".into(), note: String::new() };
        assert_eq!(step(&mut d, "x", bad).unwrap_err().code, "DESK_REASON");
        assert!(!d.advice.contains_key("x"), "실패하면 남기지 않는다");
        step(&mut d, "x", Step::Delete { reason: "already".into(), note: "지난주에 함".into() }).unwrap();
        assert_eq!(d.advice["x"].status, "deleted");
        assert_eq!(d.advice["x"].reason.as_deref(), Some("already"));
        assert_eq!(d.advice["x"].note, "지난주에 함");
        step(&mut d, "x", Step::Reopen).unwrap();
        assert!(!d.advice.contains_key("x"));
        step(&mut d, "x", Step::Reopen).unwrap();
        // 결정이 없는 것은 멈춤·처리 시작을 할 수 없고, 보고서에 없으면 모른다
        for s in [Step::Cancel, Step::Processing] {
            assert_eq!(step(&mut d, "new", s).unwrap_err().code, "DESK_STATE");
        }
        assert_eq!(apply(&mut d, "zz", None, Step::Queue, "owner", AT).unwrap_err().code, "DESK_UNKNOWN");
        assert_eq!(apply(&mut d, "zz", None, Step::Done, "owner", AT).unwrap_err().code, "DESK_UNKNOWN");
        // 바로 완료: 새 제안·논의 중·나중에에서 버튼 하나로 (2026-12-09)
        step(&mut d, "new", Step::Done).unwrap();
        assert_eq!(d.advice["new"].status, "done", "보고함에 없던 새 제안도 바로 완료");
        step(&mut d, "dz", Step::Discuss { session: "s9".into() }).unwrap();
        step(&mut d, "dz", Step::Done).unwrap();
        assert_eq!(d.advice["dz"].status, "done");
        step(&mut d, "l", Step::Done).unwrap();
        assert_eq!(d.advice["l"].status, "done");
        // 맡겨서 도는 중이면 멈춰야 하므로 거부, 할 일로·삭제된 것은 상태가 맞지 않는다
        step(&mut d, "q", Step::Queue).unwrap();
        assert_eq!(step(&mut d, "q", Step::Done).unwrap_err().code, "DESK_BUSY");
        assert_eq!(step(&mut d, "t", Step::Done).unwrap_err().code, "DESK_STATE", "할 일로 보낸 것은 완료 대상 아님");
        assert_eq!(step(&mut d, "t", Step::Cancel).unwrap_err().code, "DESK_STATE");
    }

    /// 보고서·state.json·desk.json·자동 정리 기록을 깔고 (today, now_secs) 를 돌려준다
    fn fixture(root: &Path) -> (i64, u64) {
        let _ = load(root); // 이 workspace 의 재시작 복구를 먼저 끝낸다 (처리 줄을 그대로 보려고)
        let report_ids = ["a1", "a2", "a3", "a4", "a5", "a6", "a8", "a9", "a10", "a11", "a12", "a14"];
        let advice: Vec<Value> = report_ids.iter().map(|id| item(id, Some("app"))).collect();
        advice::save_report(
            root,
            &json!({"at": "2026-11-13T00:30:00.000Z", "source": "rule", "advice": advice, "errors": ["x"]}),
        )
        .unwrap();
        advice::save_state(root, &json!({"dismissed": {"a6": "t", "a14": "t"}})).unwrap();
        let mut d = Desk::default();
        let mut put = |id: &str, e: Entry| {
            d.advice.insert(id.into(), e);
        };
        put("a2", Entry { until: Some("2026-11-10".into()), ..entry("a2", "later", "2026-11-03T00:00:00.000Z") });
        // '기한 전 나중에'는 실제 오늘과 무관해야 한다 — advice::visible 이 dates::today() 를 쓰므로
        // 가까운 날짜를 쓰면 그 날이 지난 뒤 테스트가 깨진다 (2026-11-20 에 실제로 깨졌다).
        put("a3", Entry { until: Some("2099-01-01".into()), ..entry("a3", "later", "2026-11-13T05:00:00.000Z") });
        put("a4", Entry { session: Some("s4".into()), ..entry("a4", "discussing", "2026-11-13T01:00:00.000Z") });
        put("a5", Entry { reason: Some("wrong".into()), ..entry("a5", "deleted", "2026-11-13T06:00:00.000Z") });
        put("a7", entry("a7", "discussing", "2026-11-13T09:00:00.000Z"));
        put("a13", Entry { until: Some("2026-11-01".into()), ..entry("a13", "later", "2026-11-01T00:00:00.000Z") });
        put("a14", entry("a14", "discussing", "2026-11-13T09:30:00.000Z"));
        let mut a9 = entry("a9", "queued", "2026-11-13T01:00:00.000Z");
        a9.set("processing", "xita", "2026-11-13T04:00:00.000Z");
        put("a9", a9);
        put("a8", entry("a8", "queued", "2026-11-13T03:00:00.000Z"));
        let mut a10 = entry("a10", "reported", "2026-11-13T05:00:00.000Z");
        a10.report =
            Some(Report { at: "2026-11-13T05:00:00.000Z".into(), text: "## 결과".into(), ok: true, session: None });
        put("a10", a10);
        put("a11", Entry { change: Some("app-c".into()), ..entry("a11", "todo", "2026-11-13T08:00:00.000Z") });
        put("a12", entry("a12", "done", "2026-11-13T07:00:00.000Z"));
        let acked = json!({"at": "2026-11-13T03:30:00.000Z", "kind": "version", "target": "app", "op_id": "op5"});
        d.acked.insert(record_key(&acked), AT.into());
        write(root, &d).unwrap();
        let log = [
            json!({"at": "2026-10-20T00:00:00.000Z", "kind": "release", "target": "r", "op_id": "op0"}),
            json!({"at": "2026-11-12T00:00:00.000Z", "kind": "judge", "product": "app", "target": "app", "to": ""}),
            acked,
            json!({"at": "2026-11-13T04:00:00.000Z", "kind": "new", "target": "c2", "name": "되돌린 것", "op_id": "op2"}),
            json!({"at": "2026-11-13T06:00:00.000Z", "kind": "move", "product": "app", "target": "c1", "name": "할 일", "from": "BUILD", "to": "SHIPPED", "reason": "커밋", "by": "model", "op_id": "op1"}),
            json!({"at": "2026-11-13T07:00:00.000Z", "kind": "undo", "op_id": "op2", "by": "owner"}),
        ];
        let text: String = log.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(autopilot::log_path(root), text).unwrap();
        (dates::parse_day("2026-11-13").unwrap(), iso_secs("2026-11-13T12:00:00.000Z").unwrap())
    }

    #[test]
    fn overview_groups_cards_and_records() {
        let root = tmp("view");
        let (today, now_secs) = fixture(&root);
        let v = overview(&root, today, now_secs);
        assert_eq!(v["ok"], true);
        assert_eq!(ids(&v["decide"]), ["a1", "a2", "a4", "a7", "a13"], "새 것·기한 된 나중에·논의 (숨긴 a6·a14 제외)");
        assert_eq!(v["decide"][0]["status"], "new");
        assert_eq!(v["decide"][0]["session"], Value::Null);
        assert_eq!(v["decide"][0]["type"], "advice");
        assert_eq!(v["decide"][0]["title"], "제안 a1");
        assert_eq!(v["decide"][1]["status"], "later");
        assert_eq!(v["decide"][2]["session"], "s4");
        assert_eq!(ids(&v["working"]), ["a9", "a8"], "맡긴 순");
        assert_eq!(v["working"][0]["status"], "processing");
        let reports = v["reports"].as_array().unwrap();
        assert_eq!(reports.len(), 3, "{reports:?}");
        assert_eq!((reports[0]["type"].as_str(), reports[0]["target"].as_str()), (Some("record"), Some("c1")));
        assert_eq!(reports[0]["from"], "BUILD");
        assert_eq!(reports[0]["op_id"], "op1");
        assert!(reports[0]["key"].as_str().is_some_and(|k| k.len() == 12));
        assert_eq!((reports[1]["type"].as_str(), reports[1]["id"].as_str()), (Some("advice"), Some("a10")));
        assert_eq!(reports[1]["report"]["text"], "## 결과");
        assert_eq!(reports[2]["kind"], "judge", "op_id 없는 기록도 보인다");
        assert_eq!(ids(&v["past"]), ["a11", "a12", "a5", "a3"], "할 일·확인·삭제·기한 전 나중에, 최근 순");
        assert_eq!(v["past"][2]["reason"], "wrong");
        assert_eq!(v["past"][0]["change"], "app-c");
        assert_eq!(v["counts"], json!({"decide": 5, "working": 2, "reports": 3}));
        assert_eq!(v["analysis"]["at"], "2026-11-13T00:30:00.000Z");
        assert_eq!(v["analysis"]["errors"], json!(["x"]));
        // 같은 기록은 같은 열쇠
        assert_eq!(overview(&root, today, now_secs)["reports"][0]["key"], reports[0]["key"]);
        // 다른 곳에서 쓰는 것: 옛 목록에서 뺄 것, 분석 입력
        let hidden = hidden(&root, today);
        for id in ["a3", "a5", "a8", "a9", "a10", "a11", "a12"] {
            assert!(hidden.contains(id), "{id}");
        }
        for id in ["a2", "a4", "a7", "a13"] {
            assert!(!hidden.contains(id), "{id}");
        }
        let visible = advice::visible(&root).unwrap();
        assert_eq!(ids(&visible["advice"]), ["a1", "a2", "a4"], "옛 목록: 숨김·보고함에서 정한 것 제외");
        let declined = declined(&root, None);
        assert_eq!(declined, vec![json!({"title": "제안 a5", "product": "app", "reason": "wrong", "note": ""})]);
        assert!(super::declined(&root, Some("other")).is_empty());
        let mut busy = in_progress(&root, Some("app"));
        busy.sort();
        assert_eq!(busy, ["제안 a10", "제안 a11", "제안 a14", "제안 a4", "제안 a7", "제안 a8", "제안 a9"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ack_closes_records_and_reports() {
        let root = tmp("ack");
        let (today, now_secs) = fixture(&root);
        let key = overview(&root, today, now_secs)["reports"][0]["key"].as_str().unwrap().to_string();
        ack(&root, std::slice::from_ref(&key), false, now_secs).unwrap();
        let v = overview(&root, today, now_secs);
        assert_eq!(v["counts"]["reports"], 2);
        assert!(load(&root).acked.contains_key(&key));
        ack(&root, &[], true, now_secs).unwrap();
        let v = overview(&root, today, now_secs);
        assert_eq!(v["counts"]["reports"], 0, "{}", v["reports"]);
        assert_eq!(load(&root).advice["a10"].status, "done", "처리 보고도 확인");
        assert_eq!(ids(&v["past"])[0], "a10");
        // 오래된 확인 표시는 지운다
        assert_eq!(load(&root).acked.len(), 3);
        ack(&root, &[], false, now_secs + 40 * 86_400).unwrap();
        assert!(load(&root).acked.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /* 기록 삭제 (새, 2026-11-20) — 감시 로그에서 그 줄만 지우고 저널·다른 기록·제안은 건드리지 않는다 */
    #[test]
    fn delete_records_removes_only_that_line_and_keeps_the_journal() {
        let root = tmp("recdel");
        let (today, now_secs) = fixture(&root);
        let v = overview(&root, today, now_secs);
        let key = v["reports"][0]["key"].as_str().unwrap().to_string();
        let log_file = autopilot::log_path(&root);
        let lines = std::fs::read_to_string(&log_file).unwrap().lines().count();
        // 저널(되돌리기 거리)은 기록 삭제와 무관하게 남아야 한다
        let journal = root.join(".xita").join("agent-ops.jsonl");
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
        let journal_text = "{\"op_id\":\"op1\",\"summary\":\"할 일 옮김\"}\n";
        std::fs::write(&journal, journal_text).unwrap();

        assert_eq!(delete_records(&root, std::slice::from_ref(&key)).unwrap(), 1);
        assert_eq!(std::fs::read_to_string(&log_file).unwrap().lines().count(), lines - 1, "그 줄만 사라진다");
        let v2 = overview(&root, today, now_secs);
        assert_eq!(v2["counts"]["reports"], 2, "기록 하나가 줄었다: {}", v2["reports"]);
        assert!(v2["reports"].as_array().unwrap().iter().all(|r| r["key"] != key));
        assert_eq!(ids(&v2["decide"]), ids(&v["decide"]), "제안 카드는 그대로");
        assert_eq!(std::fs::read_to_string(&journal).unwrap(), journal_text, "저널은 그대로");

        // 확인 표시가 남아 있어도 되살아나지 않는다 (로그에서 지웠으므로)
        ack(&root, std::slice::from_ref(&key), false, now_secs).unwrap();
        assert!(overview(&root, today, now_secs)["reports"].as_array().unwrap().iter().all(|r| r["key"] != key));
        // 없는 열쇠는 0, 빈 열쇠는 거절
        assert_eq!(delete_records(&root, &["없는열쇠".into()]).unwrap(), 0);
        assert!(delete_records(&root, &[]).is_err());
        assert!(delete_records(&root, &["  ".into()]).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn record_delete_route_removes_the_record() {
        let root = tmp("recdelhttp");
        let (today, now_secs) = fixture(&root);
        let key = overview(&root, today, now_secs)["reports"][0]["key"].as_str().unwrap().to_string();
        let st = Arc::new(crate::AppState {
            home: root.join("home"),
            token: "tok".into(),
            ws: Workspace::open(&root),
            live: Default::default(),
            portfolio: Default::default(),
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let app = crate::router(st);
        tokio::spawn(async move {
            let _ = axum::serve(l, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
        });
        let c = reqwest::Client::new();
        let url = format!("{base}/v1/desk/record/delete");
        assert_eq!(c.post(&url).send().await.unwrap().status(), 401, "토큰 필요");
        let v: Value =
            c.post(&url).bearer_auth("tok").json(&json!({"key": key})).send().await.unwrap().json().await.unwrap();
        assert_eq!((v["ok"].clone(), v["deleted"].clone()), (json!(true), json!(1)), "{v}");
        assert!(v["reports"].as_array().unwrap().iter().all(|r| r["key"] != key));
        // 열쇠가 없으면 거절
        let bad: Value = c.post(&url).bearer_auth("tok").json(&json!({})).send().await.unwrap().json().await.unwrap();
        assert_eq!((bad["ok"].clone(), bad["code"].clone()), (json!(false), json!("DESK_KEY")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restart_turns_running_work_into_reports_once() {
        let root = tmp("restart");
        let mut d = Desk::default();
        d.advice.insert("q".into(), entry("q", "queued", AT));
        d.advice.insert("p".into(), Entry { session: Some("s9".into()), ..entry("p", "processing", AT) });
        d.advice.insert("k".into(), entry("k", "discussing", AT));
        write(&root, &d).unwrap();
        let got = load(&root);
        for id in ["q", "p"] {
            let e = &got.advice[id];
            assert_eq!(e.status, "reported");
            let r = e.report.as_ref().unwrap();
            assert!(!r.ok && r.text == RESTART_TEXT);
            assert_eq!(e.history.last().unwrap().by, "xita");
        }
        assert_eq!(got.advice["p"].report.as_ref().unwrap().session.as_deref(), Some("s9"));
        assert_eq!(got.advice["k"].status, "discussing");
        assert_eq!(read(&root).unwrap(), got, "파일에도 남는다");
        // 같은 프로세스에서는 한 번만 (이후 맡긴 것은 그대로)
        update(&root, |d| apply(d, "k", None, Step::Queue, "owner", AT)).unwrap();
        assert_eq!(load(&root).advice["k"].status, "queued");
        // 깨진 파일은 덮어쓰지 않는다
        std::fs::write(path(&root), "{nope").unwrap();
        assert_eq!(update(&root, |_| Ok(())).unwrap_err().code, "DESK_FILE");
        assert_eq!(std::fs::read_to_string(path(&root)).unwrap(), "{nope");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn app(root: &Path) -> Shared {
        Arc::new(crate::AppState {
            home: root.join("home"),
            token: "t".into(),
            ws: Workspace::open(root),
            live: Default::default(),
            portfolio: Default::default(),
        })
    }

    fn req(action: &str) -> ActReq {
        ActReq { action: action.into(), ..ActReq::default() }
    }

    #[tokio::test]
    async fn actions_make_todos_defer_delete_and_reopen() {
        let root = tmp("act");
        let st = app(&root);
        let mut p = xita_domain::Doc::default();
        p.set("name", "앱");
        st.ws.upsert("product", "app", p).unwrap();
        let advice: Vec<Value> =
            vec![item("p1", Some("app")), item("n1", None), item("u1", Some("ghost")), item("d1", Some("app"))];
        advice::save_report(&root, &json!({"at": AT, "source": "rule", "advice": advice})).unwrap();
        let today = dates::today();

        // 할 일로: 제품 할 일 (같은 열쇠면 다시 만들지 않는다)
        let v = act(&st, "p1", &req("todo")).await.unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["card"]["status"], "todo");
        let cid = v["change"].as_str().unwrap().to_string();
        let c = st.ws.read("change", &cid).unwrap().unwrap();
        assert_eq!(c.get_str("product"), Some("app"));
        assert_eq!(c.get_str("name"), Some("제안 p1"));
        assert_eq!(c.get_str("source"), Some("advice"));
        assert_eq!(c.get_str("source_key"), Some("advice:p1"));
        assert_eq!((c.get_str("intent"), c.get_str("goal")), (Some("근거 p1"), Some("할 일 p1")));
        assert!(c.body.contains("근거 p1") && c.body.contains("할 일 p1"), "메모에 why·action");
        assert_eq!(act(&st, "p1", &req("todo")).await.unwrap()["change"], cid.as_str());
        assert_eq!(st.ws.list("change").unwrap().len(), 1);
        // 자가 관리가 같은 조언으로 이미 만든 할 일(같은 열쇠)이 있으면 그것을 쓴다
        let mut auto = xita_domain::Doc::default();
        auto.set("product", "app");
        auto.set("name", "자동으로 만든 것");
        auto.set("status", "IDEA");
        auto.set("source", "autopilot:advice");
        auto.set("source_key", "advice:d1");
        st.ws.upsert("change", "app-auto", auto).unwrap();
        assert_eq!(make_todo(&st.ws, "d1", &item("d1", Some("app"))).unwrap(), "app-auto");
        st.ws.remove("change", "app-auto").unwrap();
        // 제품이 없거나 없는 제품이면 메모함
        let v = act(&st, "n1", &req("todo")).await.unwrap();
        let memo = st.ws.read("workbench", v["change"].as_str().unwrap()).unwrap().unwrap();
        assert_eq!(memo.get_str("name"), Some("제안 n1"));
        // 나중에: 기본 7일, 날짜가 틀리면 거절
        let v = act(&st, "u1", &req("later")).await.unwrap();
        assert_eq!(v["card"]["until"], dates::ymd(today + 7));
        let bad = ActReq { until: Some("next week".into()), ..req("later") };
        assert_eq!(act(&st, "u1", &bad).await.unwrap_err().code, "DESK_UNTIL");
        // 삭제: 이유가 있어야 하고, 옛 숨기기에도 들어간다
        assert_eq!(act(&st, "d1", &req("delete")).await.unwrap_err().code, "DESK_REASON");
        assert!(!load(&root).advice.contains_key("d1"));
        let del = ActReq { reason: Some("wrong".into()), note: Some(" 방향이 틀림 ".into()), ..req("delete") };
        let v = act(&st, "d1", &del).await.unwrap();
        assert_eq!((v["card"]["status"].as_str(), v["card"]["note"].as_str()), (Some("deleted"), Some("방향이 틀림")));
        assert!(advice::load_state(&root)["dismissed"]["d1"].is_string());
        let view = overview(&root, today, dates::now_secs());
        assert!(ids(&view["decide"]).is_empty(), "{}", view["decide"]);
        assert!(ids(&view["past"]).contains(&"d1".to_string()));
        // 되살리기: 보고함과 옛 숨기기에서 빠져 다시 새 것
        let v = act(&st, "d1", &req("reopen")).await.unwrap();
        assert_eq!(v["card"]["status"], "new");
        assert!(advice::load_state(&root)["dismissed"].get("d1").is_none());
        assert_eq!(ids(&overview(&root, today, dates::now_secs())["decide"]), ["d1"]);
        // 상태가 맞지 않는 동작·모르는 동작·모르는 제안
        assert_eq!(act(&st, "p1", &req("done")).await.unwrap_err().code, "DESK_STATE");
        assert_eq!(act(&st, "p1", &req("cancel")).await.unwrap_err().code, "DESK_STATE");
        assert_eq!(act(&st, "p1", &req("bogus")).await.unwrap_err().code, "DESK_ACTION");
        assert_eq!(act(&st, "nope", &req("todo")).await.unwrap_err().code, "DESK_UNKNOWN");
        // 세션이 이미 있으면 묻기는 그 세션을 그대로 (새 세션·새 턴 없음)
        update(&root, |d| {
            d.advice.insert("r1".into(), Entry { session: Some("s-old".into()), ..entry("r1", "reported", AT) });
            Ok(())
        })
        .unwrap();
        let v = act(&st, "r1", &req("discuss")).await.unwrap();
        assert_eq!((v["card"]["status"].as_str(), v["session"].as_str()), (Some("discussing"), Some("s-old")));
        assert!(st.live.lock().unwrap().is_empty());
        let n = load(&root).advice["r1"].history.len();
        act(&st, "r1", &req("discuss")).await.unwrap();
        assert_eq!(load(&root).advice["r1"].history.len(), n, "이미 논의 중이면 그대로");
        // 처리 줄에 있으면 멈추기만
        update(&root, |d| apply(d, "r1", None, Step::Queue, "owner", AT)).unwrap();
        assert_eq!(act(&st, "r1", &req("todo")).await.unwrap_err().code, "DESK_BUSY");
        let _ = std::fs::remove_dir_all(&root);
    }

    async fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
        for _ in 0..300 {
            if ok() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("기다렸지만 되지 않음: {what}");
    }

    #[tokio::test]
    async fn executor_runs_one_per_product_and_stops_on_cancel() {
        let root = tmp("exec");
        let _ = load(&root);
        let gates: Arc<Mutex<HashMap<String, Arc<Notify>>>> = Arc::default();
        let started: Arc<Mutex<Vec<String>>> = Arc::default();
        let running: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
        let overlap = Arc::new(AtomicBool::new(false));
        let gate = {
            let gates = gates.clone();
            move |id: &str| gates.lock().unwrap().entry(id.to_string()).or_default().clone()
        };
        let job: exec::Job = {
            let (gate, started, running, overlap) = (gate.clone(), started.clone(), running.clone(), overlap.clone());
            Arc::new(move |id: String, e: Entry, cancel: xita_loop::Cancel| {
                let (gate, started, running, overlap) =
                    (gate.clone(), started.clone(), running.clone(), overlap.clone());
                Box::pin(async move {
                    assert!(id != "boom", "처리 안에서 패닉");
                    let lane = exec::lane(&e.item);
                    {
                        let mut r = running.lock().unwrap();
                        let n = r.entry(lane.clone()).or_default();
                        *n += 1;
                        if *n > 1 {
                            overlap.store(true, Ordering::SeqCst);
                        }
                    }
                    started.lock().unwrap().push(id.clone());
                    let g = gate(&id);
                    let ok = tokio::select! {
                        () = g.notified() => true,
                        () = cancel.cancelled() => false,
                    };
                    *running.lock().unwrap().get_mut(&lane).unwrap() -= 1;
                    exec::Outcome { ok, text: format!("## 결과\n{id}"), session: Some(format!("s-{id}")) }
                })
            })
        };
        let ex = exec::Exec::new(root.clone(), job);
        let queue = |id: &str, product: Option<&str>| {
            let it = item(id, product);
            update(&root, |d| apply(d, id, Some(&it), Step::Queue, "owner", AT)).unwrap();
            ex.enqueue(&exec::lane(&it), id);
        };
        let status = |id: &str| load(&root).advice.get(id).map(|e| e.status.clone()).unwrap_or_default();
        let has = |id: &str| started.lock().unwrap().iter().any(|x| x == id);

        queue("a1", Some("p"));
        queue("a2", Some("p"));
        queue("b1", Some("q"));
        queue("n1", None);
        wait_until("제품마다 하나씩 시작", || has("a1") && has("b1") && has("n1")).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!has("a2"), "같은 제품은 차례를 기다린다");
        assert_eq!((status("a1"), status("a2")), ("processing".to_string(), "queued".to_string()));
        gate("a1").notify_one();
        wait_until("a1 보고 뒤 a2 시작", || status("a1") == "reported" && has("a2")).await;
        let a1 = load(&root).advice["a1"].clone();
        let r = a1.report.unwrap();
        assert!(r.ok && r.text == "## 결과\na1" && r.session.as_deref() == Some("s-a1"));
        assert_eq!(a1.history.last().unwrap().by, "xita");

        // 기다리는 것을 멈추면 줄에서 빠지고 돌지 않는다
        queue("a3", Some("p"));
        update(&root, |d| apply(d, "a3", None, Step::Cancel, "owner", AT)).unwrap();
        ex.cancel("a3");
        assert!(!load(&root).advice.contains_key("a3"), "새 것으로 돌아간다");
        // 도는 것을 멈추면 보고는 '소유자가 멈춤' 그대로, 세션만 채운다
        update(&root, |d| apply(d, "a2", None, Step::Cancel, "owner", AT)).unwrap();
        ex.cancel("a2");
        wait_until("a2 멈춤", || load(&root).advice["a2"].session.is_some()).await;
        let a2 = load(&root).advice["a2"].clone();
        assert_eq!(a2.status, "reported");
        assert_eq!(a2.report.as_ref().unwrap().text, STOPPED_TEXT);
        assert!(!a2.report.unwrap().ok);
        assert_eq!(a2.session.as_deref(), Some("s-a2"));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!has("a3"));

        // 처리가 패닉해도 보고(실패)로 남고 줄은 계속 돈다
        queue("boom", Some("z"));
        queue("z2", Some("z"));
        wait_until("패닉 보고", || status("boom") == "reported" && has("z2")).await;
        let boom = load(&root).advice["boom"].report.clone().unwrap();
        assert!(!boom.ok && boom.text.contains("xita bug"), "{}", boom.text);

        for id in ["b1", "n1", "z2"] {
            gate(id).notify_one();
        }
        wait_until("모두 보고", || ["b1", "n1", "z2"].iter().all(|id| status(id) == "reported")).await;
        assert!(!overlap.load(Ordering::SeqCst), "같은 줄에서 둘이 같이 돌지 않았다");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 실제 데몬 라우터(토큰 포함)로 경로·본문·실패 모양을 본다
    #[tokio::test]
    async fn routes_answer_through_the_daemon_router() {
        let root = tmp("http");
        let st = Arc::new(crate::AppState {
            home: root.join("home"),
            token: "tok".into(),
            ws: Workspace::open(&root),
            live: Default::default(),
            portfolio: Default::default(),
        });
        advice::save_report(&root, &json!({"at": AT, "advice": [item("h1", None)]})).unwrap();
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let app = crate::router(st);
        tokio::spawn(async move {
            let _ = axum::serve(l, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
        });
        let c = reqwest::Client::new();
        assert_eq!(c.get(format!("{base}/v1/desk")).send().await.unwrap().status(), 401, "토큰 필요");
        let get = || async { c.get(format!("{base}/v1/desk")).bearer_auth("tok").send().await.unwrap() };
        let v: Value = get().await.json().await.unwrap();
        assert_eq!((v["ok"].clone(), v["counts"]["decide"].clone()), (json!(true), json!(1)));
        let post = |path: &str, body: Value| c.post(format!("{base}{path}")).bearer_auth("tok").json(&body).send();
        let v: Value = post("/v1/desk/advice/h1", json!({"action": "later", "until": "2099-01-01"}))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!((v["card"]["status"].as_str(), v["card"]["until"].as_str()), (Some("later"), Some("2099-01-01")));
        assert!(v.get("session").is_some() && v.get("change").is_some());
        let v: Value = post("/v1/desk/advice/h1", json!({"action": "delete"})).await.unwrap().json().await.unwrap();
        assert_eq!(
            (v["ok"].clone(), v["code"].clone(), v["recoverable"].clone()),
            (json!(false), json!("DESK_REASON"), json!(true))
        );
        assert!(v["message"].is_string());
        let v: Value = post("/v1/desk/ack", json!({"all": true})).await.unwrap().json().await.unwrap();
        assert_eq!(v["counts"], json!({"decide": 0, "working": 0, "reports": 0}));
        assert_eq!(ids(&v["past"]), ["h1"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// (받은 마지막 사용자 말, 그때 세션의 (attended, hands_off, mode))
    type Seen = Arc<Mutex<Vec<(String, Option<(bool, bool, String)>)>>>;
    type Slot = Arc<Mutex<Option<Arc<crate::Live>>>>;

    /// 가짜 OpenAI 호환 서버: 받은 말과 그때의 무인 처리 표시를 적고, 정해 둔 답 하나를 흘려보낸다
    async fn mock_llm(answer: &'static str, seen: Seen, slot: Slot) -> u16 {
        let handler = move |Json(body): Json<Value>| {
            let (seen, slot) = (seen.clone(), slot.clone());
            async move {
                let user = body["messages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .rev()
                    .find(|m| m["role"] == "user")
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or_default()
                    .to_string();
                let flags = slot.lock().unwrap().as_ref().map(|l| {
                    (l.approvals.attended(), l.approvals.hands_off(), l.approvals.mode().as_str().to_string())
                });
                seen.lock().unwrap().push((user, flags));
                let chunk = json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": answer}}]});
                let stop = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]});
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    format!("data: {chunk}\n\ndata: {stop}\n\ndata: [DONE]\n\n"),
                )
            }
        };
        let app = Router::new().route("/v1/chat/completions", post(handler));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(l, app).await;
        });
        port
    }

    fn first_user_line(home: &Path, sid: &str) -> String {
        let log = std::fs::read_to_string(home.join("sessions").join(sid).join("session.v1.jsonl")).unwrap_or_default();
        log.lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|v| v["type"] == "user/message")
            .and_then(|v| v["text"].as_str().and_then(|t| t.lines().next()).map(str::to_string))
            .unwrap_or_default()
    }

    /// 실제 세션·턴 경로 (가짜 모델 서버): 묻기 첫 턴, 논의 세션을 이은 즉시 처리, 새 세션 즉시 처리
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn discuss_and_process_run_real_session_turns() {
        let root = tmp("e2e");
        let st = app(&root);
        let seen: Seen = Arc::default();
        let slot: Slot = Arc::default();
        let answer = "## 결과 (한 줄)\n처리했습니다\n## 남은 일 (사용자 결정 필요)\n푸시";
        let port = mock_llm(answer, seen.clone(), slot.clone()).await;
        std::fs::create_dir_all(&st.home).unwrap();
        let cfg = format!(
            "default_provider = \"mock\"\n\n[[providers]]\nid = \"mock\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nmodels = [\"m\"]\ntimeout_secs = 10\n\n[retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n"
        );
        std::fs::write(st.home.join("config.toml"), cfg).unwrap();
        let mut p = xita_domain::Doc::default();
        p.set("name", "앱");
        st.ws.upsert("product", "app", p).unwrap();
        advice::save_report(&root, &json!({"at": AT, "advice": [item("d1", Some("app")), item("p1", Some("app"))]}))
            .unwrap();
        let is_open = |sid: &str| st.live.lock().unwrap().contains_key(sid);

        // 묻기: 세션을 열고 첫 턴을 뒤에서. 화면이 쥐지 않았으면 턴 뒤에 거둔다 (로그는 남는다)
        let v = act(&st, "d1", &req("discuss")).await.unwrap();
        let sid = v["session"].as_str().unwrap().to_string();
        assert_eq!(v["card"]["status"], "discussing");
        wait_until("논의 첫 턴", || seen.lock().unwrap().len() == 1 && !is_open(&sid)).await;
        assert_eq!(first_user_line(&st.home, &sid), "제안 논의: 제안 d1", "첫 줄이 세션 제목");
        assert!(seen.lock().unwrap()[0].0.contains("아직 아무것도 바꾸지 마세요"));

        // 화면이 그 논의 세션을 연 채로(ask 모드) 즉시 처리: 같은 세션을 이어 쓰고, 턴 동안만 무인 처리
        let (_, live) = st.open(&crate::Open { id: Some(sid.clone()), ..Default::default() }, true).unwrap();
        live.holders.fetch_add(1, Ordering::SeqCst);
        live.approvals.set_mode(xita_harness::permissions::Mode::Ask);
        *slot.lock().unwrap() = Some(live.clone());
        let ex = exec::Exec::new(root.clone(), exec::session_job(st.clone()));
        update(&root, |d| apply(d, "d1", None, Step::Queue, "owner", AT)).unwrap();
        ex.enqueue("app", "d1");
        wait_until("이어 쓴 처리 보고", || load(&root).advice["d1"].status == "reported").await;
        let e = load(&root).advice["d1"].clone();
        let r = e.report.unwrap();
        assert!(r.ok, "{}", r.text);
        assert_eq!(r.text, answer, "마지막 어시스턴트 답 전문");
        assert_eq!((e.session.as_deref(), r.session.as_deref()), (Some(sid.as_str()), Some(sid.as_str())));
        let (said, flags) = seen.lock().unwrap()[1].clone();
        assert!(said.contains("제안 처리: 제안 d1") && said.contains("위 논의 내용을 반영해"), "{said}");
        assert_eq!(flags, Some((false, true, "auto".to_string())), "턴 동안: 묻지 않고 거절·바깥 작업 막기·auto");
        let a = &live.approvals;
        assert_eq!((a.attended(), a.hands_off(), a.mode().as_str()), (true, false, "ask"), "턴 뒤 원래대로");
        assert!(is_open(&sid), "화면이 쥔 세션은 거두지 않는다");
        assert!(live.cancel.lock().unwrap().is_none(), "busy_turns 에서 빠진다");

        // 논의 없이 즉시 처리: 새 세션(auto)에서 돌고, 쥔 화면이 없으니 끝나면 거둔다
        *slot.lock().unwrap() = None;
        update(&root, |d| apply(d, "p1", Some(&item("p1", Some("app"))), Step::Queue, "owner", AT)).unwrap();
        ex.enqueue("app", "p1");
        wait_until("새 세션 처리 보고", || load(&root).advice["p1"].status == "reported").await;
        let e = load(&root).advice["p1"].clone();
        let psid = e.session.clone().unwrap();
        assert_ne!(psid, sid);
        assert!(e.report.unwrap().ok);
        assert_eq!(first_user_line(&st.home, &psid), "제안 처리: 제안 p1");
        assert!(!seen.lock().unwrap()[2].0.contains("위 논의 내용을 반영해"));
        assert_eq!(std::fs::read_to_string(st.home.join("sessions").join(&psid).join("mode")).unwrap().trim(), "auto");
        wait_until("처리 세션 거둠", || !is_open(&psid)).await;
        let _ = std::fs::remove_dir_all(&root);
    }
}
