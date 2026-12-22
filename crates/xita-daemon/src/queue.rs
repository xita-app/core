//! 세션 대기열 — 도는 턴이 있을 때 보낸 말을 데몬이 들고 있다가, 턴이 정상 종료하면 순서대로 띄운다.
//!
//! - `POST /v1/sessions/{id}/turn` 은 도는 턴이 있으면 거절(409)하지 않고 대기열에 넣고 `202 {queued, id, position}` 로 답한다.
//! - 턴이 **정상 종료**하면 [`drain`] 이 바로 다음 대기열 턴을 띄운다(연쇄). 화면이 숨거나 닫혀도 진행된다.
//! - 턴이 **취소·오류**로 끝나면 남은 대기열은 멈춘다(`held`) — 보내지 않고 알리기만 한다. `continue` 로 풀거나 `clear` 로 비운다.
//! - 상태는 `queue` 지켜보기 이벤트와 `GET /v1/sessions/{id}` 에 `{queue: [{id, input, images}], held}` 로 보인다.
//! - 대기열은 세션 폴더 `queue.json` 에도 남는다 — 데몬이 재시작하면 다시 읽어 이어서 돈다. 도는 중이던 턴이 데몬 안 턴이라
//!   재시작과 함께 끊겼으면 멈춘 상태로 되살린다(`held`, 사람이 '계속'). 살아 있는 워커 턴이면 그 턴이 끝날 때 이어진다.
//! - 대기열에 넣을 때 함께 온 모델 선택·터미널 환경([`Pick`])은 그 말이 돌 때 적용된다 — 보통 턴과 같다.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use axum::extract::{ConnectInfo, Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use xita_harness::kit::TerminalEnv;

use crate::{Choice, Live, Shared};

/// 한 세션에 쌓아 둘 수 있는 말 수
const MAX_QUEUE: usize = 32;
/// 세션 폴더에 두는 대기열 파일
const FILE: &str = "queue.json";

pub(crate) struct Queued {
    pub id: u64,
    pub input: String,
    pub images: Vec<xita_llm::Image>,
    /// 넣을 때 함께 온 선택 (없으면 세션의 현재 선택·환경으로 돈다)
    pub pick: Option<Pick>,
}

/// 대기열에 넣을 때 함께 온 요청의 나머지 — 이 말이 돌 때 세션의 모델을 바꾸고 터미널 환경을 넣는다
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Pick {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub terminal: TerminalEnv,
}

/* 대기열을 데몬이 가진다 (새, 2026-12-21)
 * 변경 전 정책: 대기열은 웹 페이지 메모리에만 있었다. 데몬은 도는 턴이 있으면 새 턴을 409 로 거절했고, 화면이 턴 끝 이벤트를
 *   받아야 다음 말을 보냈다. 탭이 숨거나 다른 메뉴로 가면 채팅 화면이 끝을 못 보고, 돌아올 때야 대기열이 실행됐다.
 * 변경 후 정책: 도는 턴이 있을 때 보낸 말을 데몬 대기열에 넣는다(202). 턴이 정상 종료하면 데몬이 순서대로 다음 턴을 띄운다.
 *   취소·오류로 끝나면 대기열을 멈추고(held) 알린다 — `continue` 전에는 보내지 않는다. 요청에 든 모델 선택·터미널 환경은
 *   그 말이 돌 때 적용된다. 대기열은 세션 폴더 `queue.json` 에 남아 데몬이 재시작해도 살아 있다(보강, 같은 날).
 *   멈춘 워커가 세션 flock 을 쥐고 있어 진행이 안 되는 상태(데몬이 아는 도는 턴이 없음)는 전처럼 409 로 거절한다.
 * 변경 이유: 페이지가 숨어도 작업이 끝나면 자동으로 다음 메시지가 실행되게 (소유자 2026-12-21).
 * 영향 범위: `POST /v1/sessions/{id}/turn` 의 바쁜 때 응답(409 → 202), 새 `POST /v1/sessions/{id}/queue`, `queue` 지켜보기 이벤트,
 *   `GET /v1/sessions/{id}` 의 `queue`·`held` 필드, 세션 폴더의 `queue.json`. 대기열이 비어 있으면 모든 동작이 전과 같다. */

