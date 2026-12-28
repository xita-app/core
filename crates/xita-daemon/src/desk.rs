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

mod check;
mod exec;

pub(crate) use exec::unattended_turn;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use axum::extract::{Path as UrlPath, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
pub use xita_domain::desk::{
    Desk, Entry, Fail, STOPPED_TEXT, Step, apply, card, card_of, find_in_report, follow_change, later_until, make_todo,
    record_key, set_dismissed,
};

use crate::Shared;
use crate::portfolio::{autopilot, dates};

fn fail_json(f: &Fail) -> Json<Value> {
    Json(json!({"ok": false, "code": f.code, "message": f.message, "recoverable": true}))
}

fn now() -> String {
    xita_domain::store::now_iso()
}

/// 이 데몬 프로세스에서 이미 재시작 복구를 한 workspace
static RECOVERED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/* 재시작 복구 (데몬 전용)
 * 변경 전 정책: load_locked 안에서 직접 복구했다.
 * 변경 후 정책: 데몬이 이 workspace 를 처음 읽을 때만 `xita_domain::desk::recover_stale` 를 한 번 부른다.
 *   워커·CLI 프로세스는 `xita_domain::desk::load_raw`·`update_raw` 를 써서 실행 중인 처리 카드를 잘못 멈추지 않는다.
 * 변경 이유: 도메인 분리 뒤에도 데몬 재시작 복구와 프로세스 간 안전성을 함께 유지 (소유자 2026-12-20).
 * 영향 범위: 데몬 시작 뒤 첫 읽기 한 번. */
fn ensure_recovered(root: &Path) -> Result<(), String> {
    let first = {
        let mut seen = RECOVERED.lock().unwrap_or_else(PoisonError::into_inner);
        let new = !seen.iter().any(|p| p == root);
        if new {
            seen.push(root.to_path_buf());
        }
        new
    };
    if first {
        xita_domain::desk::recover_stale(root)?;
    }
    Ok(())
}

/// 지금 보고함 (읽지 못하면 빈 것)
pub fn load(root: &Path) -> Desk {
    let _ = ensure_recovered(root);
    xita_domain::desk::load_raw(root)
}

/// 잠금 안에서 읽고 고쳐 쓴다. `f` 가 실패하면 쓰지 않는다.
pub fn update<R>(root: &Path, f: impl FnOnce(&mut Desk) -> Result<R, Fail>) -> Result<R, Fail> {
    ensure_recovered(root).map_err(|e| Fail::new("DESK_FILE", e))?;
    xita_domain::desk::update_raw(root, f)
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

/// 보고함 보기 (`GET /v1/desk`)
pub fn overview(root: &Path, today: i64, now_secs: u64) -> Value {
    let d = load(root);
    xita_domain::desk::overview_from(root, &d, today, now_secs)
}

// ---- 다른 곳에서 쓰는 것 (분석·옛 조언 목록·자가 관리) ---------------------------------

/// 옛 조언 목록·자가 관리에서 뺄 제안: 처리 줄·보고·확인·할 일·삭제·기한 전 '나중에'
pub fn hidden(root: &Path, today: i64) -> HashSet<String> {
    xita_domain::desk::hidden_from(&load(root), today)
}

/// 분석에 넘길 지운 제안 (최근 40개): title·product·reason·note
pub fn declined(root: &Path, product: Option<&str>) -> Vec<Value> {
    xita_domain::desk::declined_from(&load(root), product)
}

/// 분석에 넘길 진행 중 제안의 제목: 논의·처리 줄·보고·할 일
pub fn in_progress(root: &Path, product: Option<&str>) -> Vec<String> {
    xita_domain::desk::in_progress_from(&load(root), product)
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
        .route("/v1/desk/approve", post(post_approve))
        .route("/v1/desk/ack", post(post_ack))
        .route("/v1/desk/record/delete", post(post_record_delete))
}

/// 화면에 주는 보고함: 보기 + 제안 성적표 + 자동 분석이 꺼져 있는지
fn page(st: &Shared) -> Value {
    let root = st.ws.root();
    let mut v = overview(root, dates::today(), dates::now_secs());
    v["outcomes"] = json!(crate::portfolio::outcomes::view(root, dates::today()));
    // 꺼 둔 채 잊으면 제안이 조용히 끊긴다 — 화면이 그 사실을 알린다
    v["paused"] = json!(xita_harness::settings::load(&st.home).portfolio.auto_research == Some(false));
    v
}

async fn get_desk(State(st): State<Shared>) -> Json<Value> {
    Json(page(&st))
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
    /// 즉시 처리(process) 때 푸시·스토어 문구 업로드·프로덕션 배포까지 승인한다. 없으면 이 컴퓨터의 커밋까지만
    #[serde(default)]
    pub ship: bool,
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
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    UrlPath(id): UrlPath<String>,
    body: Option<Json<ActReq>>,
) -> Json<Value> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    if req.ship
        && let Err(f) = may_ship(&st, addr)
    {
        return fail_json(&f);
    }
    let _g = actions().lock().await;
    match act(&st, &id, &req).await {
        Ok(v) => Json(v),
        Err(f) => fail_json(&f),
    }
}

/// 스토어 반영·배포 승인은 승인 요청(approvals)과 같은 규칙: xita 웹을 꺼 두었으면 이 맥에서만
fn may_ship(st: &Shared, addr: std::net::SocketAddr) -> Result<(), Fail> {
    if addr.ip().is_loopback() || crate::web::enabled(&st.home) {
        return Ok(());
    }
    Err(Fail::new("DESK_REMOTE", "xita 웹이 꺼져 있어 스토어 반영·배포 승인은 이 맥에서만 할 수 있습니다"))
}

#[derive(Deserialize, Default)]
struct ApproveReq {
    #[serde(default)]
    ids: Vec<String>,
    /// 미룰 제안('모두 나중에'). 지우지 않고 30일 뒤 다시 올린다
    #[serde(default)]
    later: Vec<String>,
    /// 체크를 뺀 제안. 폐기한다(삭제, 이유 unneeded)
    #[serde(default)]
    drop: Vec<String>,
    /// 거짓이면 작업만 하고 내보내지 않는다. 없으면 참
    ship: Option<bool>,
}

/* 여러 제안을 한 번에 승인 (새, 2026-12-23)
 * 변경 전 정책: 제안을 하나씩 승인했다. 첫 승인이 곧바로 처리를 시작해, 뒤이어 승인한 같은 앱의 제안은 따로 처리·배포됐다.
 * 변경 후 정책: 고른 제안을 모두 줄에 넣은 뒤 처리를 시작한다. 같은 제품이면 처리 하나로 모인다(gather). 하나라도 맡길 수 없으면
 *   아무것도 맡기지 않는다.
 * 변경 이유: 같은 앱의 제안은 묶어서 승인·처리·보고한다 (사용자 요청 2026-12-23).
 * 영향 범위: `POST /v1/desk/approve`. 승인 범위와 규칙은 `process` 의 `ship: true` 와 같다.
 *
 * (변경, 2026-12-24) 체크를 뺀 제안은 폐기
 * 변경 전 정책: 앱 보고에서 체크를 뺀 제안은 `later` 로 받아 30일 뒤 다시 올렸다.
 * 변경 후 정책: 체크를 뺀 제안은 `drop` 으로 받아 삭제(이유 unneeded)한다. 옛 숨기기 목록에 넣고, 만들어 둔 아이디어 할 일은
 *   취소한다(카드의 삭제와 같다). `later` 는 '모두 나중에'에만 쓴다. 하나라도 지울 수 없으면 아무것도 바꾸지 않는다.
 * 변경 이유: 고른 것만 처리하고 고르지 않은 것은 버린다 (사용자 요청 2026-12-24).
 * 영향 범위: `POST /v1/desk/approve` 의 `drop`. 옛 화면이 보내는 `later` 는 전처럼 미룬다.
 *   돌려주는 값: (맡긴 제안, 지운 제안). */
#[allow(clippy::type_complexity)]
fn queue_all(
    root: &Path,
    ids: &[String],
    later: &[String],
    drop: &[String],
    ship: bool,
) -> Result<(Vec<(String, Value)>, Vec<(String, Value)>), Fail> {
    let d = load(root);
    let find = |list: &[String], skip: &[(String, Value)]| -> Result<Vec<(String, Value)>, Fail> {
        let mut out: Vec<(String, Value)> = Vec::new();
        for id in list.iter().map(|i| i.trim()).filter(|i| !i.is_empty()) {
            if out.iter().chain(skip).any(|(k, _)| k == id) {
                continue;
            }
            let item = d.advice.get(id).map(|e| e.item.clone()).or_else(|| find_in_report(root, id));
            let item = item.ok_or_else(|| Fail::new("DESK_UNKNOWN", format!("모르는 제안입니다: {id}")))?;
            out.push((id.to_string(), item));
        }
        Ok(out)
    };
    let items = find(ids, &[])?;
    let later = find(later, &items)?;
    let taken: Vec<(String, Value)> = items.iter().chain(&later).cloned().collect();
    let dropped = find(drop, &taken)?;
    if items.is_empty() && later.is_empty() && dropped.is_empty() {
        return Err(Fail::new("DESK_EMPTY", "승인할 제안을 고르지 않았습니다"));
    }
    let at = now();
    // 기한을 안 주면 7일 뒤라, 23일을 더해 30일 뒤로
    let until = later_until(None, dates::today() + 23)?;
    update(root, |d| {
        for (id, item) in &later {
            apply(d, id, Some(item), Step::Later { until: until.clone() }, "owner", &at)?;
        }
        for (id, item) in &dropped {
            let step =
                Step::Delete { reason: "unneeded".into(), note: "일괄 승인에서 체크를 뺐습니다".into() };
            apply(d, id, Some(item), step, "owner", &at)?;
        }
        for (id, item) in &items {
            apply(d, id, Some(item), Step::Queue, "owner", &at)?;
            if let Some(e) = d.advice.get_mut(id) {
                e.ship = ship;
            }
        }
        Ok(())
    })?;
    Ok((items, dropped))
}

async fn post_approve(
    State(st): State<Shared>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    body: Option<Json<ApproveReq>>,
) -> Json<Value> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let ship = req.ship != Some(false);
    if ship && let Err(f) = may_ship(&st, addr) {
        return fail_json(&f);
    }
    let _g = actions().lock().await;
    match queue_all(st.ws.root(), &req.ids, &req.later, &req.drop, ship) {
        Ok((items, dropped)) => {
            // 카드의 삭제와 같이: 옛 숨기기 목록, 만들어 둔 아이디어 할 일 취소
            for (id, item) in &dropped {
                set_dismissed(st.ws.root(), id, true);
                follow_change(&st.ws, item, true);
            }
            for (id, item) in &items {
                executor(&st).enqueue(&exec::lane(item), id);
            }
            Json(page(&st))
        }
        Err(f) => fail_json(&f),
    }
}

