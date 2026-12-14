//! xitad 가 부르는 workspace 연산 — 옛 Swift FFI(`bridge.rs`)를 옮긴 것.
//!
//! 인자는 문자열·스칼라, 반환은 옛 FFI 와 같은 JSON 문자열이다(성공 `{"ok":true,…}`,
//! 실패 `{ok:false, code, message, recoverable}`). 옛 앱 화면이 쓰던 응답 모양을 그대로 지키려고
//! 직렬화 코드도 바꾸지 않았다.

use std::panic::{self, AssertUnwindSafe};
use std::path::Path;

use crate::error::CoreError;
use crate::index::IndexEngine;
use crate::operation::{OpKind, Operation, OperationEngine, Outcome, OPERATION_VERSION};
use crate::storage::{EntityType, Workspace};
use crate::sync::{SyncCursor, SyncEngine, SyncPullRequest};
use crate::Result as CoreResult;

// 옛 FFI 본문을 그대로 쓰려고 남긴 어댑터: C 문자열 대신 &str 을 받는다
fn cstr(s: &str) -> Option<String> {
    Some(s.to_owned())
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

fn ok_json(entries: &[(&str, String)]) -> String {
    let mut s = String::from("{\"ok\":true");
    for (k, v) in entries {
        s.push_str(",\"");
        s.push_str(k);
        s.push_str("\":");
        s.push_str(v);
    }
    s.push('}');
    s
}

fn err_json(err: &CoreError) -> String {
    format!(
        "{{\"ok\":false,\"code\":\"{}\",\"message\":\"{}\",\"recoverable\":{}}}",
        err.code(),
        json_escape(&err.message()),
        err.recoverable()
    )
}

fn guard<F: FnOnce() -> CoreResult<String>>(f: F) -> String {
    let result = panic::catch_unwind(AssertUnwindSafe(f));
    match result {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => err_json(&e),
        Err(_) => err_json(&CoreError::Unknown("bridge panic".into())),
    }
}

fn ws_from(path: &str) -> CoreResult<Workspace> {
    let path = cstr(path).ok_or(CoreError::WorkspaceNotFound)?;
    if !Path::new(&path).is_dir() {
        return Err(CoreError::WorkspaceNotFound);
    }
    Workspace::open(&path)
}

/// workspace 열기: `{"ok":true,"schema_version":1}` 또는 typed error.
pub fn xita_ws_open(path: &str) -> String {
    guard(|| {
        let ws = ws_from(path)?;
        Ok(ok_json(&[("schema_version", ws.schema_version()?.to_string())]))
    })
}

/// operation 적용 (Create/UpdateField/UpdateStatus 단일 필드 형태).
/// kind: "create" | "update_field" | "update_status" | "resolve_conflict"
#[allow(clippy::too_many_arguments)]
pub fn xita_ws_apply_op(
    path: &str,
    op_id: &str,
    device_id: &str,
    target: &str,
    target_id: &str,
    base_revision: u64,
    kind: &str,
    field_key: &str,
    field_value: &str,
) -> String {
    guard(|| {
        let ws = ws_from(path)?;
        let op_id = cstr(op_id).ok_or(CoreError::OperationRejected)?;
        let device_id = cstr(device_id).ok_or(CoreError::OperationRejected)?;
        let target_name = cstr(target).ok_or(CoreError::OperationRejected)?;
        let target_id = cstr(target_id).ok_or(CoreError::OperationRejected)?;
        let kind_name = cstr(kind).ok_or(CoreError::OperationRejected)?;
        let key = cstr(field_key).ok_or(CoreError::OperationRejected)?;
        let value = cstr(field_value).ok_or(CoreError::OperationRejected)?;

        let target = type_from_dir(&target_name).ok_or(CoreError::OperationRejected)?;
        let kind = match kind_name.as_str() {
            "create" => OpKind::Create,
            "update_field" => OpKind::UpdateField,
            "update_status" => OpKind::UpdateStatus,
            "resolve_conflict" => OpKind::ResolveConflict,
            "delete" => OpKind::Delete,
            _ => return Err(CoreError::OperationRejected),
        };
        let value = coerce_or_scalar(&value);

        let op = Operation {
            version: OPERATION_VERSION,
            op_id,
            device_id,
            target,
            target_id,
            base_revision,
            kind,
            fields: vec![(key, value)],
        };
        let outcome = OperationEngine::new(ws).apply(&op)?;
        let verdict = match outcome.verdict {
            None => "null".to_string(),
            Some(_) => variant_json(&outcome),
        };
        Ok(ok_json(&[
            ("status", string_json(outcome.status)),
            ("verdict", verdict),
            ("entity_revision", outcome.entity_revision.to_string()),
            ("workspace_revision", outcome.workspace_revision.to_string()),
            ("message", string_json(&outcome.message)),
        ]))
    })
}

fn variant_json(outcome: &Outcome) -> String {
    use crate::operation::Verdict;
    let name = match outcome.verdict {
        Some(Verdict::Safe) => "SAFE",
        Some(Verdict::SafeNonOverlap) => "SAFE_NON_OVERLAP",
        Some(Verdict::Conflict) => "CONFLICT",
        Some(Verdict::Rejected) => "REJECTED",
        None => "NONE",
    };
    format!("\"{}\"", name)
}

fn string_json(s: &str) -> String {
    format!("\"{}\"", json_escape(s))
}

fn coerce_or_scalar(raw: &str) -> crate::doc::FmValue {
    if let Ok(n) = raw.parse::<i64>() {
        return crate::doc::FmValue::Integer(n);
    }
    if raw == "true" || raw == "false" {
        return crate::doc::FmValue::Boolean(raw == "true");
    }
    crate::doc::FmValue::Scalar(raw.to_string())
}

/// incremental pull: `{"ok":true,"workspace_revision":N,"changes":[{type,id,revision,name,status,fields}...]}`
/* 변경 전 정책: pull 의 changes 에 문서 요약(name·status·product·kind·updated_at)만 실어 보냈다. 클라이언트가
 *   필드 값을 보려면 문서마다 getDoc 를 따로 불러야 했고, 화면(사이드바 배지 등)이 그걸 메인 스레드에서 동기로
 *   부르면 제품을 고를 때마다 창이 멈췄다.
 * 변경 후 정책: changes 각 항목에 fields 객체(getDoc 과 같은 문자열 직렬화)를 함께 실어 보낸다. 기존 키는 그대로라
 *   옛 클라이언트는 무시하면 된다.
 * 변경 이유: 목록 한 번으로 필드까지 받아 화면이 문서를 다시 부르지 않게 (데스크탑 사이드바 전환 느림, 소유자 2026-11-10).
 * 영향 범위: /v1/ws/pull 응답 크기가 커진다(필드 포함). xita 데스크탑·xita 웹 모두 기존 키를 그대로 쓴다. */
pub fn xita_ws_pull(path: &str, cursor: u64) -> String {
    guard(|| {
        let ws = ws_from(path)?;
        let resp =
            SyncEngine::new(ws.clone()).pull(&SyncPullRequest { protocol_version: 1, cursor: SyncCursor(cursor) })?;
        let mut changes = String::from("[");
        for (i, c) in resp.changes.iter().enumerate() {
            if i > 0 {
                changes.push(',');
            }
            let name = field_str(c, "name").unwrap_or_else(|| c.target_id.clone());
            let status = field_str(c, "status").unwrap_or_default();
            let product = field_str(c, "product").unwrap_or_default();
            let kind = field_str(c, "kind").unwrap_or_default();
            let updated = field_str(c, "updated_at").unwrap_or_default();
            changes.push_str(&format!(
                "{{\"type\":\"{}\",\"id\":\"{}\",\"revision\":{},\"name\":\"{}\",\"status\":\"{}\",\"product\":\"{}\",\"kind\":\"{}\",\"updated_at\":\"{}\",\"fields\":{}}}",
                c.target.dir(),
                json_escape(&c.target_id),
                c.revision,
                json_escape(&name),
                json_escape(&status),
                json_escape(&product),
                json_escape(&kind),
                json_escape(&updated),
                fields_json(c)
            ));
        }
        changes.push(']');
        // changes 는 이미 JSON 배열 문자열이므로 값으로 그대로 삽입
        Ok(ok_json(&[("workspace_revision", resp.workspace_revision.to_string()), ("changes", changes)]))
    })
}

/// 문서 필드 전체를 JSON 객체로 (getDoc 의 fields 직렬화와 같은 모양)
fn fields_json(change: &crate::sync::EntityChange) -> String {
    let mut out = String::from("{");
    for (i, (k, v)) in change.fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let sv = match v {
            crate::doc::FmValue::Scalar(s) => s.clone(),
            crate::doc::FmValue::Integer(n) => n.to_string(),
            crate::doc::FmValue::Boolean(b) => b.to_string(),
            crate::doc::FmValue::Null => String::new(),
            crate::doc::FmValue::List(l) => l.join(", "),
        };
        out.push_str(&format!("\"{}\":\"{}\"", json_escape(k), json_escape(&sv)));
    }
    out.push('}');
    out
}

