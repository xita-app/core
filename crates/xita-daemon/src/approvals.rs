//! `/v1/approvals` — 에이전트 승인 요청 (정책표, 도메인맵 결정 #5).
//!
//! 요청은 workspace `proposals/`(`kind: ACTION`)에 있다 (`xita_domain::approvals`). 여기는 소유자의 답을 받고,
//! 승인된 요청을 실행하고, 만료를 처리한다.
//! - xita 데스크탑의 기존 "승인/거절" 버튼(문서 status 만 바꾸는 `/v1/ws/op`)으로 승인해도 `sweep` 이 곧 실행한다.
//! - 실행: `work.ship` = xita 데스크탑 "승인하고 기능에 반영" 과 같은 `approve_change`, `release.complete` = 출시 완료,
//!   `deploy` = 배포 작업 시작, `store.listing` = 스토어 등록정보 업로드 시작 (둘 다 끝나면 결과를 요청에 남긴다).

use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};

use axum::extract::{ConnectInfo, Path as UrlPath, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use xita_domain::approvals;

use crate::Shared;
use crate::portfolio::{deploy, listing};

/// 만료·승인된 요청을 살피는 간격
/// 승인 없이 바로 실행할 요청(기본 정책)도 이 간격으로 집어 가므로 짧게 둔다 (2026-11-04: 30 → 5초)
const SWEEP_SECS: u64 = 5;

pub fn routes() -> Router<Shared> {
    Router::new().route("/v1/approvals", get(list)).route("/v1/approvals/{id}", post(decide))
}

fn fail(message: impl Into<String>) -> Json<Value> {
    Json(json!({"ok": false, "code": "APPROVAL", "message": message.into(), "recoverable": true}))
}

fn row(d: &xita_domain::Doc) -> Value {
    json!({
        "id": d.id(), "action": d.get_str("action"), "status": d.get_str("status"), "product": d.get_str("product"),
        "target": d.get_str("target"), "title": d.get_str("name"), "detail": d.get_str("proposal"),
        "reason": d.get_str("reason"), "expires_at": d.get_str("expires_at"), "created_at": d.get_str("created_at"),
        "decided_at": d.get_str("decided_at"), "finished_at": d.get_str("finished_at"), "result": d.get_str("result"),
        "job": d.get_str("job"), "params": approvals::params(d),
    })
}

/// 기다리는 요청 + 최근 끝난 것 20개
async fn list(State(st): State<Shared>) -> Json<Value> {
    {
        let _g = transitions();
        let _ = approvals::expire(&st.ws, approvals::now_ms());
    }
    match approvals::list(&st.ws) {
        Ok(all) => {
            let pending: Vec<Value> = all.iter().filter(|d| d.get_str("status") == Some("pending")).map(row).collect();
            let mut recent: Vec<&xita_domain::Doc> =
                all.iter().filter(|d| d.get_str("status") != Some("pending")).collect();
            recent.sort_by(|a, b| b.get_str("updated_at").cmp(&a.get_str("updated_at")));
            let recent: Vec<Value> = recent.into_iter().take(20).map(row).collect();
            Json(json!({"ok": true, "pending": pending, "recent": recent}))
        }
        Err(e) => fail(e.to_string()),
    }
}

#[derive(Deserialize)]
struct DecideReq {
    /// approve | reject
    decision: String,
    #[serde(default)]
    note: Option<String>,
}

/*
 * 변경 전 정책: proposal 문서의 승인·거절은 상태 값만 바꿨고, 그 뒤에 실행되는 일은 없었다.
 * 변경 후 정책: 동작(`action`)이 붙은 요청은 승인하면 데몬이 바로 실행하고 결과(`applied`·`failed`·배포는 `running`)를 남긴다.
 *   거절은 `rejected`. 만료가 지난 요청은 승인할 수 없다.
 * 변경 이유: 결정 #5 — 출시·출시 완료·배포는 소유자 승인 뒤 실행 (소유자 확정 2026-11-02).
 * 영향 범위: `kind: ACTION` proposal 만. 다른 proposal(방향 제안 등)은 이 경로로 오지 않는다(없는 요청 오류).
 *   배포 승인은 같은 맥에서만 받는다 (직접 배포 `/v1/deploy` 와 같은 규칙. 거절은 어디서든).
 *
 * 변경 전 정책: 배포 승인은 같은 맥(loopback)에서 온 요청만 받았다. 다른 기기의 xita 웹 채팅에서 누르면
 *   "deploy can only be approved from this machine" 으로 막혔다.
 * 변경 후 정책: 같은 맥은 늘 받고, 다른 기기는 토큰이 있고 xita 웹이 켜져 있을 때 받는다 (작업 터미널 `/v1/runs` 와 같은 규칙).
 *   직접 배포 시작(`/v1/deploy` POST)은 그대로 같은 맥에서만 — 원격에서는 에이전트가 남긴 요청을 승인하는 길만 열린다.
 * 변경 이유: xita 웹 채팅에서 배포 승인 카드를 눌러도 막혔다 (소유자 요청 2026-11-03). 웹이 켜져 있으면 토큰이 이미 셸 권한이라
 *   배포 승인만 막는 것은 보호가 되지 않는다.
 * 영향 범위: `action: deploy` 요청의 승인. xita 웹을 끄면 다른 기기는 다시 막힌다. 프로덕션 승인 확인창은 웹에 그대로 있다.
 */
async fn decide(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
    Json(b): Json<DecideReq>,
) -> Json<Value> {
    let approve = match b.decision.as_str() {
        "approve" => true,
        "reject" => false,
        _ => return fail("decision must be approve or reject"),
    };
    let _g = transitions();
    if approve
        && !addr.ip().is_loopback()
        && !crate::web::enabled(&st.home)
        && approvals::get(&st.ws, &id).is_ok_and(|d| matches!(d.get_str("action"), Some("deploy" | "store.listing")))
    {
        return fail("xita web is turned off — deploy can only be approved from this machine");
    }
    let d = match approvals::decide(&st.ws, &id, approve, b.note.as_deref()) {
        Ok(d) => d,
        Err(e) => return fail(e.to_string()),
    };
    let d = if approve { apply_once(&st, &id) } else { Ok(d) };
    match d {
        Ok(d) => Json(json!({"ok": true, "approval": row(&d)})),
        Err(e) => fail(e),
    }
}

/// 요청 상태를 바꾸는 일(답·만료·실행)은 한 번에 하나씩 (확인과 쓰기 사이에 다른 쪽이 끼어 상태를 되돌리지 않게).
/// 실행은 짧다: 출시·출시 완료는 파일 쓰기, 배포는 작업을 띄우기만 한다
fn transitions() -> std::sync::MutexGuard<'static, ()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(Default::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 승인된 요청 하나를 실행하고 결과를 남긴다 (호출하는 쪽이 `transitions` 를 잡고 있다)
fn apply_once(st: &Shared, id: &str) -> Result<xita_domain::Doc, String> {
    let d = approvals::get(&st.ws, id).map_err(|e| e.to_string())?;
    if d.get_str("status") != Some("approved") {
        return Ok(d);
    }
    let target = d.get_str("target").unwrap_or_default().to_string();
    let product = d.get_str("product").unwrap_or_default().to_string();
    let done =
        |status: &str, note: &str| approvals::set_status(&st.ws, id, status, Some(note)).map_err(|e| e.to_string());
    match d.get_str("action").unwrap_or_default() {
        "work.ship" => {
            let root = st.ws.root().display().to_string();
            // 승인 뒤 실행도 저널에 남긴다 (바로 출시하는 경로와 같은 규칙: xita_undo 로 되돌릴 수 있어야 한다)
            if let Err(e) = xita_harness::work_tools::journal_ship(&st.ws, &root, &target) {
                return done("failed", &e);
            }
            let v: Value = serde_json::from_str(&xita_ws::calls::xita_ws_approve_change(&root, &target))
                .unwrap_or_else(|_| json!({"ok": false}));
            if v["ok"] == true {
                done("applied", &format!("{target} → SHIPPED"))
            } else {
                done("failed", v["message"].as_str().unwrap_or("approve_change failed"))
            }
        }
        "release.complete" => match xita_domain::records::complete_release(&st.ws, &target) {
            Ok(_) => done("applied", &format!("{target} → RELEASED")),
            Err(e) => done("failed", &e.to_string()),
        },
        "deploy" => {
            let p = approvals::params(&d);
            let o = deploy::Opts {
                track: p["track"].as_str().unwrap_or_default().to_string(),
                notes: p["notes"].as_str().map(str::to_string),
                notes_en: p["notes_en"].as_str().map(str::to_string),
                notes_ja: p["notes_ja"].as_str().map(str::to_string),
                submit: p["submit"].as_bool().unwrap_or(false),
                notes_only: p["notes_only"].as_bool().unwrap_or(false),
                bump: p["bump"].as_bool().unwrap_or(true),
                dry_run: false,
                // 소유자가 승인한 요청이 프로덕션 확인이다
                confirmed: true,
            };
            match deploy::start(st, &product, o, Some(id.to_string())) {
                Ok(_) => approvals::get(&st.ws, id).map_err(|e| e.to_string()),
                Err(e) => done("failed", &e),
            }
        }
        "store.listing" => {
            let p = approvals::params(&d);
            let o = listing::Opts {
                dry_run: p["dry_run"].as_bool().unwrap_or(false),
                no_images: p["no_images"].as_bool().unwrap_or(false),
                // 소유자가 승인한 요청이 확인이다
                confirmed: true,
            };
            match listing::start(st, &product, o, Some(id.to_string())) {
                Ok(_) => approvals::get(&st.ws, id).map_err(|e| e.to_string()),
                Err(e) => done("failed", &e),
            }
        }
        other => done("failed", &format!("unknown action {other}")),
    }
}

/// 만료 처리 + 다른 경로(xita 데스크탑 proposal 버튼, 정책상 자동 승인)로 승인된 요청 실행
pub fn sweep(st: &Shared) {
    let _g = transitions();
    let _ = approvals::expire(&st.ws, approvals::now_ms());
    let Ok(all) = approvals::list(&st.ws) else { return };
    // 배포 작업은 메모리에만 있다: 데몬이 다시 떠서 작업이 없으면 결과를 알 수 없다고 남긴다
    for d in all.iter().filter(|d| d.get_str("status") == Some("running")) {
        if d.get_str("job").is_none_or(|j| deploy::job_json(j).is_none()) {
            let _ = approvals::set_status(
                &st.ws,
                d.id(),
                "failed",
                Some("xitad 가 다시 시작돼 배포 결과를 모릅니다 — Play Console 에서 확인하세요"),
            );
        }
    }
    for d in all.iter().filter(|d| d.get_str("status") == Some("approved")) {
        if let Err(e) = apply_once(st, d.id()) {
            eprintln!("xitad approvals: {}: {e}", d.id());
        }
    }
}

pub fn spawn_loop(st: Shared) {
    tokio::spawn(async move {
        loop {
            sweep(&st);
            tokio::time::sleep(std::time::Duration::from_secs(SWEEP_SECS)).await;
        }
    });
}
