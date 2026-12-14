//! 승인 대기열: 에이전트가 하려는 일 중 소유자 승인이 필요한 것 (도메인맵 결정 #5 정책표).
//!
//! 요청은 `proposals` 문서(xita 데스크탑이 이미 "승인/거절" 버튼으로 다루는 종류)에 `action` 필드를 붙여 남긴다.
//! 상태: `pending` → `approved`(소유자) → `applied`·`failed`(데몬이 실행) / `rejected`(소유자) / `expired`(만료 시간이 지남).
//! 실행은 데몬이 맡는다 (`xita-daemon/src/approvals.rs`). 여기는 만들기·읽기·상태 바꾸기만 한다.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value as Json, json};

use crate::doc::Doc;
use crate::store::{DomainError, Result, Workspace, iso_from_millis, now_iso, uniq_suffix};

/// 승인 정책표에 적을 수 있는 동작
/// - `work.ship`: 할 일을 출시(SHIPPED)로
/// - `release.complete`: 출시 계획을 출시 완료(RELEASED)로
/// - `deploy`: 빌드·스토어 업로드
/// - `store.listing`: 스토어 등록정보(문구·이미지) 업로드
///
/// 홍보 게시·삭제·외부 전송은 아직 그런 도구가 없다. 도구를 만들면 여기에 동작을 더하고 기본 승인 목록에 넣는다.
pub const ACTIONS: &[&str] = &["work.ship", "release.complete", "deploy", "store.listing"];

/// `proposals` 문서 중 이 대기열이 만든 것 (`kind`)
pub const KIND: &str = "ACTION";

/// 정책표: 승인이 필요한 동작과 만료 시간. 나머지 기록은 바로 쓰고 `xita_undo` 로 되돌린다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub require: Vec<String>,
    pub expire_hours: u64,
}

/*
 * 변경 전 정책: 기본 정책표는 출시·출시 완료·배포를 모두 소유자 승인으로 두었고, 프로덕션 배포는 정책표와 상관없이 늘 승인을 받았다.
 * 변경 후 정책: 기본 정책표는 비어 있다 — 모든 동작을 바로 실행한다(되돌리기는 xita_undo). 승인은 config `[approval] require` 에
 *   적은 동작만 받는다. 프로덕션 배포의 고정 승인도 없앴다.
 * 변경 이유: xita 는 1인 개발자 도구다. 요청자가 개발자이자 소유자라 승인 절차가 필요 없다 (소유자 2026-11-04).
 * 영향 범위: 에이전트의 출시(work.ship)·출시 완료·배포 요청. 정책표에 적은 동작과 이미 쌓인 승인 요청은 전처럼 처리한다.
 */
impl Default for Policy {
    fn default() -> Self {
        Self { require: vec![], expire_hours: 24 }
    }
}

impl Policy {
    pub fn needs(&self, action: &str) -> bool {
        self.require.iter().any(|a| a == action)
    }
}

pub struct Request<'a> {
    pub action: &'a str,
    pub product: &'a str,
    /// 동작 대상 (할 일·출시 id, 배포면 제품 id)
    pub target: &'a str,
    /// 한 줄 요약 (화면 제목)
    pub title: &'a str,
    /// 승인 화면에 보일 자세한 내용
    pub detail: &'a str,
    /// 에이전트가 적은 이유
    pub reason: Option<&'a str>,
    /// 실행에 필요한 값 (배포 트랙·노트 등)
    pub params: Json,
    /// 요청한 세션
    pub session: Option<&'a str>,
    /// 소유자가 대화에서 직접 시킨 일 (하네스가 메시지와 대조했다). 프로덕션 배포도 승인 없이 실행
    pub owner_ordered: bool,
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub(crate) fn is_action(d: &Doc) -> bool {
    d.get_str("kind") == Some(KIND) && d.get_str("action").is_some()
}

/*
 * 변경 전 정책: 에이전트가 승인이 필요한 일(SHIPPED)을 하려 하면 오류만 돌려줬다. 승인을 요청하고 기다릴 곳이 없었다.
 * 변경 후 정책: 정책표에서 승인이 필요한 동작은 `proposals` 에 `pending` 요청으로 남긴다(만료 시간 포함).
 *   정책표에 없는 동작은 바로 `approved` 로 남겨 데몬이 곧 실행한다(`auto_approved`). 같은 동작·대상의 `pending`·`approved`
 *   요청이 이미 있으면(값까지 같을 때) 새로 만들지 않고 그것을 돌려준다. (2026-11-04: 기본 정책표는 비어 있고 프로덕션 고정 승인도 없앴다 — Policy::default)
 * 변경 이유: 결정 #5 (소유자 확정 2026-11-02) — 기록은 자동 + 되돌리기, 출시·출시 완료·배포는 승인.
 * 영향 범위: workspace `proposals/` 문서와 events.jsonl (`APPROVAL_REQUESTED`). 기존 proposal 문서(kind DIRECTION 등)는 건드리지 않는다.
 * 2026-11-04: `owner_ordered`(소유자가 대화에서 직접 시켰고 하네스가 메시지와 대조함)면 프로덕션 배포라도 승인 없이 `approved` 로 남긴다.
 */