fn field_str(change: &crate::sync::EntityChange, key: &str) -> Option<String> {
    change.fields.iter().find(|(k, _)| k == key).map(|(_, v)| match v {
        crate::doc::FmValue::Scalar(s) => s.clone(),
        crate::doc::FmValue::Integer(n) => n.to_string(),
        crate::doc::FmValue::Boolean(b) => b.to_string(),
        other => format!("{:?}", other),
    })
}

/// derived index rebuild: `{"ok":true,"schema_version":1,"workspace_revision":N,"docs":N}`
pub fn xita_ws_index_rebuild(path: &str) -> String {
    guard(|| {
        let ws = ws_from(path)?;
        let meta = IndexEngine::rebuild(&ws)?;
        Ok(ok_json(&[
            ("schema_version", meta.schema_version.to_string()),
            ("workspace_revision", meta.workspace_revision.to_string()),
            ("docs", meta.docs.len().to_string()),
        ]))
    })
}

fn type_from_dir(dir: &str) -> Option<EntityType> {
    match dir {
        "product" | "products" => Some(EntityType::Product),
        "change" | "changes" => Some(EntityType::Change),
        "decision" | "decisions" => Some(EntityType::Decision),
        "artifact" | "artifacts" => Some(EntityType::Artifact),
        "workbench" => Some(EntityType::Workbench),
        "release" | "releases" => Some(EntityType::Release),
        "capability" | "capabilities" => Some(EntityType::Capability),
        "readiness" => Some(EntityType::Readiness),
        "proposal" | "proposals" => Some(EntityType::Proposal),
        "review" | "reviews" => Some(EntityType::Review),
        "reference" | "references" => Some(EntityType::Reference),
        "dispatch" | "dispatches" => Some(EntityType::Dispatch),
        "patch" | "patches" => Some(EntityType::Patch),
        "milestone" | "milestones" => Some(EntityType::Milestone),
        "insight" | "insights" => Some(EntityType::Insight),
        _ => None,
    }
}