pub(crate) struct QueueState {
    pub items: VecDeque<Queued>,
    /// 대기열이 멈춰 있다 — 앞 턴이 취소·오류로 끝났거나 데몬 재시작으로 끊겼다. `continue` 전에는 보내지 않는다
    pub held: bool,
    seq: u64,
    /// 저장 위치 — 데몬 홈과 이 세션의 id (handoff 로 바뀐다, [`rekey`])
    home: PathBuf,
    sid: String,
}

#[derive(Serialize, Deserialize)]
struct SavedItem {
    id: u64,
    input: String,
    #[serde(default)]
    images: Vec<xita_llm::Image>,
    #[serde(default)]
    pick: Option<Pick>,
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    queue: Vec<SavedItem>,
    #[serde(default)]
    held: bool,
    /// 저장할 때 턴이 도는 중이었다 — 데몬이 재시작한 뒤 이 값이 참이고 살아 있는 워커가 없으면 그 턴은 재시작으로 끊긴 것
    #[serde(default)]
    running: bool,
    #[serde(default)]
    seq: u64,
}

fn file(home: &Path, sid: &str) -> PathBuf {
    home.join("sessions").join(sid).join(FILE)
}

fn worker_alive(home: &Path, sid: &str) -> bool {
    crate::worker::live_registrations(home).iter().any(|e| e.sid == sid)
}

/// 세션을 열 때 대기열 파일을 읽는다. 없으면 빈 대기열. 읽지 못하면 빈 것으로 두고 파일은 지우지 않는다.
/// 저장 때 도는 중이던 턴이 살아 있는 워커가 아니면(데몬 안 턴) 재시작으로 끊긴 것이라 멈춘 상태로 되살린다
pub(crate) fn load(home: &Path, sid: &str) -> QueueState {
    let saved = std::fs::read(file(home, sid)).ok().and_then(|b| serde_json::from_slice::<Saved>(&b).ok());
    let Some(saved) = saved else {
        return QueueState {
            items: VecDeque::new(),
            held: false,
            seq: 0,
            home: home.to_path_buf(),
            sid: sid.to_string(),
        };
    };
    let interrupted = saved.running && !worker_alive(home, sid);
    QueueState {
        items: saved
            .queue
            .into_iter()
            .map(|m| Queued { id: m.id, input: m.input, images: m.images, pick: m.pick })
            .collect(),
        held: saved.held || interrupted,
        seq: saved.seq,
        home: home.to_path_buf(),
        sid: sid.to_string(),
    }
}