pub fn request(ws: &Workspace, policy: &Policy, r: Request<'_>) -> Result<Doc> {
    if !ACTIONS.contains(&r.action) {
        return Err(DomainError::Invalid(format!("unknown action {}", r.action)));
    }
    // 같은 동작·대상·값의 열린 요청이 있으면 그것 (값이 다르면 — 다른 트랙 배포 등 — 새 요청)
    if let Some(open) = list(ws)?.into_iter().find(|d| {
        d.get_str("action") == Some(r.action)
            && d.get_str("target") == Some(r.target)
            && params(d) == r.params
            && matches!(d.get_str("status"), Some("pending" | "approved"))
    }) {
        return Ok(open);
    }
    // 정책표에 적은 동작만 승인 (소유자가 대화에서 직접 시킨 것은 빼고)
    let needs = !r.owner_ordered && policy.needs(r.action);
    // 할 일에 묶인 요청은 `<할 일 id>-…` 라서 xita 데스크탑 할 일 화면의 제안 목록에도 보인다
    let prefix = if r.action == "work.ship" { r.target } else { r.product };
    let id = format!("{prefix}-op-{}", uniq_suffix());
    let expires = now_ms() + policy.expire_hours * 3_600_000;
    let mut d = Doc::default();
    d.set("product", r.product);
    d.set("name", r.title);
    d.set("kind", KIND);
    d.set("severity", if matches!(r.action, "deploy" | "store.listing") { "high" } else { "medium" });
    d.set("proposal", r.detail);
    d.set("reason", r.reason.map(str::trim).unwrap_or_default());
    d.set("status", if needs { "pending" } else { "approved" });
    d.set("action", r.action);
    d.set("target", r.target);
    d.set("params", r.params.to_string());
    d.set("source", "xita-cli");
    if let Some(s) = r.session {
        d.set("session", s);
    }
    if needs {
        d.set("expires_at", iso_from_millis(expires));
        d.set("expires_ms", expires);
    } else {
        d.set("auto_approved", true);
        d.set("decided_at", now_iso());
    }
    d.body = format!("# {}\n\n{}\n", r.title, r.detail);
    let doc = ws.upsert("proposal", &id, d)?;
    ws.record_event(
        if needs { "APPROVAL_REQUESTED" } else { "APPROVAL_AUTO" },
        Some(r.product),
        (r.action == "work.ship").then_some(r.target),
        &format!("승인 요청: {}", r.title),
        Some(r.action),
    )?;
    Ok(doc)
}

/// 이 대기열이 만든 요청 전부 (오래된 것부터)
pub fn list(ws: &Workspace) -> Result<Vec<Doc>> {
    let mut v: Vec<Doc> = ws.list("proposal")?.into_iter().filter(is_action).collect();
    v.sort_by(|a, b| a.get_str("created_at").cmp(&b.get_str("created_at")));
    Ok(v)
}

pub fn get(ws: &Workspace, id: &str) -> Result<Doc> {
    ws.read("proposal", id)?.filter(is_action).ok_or_else(|| DomainError::NotFound("proposal", id.into()))
}

/// 실행에 넘길 값. 문자열 JSON(이 모듈이 쓰는 모양)이나, 다른 경로가 YAML 객체로 쓴 것도 읽는다
pub fn params(d: &Doc) -> Json {
    match d.meta.get("params") {
        Some(serde_yaml_ng::Value::String(p)) => serde_json::from_str(p).unwrap_or_else(|_| json!({})),
        Some(v @ serde_yaml_ng::Value::Mapping(_)) => serde_json::to_value(v).unwrap_or_else(|_| json!({})),
        _ => json!({}),
    }
}

/// 만료 시간이 지난 `pending` 요청을 `expired` 로. 바꾼 id 들
pub fn expire(ws: &Workspace, now: u64) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for d in list(ws)? {
        let due = d.get_u64("expires_ms").is_some_and(|t| t <= now);
        if d.get_str("status") == Some("pending") && due {
            let id = d.id().to_string();
            set_status(ws, &id, "expired", None)?;
            out.push(id);
        }
    }
    Ok(out)
}