/// fields 포맷: 한 줄에 `key\tvalue`, 줄로 구분 (multi-field create/update).
fn parse_fields_tsv(tsv: &str) -> Vec<(String, crate::doc::FmValue)> {
    tsv.lines()
        .filter_map(|l| {
            let mut parts = l.splitn(2, '\t');
            let k = parts.next()?.trim();
            let v = parts.next()?;
            if k.is_empty() {
                return None;
            }
            Some((k.to_string(), coerce_or_scalar(v.trim())))
        })
        .collect()
}

/// multi-field operation — 단일 필드 버전을 대체하는 확장 API.
#[allow(clippy::too_many_arguments)]
pub fn xita_ws_apply_op_multi(
    path: &str,
    op_id: &str,
    device_id: &str,
    target: &str,
    target_id: &str,
    base_revision: u64,
    kind: &str,
    fields_tsv: &str,
) -> String {
    let fields = parse_fields_tsv(fields_tsv);
    apply_fields(path, op_id, device_id, target, target_id, base_revision, kind, fields)
}

/// `xita_ws_apply_op_multi` 의 HTTP 판: 필드를 TSV 대신 (키, 값) 목록으로 받아 값의 줄바꿈·탭을 지킨다.
/// `#body` 는 본문이라 숫자·불리언으로 바꾸지 않는다.
#[allow(clippy::too_many_arguments)]
pub fn xita_ws_apply_op_fields(
    path: &str,
    op_id: &str,
    device_id: &str,
    target: &str,
    target_id: &str,
    base_revision: u64,
    kind: &str,
    fields: &[(String, String)],
) -> String {
    let fields = fields
        .iter()
        .filter(|(k, _)| !k.trim().is_empty())
        .map(|(k, v)| {
            let value = if k == "#body" { crate::doc::FmValue::Scalar(v.clone()) } else { coerce_or_scalar(v.trim()) };
            (k.trim().to_string(), value)
        })
        .collect();
    apply_fields(path, op_id, device_id, target, target_id, base_revision, kind, fields)
}