fn respond(root: &Path, id: &str, item: &Value) -> Value {
    let d = load(root);
    let c = match d.advice.get(id) {
        Some(e) => card_of(&d, id, e),
        None => card(id, item, None),
    };
    let c = xita_domain::desk::with_detail(&xita_domain::store::Workspace::open(root), c);
    json!({"ok": true, "session": c["session"], "change": c["change"], "card": c})
}

/// 동작 하나. 세션·할 일·처리 줄 같은 바깥 일을 하고 desk.json 을 바꾼다
pub async fn act(st: &Shared, id: &str, req: &ActReq) -> Result<Value, Fail> {
    let root = st.ws.root().to_path_buf();
    let at = now();
    let desk = load(&root);
    let cur = desk.advice.get(id).cloned();
    // 함께 처리한 제안 (지우기·되살리기를 같이 따라간다)
    let with: Vec<(String, Value)> = cur
        .iter()
        .flat_map(|e| &e.with)
        .filter_map(|m| desk.advice.get(m).map(|x| (m.clone(), x.item.clone())))
        .collect();
    let item = match &cur {
        Some(e) => e.item.clone(),
        None => {
            find_in_report(&root, id).ok_or_else(|| Fail::new("DESK_UNKNOWN", format!("모르는 제안입니다: {id}")))?
        }
    };
    let action = req.action.trim();
    if action != "cancel" && cur.as_ref().is_some_and(Entry::working) {
        return Err(xita_domain::desk::busy());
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
                exec::start_discussion(st, sid, live, id, &item, req.message.as_deref());
            }
        },
        "process" => {
            step(Step::Queue)?;
            update(&root, |d| {
                if let Some(e) = d.advice.get_mut(id) {
                    e.ship = req.ship;
                    // 이번에는 내보내지 않기로 했다
                    if !req.ship {
                        e.pending = None;
                    }
                }
                Ok(())
            })?;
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
            follow_change(&st.ws, &item, true);
            for (m, it) in &with {
                set_dismissed(&root, m, true);
                follow_change(&st.ws, it, true);
            }
        }
        "done" => step(Step::Done)?,
        "reopen" => {
            step(Step::Reopen)?;
            set_dismissed(&root, id, false);
            follow_change(&st.ws, &item, false);
            for (m, it) in &with {
                set_dismissed(&root, m, false);
                follow_change(&st.ws, it, false);
            }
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
pub fn ack(root: &Path, keys: &[String], all: bool, now_secs: u64) -> Result<(), Fail> {
    ensure_recovered(root).map_err(|e| Fail::new("DESK_FILE", e))?;
    xita_domain::desk::ack_raw(root, keys, all, now_secs)
}

async fn post_ack(State(st): State<Shared>, body: Option<Json<AckReq>>) -> Json<Value> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let _g = actions().lock().await;
    let root = st.ws.root();
    match ack(root, &req.keys, req.all, dates::now_secs()) {
        Ok(()) => Json(page(&st)),
        Err(f) => fail_json(&f),
    }
}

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
            let mut v = page(&st);
            v["deleted"] = json!(n);
            Json(v)
        }
        Err(f) => fail_json(&f),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};

    use tokio::sync::Notify;
    use xita_domain::Workspace;
    use xita_domain::desk::{Hist, RESTART_TEXT, Report, iso_secs, path, read_file as read, write_file as write};

    use super::*;
    use crate::portfolio::advice;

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

    /// 같은 제품의 승인은 처리 하나·보고 하나가 되고, 그 카드의 결정은 모인 제안 모두에 미친다
    #[tokio::test]
    async fn approvals_for_one_product_become_one_run_and_one_report() {
        let root = tmp("batch");
        update(&root, |d| {
            for id in ["m1", "m2"] {
                d.advice.insert(id.into(), entry(id, "discussing", AT));
            }
            // 전에 승인해 이미 보고된 제안은 이번 승인에 끌려오지 않는다 (2026-12-24)
            d.advice.insert("r1".into(), Entry { ship: true, ..entry("r1", "reported", AT) });
            d.advice.insert("local".into(), entry("local", "reported", AT));
            let other = Entry { item: item("o1", Some("other")), ship: true, ..entry("o1", "reported", AT) };
            d.advice.insert("o1".into(), other);
            Ok(())
        })
        .unwrap();
        assert_eq!(queue_all(&root, &["m1".into(), "nope".into()], &[], &[], true).unwrap_err().code, "DESK_UNKNOWN");
        assert_eq!(load(&root).advice["m1"].status, "discussing", "하나라도 모르면 아무것도 맡기지 않는다");
        assert_eq!(queue_all(&root, &[], &[], &[], true).unwrap_err().code, "DESK_EMPTY");

        type Runs = Vec<(String, Vec<String>)>;
        let runs: Arc<Mutex<Runs>> = Arc::default();
        let job: exec::Job = {
            let runs = runs.clone();
            Arc::new(move |id: String, e: Entry, _| {
                runs.lock().unwrap().push((id, e.with));
                Box::pin(async {
                    exec::Outcome { ok: true, text: "## 결과\n끝".into(), session: Some("s1".into()) }
                })
            })
        };
        let ex = exec::Exec::new(root.clone(), job);
        let (queued, dropped) = queue_all(&root, &["m1".into(), "m2".into()], &[], &[], true).unwrap();
        assert!(dropped.is_empty());
        for (id, it) in queued {
            ex.enqueue(&exec::lane(&it), &id);
        }
        wait_until("한 번에 보고", || load(&root).advice["m1"].status == "reported").await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(*runs.lock().unwrap(), [("m1".to_string(), vec!["m2".to_string()])], "고른 제안만 모은다");

        let v = overview(&root, dates::today(), dates::now_secs());
        let mut shown = ids(&v["reports"]);
        shown.sort();
        assert_eq!(shown, ["local", "m1", "o1", "r1"], "모인 제안은 따로 보이지 않고, 전의 보고는 그대로 남는다");
        let c = v["reports"].as_array().unwrap().iter().find(|c| c["id"] == "m1").unwrap().clone();
        assert_eq!((c["with"].as_array().unwrap().len(), &c["with"][0]["title"]), (1, &json!("제안 m2")));

        update(&root, |d| apply(d, "m1", None, Step::Done, "owner", AT)).unwrap();
        let d = load(&root);
        assert!(
            ["m1", "m2"].iter().all(|id| d.advice[*id].status == "done")
                && ["o1", "r1"].iter().all(|id| d.advice[*id].status == "reported")
        );
        update(&root, |d| apply(d, "m1", None, Step::Reopen, "owner", AT)).unwrap();
        assert_eq!(load(&root).advice.keys().collect::<Vec<_>>(), ["local", "o1", "r1"], "모두 결정할 것으로 돌아간다");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 앱 보고에서 체크를 뺀 제안은 폐기하고, '모두 나중에'만 30일 뒤로 미룬다
    #[test]
    fn unchecked_items_are_dropped_and_later_still_postpones() {
        let root = tmp("drop");
        update(&root, |d| {
            for id in ["k1", "k2", "k3", "l1"] {
                d.advice.insert(id.into(), entry(id, "discussing", AT));
            }
            d.advice.insert("busy".into(), entry("busy", "processing", AT));
            Ok(())
        })
        .unwrap();
        // 지울 수 없는 것이 하나라도 있으면 아무것도 바꾸지 않는다
        let err = queue_all(&root, &["k1".into()], &[], &["k2".into(), "busy".into()], true).unwrap_err();
        assert_eq!(err.code, "DESK_BUSY");
        assert_eq!(load(&root).advice["k1"].status, "discussing");
        assert_eq!(load(&root).advice["k2"].status, "discussing");

        let (queued, dropped) =
            queue_all(&root, &["k1".into()], &["l1".into()], &["k2".into(), "k3".into()], true).unwrap();
        assert_eq!(queued.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["k1"]);
        assert_eq!(dropped.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["k2", "k3"]);
        let d = load(&root);
        assert_eq!(d.advice["k1"].status, "queued");
        for id in ["k2", "k3"] {
            assert_eq!(d.advice[id].status, "deleted");
            assert_eq!(d.advice[id].reason.as_deref(), Some("unneeded"));
        }
        assert_eq!(d.advice["l1"].status, "later", "later 는 전처럼 미룬다");
        // 체크를 모두 빼고 지우기만 해도 받는다
        update(&root, |d| apply(d, "k1", None, Step::Cancel, "owner", AT)).unwrap();
        let (q, x) = queue_all(&root, &[], &[], &["k1".into()], true).unwrap();
        assert!(q.is_empty() && x.len() == 1);
        assert_eq!(load(&root).advice["k1"].status, "deleted");
        let _ = std::fs::remove_dir_all(&root);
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
        assert_eq!(
            ids(&v["decide"]),
            ["a2", "a4", "a7", "a13", "a1"],
            "이미 손댄 것 먼저, 그다음 새 것 (숨긴 a6·a14 제외)"
        );
        assert_eq!(v["decide"][4]["status"], "new");
        assert_eq!(v["decide"][4]["session"], Value::Null);
        assert_eq!(v["decide"][4]["type"], "advice");
        assert_eq!(v["decide"][4]["title"], "제안 a1");
        assert_eq!(v["decide"][0]["status"], "later");
        assert_eq!(v["decide"][1]["session"], "s4");
        assert_eq!(ids(&v["working"]), ["a9", "a8"], "맡긴 순");
        assert_eq!(v["working"][0]["status"], "processing");
        assert_eq!(ids(&v["reports"]), ["a10"], "처리 보고만");
        assert_eq!(v["reports"][0]["report"]["text"], "## 결과");
        // 자동 기록은 확인을 요구하지 않는 log 로만 온다 (전에 확인한 것도 그대로 보인다)
        let log = v["log"].as_array().unwrap();
        assert_eq!(ids(&v["log"]), ["move", "version", "judge"], "되돌린 것·14일 지난 것 제외");
        assert_eq!((log[0]["type"].as_str(), log[0]["target"].as_str()), (Some("record"), Some("c1")));
        assert_eq!((log[0]["from"].as_str(), log[0]["op_id"].as_str()), (Some("BUILD"), Some("op1")));
        assert!(log[0]["key"].as_str().is_some_and(|k| k.len() == 12));
        assert_eq!(ids(&v["past"]), ["a11", "a12", "a5", "a3"], "할 일·확인·삭제·기한 전 나중에, 최근 순");
        assert_eq!(v["past"][2]["reason"], "wrong");
        assert_eq!(v["past"][0]["change"], "app-c");
        assert_eq!(
            v["counts"],
            json!({"decide": 1, "working": 2, "reports": 1}),
            "앱 하나로 세고 자동 기록은 세지 않는다"
        );
        assert_eq!(v["analysis"]["at"], "2026-11-13T00:30:00.000Z");
        assert_eq!(v["analysis"]["errors"], json!(["x"]));
        // 같은 기록은 같은 열쇠
        assert_eq!(overview(&root, today, now_secs)["log"][0]["key"], log[0]["key"]);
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

    /// 매출에 가까운 앱부터 다섯만 보이고, 한 앱의 제안은 갈라지지 않으며, 진행 관리 안내는 올리지 않는다.
    /// 정리 담당의 최종 보고가 있으면 그 순서·합침·뺌을 따르고, 그 뒤에 온 제안도 빠지지 않는다
    #[test]
    fn decide_is_a_short_list_ranked_by_revenue() {
        let root = tmp("rank");
        let _ = load(&root);
        let a = |id: &str, product: &str, kind: &str, impact: &str| json!({"id": id, "product": product, "kind": kind, "impact": impact, "title": id, "why": "", "action": ""});
        let advice = json!([
            a("work", "p1", "work", "medium"),
            a("rel-low", "p1", "release", "low"),
            a("rel", "p2", "release", "medium"),
            a("feat", "p3", "feature", "medium"),
            a("s1", "p1", "store", "high"),
            a("s2", "p1", "pricing", "high"),
            a("s3", "p1", "marketing", "high"),
            a("광고 상태 점검", "p6", "revenue", "high"),
            a("m1", "p4", "marketing", "medium"),
            a("m2", "p4", "marketing", "low"),
            a("err", "p5", "error", "high"),
            a("last", "p7", "feature", "low"),
        ]);
        advice::save_report(&root, &json!({"at": AT, "advice": advice})).unwrap();
        let view = || overview(&root, dates::parse_day("2026-11-13").unwrap(), iso_secs(AT).unwrap());
        let v = view();
        assert_eq!(
            ids(&v["decide"]),
            ["s1", "s2", "s3", "err", "m1", "m2", "feat", "rel"],
            "한 앱의 제안은 모두 함께, 진행 관리·낮은 배포 안내·점검은 없음"
        );
        assert_eq!(ids(&v["backlog"]), ["last"], "여섯째 앱은 다음에");
        assert_eq!(v["counts"]["decide"], 5, "앱 수로 센다");
        assert_eq!(v["apps"].as_array().unwrap().len(), 6);
        assert_eq!(
            (&v["apps"][0]["product"], &v["apps"][0]["headline"]),
            (&json!("p1"), &Value::Null),
            "보고 전에는 묶기만"
        );

        let row = |id: &str, also: &[&str]| json!({"id": id, "note": format!("{id} 이유"), "also": also});
        let briefs = json!({
            "p1": {"headline": "결론", "summary": "설명", "items": [row("s3", &["s1"])], "dropped": [{"id": "s2", "reason": "부딪침"}]},
            "p4": {"headline": "일부", "summary": "", "items": [row("m2", &[]), row("gone", &[])], "dropped": []},
            "p5": {"headline": "뺀 것만", "summary": "", "items": [row("gone", &[])], "dropped": [{"id": "err", "reason": "끝남"}]},
        });
        xita_domain::desk::save_briefs(&root, &briefs).unwrap();
        let v = view();
        let app = |p: &str| v["apps"].as_array().unwrap().iter().find(|a| a["product"] == p).cloned();
        let p1 = app("p1").unwrap();
        assert_eq!((p1["headline"].as_str(), p1["items"].clone()), (Some("결론"), json!([row("s3", &["s1"])])));
        assert_eq!(
            p1["dropped"],
            json!([{"id": "s2", "title": "s2", "reason": "부딪침"}]),
            "뺀 것은 이유와 함께 남는다"
        );
        assert_eq!(ids(&v["decide"])[..2], ["s3", "s1"], "보고 순서, 합친 제안도 함께");
        let p4 = app("p4").unwrap();
        assert_eq!(p4["headline"], Value::Null, "이미 정한 항목이 든 결론은 보이지 않는다");
        assert_eq!(p4["items"].as_array().unwrap().len(), 2, "보고 뒤에 온 제안(m1)도 붙는다");
        assert!(app("p5").is_none(), "뺀 것만 남은 앱은 올리지 않는다");
        assert!(ids(&v["decide"]).contains(&"last".to_string()), "빈 자리에 다음 앱이 올라온다");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reports_without_owner_work_need_no_ack() {
        use xita_domain::desk::needs_owner;
        for t in [
            "## 남은 일\n없음",
            "## 결과\nx\n## 남은 일 (사용자 결정 필요)\n- 없습니다.\n",
            "## 남은 일\n\n## 내보낸 것\n- 올림",
        ] {
            assert!(!needs_owner(t), "{t}");
        }
        for t in [
            "## 결과\n끝",
            "## 남은 일\n- 가격 정하기",
            "## 남은 일\n없음\n## 남은 일 (스토어)\n- 심사 제출",
            "## 남은 일\n없음\n- 가격 정하기",
        ] {
            assert!(needs_owner(t), "{t}");
        }
    }

    /// 자동 조사 제안은 결정할 것 카드로, 바뀐 것 없는 기록은 빼고, 나머지 기록은 확인 없이 log 로만
    #[test]
    fn auto_proposals_become_cards_and_notes_need_no_ack() {
        let root = tmp("split");
        let _ = load(&root);
        let ws = Workspace::open(&root);
        let mut c = xita_domain::doc::Doc::default();
        for (k, v) in
            [("product", "app"), ("name", "자동 백업"), ("status", "IDEA"), ("origin", "agent"), ("goal", "백업 추가")]
        {
            c.set(k, v);
        }
        ws.upsert("change", "c1", c).unwrap();
        let row = |kind: &str, target: &str, reason: &str| json!({"at": "2026-11-13T06:00:00.000Z", "kind": kind, "product": "app", "target": target, "reason": reason});
        let mut new = row("new", "c1", "경쟁 앱에는 있다");
        new["name"] = json!("자동 백업");
        new["by"] = json!("autopilot:competitor");
        let log = [
            new,
            row("research", "i1", "요약"),
            row("triage", "", "제안 6개 중 합침 0 · 이미 있는 할 일과 겹쳐 뺌 2"),
            row("judge", "app", "할 일 7개 판정: 끝남 0 · 불필요 0 · 유지 7"),
            row("judge", "app2", "할 일 6개 판정: 끝남 1 · 불필요 0 · 유지 5"),
            row("review", "abc", "코드 리뷰 (abc까지): 결함 높음 0 · 중간 0 · 낮음 0"),
        ];
        let text: String = log.iter().map(|l| format!("{l}\n")).collect();
        std::fs::create_dir_all(root.join("monitor")).unwrap();
        std::fs::write(autopilot::log_path(&root), text).unwrap();
        let (today, secs) = (dates::parse_day("2026-11-13").unwrap(), iso_secs("2026-11-13T12:00:00.000Z").unwrap());
        let v = overview(&root, today, secs);
        assert_eq!(v["counts"], json!({"decide": 1, "working": 0, "reports": 0}), "{v}");
        assert_eq!(ids(&v["log"]), ["judge", "triage", "research"], "바뀐 것 없는 판정·결함 없는 리뷰는 뺀다");
        let card = &v["decide"][0];
        assert_eq!((card["title"].as_str(), card["action"].as_str()), (Some("자동 백업"), Some("백업 추가")));
        // 모두 확인은 처리 보고만 닫는다. 제안은 결정할 때까지 남는다
        ack(&root, &[], true, secs).unwrap();
        assert_eq!(overview(&root, today, secs)["counts"], json!({"decide": 1, "working": 0, "reports": 0}));
        // 할 일로: 새로 만들지 않고 이미 있는 할 일을 소유자 것으로 올린다
        let item = json!({"title": "자동 백업", "product": "app", "change": "c1"});
        assert_eq!(make_todo(&ws, "x", &item).unwrap(), "c1");
        assert_eq!(ws.list("change").unwrap().len(), 1);
        assert_eq!(ws.read("change", "c1").unwrap().unwrap().get_str("origin"), Some("owner"));
        // 지우면 할 일도 취소돼 카드가 사라지고, 되살리면 둘 다 돌아온다
        follow_change(&ws, &item, true);
        assert_eq!(ws.read("change", "c1").unwrap().unwrap().get_str("status"), Some("CANCELLED"));
        assert_eq!(overview(&root, today, secs)["counts"]["decide"], 0);
        follow_change(&ws, &item, false);
        assert_eq!(overview(&root, today, secs)["counts"]["decide"], 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ack_closes_records_and_reports() {
        let root = tmp("ack");
        let (today, now_secs) = fixture(&root);
        let key = overview(&root, today, now_secs)["log"][0]["key"].as_str().unwrap().to_string();
        ack(&root, std::slice::from_ref(&key), false, now_secs).unwrap();
        let v = overview(&root, today, now_secs);
        assert_eq!(v["counts"]["reports"], 1, "처리 보고는 그대로");
        assert!(load(&root).acked.contains_key(&key));
        ack(&root, &[], true, now_secs).unwrap();
        let v = overview(&root, today, now_secs);
        assert_eq!(v["counts"]["reports"], 0, "{}", v["reports"]);
        assert_eq!(load(&root).advice["a10"].status, "done", "처리 보고도 확인");
        assert_eq!(ids(&v["past"])[0], "a10");
        // 오래된 확인 표시는 지운다
        assert_eq!(load(&root).acked.len(), 2);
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
        let key = v["log"][0]["key"].as_str().unwrap().to_string();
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
        assert_eq!(v2["log"].as_array().unwrap().len(), 2, "기록 하나가 줄었다: {}", v2["log"]);
        assert!(v2["log"].as_array().unwrap().iter().all(|r| r["key"] != key));
        assert_eq!(ids(&v2["decide"]), ids(&v["decide"]), "제안 카드는 그대로");
        assert_eq!(std::fs::read_to_string(&journal).unwrap(), journal_text, "저널은 그대로");

        // 확인 표시가 남아 있어도 되살아나지 않는다 (로그에서 지웠으므로)
        ack(&root, std::slice::from_ref(&key), false, now_secs).unwrap();
        assert!(overview(&root, today, now_secs)["log"].as_array().unwrap().iter().all(|r| r["key"] != key));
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
        let key = overview(&root, today, now_secs)["log"][0]["key"].as_str().unwrap().to_string();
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
        assert!(v["log"].as_array().unwrap().iter().all(|r| r["key"] != key));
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
                    let rest = if id == "quiet" { "\n## 남은 일\n없음" } else { "" };
                    exec::Outcome { ok, text: format!("## 결과\n{id}{rest}"), session: Some(format!("s-{id}")) }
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
        queue("b1", Some("q"));
        queue("n1", None);
        wait_until("제품마다 하나씩 시작", || has("a1") && has("b1") && has("n1")).await;
        // 이미 시작한 처리에는 모이지 않는다
        queue("a2", Some("p"));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!has("a2"), "같은 제품은 차례를 기다린다");
        assert_eq!((status("a1"), status("a2")), ("processing".to_string(), "queued".to_string()));
        gate("a1").notify_one();
        wait_until("a1 보고 뒤 a2 시작", || status("a1") == "reported" && has("a2")).await;
        let a1 = load(&root).advice["a1"].clone();
        let r = a1.report.unwrap();
        assert!(r.ok && r.text == "## 결과\na1" && r.session.as_deref() == Some("s-a1"));
        assert_eq!(a1.history.last().unwrap().by, "xita");

        // 성공했고 정할 것이 없으면 확인을 기다리지 않고 닫힌다. 보고는 남는다
        gate("quiet").notify_one();
        queue("quiet", Some("r"));
        wait_until("스스로 닫힘", || status("quiet") == "done").await;
        assert!(load(&root).advice["quiet"].report.as_ref().unwrap().ok);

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
        wait_until("패닉 보고", || status("boom") == "reported").await;
        queue("z2", Some("z"));
        wait_until("패닉 뒤에도 돈다", || has("z2")).await;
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

    /// 저장소가 겹칠 때의 처리: 분리 폴더에서 바로 하고, 바뀐 것이 없으면 치우고, 있으면 합치기를 남은 일로 남긴다 (2026-12-28)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_busy_repo_sends_desk_work_to_a_split_folder() {
        let root = tmp("busy");
        let st = app(&root);
        let answer = "## 결과 (한 줄)\n처리했습니다\n## 남은 일 (사용자 결정 필요)\n없음";
        let port = mock_llm(answer, Arc::default(), Arc::default()).await;
        std::fs::create_dir_all(&st.home).unwrap();
        let cfg = format!(
            "default_provider = \"mock\"\n\n[[providers]]\nid = \"mock\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nmodels = [\"m\"]\ntimeout_secs = 10\n\n[retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n"
        );
        std::fs::write(st.home.join("config.toml"), cfg).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let o = std::process::Command::new("git").arg("-C").arg(&repo).args(args).output().unwrap();
            assert!(o.status.success(), "{args:?} {}", String::from_utf8_lossy(&o.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        for (k, v) in [("user.email", "user@example.com"), ("user.name", "user"), ("core.hooksPath", "/dev/null")] {
            git(&["config", k, v]);
        }
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "first"]);
        let mut p = xita_domain::Doc::default();
        p.set("name", "앱");
        p.set("repo_path", repo.display().to_string());
        st.ws.upsert("product", "app", p).unwrap();
        let cwd_of = |sid: &str| std::fs::read_to_string(st.home.join("sessions").join(sid).join("cwd")).unwrap();
        let ex = exec::Exec::new(root.clone(), exec::session_job(st.clone()));
        let run = |id: &'static str, ship: bool| {
            update(&root, |d| {
                apply(d, id, Some(&item(id, Some("app"))), Step::Queue, "owner", AT)?;
                d.advice.get_mut(id).unwrap().ship = ship;
                Ok(())
            })
            .unwrap();
            ex.enqueue("app", id);
        };
        let status = |id: &str| load(&root).advice[id].status.clone();

        // 비었으면 전처럼 원래 저장소에서, 정할 것이 없으니 스스로 닫힌다
        run("f1", false);
        wait_until("빈 저장소", || status("f1") == "done").await;
        let first = load(&root).advice["f1"].session.clone().unwrap();
        assert_eq!(cwd_of(&first), repo.display().to_string());
        assert!(crate::worktree::load(&st.home).is_empty());

        // 쓰는 중이면 기다리지 않고 분리 폴더에서. 바뀐 것이 없으면 치우고 세션은 원래 폴더로 되돌린다
        let held = crate::runs::claim_folder(&st, &repo, "다른 작업").unwrap();
        run("f2", false);
        wait_until("분리 폴더 처리", || status("f2") == "done").await;
        let e = load(&root).advice["f2"].clone();
        let log = std::fs::read_to_string(
            st.home.join("sessions").join(e.session.as_deref().unwrap()).join("session.v1.jsonl"),
        )
        .unwrap();
        assert!(log.contains("/.xita/worktrees/f2") && log.contains("git worktree"), "분리 폴더에서 일했다");
        assert!(cwd_of(e.session.as_deref().unwrap()).ends_with("/repo"), "세션은 제품 폴더로 돌아온다");
        assert!(crate::worktree::load(&st.home).is_empty() && !repo.join(".xita/worktrees/f2").exists());

        // 안 합친 변경이 있으면 거기서 잇고, 보고는 합치기를 남은 일로 남긴다
        let s = crate::worktree::create(&st.home, &repo, "f3", "제안", "app", "").unwrap();
        std::fs::write(s.cwd.join("b.txt"), "new\n").unwrap();
        run("f3", false);
        wait_until("합치기 남음", || status("f3") == "reported").await;
        let text = load(&root).advice["f3"].report.clone().unwrap().text;
        assert!(text.contains("## 남은 일 (합치기)") && text.contains("xita/f3"), "{text}");
        assert!(s.cwd.join("b.txt").is_file());

        // 그 상태로 배포까지 승인하면 변경이 빠진 채 나가지 않게 멈춘다
        run("f3", true);
        wait_until("배포 멈춤", || load(&root).advice["f3"].report.as_ref().is_some_and(|r| !r.ok)).await;
        let text = load(&root).advice["f3"].report.clone().unwrap().text;
        assert!(text.contains("먼저 합친 뒤"), "{text}");
        drop(held);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 검수: 재현된 문제는 만든 세션으로 돌아가 고쳐지고, 끝까지 남으면 내보내지 않는다. 끄면 하지 않는다 (2026-12-28)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_review_sends_real_problems_back_and_holds_the_release() {
        let root = tmp("review");
        let st = app(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let o = std::process::Command::new("git").arg("-C").arg(&repo).args(args).output().unwrap();
            assert!(o.status.success(), "{args:?} {}", String::from_utf8_lossy(&o.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        for (k, v) in [("user.email", "user@example.com"), ("user.name", "user"), ("core.hooksPath", "/dev/null")] {
            git(&["config", k, v]);
        }
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "first"]);

        // 모델 흉내: 만들면 a.txt 를 바꾸고, 돌려받으면 고친다. 검수는 고쳐질 때까지 재현을 적는다 (stubborn 이면 계속)
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let stubborn = Arc::new(AtomicBool::new(false));
        let (log, hard, file) = (asked.clone(), stubborn.clone(), repo.join("a.txt"));
        let handler = move |Json(body): Json<Value>| {
            let msgs = body["messages"].as_array().cloned().unwrap_or_default();
            let user = msgs.iter().rev().find(|m| m["role"] == "user").and_then(|m| m["content"].as_str());
            let user = user.unwrap_or_default().to_string();
            log.lock().unwrap().push(user.clone());
            // 쓸 때마다 다른 내용 (직전 커밋과 같아지면 변경이 없는 것이 된다)
            let turn = xita_domain::store::uniq_suffix();
            let report = |t: &str| format!("## 결과 (한 줄)\n{t}\n## 남은 일 (사용자 결정 필요)\n없음");
            let answer = if user.starts_with("검수: ") {
                let good = std::fs::read_to_string(&file).unwrap().contains("fixed") && !hard.load(Ordering::SeqCst);
                let bad = "{\"title\":\"빈 줄에서 죽음\",\"file\":\"a.txt:1\",\"why\":\"w\",\"repro\":\"cat a.txt\"}";
                format!("```json\n{{\"verdict\":\"x\",\"findings\":[{}]}}\n```", if good { "" } else { bad })
            } else if user.starts_with("검수에서") {
                std::fs::write(&file, format!("fixed {turn}\n")).unwrap();
                report("고쳤습니다")
            } else {
                std::fs::write(&file, format!("broken {turn}\n")).unwrap();
                report("처음 만들었습니다")
            };
            async move {
                let chunk = json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": answer}}]});
                let stop = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]});
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    format!("data: {chunk}\n\ndata: {stop}\n\ndata: [DONE]\n\n"),
                )
            }
        };
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(l, Router::new().route("/v1/chat/completions", post(handler))).await;
        });
        std::fs::create_dir_all(&st.home).unwrap();
        let cfg = format!(
            "default_provider = \"mock\"\n\n[[providers]]\nid = \"mock\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nmodels = [\"m\"]\ntimeout_secs = 10\n\n[retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n"
        );
        std::fs::write(st.home.join("config.toml"), cfg).unwrap();
        let mut p = xita_domain::Doc::default();
        p.set("name", "앱");
        p.set("repo_path", repo.display().to_string());
        st.ws.upsert("product", "app", p).unwrap();
        let ex = exec::Exec::new(root.clone(), exec::session_job(st.clone()));
        let run = |id: &'static str, ship: bool| {
            update(&root, |d| {
                apply(d, id, Some(&item(id, Some("app"))), Step::Queue, "owner", AT)?;
                d.advice.get_mut(id).unwrap().ship = ship;
                Ok(())
            })
            .unwrap();
            ex.enqueue("app", id);
        };
        let entry = |id: &str| load(&root).advice[id].clone();
        let count = |head: &str| asked.lock().unwrap().iter().filter(|t| t.starts_with(head)).count();

        // 불합격 → 고침 → 합격. 보고는 고친 뒤의 것이고 정할 것이 없으니 스스로 닫힌다
        run("r1", false);
        wait_until("검수 뒤 닫힘", || entry("r1").status == "done").await;
        let text = entry("r1").report.unwrap().text;
        assert!(text.contains("고쳤습니다") && !text.contains("처음 만들었습니다"), "{text}");
        assert!(text.contains("## 검수") && text.contains("1번 고침"), "{text}");
        assert_eq!((count("검수: "), count("검수에서")), (2, 1));
        let seen = asked.lock().unwrap().iter().find(|t| t.starts_with("검수: ")).cloned().unwrap();
        assert!(
            seen.contains("+broken") && !seen.contains("처음 만들었습니다"),
            "변경은 주고 만든 쪽 말은 주지 않는다"
        );

        // 끝까지 남으면 두 번만 돌려보내고, 승인했어도 내보내지 않는다
        git(&["commit", "-qam", "second"]);
        stubborn.store(true, Ordering::SeqCst);
        asked.lock().unwrap().clear();
        run("r2", true);
        wait_until("검수에서 멈춤", || entry("r2").status == "reported").await;
        let r = entry("r2").report.unwrap();
        assert!(!r.ok && r.text.contains("## 남은 일 (검수)") && r.text.contains("내보내지 않았습니다"), "{}", r.text);
        assert!(!r.text.contains("## 내보낸 것"));
        assert_eq!((count("검수: "), count("검수에서")), (3, 2));

        // 끄면 전과 같다
        crate::portfolio::models::apply(&st.home, &json!({"section": "review", "enabled": false})).unwrap();
        git(&["commit", "-q", "--allow-empty", "-am", "third"]);
        asked.lock().unwrap().clear();
        run("r3", false);
        wait_until("검수 없이 닫힘", || entry("r3").status == "done").await;
        assert_eq!(count("검수: "), 0);
        assert!(!entry("r3").report.unwrap().text.contains("## 검수"));
        let _ = std::fs::remove_dir_all(&root);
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
