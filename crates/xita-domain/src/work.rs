//! 작업 항목(change)·마일스톤. TS `domain.ts` · `ops.ts` 의 규칙을 그대로 따른다.

use serde_json::{Value as Json, json};
use serde_yaml_ng::Value;

use crate::doc::Doc;
use crate::journal::Op;
use crate::store::{DomainError, Result, Workspace, slugify, uniq_suffix};

/// 상태 전이표 (TS `ALLOWED`, Rust 구 `lifecycle.rs` 와 같은 표)
pub fn allowed(from: &str) -> &'static [&'static str] {
    match from.to_ascii_uppercase().as_str() {
        "IDEA" => &["PLAN", "BUILD", "PAUSED", "CANCELLED"],
        "PLAN" => &["BUILD", "REVIEW", "SHIP_READY", "PAUSED", "CANCELLED"],
        "BUILD" => &["PLAN", "REVIEW", "SHIP_READY", "PAUSED", "CANCELLED"],
        "REVIEW" => &["BUILD", "SHIP_READY", "PAUSED", "CANCELLED"],
        "SHIP_READY" => &["SHIPPED", "BUILD", "PAUSED", "CANCELLED"],
        "PAUSED" => &["PLAN", "BUILD", "CANCELLED"],
        _ => &[],
    }
}

fn stage(status: &str) -> Option<&'static str> {
    Some(match status {
        "IDEA" => "idea",
        "PLAN" => "plan",
        "BUILD" | "REVIEW" => "build",
        "SHIP_READY" | "SHIPPED" => "ship",
        _ => return None,
    })
}

/// 사람이 승인해야 하는 상태 (출시). 에이전트는 이 상태로 직접 옮기지 않는다.
pub const NEEDS_APPROVAL: &[&str] = &["SHIPPED"];

const NOTE_HEAD: &str = "\n## 메모\n\n";

/// 본문의 `## 메모` 구역을 바꾸거나 더한다 (TS `setChangeNote`)
pub fn set_note(body: &str, note: &str) -> String {
    let text = note.trim();
    if let Some(start) = body.find(NOTE_HEAD) {
        let after = start + NOTE_HEAD.len();
        let end = body[after..].find("\n## ").map_or(body.len(), |i| after + i);
        let mut out = body[..start].to_string();
        if !text.is_empty() {
            out.push_str(&format!("{NOTE_HEAD}{text}\n"));
        }
        out.push_str(&body[end..]);
        return if text.is_empty() { format!("{}\n", out.trim_end()) } else { out };
    }
    if text.is_empty() { body.to_string() } else { format!("{}\n\n## 메모\n\n{text}\n", body.trim_end()) }
}

pub fn note(body: &str) -> String {
    let Some(start) = body.find(NOTE_HEAD) else { return String::new() };
    let after = start + NOTE_HEAD.len();
    let end = body[after..].find("\n## ").map_or(body.len(), |i| after + i);
    body[after..end].trim().to_string()
}

pub struct Written {
    pub doc: Doc,
    pub op: Op,
}

fn require_product(ws: &Workspace, product: &str) -> Result<Doc> {
    ws.read("product", product)?.ok_or_else(|| DomainError::NotFound("product", product.into()))
}

pub struct NewChange<'a> {
    pub product: &'a str,
    pub title: &'a str,
    /// IDEA(기본) | PLAN | BUILD
    pub status: Option<&'a str>,
    pub priority: Option<&'a str>,
    pub note: Option<&'a str>,
    pub milestone: Option<&'a str>,
    /// 출처: owner(사용자가 처리할 것) | agent(에이전트 작업 기록). 없으면 owner.
    /// 할일 목록은 agent 를 기본으로 숨긴다 — 사용자가 매일 수많은 앱을 일일이 볼 수 없게 (2026-11-27).
    pub origin: Option<&'a str>,
}