#[allow(clippy::too_many_arguments)]
fn apply_fields(
    path: &str,
    op_id: &str,
    device_id: &str,
    target: &str,
    target_id: &str,
    base_revision: u64,
    kind: &str,
    fields: Vec<(String, crate::doc::FmValue)>,
) -> String {
    guard(|| {
        let ws = ws_from(path)?;
        let target =
            type_from_dir(&cstr(target).ok_or(CoreError::OperationRejected)?).ok_or(CoreError::OperationRejected)?;
        let kind = match kind {
            "create" => OpKind::Create,
            "update_field" => OpKind::UpdateField,
            "update_status" => OpKind::UpdateStatus,
            "resolve_conflict" => OpKind::ResolveConflict,
            "delete" => OpKind::Delete,
            _ => return Err(CoreError::OperationRejected),
        };
        let is_delete = kind == OpKind::Delete;
        if fields.is_empty() && !is_delete {
            return Err(CoreError::OperationRejected);
        }
        let op = Operation {
            version: OPERATION_VERSION,
            op_id: cstr(op_id).ok_or(CoreError::OperationRejected)?,
            device_id: cstr(device_id).ok_or(CoreError::OperationRejected)?,
            target,
            target_id: cstr(target_id).ok_or(CoreError::OperationRejected)?,
            base_revision,
            kind,
            fields: if is_delete {
                vec![("unused".to_string(), crate::doc::FmValue::Scalar("".into()))]
            } else {
                fields
            },
        };
        let outcome = OperationEngine::new(ws).apply(&op)?;
        let verdict = match outcome.verdict {
            None => "null".to_string(),
            Some(_) => variant_json(&outcome),
        };
        Ok(ok_json(&[
            ("status", string_json(outcome.status)),
            ("verdict", verdict),
            ("entity_revision", outcome.entity_revision.to_string()),
            ("workspace_revision", outcome.workspace_revision.to_string()),
            ("message", string_json(&outcome.message)),
        ]))
    })
}