/// 대기열을 세션 폴더에 남긴다 — 비어 있고 멈춰 있지 않으면 파일을 지운다. 못 써도 진행은 막지 않는다(데몬이 살아 있는 동안은 메모리가 맞다)
pub(crate) fn persist(live: &Live) {
    let q = live.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let path = file(&q.home, &q.sid);
    if q.items.is_empty() && !q.held {
        let _ = std::fs::remove_file(path);
        return;
    }
    let saved = Saved {
        queue: q
            .items
            .iter()
            .map(|m| SavedItem { id: m.id, input: m.input.clone(), images: m.images.clone(), pick: m.pick.clone() })
            .collect(),
        held: q.held,
        running: turn_tracked(live),
        seq: q.seq,
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_vec_pretty(&saved) {
        let _ = xita_domain::store::atomic_write(&path, &String::from_utf8_lossy(&text));
    }
}

/// 세션 id 가 바뀌었다(handoff) — 옛 폴더의 파일을 지우고 새 폴더에 다시 남긴다
pub(crate) fn rekey(live: &Live, to: &str) {
    {
        let mut q = live.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = std::fs::remove_file(file(&q.home, &q.sid));
        q.sid = to.to_string();
    }
    persist(live);
}

/// 세션을 열었을 때 남은 대기열이 멈춰 있지 않으면 이어서 돈다
pub(crate) fn resume(st: Shared, live: std::sync::Arc<Live>) {
    let q = live.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let go = !q.items.is_empty() && !q.held;
    drop(q);
    if go {
        tokio::spawn(drain(st, live));
    }
}

/// 이 세션에 데몬이 아는 도는 턴이 있나 (in-daemon 턴의 취소 손잡이 또는 워커 손잡이)
pub(crate) fn turn_tracked(live: &Live) -> bool {
    live.cancel.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some()
        || live.worker.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some()
}

/// 지켜보는 화면에 보내는 대기열 상태
pub(crate) fn snapshot(live: &Live) -> Value {
    let q = live.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    json!({
        "queue": q.items.iter().map(|m| json!({"id": m.id, "input": m.input.chars().take(400).collect::<String>(), "images": m.images.len()})).collect::<Vec<_>>(),
        "held": q.held,
    })
}

/// 지켜보는 화면에 대기열 상태를 보낸다 — 비어 있어도 보낸다: 마지막 말이 꺼내져 비게 되는 순간에 화면이 카드를 지워야 한다
pub(crate) fn announce(live: &Live) {
    let _ = live.watch.send(("queue".into(), snapshot(live).to_string()));
}

/// 대기열에 넣는다. 돌려주는 것은 (대기열 id, 몇 번째)
pub(crate) fn push(
    live: &Live,
    input: String,
    images: Vec<xita_llm::Image>,
    pick: Option<Pick>,
) -> Result<(u64, usize), String> {
    let mut q = live.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if q.items.len() >= MAX_QUEUE {
        return Err(format!("대기열은 한 세션에 {MAX_QUEUE}개까지입니다 — 끝나거나 비워진 뒤 보내 주세요"));
    }
    q.seq += 1;
    let id = q.seq;
    q.items.push_back(Queued { id, input, images, pick });
    let pos = q.items.len();
    drop(q);
    persist(live);
    announce(live);
    Ok((id, pos))
}

/// 멈춤 상태를 바꾼다(멈춤 풀기·멈추기)하고 남긴다·알린다
pub(crate) fn set_held(live: &Live, held: bool) {
    live.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner).held = held;
    persist(live);
    announce(live);
}

/// 턴 끝에 부른다 — 정상 종료면 멈춤 없이 그대로, 취소·오류면 멈춘다
pub(crate) fn on_turn_end(live: &Live, ok: bool) {
    let q = live.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (left, held) = (q.items.len(), q.held);
    drop(q);
    if left == 0 {
        return;
    }
    if !ok && !held {
        set_held(live, true);
    }
}