pub fn create_change(ws: &Workspace, c: NewChange<'_>) -> Result<Written> {
    require_product(ws, c.product)?;
    let title = c.title.trim();
    if title.is_empty() {
        return Err(DomainError::Invalid("title is empty".into()));
    }
    let status = c.status.unwrap_or("IDEA").to_ascii_uppercase();
    if !["IDEA", "PLAN", "BUILD"].contains(&status.as_str()) {
        return Err(DomainError::Invalid(format!("new work starts as IDEA, PLAN or BUILD (got {status})")));
    }
    if let Some(m) = c.milestone
        && ws.read("milestone", m)?.is_none()
    {
        return Err(DomainError::NotFound("milestone", m.into()));
    }
    let mut id = slugify(title);
    if id == "item" || ws.read("change", &id)?.is_some() {
        id = format!("{}-{}-{}", c.product, if id == "item" { "c" } else { id.as_str() }, uniq_suffix());
    }
    let mut d = Doc::default();
    d.set("id", id.as_str());
    d.set("type", "change");
    d.set("product", c.product);
    d.set("name", title);
    d.set("status", status.as_str());
    d.set("stage", stage(&status).unwrap_or("idea"));
    d.set("priority", c.priority.unwrap_or("normal").to_ascii_lowercase());
    d.set("origin", c.origin.unwrap_or("owner"));
    if let Some(m) = c.milestone {
        d.set("milestone_id", m);
    }
    d.body = format!("# {title}\n");
    if let Some(n) = c.note {
        d.body = set_note(&d.body, n);
    }
    let op = ws.journal("change", &id, &format!("할 일 추가: {title}"))?;
    let doc = ws.upsert("change", &id, d)?;
    ws.record_event("CHANGE_CREATED", Some(c.product), Some(&id), &format!("할 일 추가: {title}"), Some(&status))?;
    Ok(Written { doc, op })
}

pub fn move_change(ws: &Workspace, id: &str, to: &str, note_text: Option<&str>) -> Result<Written> {
    let mut d = ws.read("change", id)?.ok_or_else(|| DomainError::NotFound("change", id.into()))?;
    let from = d.get_str("status").unwrap_or("IDEA").to_ascii_uppercase();
    let to = to.to_ascii_uppercase();
    if from == to {
        return Err(DomainError::Invalid(format!("{id} is already {to}")));
    }
    if NEEDS_APPROVAL.contains(&to.as_str()) {
        return Err(DomainError::Invalid(format!(
            "{to} needs the owner's approval (release). Ask the owner to approve it in the console; do not retry."
        )));
    }
    if !allowed(&from).contains(&to.as_str()) {
        return Err(DomainError::Invalid(format!(
            "cannot move {from} → {to}; allowed from {from}: {}",
            allowed(&from).join(", ")
        )));
    }
    let name = d.get_str("name").unwrap_or(id).to_string();
    d.set("status", to.as_str());
    if let Some(s) = stage(&to) {
        d.set("stage", s);
    }
    if let Some(n) = note_text.filter(|n| !n.trim().is_empty()) {
        d.set("last_note", n.trim());
    }
    let product = d.get_str("product").map(str::to_string);
    let op = ws.journal("change", id, &format!("상태 이동 {from}→{to}: {name}"))?;
    let doc = ws.upsert("change", id, d)?;
    ws.record_event("CHANGE_MOVED", product.as_deref(), Some(id), &format!("{name}: {from} → {to}"), note_text)?;
    Ok(Written { doc, op })
}

pub struct ChangeEdit<'a> {
    pub title: Option<&'a str>,
    pub priority: Option<&'a str>,
    pub note: Option<&'a str>,
    pub milestone: Option<&'a str>,
    /// 마지막 상태 이동 사유 (frontmatter `last_note`). 빈 문자열은 지운다
    pub last_note: Option<&'a str>,
    /// 작업 시작 기준 커밋 (`run_base_commit`). 빈 문자열은 지운다
    pub base_commit: Option<&'a str>,
    /// 이어 둔 xita 세션 (`agent_session`). 빈 문자열은 연결을 끊는다
    pub agent_session: Option<&'a str>,
    /// 확인 필요 신호 (`run_attention`: failed·unfinished). 빈 문자열은 지운다
    pub run_attention: Option<&'a str>,
}