/// canonical Agent Handoff(markdown) 생성 — agent.rs 가 product/change 를 직접 읽는다.
pub fn xita_build_handoff(path: &str, product_id: &str, change_id: &str) -> String {
    guard(|| {
        let ws = ws_from(path)?;
        let md = crate::agent::build_handoff(
            &ws,
            &cstr(product_id).ok_or(CoreError::OperationRejected)?,
            &cstr(change_id).ok_or(CoreError::OperationRejected)?,
        )?;
        Ok(format!("{{\"ok\":true,\"markdown\":{}}}", string_json(&md)))
    })
}

/// PATH 에서 감지되는 agent 바이너리 목록.
pub fn xita_detect_agents() -> String {
    guard(|| {
        let names: Vec<String> = crate::agent::detect_agents().iter().map(|k| k.as_str().to_string()).collect();
        let arr = names.iter().map(|n| format!("\"{}\"", json_escape(n))).collect::<Vec<_>>().join(",");
        Ok(format!("{{\"ok\":true,\"agents\":[{}]}}", arr))
    })
}

/// 지정 디렉토리의 git repository 검사 (inspection 전용, §16).
pub fn xita_git_inspect(dir: &str) -> String {
    guard(|| {
        let d = cstr(dir).ok_or(CoreError::GitError)?;
        let p = std::path::Path::new(&d);
        let is_repo = crate::git::GitRepo::detect(p);
        let (branch, remote, head) = if is_repo {
            let repo = crate::git::GitRepo::open(p)?;
            (repo.current_branch()?, repo.remote_url(), repo.head_commit())
        } else {
            (None, None, None)
        };
        let opt_json = |v: Option<String>| match v {
            Some(s) => string_json(&s),
            None => "null".to_string(),
        };
        Ok(format!(
            "{{\"ok\":true,\"is_repo\":{},\"branch\":{},\"remote\":{},\"head\":{}}}",
            is_repo,
            opt_json(branch),
            opt_json(remote),
            opt_json(head)
        ))
    })
}

/// Needs You 성 conflict 목록 (`.xita/conflicts.jsonl`).
pub fn xita_ws_conflicts(path: &str) -> String {
    guard(|| {
        let ws = ws_from(path)?;
        let raw = std::fs::read_to_string(ws.meta_dir().join("conflicts.jsonl")).unwrap_or_default();
        let mut items = Vec::new();
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            // "op_id|target_id|base|canonical|kind"
            let parts: Vec<&str> = line.split('|').collect();
            if parts.len() >= 5 {
                items.push(format!(
                    "{{\"op_id\":\"{}\",\"target_id\":\"{}\",\"base_revision\":{},\"canonical_revision\":{},\"kind\":\"{}\"}}",
                    json_escape(parts[0]),
                    json_escape(parts[1]),
                    parts[2].parse::<u64>().unwrap_or(0),
                    parts[3].parse::<u64>().unwrap_or(0),
                    json_escape(parts[4])
                ));
            }
        }
        Ok(format!("{{\"ok\":true,\"conflicts\":[{}]}}", items.join(",")))
    })
}

/// 단건 문서 (detail 뷰/본문 편집용): fields 문자열화 + body.
pub fn xita_ws_get_doc(path: &str, target: &str, id: &str) -> String {
    guard(|| {
        let ws = ws_from(path)?;
        let ty =
            type_from_dir(&cstr(target).ok_or(CoreError::OperationRejected)?).ok_or(CoreError::OperationRejected)?;
        let id = cstr(id).ok_or(CoreError::OperationRejected)?;
        let doc = ws.read_entity(ty, &id)?;
        let mut fields = String::from("{");
        for (i, (k, v)) in doc.fields.iter().enumerate() {
            if i > 0 {
                fields.push(',');
            }
            let sv = match v {
                crate::doc::FmValue::Scalar(s) => s.clone(),
                crate::doc::FmValue::Integer(n) => n.to_string(),
                crate::doc::FmValue::Boolean(b) => b.to_string(),
                crate::doc::FmValue::Null => String::new(),
                crate::doc::FmValue::List(l) => l.join(", "),
            };
            fields.push_str(&format!("\"{}\":\"{}\"", json_escape(k), json_escape(&sv)));
        }
        fields.push('}');
        Ok(format!("{{\"ok\":true,\"fields\":{},\"body\":{}}}", fields, string_json(&doc.body)))
    })
}