/// 소유자의 답. `pending` 만 바꿀 수 있다 (만료가 지났으면 먼저 `expired` 로 바꾸고 거부).
pub fn decide(ws: &Workspace, id: &str, approve: bool, note: Option<&str>) -> Result<Doc> {
    let d = get(ws, id)?;
    if d.get_str("status") == Some("pending") && d.get_u64("expires_ms").is_some_and(|t| t <= now_ms()) {
        set_status(ws, id, "expired", None)?;
        return Err(DomainError::Invalid(format!("{id} expired; ask again")));
    }
    if d.get_str("status") != Some("pending") {
        return Err(DomainError::Invalid(format!("{id} is {}, not pending", d.get_str("status").unwrap_or("unknown"))));
    }
    set_status(ws, id, if approve { "approved" } else { "rejected" }, note)
}

/// 상태와 결과 메모를 남긴다 (`applied`·`failed` 는 데몬이 실행 뒤에)
pub fn set_status(ws: &Workspace, id: &str, status: &str, note: Option<&str>) -> Result<Doc> {
    let mut d = get(ws, id)?;
    let product = d.get_str("product").map(str::to_string);
    let title = d.get_str("name").unwrap_or(id).to_string();
    d.set("status", status);
    let stamp = if matches!(status, "approved" | "rejected") { "decided_at" } else { "finished_at" };
    d.set(stamp, now_iso());
    if let Some(n) = note.map(str::trim).filter(|n| !n.is_empty()) {
        d.set("result", n);
    }
    let doc = ws.upsert("proposal", id, d)?;
    let event = match status {
        "approved" => "APPROVAL_APPROVED",
        "rejected" => "APPROVAL_REJECTED",
        "expired" => "APPROVAL_EXPIRED",
        "applied" => "APPROVAL_APPLIED",
        "running" => "APPROVAL_RUNNING",
        _ => "APPROVAL_FAILED",
    };
    ws.record_event(event, product.as_deref(), None, &format!("{title}: {status}"), note)?;
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::tmp_ws;

    fn req<'a>(action: &'a str, target: &'a str) -> Request<'a> {
        Request {
            action,
            product: "novel",
            target,
            title: "Ship it",
            detail: "move to SHIPPED",
            reason: Some("tests pass"),
            params: json!({"track": "internal"}),
            session: Some("s-1"),
            owner_ordered: false,
        }
    }

    #[test]
    fn requests_wait_expire_and_are_decided_once() {
        let ws = tmp_ws();
        // 기본은 승인 없음 (1인 개발자). 승인을 켠 정책표로 기다림·만료·답을 본다
        assert!(Policy::default().require.is_empty());
        let p = Policy { require: ACTIONS.iter().map(|a| a.to_string()).collect(), expire_hours: 24 };
        let a = request(&ws, &p, req("work.ship", "dark-mode")).unwrap();
        assert_eq!(a.get_str("status"), Some("pending"));
        assert!(a.id().starts_with("dark-mode-op-"), "shows under the work item in xita desktop");
        // 같은 대상의 열린 요청은 다시 만들지 않는다
        assert_eq!(request(&ws, &p, req("work.ship", "dark-mode")).unwrap().id(), a.id());
        assert_eq!(params(&a)["track"], "internal");

        let b = request(&ws, &p, req("deploy", "novel")).unwrap();
        assert!(expire(&ws, now_ms()).unwrap().is_empty());
        assert_eq!(expire(&ws, now_ms() + 25 * 3_600_000).unwrap().len(), 2);
        assert!(decide(&ws, b.id(), true, None).is_err(), "expired requests cannot be approved");

        let c = request(&ws, &p, req("release.complete", "novel-v2")).unwrap();
        assert_eq!(decide(&ws, c.id(), false, Some("not yet")).unwrap().get_str("status"), Some("rejected"));
        assert!(decide(&ws, c.id(), true, None).is_err(), "answered once");
        assert!(request(&ws, &p, req("promo.post", "x")).is_err());

        // 정책표에 없는 동작은 바로 approved (데몬이 실행)
        let auto = Policy { require: vec![], expire_hours: 24 };
        let d = request(&ws, &auto, req("deploy", "other")).unwrap();
        assert_eq!(d.get_str("status"), Some("approved"));
        assert!(d.get_u64("expires_ms").is_none());
        let mut prod = req("deploy", "third");
        prod.params = json!({"track": "production"});
        assert_eq!(
            request(&ws, &auto, prod).unwrap().get_str("status"),
            Some("approved"),
            "production too runs without approval unless the policy lists deploy"
        );
        // 값이 다르면 새 요청
        let mut beta = req("work.ship", "dark-mode");
        beta.params = json!({"x": 1});
        assert_ne!(request(&ws, &p, beta).unwrap().id(), a.id());
    }
}