pub fn edit_change(ws: &Workspace, id: &str, e: ChangeEdit<'_>) -> Result<Written> {
    let mut d = ws.read("change", id)?.ok_or_else(|| DomainError::NotFound("change", id.into()))?;
    let mut what = Vec::new();
    if let Some(t) = e.title.map(str::trim).filter(|t| !t.is_empty()) {
        d.set("name", t);
        d.body = match d.body.find("# ") {
            Some(0) => {
                let end = d.body.find('\n').unwrap_or(d.body.len());
                format!("# {t}{}", &d.body[end..])
            }
            _ => format!("# {t}\n\n{}", d.body),
        };
        what.push("제목");
    }
    if let Some(p) = e.priority {
        d.set("priority", p.to_ascii_lowercase());
        what.push("우선순위");
    }
    if let Some(m) = e.milestone {
        if m.is_empty() {
            d.meta.remove("milestone_id");
        } else {
            if ws.read("milestone", m)?.is_none() {
                return Err(DomainError::NotFound("milestone", m.into()));
            }
            d.set("milestone_id", m);
        }
        what.push("마일스톤");
    }
    if let Some(n) = e.note {
        d.body = set_note(&d.body, n);
        what.push("메모");
    }
    /* 이동 사유·기준 커밋도 고칠 수 있게 한다 (새)
     * 변경 전 정책: `last_note` 는 상태 이동(move_change)만 썼고, `run_base_commit` 은 작업 시작 때 한 번 적힌 뒤
     *   아무 도구로도 못 고쳤다. 잘못된 이동 사유를 정정하려면 다른 상태로 왕복해야 했고, 잘못된 기준 커밋은
     *   리뷰 diff 기준이라 계속 틀어진 채 남았다.
     * 변경 후 정책: edit_change 가 두 필드를 받는다. 빈 문자열은 지우고, 기준 커밋은 git sha 모양(16진수 7~40자)만 받는다.
     * 변경 이유: 기록을 고칠 길이 없는 필드가 있었다 (2026-11-19 불일치 전수 조사, 소유자가 편집 도구 추가를 결정).
     * 영향 범위: 할 일 문서의 두 필드. 저널에 남겨 xita_undo 로 되돌린다. 상태 이동·리뷰 수집 로직은 그대로다.
     */
    if let Some(n) = e.last_note {
        let n = n.trim();
        if n.is_empty() {
            d.meta.remove("last_note");
        } else {
            d.set("last_note", n);
        }
        what.push("이동 사유");
    }
    if let Some(c) = e.base_commit {
        let c = c.trim();
        if c.is_empty() {
            d.meta.remove("run_base_commit");
        } else {
            if !(7..=40).contains(&c.len()) || !c.chars().all(|ch| ch.is_ascii_hexdigit()) {
                return Err(DomainError::Invalid("base_commit must be a git commit sha (7-40 hex digits)".into()));
            }
            d.set("run_base_commit", c);
        }
        what.push("기준 커밋");
    }
    /* 세션 연결·확인 필요 신호도 고칠 수 있게 한다 (새)
     * 변경 전 정책: `agent_session` 은 작업 시작 때 한 번 적히고, `run_attention` 은 데몬이 실행이 끝날 때만 썼다.
     *   잘못 이어진 세션이나 이미 확인한 실패 신호를 말로 바로잡을 길이 없었다(저널 밖 직접 수정뿐).
     * 변경 후 정책: edit_change 가 두 필드를 받는다. 빈 문자열은 지우고, 확인 필요 신호는 failed·unfinished 만 받는다.
     * 변경 이유: agent_session·run_* 에 정정 경로가 없었다 (2026-11-19 불일치 전수 조사).
     * 영향 범위: 할 일 문서의 두 필드. 저널에 남겨 xita_undo 로 되돌린다. 실행 사실(run_state·종료 코드·신호)은
     *   데몬의 기록이라 그대로 두고, 데몬이 다음 실행 때 이 필드를 다시 쓸 수 있다.
     */
    if let Some(v) = e.agent_session {
        let v = v.trim();
        if v.is_empty() {
            d.meta.remove("agent_session");
        } else {
            d.set("agent_session", v);
        }
        what.push("세션 연결");
    }
    if let Some(v) = e.run_attention {
        let v = v.trim();
        if v.is_empty() {
            d.set("run_attention", "");
        } else {
            if !["failed", "unfinished"].contains(&v) {
                return Err(DomainError::Invalid("run_attention must be failed, unfinished or empty".into()));
            }
            d.set("run_attention", v);
        }
        what.push("확인 신호");
    }
    if what.is_empty() {
        return Err(DomainError::Invalid("nothing to change".into()));
    }
    let name = d.get_str("name").unwrap_or(id).to_string();
    let op = ws.journal("change", id, &format!("{} 수정: {name}", what.join("·")))?;
    let doc = ws.upsert("change", id, d)?;
    Ok(Written { doc, op })
}