/// lifecycle 전이 테이블 (UI 메뉴 구성용).
pub fn xita_valid_transitions(current: &str) -> String {
    guard(|| {
        let cur = cstr(current).unwrap_or_default();
        let list: Vec<String> = crate::lifecycle::allowed_next(&cur).iter().map(|s| format!("\"{}\"", s)).collect();
        Ok(format!("{{\"ok\":true,\"transitions\":[{}]}}", list.join(",")))
    })
}

/// 서사 본문 갱신 — op_id 자동 생성, base_revision 생략 시 current.
///
/// /* 같은 초의 두 번째 본문 저장 유실 (변경, 2026-11-18)
///  * 변경 전 정책: op_id 가 `body-<pid>-<epoch 초>` 라 같은 초의 두 번째 요청이 같은 op_id 가 되어
///  *   DEDUPED 로 버려졌는데 응답은 `ok:true` 였다. 호출자는 저장이 안 된 것을 알 수 없었다.
///  * 변경 후 정책: op_id 를 `uniq_suffix()`(밀리초+pid+증가수)로 만들어 요청마다 고유하다. 적용되지 않은
///  *   결과(CONFLICT·REJECTED 등)는 ok:true 대신 typed error 로 돌려준다.
///  * 변경 이유: sync-docs 사본 시험에서 본문 8개 중 7개가 유실됐다 (소유자 2026-11-06, workspace-1).
///  * 영향 범위: `PUT /v1/ws/doc/{target}/{id}/body` 하나. 정상 저장은 지금과 같은 응답. 실패는 이제 ok:false 로 보인다. */
pub fn xita_ws_set_body(path: &str, target: &str, id: &str, body: &str) -> String {
    guard(|| {
        let ws = ws_from(path)?;
        let ty =
            type_from_dir(&cstr(target).ok_or(CoreError::OperationRejected)?).ok_or(CoreError::OperationRejected)?;
        let id = cstr(id).ok_or(CoreError::OperationRejected)?;
        let body = cstr(body).unwrap_or_default();
        let op_id = format!("body-{}", crate::uniq_suffix());
        let op = Operation {
            version: OPERATION_VERSION,
            op_id,
            device_id: "xita-macos".into(),
            target: ty,
            target_id: id,
            base_revision: 0,
            kind: OpKind::UpdateField,
            fields: vec![("#body".to_string(), crate::doc::FmValue::Scalar(body))],
        };
        let outcome = OperationEngine::new(ws).apply(&op)?;
        // 적용되지 않았으면 조용히 넘기지 않는다 (op_id 가 고유하니 DEDUPED 는 나올 수 없다)
        match outcome.status {
            "APPLIED" => {}
            "CONFLICT" => return Err(CoreError::RevisionConflict),
            _ => return Err(CoreError::OperationRejected),
        }
        Ok(ok_json(&[
            ("status", string_json(outcome.status)),
            ("entity_revision", outcome.entity_revision.to_string()),
            ("message", string_json(&outcome.message)),
        ]))
    })
}

/// §20 DoS 템플릿 적용
pub fn xita_apply_ship_template(path: &str, product_id: &str, product_type: &str) -> String {
    guard(|| {
        let ws = ws_from(path)?;
        let created = crate::agent::apply_ship_template(
            &ws,
            &cstr(product_id).ok_or(CoreError::OperationRejected)?,
            &cstr(product_type).unwrap_or_else(|| "WEB_SAAS".into()),
        )?;
        Ok(format!("{{\"ok\":true,\"groups\":{}}}", created))
    })
}