/// 비어 있지 않고 멈춰 있지 않으면 다음 말을 띄운다. 러너 잠금을 잡은 때만 꺼낸다 — 다른 요청이 먼저 턴을 시작했으면
/// 그 턴이 끝날 때 다시 온다. 정상 종료면 계속 이어 간다.
pub(crate) async fn drain(st: Shared, live: std::sync::Arc<Live>) {
    loop {
        let (mut guard, m) = {
            let mut q = live.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if q.held || q.items.is_empty() {
                return;
            }
            let Ok(guard) = live.runner.clone().try_lock_owned() else { return };
            let Some(m) = q.items.pop_front() else { return };
            drop(q);
            announce(&live);
            (guard, m)
        };
        // 넣을 때 함께 온 모델 선택·터미널 환경을 이 턴에 적용한다 (보통 턴과 같다). 선택이 쓸 수 없는 것이면
        // (없는 모델·추론) 세션의 현재 선택으로 돈다 — 보낸 사람의 뜻을 살릴 수 없을 때 턴 자체를 막지는 않는다
        if let Some(p) = &m.pick {
            if p.provider.is_some() || p.model.is_some() || p.effort.is_some() {
                let c = Choice {
                    provider: p.provider.clone().or_else(|| Some(guard.sel.provider.clone())),
                    model: p.model.clone().or_else(|| p.provider.is_none().then(|| guard.sel.model.clone())),
                    effort: p.effort.clone().or_else(|| guard.sel.effort.map(|e| e.as_str().to_string())),
                };
                if let Ok((_, sel)) = crate::choose(&st.home, &c) {
                    let _ = guard.switch(sel);
                }
            }
            if !p.terminal.is_empty() {
                guard.approvals.set_client_env(p.terminal.clone());
            }
        }
        // 대기열 턴에는 응답 스트림이 없다 — origin 을 비워 모든 화면이 지켜보기로 그리게 한다
        let (_, handle) = crate::start_turn_auto(st.clone(), live.clone(), guard, m.input, m.images, None, None);
        let Ok(end) = handle.await else { return };
        on_turn_end(&live, end.ok);
        announce(&live);
        if !end.ok {
            return;
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct QueueReq {
    /// continue (멈춤 풀기) · clear (모두 비우기) · remove (하나 빼기)
    action: String,
    #[serde(default)]
    id: Option<u64>,
}

pub(crate) async fn queue_req(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    UrlPath(id): UrlPath<String>,
    axum::Json(body): axum::Json<QueueReq>,
) -> Result<axum::response::Response, (StatusCode, axum::Json<Value>)> {
    let (_, live) = st.live(Some(&id), &Choice::default(), addr.ip().is_loopback())?;
    let err = |m: &str| crate::err(StatusCode::BAD_REQUEST, m);
    match body.action.as_str() {
        "continue" => {
            set_held(&live, false);
            tokio::spawn(drain(st.clone(), live.clone()));
        }
        "clear" => {
            {
                let mut q = live.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                q.items.clear();
                q.held = false;
            }
            persist(&live);
            announce(&live);
        }
        "remove" => {
            let Some(qid) = body.id else { return Err(err("id 가 필요합니다")) };
            {
                let mut q = live.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(i) = q.items.iter().position(|m| m.id == qid) else {
                    return Err(err("대기열에 없는 말입니다"));
                };
                q.items.remove(i);
                if q.items.is_empty() {
                    q.held = false;
                }
            }
            persist(&live);
            announce(&live);
        }
        other => return Err(err(&format!("알 수 없는 동작입니다: {other}"))),
    }
    let v = snapshot(&live);
    Ok((StatusCode::OK, axum::Json(json!({"ok": true, "queue": v["queue"], "held": v["held"]}))).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 파일에 남긴 것을 다시 읽으면 같은 대기열이 되고, 도는 중이었다고 적힌 것은 살아 있는 워커가 없으면 멈춤으로 되살아난다
    #[test]
    fn saved_queue_round_trips_and_an_interrupted_turn_comes_back_held() {
        let root = std::env::temp_dir().join(format!("xita-queue-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sid = "s1";
        std::fs::create_dir_all(root.join("sessions").join(sid)).unwrap();
        let fresh = load(&root, sid);
        assert!(fresh.items.is_empty() && !fresh.held, "파일이 없으면 빈 대기열");

        let saved = Saved {
            queue: vec![SavedItem {
                id: 1,
                input: "둘째".into(),
                images: vec![],
                pick: Some(Pick {
                    provider: None,
                    model: None,
                    effort: Some("low".into()),
                    terminal: TerminalEnv::new(),
                }),
            }],
            held: false,
            running: true,
            seq: 1,
        };
        std::fs::write(file(&root, sid), serde_json::to_vec(&saved).unwrap()).unwrap();
        let back = load(&root, sid);
        assert_eq!(back.items.len(), 1);
        assert_eq!((back.items[0].id, back.items[0].input.as_str()), (1, "둘째"));
        assert_eq!(
            back.items[0].pick.as_ref().and_then(|p| p.effort.as_deref()),
            Some("low"),
            "넣을 때 온 선택도 남는다"
        );
        assert!(back.held, "도는 중이던 턴이 데몬 안 턴이면 재시작으로 끊긴 것 — 멈춤으로 되살린다");

        let mut idle = saved;
        idle.running = false;
        std::fs::write(file(&root, sid), serde_json::to_vec(&idle).unwrap()).unwrap();
        assert!(!load(&root, sid).held, "쉬던 세션에 남은 대기열은 멈추지 않는다");
        let _ = std::fs::remove_dir_all(&root);
    }
}