pub fn create_milestone(
    ws: &Workspace,
    product: &str,
    name: &str,
    target_date: Option<&str>,
    description: Option<&str>,
) -> Result<Written> {
    require_product(ws, product)?;
    let name = name.trim();
    if name.is_empty() {
        return Err(DomainError::Invalid("milestone name is empty".into()));
    }
    let mut id = format!("{product}-m-{}", slugify(name));
    if ws.read("milestone", &id)?.is_some() {
        id = format!("{id}-{}", uniq_suffix());
    }
    let mut d = Doc::default();
    d.set("product", product);
    d.set("name", name);
    d.set("target_date", target_date.map_or(Value::Null, |t| Value::String(t.into())));
    d.set("status", "planned");
    d.set("description", description.map_or(Value::Null, |t| Value::String(t.into())));
    d.body = format!("# {name}\n\n{}", description.unwrap_or_default());
    let op = ws.journal("milestone", &id, &format!("마일스톤 추가: {name}"))?;
    let doc = ws.upsert("milestone", &id, d)?;
    ws.record_event("MILESTONE_CREATED", Some(product), None, &format!("마일스톤 추가: {name}"), target_date)?;
    Ok(Written { doc, op })
}

/*
 * 변경 전 정책: 마일스톤은 만들기만 있고 이름·목표일·설명을 고칠 길이 없었다. 저널 밖에서 파일을 직접 고치면
 *   xita_undo 가 그 변경을 유실시켰다.
 * 변경 후 정책: `edit_milestone` 이 넘긴 필드만 바꾼다. 이름은 비울 수 없고, 목표일·설명은 빈 값으로 지운다.
 *   본문이 만들 때 모양 그대로면 함께 다시 만들고, 사람이 덧붙인 본문은 제목 한 줄만 바꾼다.
 * 변경 이유: 기록 편집 도구가 마일스톤에는 없었다 (2026-11-19 불일치 전수 조사).
 * 영향 범위: workspace milestones 문서. 상태(planned)와 할 일 연결은 그대로 두고, 저널에 남겨 되돌릴 수 있다.
 */
pub fn edit_milestone(
    ws: &Workspace,
    id: &str,
    name: Option<&str>,
    target_date: Option<&str>,
    description: Option<&str>,
) -> Result<Written> {
    let mut d = ws.read("milestone", id)?.ok_or_else(|| DomainError::NotFound("milestone", id.into()))?;
    let old_name = d.get_str("name").unwrap_or(id).to_string();
    let old_desc = d.get_str("description").unwrap_or_default().to_string();
    let mut what = Vec::new();
    if let Some(n) = name {
        let n = n.trim();
        if n.is_empty() {
            return Err(DomainError::Invalid("milestone name is empty".into()));
        }
        d.set("name", n);
        what.push("이름");
    }
    for (key, val, label) in [("target_date", target_date, "목표일"), ("description", description, "설명")] {
        if let Some(v) = val {
            let v = v.trim();
            d.set(key, if v.is_empty() { Value::Null } else { Value::String(v.into()) });
            what.push(label);
        }
    }
    if what.is_empty() {
        return Err(DomainError::Invalid("nothing to change".into()));
    }
    let name = d.get_str("name").unwrap_or(id).to_string();
    let desc = d.get_str("description").unwrap_or_default().to_string();
    if d.body.trim_end() == format!("# {old_name}\n\n{old_desc}").trim_end() {
        d.body = format!("# {name}\n\n{desc}");
    } else if name != old_name {
        d.body = crate::records::retitle(&d.body, &name);
    }
    let op = ws.journal("milestone", id, &format!("마일스톤 수정({}): {name}", what.join("·")))?;
    let doc = ws.upsert("milestone", id, d)?;
    Ok(Written { doc, op })
}