/// readiness item 상태 갱신
pub fn xita_patch_readiness(
    path: &str,
    product_id: &str,
    kind: &str,
    item: &str,
    status: &str,
    progress: u64,
) -> String {
    guard(|| {
        let ws = ws_from(path)?;
        let changed = crate::agent::patch_readiness(
            &ws,
            &cstr(product_id).ok_or(CoreError::OperationRejected)?,
            &cstr(kind).ok_or(CoreError::OperationRejected)?,
            &cstr(item).ok_or(CoreError::OperationRejected)?,
            &cstr(status).ok_or(CoreError::OperationRejected)?,
            progress,
        )?;
        Ok(format!("{{\"ok\":true,\"changed\":{}}}", changed))
    })
}

/// §67 Settings — Ship Template 미리보기 {ok, groups:[{kind, items:[...]}]}
pub fn xita_ship_template_preview(product_type: &str) -> String {
    guard(|| {
        let t = cstr(product_type).unwrap_or_else(|| "WEB_SAAS".into());
        let groups: Vec<String> = crate::agent::ship_template_preview(&t)
            .into_iter()
            .map(|(kind, items)| {
                let its = items.iter().map(|i| format!("\"{}\"", json_escape(i))).collect::<Vec<_>>().join(",");
                format!("{{\"kind\":\"{}\",\"items\":[{}]}}", kind, its)
            })
            .collect();
        Ok(format!("{{\"ok\":true,\"product_type\":\"{}\",\"groups\":[{}]}}", json_escape(&t), groups.join(",")))
    })
}

/// §51 승인 (Mac 단독 구동 대응)
pub fn xita_ws_approve_change(path: &str, change_id: &str) -> String {
    guard(|| {
        let ws = ws_from(path)?;
        let out = crate::operation::approve_change(&ws, &cstr(change_id).ok_or(CoreError::OperationRejected)?)?;
        Ok(ok_json(&[
            ("status", string_json(out.status)),
            ("message", string_json(&out.message)),
            ("entity_revision", out.entity_revision.to_string()),
        ]))
    })
}

/// §51 승인이 쓰는 문서 목록 (저널에 미리 남기려고). {"ok":true,"targets":[{"dir":"changes","id":"…"}]}
pub fn xita_ws_approve_targets(path: &str, change_id: &str) -> String {
    guard(|| {
        let ws = ws_from(path)?;
        let id = cstr(change_id).ok_or(CoreError::OperationRejected)?;
        let rows: Vec<String> = crate::operation::approve_change_targets(&ws, &id)?
            .iter()
            .map(|(kind, id)| format!("{{\"dir\":\"{}\",\"id\":\"{}\"}}", kind.dir(), json_escape(id)))
            .collect();
        Ok(format!("{{\"ok\":true,\"targets\":[{}]}}", rows.join(",")))
    })
}

/// product readiness aggregate {overall, blockers[]}
pub fn xita_ws_readiness(path: &str, product_id: &str) -> String {
    guard(|| {
        let ws = ws_from(path)?;
        let (overall, blockers) =
            crate::agent::readiness_summary(&ws, &cstr(product_id).ok_or(CoreError::OperationRejected)?);
        let bl = blockers.iter().map(|b| format!("\"{}\"", json_escape(b))).collect::<Vec<_>>().join(",");
        Ok(format!("{{\"ok\":true,\"overall\":{},\"blockers\":[{}]}}", overall, bl))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_tsv_parse() {
        let f = parse_fields_tsv("product\tnovel\nstatus\tIDEA");
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].0, "product");
        assert_eq!(f[1].1.as_str(), Some("IDEA"));
    }

    #[test]
    fn multi_field_and_handoff_roundtrip() {
        let dir = std::env::temp_dir().join(format!("xita-calls-{}", crate::test_unique()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap();
        let out = xita_ws_apply_op_multi(d, "b1", "mac", "product", "novel", 0, "create", "name\tNovel\nversion\tv1.0");
        assert!(out.contains("\"APPLIED\""), "{out}");
        let out2 = xita_ws_apply_op_multi(d, "b2", "mac", "change", "c1", 0, "create", "product\tnovel\nstatus\tIDEA");
        assert!(out2.contains("\"APPLIED\""), "{out2}");
        let pulled = xita_ws_pull(d, 0);
        assert!(pulled.contains("\"id\":\"c1\""), "{pulled}");
        // 목록(pull)이 문서 필드까지 실어 온다 — 화면이 getDoc 를 다시 부르지 않게
        assert!(pulled.contains("\"fields\":{"), "{pulled}");
        assert!(pulled.contains("\"version\":\"v1.0\""), "{pulled}");
        let doc = xita_ws_get_doc(d, "product", "novel");
        assert!(doc.contains("\"name\":\"Novel\""), "{doc}");
        let md = xita_build_handoff(d, "novel", "c1");
        assert!(md.contains("Agent Handoff"), "{md}");
        let agents = xita_detect_agents();
        assert!(agents.contains("\"agents\""), "{agents}");
        assert!(xita_ws_open("/no/such/xita").contains("\"ok\":false"));
        let body = "# 메모\n\n둘째 줄\t탭".to_string();
        let out3 = xita_ws_apply_op_fields(
            d,
            "b3",
            "mac",
            "workbench",
            "w1",
            0,
            "create",
            &[("name".into(), "메모".into()), ("status".into(), "captured".into()), ("#body".into(), body.clone())],
        );
        assert!(out3.contains("\"APPLIED\""), "{out3}");
        assert!(xita_ws_get_doc(d, "workbench", "w1").contains("둘째 줄"));
        let raw = std::fs::read_to_string(dir.join("workbench/w1.md")).unwrap();
        assert!(raw.contains(&body), "{raw}");
    }

    /// 같은 초에 연달아 저장해도 본문이 하나도 유실되지 않는다 (옛 op_id 는 초 단위라 8개 중 7개가 사라졌다)
    #[test]
    fn rapid_body_writes_all_persist() {
        let dir = std::env::temp_dir().join(format!("xita-body-race-{}", crate::test_unique()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap();
        for i in 0..8 {
            let id = format!("m{i}");
            let out = xita_ws_apply_op_multi(d, &format!("c{i}"), "mac", "workbench", &id, 0, "create", "name\t메모");
            assert!(out.contains("\"APPLIED\""), "{out}");
        }
        // 같은 초 안에서 8개를 연달아 저장한다 (중간에 기다리지 않는다)
        for i in 0..8 {
            let id = format!("m{i}");
            let body = format!("본문 {i}");
            let out = xita_ws_set_body(d, "workbench", &id, &body);
            assert!(out.contains("\"ok\":true"), "{i}번째 저장이 실패했다: {out}");
            assert!(out.contains("\"APPLIED\""), "{i}번째가 적용되지 않았다: {out}");
        }
        for i in 0..8 {
            let raw = std::fs::read_to_string(dir.join(format!("workbench/m{i}.md"))).unwrap();
            assert!(raw.contains(&format!("본문 {i}")), "{i}번째 본문이 유실됐다: {raw}");
        }
        // 한 문서를 같은 초에 여러 번 고쳐도 마지막 것이 남는다
        for i in 0..5 {
            assert!(xita_ws_set_body(d, "workbench", "m0", &format!("고친 본문 {i}")).contains("\"APPLIED\""));
        }
        let raw = std::fs::read_to_string(dir.join("workbench/m0.md")).unwrap();
        assert!(raw.contains("고친 본문 4"), "마지막 저장이 남아야 한다: {raw}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 같은 밀리초에도 접미사가 겹치지 않는다
    #[test]
    fn uniq_suffix_never_repeats() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..5000 {
            assert!(seen.insert(crate::uniq_suffix()), "접미사가 겹쳤다");
        }
    }
}