/// 프로젝트의 작업 보드 (끝난·취소된 항목은 뒤로)
pub fn board(ws: &Workspace, product: &str) -> Result<Json> {
    let p = require_product(ws, product)?;
    let changes: Vec<Json> = ws
        .list("change")?
        .into_iter()
        .filter(|c| c.get_str("product") == Some(product))
        .map(|c| {
            let n = note(&c.body);
            json!({
                "id": c.id(),
                "title": c.get_str("name"),
                "status": c.get_str("status").unwrap_or("IDEA"),
                "priority": c.get_str("priority"),
                "milestone": c.get_str("milestone_id"),
                "note": (!n.is_empty()).then_some(n),
                "updated_at": c.get_str("updated_at"),
            })
        })
        .collect();
    let milestones: Vec<Json> = ws
        .list("milestone")?
        .into_iter()
        .filter(|m| m.get_str("product") == Some(product))
        .map(|m| {
            let id = m.id().to_string();
            let total = changes.iter().filter(|c| c["milestone"] == id.as_str()).count();
            let done = changes.iter().filter(|c| c["milestone"] == id.as_str() && c["status"] == "SHIPPED").count();
            json!({"id": id, "name": m.get_str("name"), "target_date": m.get_str("target_date"), "status": m.get_str("status"), "done": done, "total": total})
        })
        .collect();
    Ok(json!({"product": product, "name": p.get_str("name"), "changes": changes, "milestones": milestones}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::tmp_ws;

    fn ws_with_product() -> Workspace {
        let ws = tmp_ws();
        let mut p = Doc::default();
        p.set("name", "샘플 앱");
        ws.upsert("product", "sample-app", p).unwrap();
        ws
    }

    fn new<'a>(title: &'a str) -> NewChange<'a> {
        NewChange {
            product: "sample-app",
            title,
            status: None,
            priority: None,
            note: None,
            milestone: None,
            origin: None,
        }
    }

    #[test]
    fn korean_titles_get_unique_ids_and_ts_shape() {
        let ws = ws_with_product();
        let a = create_change(&ws, NewChange { note: Some("야간 모드 요청 많음"), ..new("다크 모드") }).unwrap();
        let b = create_change(&ws, new("다크 모드")).unwrap();
        assert_ne!(a.doc.id(), b.doc.id());
        assert!(a.doc.id().starts_with("sample-app-c-"));
        assert_eq!(a.doc.get_str("status"), Some("IDEA"));
        assert_eq!(a.doc.get_str("stage"), Some("idea"));
        assert_eq!(a.doc.get_str("priority"), Some("normal"));
        assert_eq!(note(&a.doc.body), "야간 모드 요청 많음");
        let eng = create_change(&ws, new("Dark Mode")).unwrap();
        assert_eq!(eng.doc.id(), "dark-mode");
        assert!(create_change(&ws, NewChange { product: "nope", ..new("x") }).is_err());
    }

    #[test]
    fn transitions_follow_table_and_shipping_needs_approval() {
        let ws = ws_with_product();
        let c = create_change(&ws, new("Widget")).unwrap();
        let id = c.doc.id().to_string();
        assert!(move_change(&ws, &id, "REVIEW", None).is_err(), "IDEA → REVIEW 는 표에 없다");
        let m = move_change(&ws, &id, "build", Some("시작")).unwrap();
        assert_eq!(m.doc.get_str("status"), Some("BUILD"));
        assert_eq!(m.doc.get_str("last_note"), Some("시작"));
        move_change(&ws, &id, "SHIP_READY", None).unwrap();
        let err = move_change(&ws, &id, "SHIPPED", None).err().unwrap().to_string();
        assert!(err.contains("approval"), "{err}");
    }

    #[test]
    fn edit_and_note_sections() {
        let ws = ws_with_product();
        let c = create_change(&ws, new("Widget")).unwrap();
        let id = c.doc.id().to_string();
        let e = edit_change(
            &ws,
            &id,
            ChangeEdit {
                title: Some("Widget v2"),
                priority: Some("HIGH"),
                note: Some("첫 메모"),
                milestone: None,
                last_note: None,
                base_commit: None,
                agent_session: None,
                run_attention: None,
            },
        )
        .unwrap();
        assert!(e.doc.body.starts_with("# Widget v2\n"));
        assert_eq!(e.doc.get_str("priority"), Some("high"));
        let e2 = edit_change(
            &ws,
            &id,
            ChangeEdit {
                title: None,
                priority: None,
                note: Some("고친 메모"),
                milestone: None,
                last_note: None,
                base_commit: None,
                agent_session: None,
                run_attention: None,
            },
        )
        .unwrap();
        assert_eq!(note(&e2.doc.body), "고친 메모");
        assert_eq!(e2.doc.body.matches("## 메모").count(), 1);
        let cleared = set_note(&e2.doc.body, "");
        assert!(!cleared.contains("## 메모"));
    }

    /// 이동 사유·기준 커밋은 편집으로 고치고 저널로 되돌린다
    #[test]
    fn the_move_reason_and_base_commit_can_be_corrected() {
        let ws = ws_with_product();
        let c = create_change(&ws, new("Widget")).unwrap();
        let id = c.doc.id().to_string();
        move_change(&ws, &id, "BUILD", Some("오타가 있는 사유")).unwrap();
        let edit = |last: Option<&str>, base: Option<&str>| {
            edit_change(
                &ws,
                &id,
                ChangeEdit {
                    title: None,
                    priority: None,
                    note: None,
                    milestone: None,
                    last_note: last,
                    base_commit: base,
                    agent_session: None,
                    run_attention: None,
                },
            )
        };
        let e = edit(Some("고친 사유"), Some("2134f5e")).unwrap();
        assert_eq!(e.doc.get_str("last_note"), Some("고친 사유"));
        assert_eq!(e.doc.get_str("run_base_commit"), Some("2134f5e"));
        assert_eq!(e.doc.get_str("status"), Some("BUILD"), "상태는 그대로");
        assert!(edit(None, Some("zzz1234")).is_err(), "16진수가 아니면 거부");
        assert!(edit(None, Some("abc")).is_err(), "너무 짧으면 거부");
        assert!(edit(None, None).is_err(), "아무것도 안 주면 거부");
        let cleared = edit(Some(""), Some("")).unwrap();
        assert!(cleared.doc.get_str("last_note").is_none());
        assert!(cleared.doc.get_str("run_base_commit").is_none());
        ws.undo(Some(&cleared.op.op_id)).unwrap();
        let back = ws.read("change", &id).unwrap().unwrap();
        assert_eq!(back.get_str("last_note"), Some("고친 사유"), "되돌리면 이전 값");
        assert_eq!(back.get_str("run_base_commit"), Some("2134f5e"));
    }

    /// 마일스톤 이름·목표일·설명과 할 일의 세션 연결·확인 신호를 고치고 되돌린다
    #[test]
    fn a_milestone_and_the_run_marks_can_be_corrected() {
        let ws = ws_with_product();
        let m = create_milestone(&ws, "sample-app", "내부 테스트", Some("2026-11-01"), Some("첫 설명")).unwrap();
        let mid = m.doc.id().to_string();
        let e = edit_milestone(&ws, &mid, Some("내부 테스트 2차"), Some("2026-12-01"), Some("고친 설명")).unwrap();
        assert_eq!(e.doc.get_str("name"), Some("내부 테스트 2차"));
        assert_eq!(e.doc.get_str("target_date"), Some("2026-12-01"));
        assert_eq!(e.doc.body, "# 내부 테스트 2차\n\n고친 설명", "만들어진 본문은 함께 다시 만든다");
        assert_eq!(e.doc.get_str("status"), Some("planned"), "상태는 그대로");
        // 사람이 덧붙인 본문은 제목 줄만 바뀐다
        let mut manual = ws.read("milestone", &mid).unwrap().unwrap();
        manual.body = format!("{}\n\n수동 메모\n", manual.body);
        ws.upsert("milestone", &mid, manual).unwrap();
        let e2 = edit_milestone(&ws, &mid, Some("내부 테스트 3차"), Some(""), None).unwrap();
        assert!(e2.doc.body.contains("수동 메모"), "덧붙인 본문은 남는다");
        assert!(e2.doc.body.starts_with("# 내부 테스트 3차\n"));
        assert!(e2.doc.get_str("target_date").is_none(), "빈 목표일은 지운다");
        assert!(edit_milestone(&ws, &mid, None, None, None).is_err(), "아무것도 안 주면 거부");
        assert!(edit_milestone(&ws, &mid, Some("  "), None, None).is_err(), "빈 이름은 거부");
        assert!(edit_milestone(&ws, "nope", Some("x"), None, None).is_err());
        ws.undo(Some(&e.op.op_id)).unwrap();
        assert_eq!(ws.read("milestone", &mid).unwrap().unwrap().get_str("name"), Some("내부 테스트"));

        let c = create_change(&ws, new("Widget")).unwrap();
        let id = c.doc.id().to_string();
        let edit = |session: Option<&str>, attention: Option<&str>| {
            edit_change(
                &ws,
                &id,
                ChangeEdit {
                    title: None,
                    priority: None,
                    note: None,
                    milestone: None,
                    last_note: None,
                    base_commit: None,
                    agent_session: session,
                    run_attention: attention,
                },
            )
        };
        let marked = edit(Some("s-9"), Some("failed")).unwrap();
        assert_eq!(marked.doc.get_str("agent_session"), Some("s-9"));
        assert_eq!(marked.doc.get_str("run_attention"), Some("failed"));
        assert!(edit(None, Some("nope")).is_err(), "정해진 신호만");
        let cleared = edit(Some(""), Some("")).unwrap();
        assert!(cleared.doc.get_str("agent_session").is_none(), "빈 세션은 연결을 끊는다");
        assert!(cleared.doc.get_str("run_attention").is_none(), "빈 신호는 확인 필요를 없앤다");
        ws.undo(Some(&cleared.op.op_id)).unwrap();
        let back = ws.read("change", &id).unwrap().unwrap();
        assert_eq!(back.get_str("agent_session"), Some("s-9"));
        assert_eq!(back.get_str("run_attention"), Some("failed"));
    }

    #[test]
    fn undo_restores_with_new_revision_and_deletes_created() {
        let ws = ws_with_product();
        let c = create_change(&ws, new("Widget")).unwrap();
        let id = c.doc.id().to_string();
        let moved = move_change(&ws, &id, "BUILD", None).unwrap();
        assert_eq!(moved.doc.get_u64("revision"), Some(2));
        let undone = ws.undo(None).unwrap();
        assert_eq!(undone.op_id, moved.op.op_id);
        let back = ws.read("change", &id).unwrap().unwrap();
        assert_eq!(back.get_str("status"), Some("IDEA"));
        assert_eq!(back.get_u64("revision"), Some(3), "되돌림도 새 리비전");
        ws.undo(None).unwrap(); // 생성 되돌림 → 삭제
        assert!(ws.read("change", &id).unwrap().is_none());
        assert!(ws.undo(Some(&moved.op.op_id)).is_err(), "이미 되돌린 것");
    }

    #[test]
    fn milestones_and_board() {
        let ws = ws_with_product();
        let m = create_milestone(&ws, "sample-app", "내부 테스트", Some("2026-11-01"), None).unwrap();
        let mid = m.doc.id().to_string();
        assert_eq!(mid, "sample-app-m-item");
        let m2 = create_milestone(&ws, "sample-app", "내부 테스트", None, None).unwrap();
        assert_ne!(m2.doc.id(), mid, "덮어쓰지 않는다");
        create_change(&ws, NewChange { milestone: Some(&mid), ..new("A") }).unwrap();
        let b = board(&ws, "sample-app").unwrap();
        assert_eq!(b["changes"].as_array().unwrap().len(), 1);
        assert_eq!(b["milestones"][0]["total"], 1);
    }
}
