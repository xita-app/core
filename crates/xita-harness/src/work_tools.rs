//! 작업 기록 도구. 말로 한 지시를 workspace 에 바로 쓰고, 되돌릴 수 있게 op id 를 돌려준다.
//!
//! 쓰기 도구는 전부 Exclusive (순서 보장). 출시(SHIPPED)처럼 사람이 승인해야 하는 이동은 도메인이 거부한다.
//!
//! ## Model Experience
//! - What the model sees: xita_* 도구 스키마 (작업 항목·마일스톤·결정·인사이트·메모·출시·기능·출시 준비·제품·스토어 등록정보·마케팅 콘텐츠·시작/마침·되돌리기).
//!   `product` 는 생략할 수 있고, 생략하면 작업 폴더에 연결된 제품이 들어간다 (system 끝 `# Current product`).
//! - Token effect: 스키마 약 3,450 토큰 (제품 추가·수정·인사이트 상태 도구가 약 500, 등록정보 도구 3개가 약 450, 마케팅 도구 2개가 약 450). 결과는 짧은 JSON (`xita_work_start` 만 handoff 마크다운).
//! - KV Cache effect: 스키마는 고정이라 모든 세션이 같다 (기본 제품은 스키마가 아니라 실행 때 넣는다).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use xita_domain::Workspace;
use xita_domain::adids;
use xita_domain::approvals;
use xita_domain::listing;
use xita_domain::marketing;
use xita_domain::records;
use xita_domain::work::{self, ChangeEdit, NewChange, Written};
use xita_llm::{BoxFuture, ToolCall, ToolSpec};
use xita_loop::Hook;
use xita_tools::{Concurrency, Registry, Tool, ToolOutput};

type Handler = fn(&Workspace, &Value) -> Result<Value, String>;

struct WorkTool {
    ws: Workspace,
    name: &'static str,
    description: &'static str,
    parameters: Value,
    safe: bool,
    run: Handler,
    ctx: Context,
}

/// 실행 때 인자에 채워 넣는 값 (스키마는 그대로 둔다)
#[derive(Debug, Clone, Default)]
pub struct Context {
    /// 작업 폴더에 연결된 제품 (`product` 를 생략하면 이 값)
    pub product: Option<String>,
    /// 지금 세션 id (`xita_work_start` 가 할 일에 남긴다)
    pub session: Option<String>,
    /// 승인 정책표 (`[approval]`). 승인이 필요한 동작은 요청으로 남긴다
    pub approval: approvals::Policy,
    /// 이번 턴에 사용자가 보낸 말 (Runner 가 턴마다 바꾼다)
    pub owner: std::sync::Arc<std::sync::Mutex<String>>,
    /// `$XITA_HOME` (로컬 데몬 주소·토큰 조회용; 생략 시 `config::home()`)
    pub home: Option<PathBuf>,
}

impl Tool for WorkTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec { name: self.name.into(), description: self.description.into(), parameters: self.parameters.clone() }
    }
    fn concurrency(&self, _args: &Value) -> Concurrency {
        if self.safe { Concurrency::Safe } else { Concurrency::Exclusive }
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let mut args = args;
            if let Some(obj) = args.as_object_mut() {
                // `_` 로 시작하는 값은 하네스만 넣는다 (모델이 `_owner_ordered` 같은 것을 꾸며 넣지 못하게)
                obj.retain(|k, _| !k.starts_with('_'));
                let given = obj.get("product").and_then(Value::as_str).is_some_and(|p| !p.trim().is_empty());
                if let Some(p) = &self.ctx.product
                    && !given
                {
                    obj.insert("product".into(), json!(p));
                }
                if let Some(id) = &self.ctx.session {
                    obj.insert("_session".into(), json!(id));
                }
                let owner = self.ctx.owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                obj.insert("_owner".into(), json!(owner));
                obj.insert(
                    "_policy".into(),
                    json!({"require": self.ctx.approval.require, "expire_hours": self.ctx.approval.expire_hours}),
                );
            }
            match (self.run)(&self.ws, &args) {
                Ok(v) => ToolOutput::ok(v.to_string()),
                Err(e) => ToolOutput::error(e),
            }
        })
    }
}

fn s<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

fn req<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    s(args, key).ok_or_else(|| format!("missing argument: {key}"))
}

/*
 * 변경 전 정책: 이미 그 상태인 할 일을 같은 상태로 옮기면 "already X" 오류를 돌려줬다.
 * 변경 후 정책: 도구(xita_work_move·xita_work_finish)는 이미 그 상태면 성공으로 "바꿀 것 없음" 을 돌려준다.
 *   finish 는 상태는 두고 작업 요약만 메모에 덧붙인다. 도메인 move_change(앱·웹 경로)의 판정은 그대로다.
 * 변경 이유: 목표가 이미 이뤄졌는데 오류로 받아 모델이 같은 호출을 반복하다 반복 방지에 걸렸다 (사용자 제보).
 * 영향 범위: 에이전트 도구의 같은 상태 이동. 다른 상태로의 이동·승인 필요 상태는 전과 같다.
 */
/// 할 일이 이미 `to` 상태면 그 상태 (대소문자 무시). 없는 할 일은 None (이동이 NotFound 를 알린다)
fn already(ws: &Workspace, id: &str, to: &str) -> Result<Option<String>, String> {
    let d = ws.read("change", id).map_err(|e| e.to_string())?;
    let cur = d.and_then(|d| d.get_str("status").map(str::to_ascii_uppercase));
    Ok(cur.filter(|c| c.eq_ignore_ascii_case(to)))
}

fn unchanged(id: &str, status: &str) -> Value {
    json!({
        "ok": true,
        "id": id,
        "status": status,
        "unchanged": true,
        "done": format!("{id} is already {status}; nothing to change. Do not call this again."),
    })
}

fn written(w: Written) -> Value {
    json!({
        "ok": true,
        "op_id": w.op.op_id,
        "done": w.op.summary,
        "id": w.doc.id(),
        "status": w.doc.get_str("status"),
        "hint": "Tell the owner in one line what you recorded. They can undo it with xita_undo.",
    })
}

/* 분리 폴더에서 한 일의 변경 모으기 (변경, 2026-12-28)
 * 변경 전 정책: 할 일의 작업 폴더는 늘 제품의 repo_path 였다.
 * 변경 후 정책: 데몬이 분리 폴더에서 시작한 할 일이면 `run_dir` 에 적힌 그 폴더를 쓴다. 비었거나 폴더가 없으면 전과 같다.
 * 변경 이유: 분리 폴더의 변경이 작업 결과에 빠지거나 원래 폴더의 다른 변경이 섞이지 않게 (사용자 요청 2026-12-28).
 * 영향 범위: xita_work_start 의 기준 커밋과 xita_work_finish 의 변경 기록. `run_dir` 이 없는 할 일은 그대로다. */
/// 할 일의 작업 폴더 (제품에 적힌 repo_path). 없거나 실제로 없는 폴더면 None — diff 를 모으지 않는다 (C7)
fn work_dir(ws: &Workspace, id: &str) -> Option<std::path::PathBuf> {
    let item = ws.read("change", id).ok()??;
    if let Some(dir) = item.get_str("run_dir").map(std::path::PathBuf::from).filter(|d| d.is_absolute() && d.is_dir()) {
        return Some(dir);
    }
    let p = item.get_str("product")?;
    let prod = ws.read("product", p).ok()??;
    let dir = records::real_path(prod.get_str("repo_path")?)?;
    dir.is_dir().then_some(dir)
}

/// 마치며 남길 검증 목록 (`tests`). 문자열 배열만 받는다 — 빈 항목은 버린다 (C7)
fn test_list(a: &Value) -> Vec<String> {
    a.get("tests")
        .and_then(Value::as_array)
        .map(|v| {
            v.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
        })
        .unwrap_or_default()
}

/*
 * 변경 전 정책: 말로 기록할 수 있는 것은 작업 항목·마일스톤뿐이고, 모든 도구가 `product` 를 꼭 받아야 했다.
 * 변경 후 정책: 결정·인사이트·메모함·출시 계획·기능·출시 준비 항목도 기록하고(`xita_records` 로 읽기), 할 일을 시작/마칠 때
 *   handoff 를 받고 상태·메모를 남긴다(`xita_work_start`·`xita_work_finish`). `product` 를 생략하면 작업 폴더에 연결된
 *   제품(`repo_path`)이 들어간다. 필드·id·첫 상태는 xita 데스크탑과 같다. 쓰기는 모두 `xita_undo` 로 되돌린다.
 * 변경 이유: "xita cli가 정리하고 xita 데스크탑이 보여 준다"는 컨셉을 완성하려고 (사용자 요청).
 * 영향 범위: 에이전트 도구 목록(스키마 약 1,300 토큰 증가, 모든 세션 공통), workspace 의 decisions·insights·workbench·
 *   releases·capabilities·readiness·changes 문서와 events.jsonl.
 * 2026-11-02 변경 전: 제품 만들기·고치기와 인사이트 상태 바꾸기는 xita 데스크탑에서만 했다.
 *   변경 후: `xita_product_add`·`xita_product_edit`(정해진 필드만)·`xita_insight_set` 을 더한다. 출시 완료는 여전히 사람이 한다.
 *   이유: AGENTS.md 남은 일 1. 영향: 도구 스키마 약 500 토큰 증가(도구 목록이 바뀌어 기존 세션은 다음 요청에서 prefix cache 를 한 번 놓친다),
 *   products·insights 문서.
 * 2026-11-19 변경 전: 결정·인사이트는 add 만 있어 본문을 고칠 수 없었고, 할 일의 `last_note` 는 상태 이동으로만,
 *   `run_base_commit` 은 아무 도구로도 못 고쳤다. workspace 가 허용 폴더인 세션에서 파일을 직접 고치면 저널 밖이라 undo 가 유실시켰다.
 *   변경 후: `xita_decision_edit`·`xita_insight_edit` 을 더하고 `xita_work_edit` 이 `last_note`·`base_commit` 을 받는다.
 *   모두 저널에 남겨 `xita_undo` 로 되돌린다. 상태는 기존 경로(move, insight_set, supersedes)가 그대로 맡는다.
 *   이유: 기록을 고칠 길이 없는 필드·종류가 있었다 (불일치 전수 조사, 소유자가 편집 도구 추가를 결정).
 *   영향: 도구 스키마 약 300 토큰 증가(도구 목록이 바뀌어 기존 세션은 다음 요청에서 prefix cache 를 한 번 놓친다),
 *   decisions·insights·changes 문서. workspace 를 파일 도구 기본 허용에 넣는 안은 저널 우회 때문에 택하지 않았다.
 * 2026-11-19 (2차) 변경 전: memo·release·capability·milestone 은 add 만 있어 고칠 수 없었고, `agent_session`·`run_attention` 도
 *   정정 경로가 없었다. SHIPPED 는 xita-ws approve_change 가 저널 없이 문서를 직접 써서 되돌릴 수 없었고, 옛 op 을 되돌리면 유실됐다.
 *   변경 후: `xita_memo_edit`·`xita_release_edit`·`xita_capability_edit`·`xita_milestone_edit` 을 더하고 `xita_work_edit` 이
 *   `agent_session`·`run_attention` 을 받는다. 출시 세 경로(에이전트 즉시·승인 실행·앱 승인)가 `journal_ship` 으로 대상 문서
 *   (기능·검토·할 일)를 저널에 남긴 뒤 승인하므로 `xita_undo` 로 되돌린다. 결과에 op_id·op_ids 를 실는다.
 *   이유: 같은 전수 조사에서 남은 누락 (소유자가 모두 처리를 지시).
 *   영향: 도구 스키마 약 400 토큰 증가, workbench·releases·capabilities·milestones·changes 문서, 출시 때 저널 3건.
 *   실행 사실(run_state·종료 코드·신호)과 데몬의 실행 신호 쓰기는 그대로 둔다 — 사람이 고칠 대상이 아니고 매 실행마다 저널이 쌓인다.
 */
pub fn register(r: &mut Registry, ws: &Workspace, ctx: Context) {
    let str_prop = |d: &str| json!({"type": "string", "description": d});
    let product_prop = || str_prop("project id; omit to use the product of the current folder");
    let tools: Vec<WorkTool> = vec![
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_work",
            description: "Show a project's work board: work items (id, title, status, priority, milestone, note) and milestones with progress.",
            parameters: json!({"type": "object", "properties": {"product": product_prop()}, "additionalProperties": false}),
            safe: true,
            run: |ws, a| work::board(ws, product(a)?).map_err(|e| e.to_string()),
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_work_add",
            description: "Record a new work item for a project. Use status IDEA for ideas (default), PLAN for to-dos, BUILD for work in progress. Items you record are this session's own records: they stay out of the owner's lists in the desktop app and web, so tell the owner in this conversation about anything they must do.",
            parameters: json!({"type": "object", "properties": {
                "product": product_prop(),
                "title": str_prop("short title in the owner's words"),
                "status": {"type": "string", "enum": ["IDEA", "PLAN", "BUILD"]},
                "priority": {"type": "string", "enum": ["low", "normal", "high"]},
                "note": str_prop("why / details, if the owner gave any"),
                "milestone": str_prop("milestone id to attach")
            }, "required": ["title"], "additionalProperties": false}),
            safe: false,
            /* 터미널 세션 기록은 늘 agent (변경, 2026-12-12)
             * 변경 전 정책: origin 을 받아 owner 로 적으면 앱·웹 할 일 목록에 보였다(기본 agent).
             * 변경 후 정책: 늘 origin=agent 로 적고 owner 옵션은 없앤다. 사용자가 할 일은 그 세션 대화에서 알린다.
             * 변경 이유: 터미널 세션이 남긴 기록은 거기서 처리하고 끝낸다 — 앱·웹은 직접 만든 것과 보고함 결정만 (사용자 2026-12-12).
             * 영향 범위: xita_work_add 로 만드는 할 일. 앱·웹·보고함이 만드는 할 일(출처 없음 = owner)은 그대로다. */
            run: |ws, a| {
                work::create_change(
                    ws,
                    NewChange {
                        product: product(a)?,
                        title: req(a, "title")?,
                        status: s(a, "status"),
                        priority: s(a, "priority"),
                        note: s(a, "note"),
                        milestone: s(a, "milestone"),
                        origin: Some("agent"),
                    },
                )
                .map(written)
                .map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_work_move",
            description: "Move a work item to another status. Flow: IDEA→PLAN/BUILD, PLAN↔BUILD→REVIEW→SHIP_READY, any→PAUSED/CANCELLED. SHIPPED (from REVIEW or SHIP_READY) ships it right away (the owner is the developer; only an [approval] policy makes it wait in the approval queue).",
            parameters: json!({"type": "object", "properties": {
                "id": str_prop("work item id"),
                "status": {"type": "string", "enum": ["IDEA", "PLAN", "BUILD", "REVIEW", "SHIP_READY", "SHIPPED", "PAUSED", "CANCELLED"]},
                "note": str_prop("short reason, optional")
            }, "required": ["id", "status"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let (id, to) = (req(a, "id")?, req(a, "status")?);
                if let Some(cur) = already(ws, id, to)? {
                    return Ok(unchanged(id, &cur));
                }
                if to.eq_ignore_ascii_case("SHIPPED") {
                    return ship(ws, a, id);
                }
                work::move_change(ws, id, to, s(a, "note")).map(written).map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_work_edit",
            description: "Change a work item's title, priority, note (replaces the note; empty string clears it), milestone (empty string detaches), last_note (the reason recorded by the last status move; empty clears it), base_commit (the commit its review diff starts from, 7-40 hex digits; empty clears it so the next start records it again), agent_session (the xita session it continues; empty string disconnects it) or run_attention (the needs-you mark: failed, unfinished, or empty to clear one you already checked).",
            parameters: json!({"type": "object", "properties": {
                "id": str_prop("work item id"),
                "title": {"type": "string"},
                "priority": {"type": "string", "enum": ["low", "normal", "high"]},
                "note": {"type": "string"},
                "milestone": {"type": "string"},
                "last_note": {"type": "string"},
                "base_commit": {"type": "string"},
                "agent_session": {"type": "string"},
                "run_attention": {"type": "string", "enum": ["failed", "unfinished", ""]}
            }, "required": ["id"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let raw = |k: &str| a.get(k).and_then(Value::as_str);
                work::edit_change(
                    ws,
                    req(a, "id")?,
                    ChangeEdit {
                        title: s(a, "title"),
                        priority: s(a, "priority"),
                        note: raw("note"),
                        milestone: raw("milestone"),
                        last_note: raw("last_note"),
                        base_commit: raw("base_commit"),
                        agent_session: raw("agent_session"),
                        run_attention: raw("run_attention"),
                    },
                )
                .map(written)
                .map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_decision_edit",
            description: "Fix a recorded decision's title, decision text or reason (reason: empty string clears it). Only what you pass changes; the status and supersede links stay as they are. Use this to correct a record, not to replace a decision — a new decision with supersedes does that.",
            parameters: json!({"type": "object", "properties": {
                "id": str_prop("decision id (see xita_records kind=decision)"),
                "product": product_prop(),
                "title": {"type": "string"},
                "decision": {"type": "string"},
                "reason": {"type": "string"}
            }, "required": ["id"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let raw = |k: &str| a.get(k).and_then(Value::as_str);
                records::edit_decision(ws, req(a, "id")?, s(a, "title"), s(a, "decision"), raw("reason"))
                    .map(written)
                    .map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_insight_edit",
            description: "Fix a recorded insight's title or body (body replaces the whole body; empty string leaves the title only). Status stays with xita_insight_set.",
            parameters: json!({"type": "object", "properties": {
                "id": str_prop("insight id (see xita_records kind=insight)"),
                "product": product_prop(),
                "title": {"type": "string"},
                "body": {"type": "string"}
            }, "required": ["id"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let raw = |k: &str| a.get(k).and_then(Value::as_str);
                records::edit_insight(ws, req(a, "id")?, s(a, "title"), raw("body"))
                    .map(written)
                    .map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_milestone_add",
            description: "Create a milestone for a project (e.g. an internal test or release round).",
            parameters: json!({"type": "object", "properties": {
                "product": product_prop(),
                "name": str_prop("milestone name"),
                "target_date": str_prop("YYYY-MM-DD, optional"),
                "description": {"type": "string"}
            }, "required": ["name"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                work::create_milestone(ws, product(a)?, req(a, "name")?, s(a, "target_date"), s(a, "description"))
                    .map(written)
                    .map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_memo_edit",
            description: "Fix a memo in the inbox (workbench): title or body (body replaces the whole body; empty string leaves the title only). Only what you pass changes.",
            parameters: json!({"type": "object", "properties": {
                "id": str_prop("memo id (see xita_records kind=workbench)"),
                "title": {"type": "string"},
                "body": {"type": "string"}
            }, "required": ["id"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let raw = |k: &str| a.get(k).and_then(Value::as_str);
                records::edit_memo(ws, req(a, "id")?, s(a, "title"), raw("body"))
                    .map(written)
                    .map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_release_edit",
            description: "Fix a planned release's name, version label or notes (version and notes: empty string clears them). Only what you pass changes; marking it released stays with xita_release_complete.",
            parameters: json!({"type": "object", "properties": {
                "id": str_prop("release id (see xita_records kind=release)"),
                "product": product_prop(),
                "name": {"type": "string"},
                "version": {"type": "string"},
                "notes": {"type": "string"}
            }, "required": ["id"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let raw = |k: &str| a.get(k).and_then(Value::as_str);
                records::edit_release(ws, req(a, "id")?, s(a, "name"), raw("version"), raw("notes"))
                    .map(written)
                    .map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_capability_edit",
            description: "Fix a recorded capability's name or status. Only what you pass changes.",
            parameters: json!({"type": "object", "properties": {
                "id": str_prop("capability id (see xita_records kind=capability)"),
                "product": product_prop(),
                "name": {"type": "string"},
                "status": {"type": "string", "enum": ["active", "shipped", "planned", "experiment", "deprecated"]}
            }, "required": ["id"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                records::edit_capability(ws, req(a, "id")?, s(a, "name"), s(a, "status"))
                    .map(written)
                    .map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_milestone_edit",
            description: "Fix a milestone's name, target date (YYYY-MM-DD) or description (date and description: empty string clears them). Only what you pass changes; work items stay attached.",
            parameters: json!({"type": "object", "properties": {
                "id": str_prop("milestone id (see xita_work)"),
                "product": product_prop(),
                "name": {"type": "string"},
                "target_date": {"type": "string"},
                "description": {"type": "string"}
            }, "required": ["id"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let raw = |k: &str| a.get(k).and_then(Value::as_str);
                work::edit_milestone(ws, req(a, "id")?, s(a, "name"), raw("target_date"), raw("description"))
                    .map(written)
                    .map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_undo",
            description: "Undo a change you recorded (the latest one if op_id is omitted). Use when the owner says it was wrong.",
            parameters: json!({"type": "object", "properties": {"op_id": str_prop("op id from a previous result, optional")}, "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                ws.undo(s(a, "op_id"))
                    .map(|op| json!({"ok": true, "undone": op.summary, "op_id": op.op_id}))
                    .map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_records",
            description: "List a project's recorded decisions, insights, releases or capabilities, or the memo inbox (workbench, not tied to a project). kind=approval lists deploy and store listing requests with their result. kind=document lists documents with their file path, the project's plus the portfolio-wide ones (runbooks like the new app playbook and ad IDs); read one with read_file.",
            parameters: json!({"type": "object", "properties": {
                "kind": {"type": "string", "enum": ["decision", "insight", "release", "capability", "workbench", "approval", "document"]},
                "product": product_prop()
            }, "required": ["kind"], "additionalProperties": false}),
            safe: true,
            run: |ws, a| {
                let kind = req(a, "kind")?;
                let p = match kind {
                    "workbench" => None,
                    // 제품이 없는 폴더에서도 포트폴리오 공용 문서는 본다
                    "document" => s(a, "product"),
                    _ => Some(product(a)?),
                };
                records::list(ws, kind, p).map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_decision_add",
            description: "Record a product decision the owner made (what was chosen and why). If it replaces an earlier decision, pass its id in supersedes.",
            parameters: json!({"type": "object", "properties": {
                "product": product_prop(),
                "title": str_prop("short title"),
                "decision": str_prop("what was decided"),
                "reason": str_prop("why, if given"),
                "supersedes": str_prop("id of the decision this replaces, optional")
            }, "required": ["title", "decision"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                records::add_decision(
                    ws,
                    product(a)?,
                    req(a, "title")?,
                    req(a, "decision")?,
                    s(a, "reason"),
                    s(a, "supersedes"),
                )
                .map(written)
                .map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_insight_add",
            description: "Record an insight about a product: something observed or learned (user feedback, data, retro, opportunity, assumption).",
            parameters: json!({"type": "object", "properties": {
                "product": product_prop(),
                "title": str_prop("one-line insight"),
                "kind": {"type": "string", "enum": records::INSIGHT_KINDS},
                "body": str_prop("details or evidence"),
                "change": str_prop("related work item id, optional")
            }, "required": ["title"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                records::add_insight(ws, product(a)?, req(a, "title")?, s(a, "kind"), s(a, "body"), s(a, "change"))
                    .map(written)
                    .map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_memo_add",
            description: "Drop a rough idea or note into the memo inbox (workbench) when it doesn't belong to a product or work item yet. Notes you record are this session's own records and stay out of the owner's memo inbox in the desktop app and web.",
            parameters: json!({"type": "object", "properties": {
                "title": str_prop("short title"),
                "body": str_prop("details, optional")
            }, "required": ["title"], "additionalProperties": false}),
            safe: false,
            // 터미널 세션 기록은 늘 agent — 앱·웹 메모함에 보이지 않는다 (사용자 2026-12-12, xita_work_add 주석)
            run: |ws, a| {
                records::add_memo(ws, req(a, "title")?, s(a, "body"), Some("agent"))
                    .map(written)
                    .map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_release_add",
            description: "Plan a release for a product (status PLANNED). Marking it released is the owner's job in the desktop app.",
            parameters: json!({"type": "object", "properties": {
                "product": product_prop(),
                "name": str_prop("release name"),
                "version": str_prop("version label, e.g. 1.4.0"),
                "notes": str_prop("release notes, optional"),
                "changes": {"type": "array", "items": {"type": "string"}, "description": "work item ids in this release"}
            }, "required": ["name"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let changes: Vec<String> = a["changes"]
                    .as_array()
                    .map(|v| v.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_default();
                records::add_release(ws, product(a)?, req(a, "name")?, s(a, "version"), s(a, "notes"), &changes)
                    .map(written)
                    .map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_capability_add",
            description: "Record a capability (feature) the product has or plans to have.",
            parameters: json!({"type": "object", "properties": {
                "product": product_prop(),
                "name": str_prop("feature name"),
                "status": {"type": "string", "enum": records::CAPABILITY_STATUSES}
            }, "required": ["name"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                records::add_capability(ws, product(a)?, req(a, "name")?, s(a, "status"))
                    .map(written)
                    .map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_readiness_set",
            description: "Update one launch-readiness checklist item (the checklist comes from a ship template applied in the desktop app).",
            parameters: json!({"type": "object", "properties": {
                "product": product_prop(),
                "kind": {"type": "string", "enum": ["PRODUCT", "TECH", "BUSINESS", "LEGAL", "ASSETS", "STORE", "QA"]},
                "item": str_prop("checklist item name exactly as it appears"),
                "status": {"type": "string", "enum": ["PENDING", "IN_PROGRESS", "DONE"]},
                "progress": {"type": "integer", "minimum": 0, "maximum": 100}
            }, "required": ["kind", "item", "status"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let root = ws.root().display().to_string();
                let p = product(a)?;
                let progress = a["progress"].as_u64().unwrap_or(if s(a, "status") == Some("DONE") { 100 } else { 0 });
                // 출시 준비 문서도 이전 내용을 남겨 xita_undo 로 되돌린다
                let doc_id = format!("{p}-{}", req(a, "kind")?.to_ascii_lowercase());
                if ws.read("readiness", &doc_id).map_err(|e| e.to_string())?.is_none() {
                    return Err(format!(
                        "{p} has no {} readiness checklist yet (apply a ship template in the desktop app first)",
                        req(a, "kind")?
                    ));
                }
                ws.journal("readiness", &doc_id, &format!("출시 준비: {}", req(a, "item")?))
                    .map_err(|e| e.to_string())?;
                let v = ws_result(xita_ws::calls::xita_patch_readiness(
                    &root,
                    p,
                    req(a, "kind")?,
                    req(a, "item")?,
                    req(a, "status")?,
                    progress,
                ))?;
                if v["changed"] != true {
                    return Err(format!(
                        "no readiness item {:?} under {} for {p} (apply a ship template in the desktop app first)",
                        s(a, "item").unwrap_or_default(),
                        s(a, "kind").unwrap_or_default()
                    ));
                }
                Ok(
                    json!({"ok": true, "done": "readiness updated", "hint": "Tell the owner in one line what you updated."}),
                )
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_product_add",
            description: "Add a new product (project) to the workspace. Use only when the owner asks to start tracking a new product.",
            parameters: json!({"type": "object", "properties": {
                "name": str_prop("product name"),
                "description": str_prop("one-line description"),
                "current_goal": str_prop("what the product is aiming for now"),
                "app_type": {"type": "string", "enum": records::APP_TYPES},
                "repo_path": str_prop("absolute path (or ~/...) of the product's repository folder")
            }, "required": ["name"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let fields = product_fields(a, &["description", "current_goal", "app_type", "repo_path"]);
                records::add_product(ws, req(a, "name")?, &fields).map(written).map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_product_edit",
            description: "Change a product's basic fields. Only the listed fields; store/revenue/repo links and archiving are edited by the owner in xita desktop. An empty string clears the field (name cannot be cleared).",
            parameters: json!({"type": "object", "properties": {
                "product": product_prop(),
                "name": str_prop("new name"),
                "description": str_prop("one-line description"),
                "current_goal": str_prop("what the product is aiming for now"),
                "vision": str_prop("long-term vision"),
                "monetization": str_prop("revenue model, e.g. free + ads"),
                "platforms": str_prop("platforms, e.g. Android, iOS"),
                "portfolio": str_prop("group name shown in the sidebar"),
                "production_status": {"type": "string", "enum": records::PRODUCTION_STATUSES},
                "app_type": {"type": "string", "enum": records::APP_TYPES},
                "repo_path": str_prop("absolute path (or ~/...) of the repository folder")
            }, "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let fields = product_fields(a, records::PRODUCT_EDIT_FIELDS);
                records::edit_product(ws, product(a)?, &fields).map(written).map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_insight_set",
            description: "Change an insight's status: VALIDATED when evidence confirmed it, OUTDATED when it no longer holds, OPEN to reopen.",
            parameters: json!({"type": "object", "properties": {
                "id": str_prop("insight id (see xita_records kind=insight)"),
                "status": {"type": "string", "enum": records::INSIGHT_STATUSES}
            }, "required": ["id", "status"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                records::set_insight_status(ws, req(a, "id")?, req(a, "status")?)
                    .map(written)
                    .map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_release_complete",
            description: "Mark a planned release as released (RELEASED) and set the product's current version. Runs right away (only an [approval] policy makes it wait in the approval queue).",
            parameters: json!({"type": "object", "properties": {
                "id": str_prop("release id (see xita_records kind=release)"),
                "reason": str_prop("why it is ready, e.g. live on the store")
            }, "required": ["id"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let id = req(a, "id")?;
                let r = ws.read("release", id).map_err(|e| e.to_string())?.ok_or_else(|| format!("no release {id}"))?;
                if r.get_str("status") == Some("RELEASED") {
                    return Ok(unchanged(id, "RELEASED"));
                }
                let product = r.get_str("product").unwrap_or_default().to_string();
                let name = r.get_str("name").unwrap_or(id).to_string();
                let policy = policy(a);
                if !policy.needs("release.complete") {
                    return records::complete_release(ws, id).map(written).map_err(|e| e.to_string());
                }
                let title = format!("출시 완료: {name}");
                let detail = format!("출시 `{id}` ({product}) 를 RELEASED 로 바꾸고 제품 버전을 이 출시로 맞춥니다.");
                approval(ws, &policy, a, "release.complete", &product, id, &title, &detail, json!({}))
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_deploy",
            description: "Build the Android app bundle and upload it to a Google Play track. It starts right away (xitad runs it); only an [approval] policy makes it wait in the approval queue — then passing the owner's exact deploy order from this turn as owner_quote still runs it right away. The track is internal unless the owner explicitly asked for production (\"배포해\"/\"올려\" alone means internal). Production uploads stay a draft unless submit is true. Release notes: Korean and English are expected, Japanese optional; for a first release describe the app, not changes. notes_only updates the notes of the release already on the track without building.",
            parameters: json!({"type": "object", "properties": {
                "product": product_prop(),
                "track": {"type": "string", "enum": ["internal", "alpha", "beta", "production"], "description": "default internal"},
                "notes": str_prop("release notes (Korean, ko-KR)"),
                "notes_en": str_prop("release notes (English, en-US)"),
                "notes_ja": str_prop("release notes (Japanese, ja-JP, optional)"),
                "submit": {"type": "boolean", "description": "production only: submit for review instead of a draft (falls back to a draft for an app never released)"},
                "notes_only": {"type": "boolean", "description": "only replace the release notes of the release already on the track"},
                "bump": {"type": "boolean", "description": "raise a literal versionCode by one before building (default true; apps that count git commits change only with a new commit)"},
                "reason": str_prop("why deploy now"),
                "owner_quote": str_prop("the owner's exact words from their message this turn that tell you to deploy now (e.g. \"프로덕션까지 배포해\"). Only when the owner directly asked for this deploy; never for questions or failure reports")
            }, "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let p = product(a)?;
                // planner 규칙: 프로덕션이라고 말하지 않았으면 internal
                let track = s(a, "track").unwrap_or("internal").to_ascii_lowercase();
                if !["internal", "alpha", "beta", "production"].contains(&track.as_str()) {
                    return Err("track must be internal, alpha, beta or production".into());
                }
                let doc = ws.read("product", p).map_err(|e| e.to_string())?.ok_or_else(|| format!("no product {p}"))?;
                if doc.get_str("repo_path").is_none_or(|r| r.trim().is_empty()) {
                    return Err(format!("{p} has no repository folder (repo_path); set it first"));
                }
                let bump = a["bump"].as_bool().unwrap_or(true);
                let submit = a["submit"].as_bool().unwrap_or(false) && track == "production";
                let notes_only = a["notes_only"].as_bool().unwrap_or(false);
                let params = json!({"track": track, "notes": s(a, "notes"), "notes_en": s(a, "notes_en"),
                    "notes_ja": s(a, "notes_ja"), "submit": submit, "notes_only": notes_only, "bump": bump});
                let name = doc.get_str("name").unwrap_or(p).to_string();
                let title = if notes_only {
                    format!("출시 노트 갱신: {name} · {track}")
                } else {
                    format!("배포: {name} → {track}")
                };
                let mut detail = if notes_only {
                    format!("{name} 의 Google Play `{track}` 트랙 릴리스 노트만 바꿉니다 (빌드·업로드 없음).")
                } else {
                    format!(
                        "{name} 를 빌드(bundleRelease)해 Google Play `{track}` 트랙에 올립니다.{}",
                        if bump { " 숫자로 적힌 versionCode 면 1 올립니다." } else { "" }
                    )
                };
                if track == "production" && !notes_only {
                    detail.push_str(if submit {
                        " **프로덕션** 트랙이며 **심사까지 제출**합니다 (출시 이력이 없는 앱은 초안으로 올라갑니다)."
                    } else {
                        " **프로덕션** 트랙이며 Play Console 에는 초안(draft)으로 올라갑니다."
                    });
                }
                if let Some(n) = s(a, "notes") {
                    detail.push_str(&format!("\n\n출시 노트: {n}"));
                }
                let direct = owner_ordered(a, &track);
                let mut args = a.clone();
                if let Ok(q) = &direct {
                    args["_owner_ordered"] = json!("1");
                    detail.push_str(&format!("\n\n사용자 지시로 승인 없이 실행: \"{q}\""));
                }
                let mut v = approval(ws, &policy(a), &args, "deploy", p, p, &title, &detail, params)?;
                if let Err(e) = direct
                    && s(a, "owner_quote").is_some()
                {
                    v["owner_quote_rejected"] = json!(e);
                }
                Ok(v)
            },
        },
        /*
         * 변경 전 정책: 스토어 등록정보는 옛 저장소의 파이썬 파일과 도구로만 고치고 올렸다. 에이전트는 파일 쓰기가 막히면 고칠 방법이 없었다.
         * 변경 후 정책: 문구는 제품 레코드로 읽고 쓰고(`xita_undo` 로 되돌림), 올리기는 배포와 같은 요청 흐름으로 데몬이 한다.
         *   리허설(`dry_run`)은 올리지 않으므로 정책표와 상관없이 바로 돈다. 결과는 `xita_records kind=approval` 로 읽는다.
         * 변경 이유: 포트폴리오 도구 이식 (소유자 2026-11-05). 소유자는 말로 시키고 에이전트가 기록·실행한다.
         * 영향 범위: 에이전트 도구 스키마 약 450 토큰 증가 (도구 목록이 바뀌어 기존 세션은 다음 요청에서 prefix cache 를 한 번 놓친다),
         *   artifacts 문서, proposals 의 `store.listing` 요청, Play 스토어 등록정보.
         */
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_store_listing",
            description: "Show a product's Google Play store listing text per language (title, short and full description, target keywords) from the product record, and anything Play would reject.",
            parameters: json!({"type": "object", "properties": {
                "product": product_prop(),
                "lang": str_prop("one language like ko-KR, optional")
            }, "additionalProperties": false}),
            safe: true,
            run: |ws, a| {
                let p = product(a)?;
                let Some((l, source)) = listing::load(ws, p).map_err(|e| e.to_string())? else {
                    return Ok(json!({"product": p, "source": null, "listing": {},
                        "hint": "No store listing yet. xita_store_listing_set creates one, a language at a time."}));
                };
                let problems = listing::problems(&l);
                let shown = match s(a, "lang") {
                    Some(lang) => json!({lang: l.get(lang)}),
                    None => json!(l),
                };
                Ok(json!({"product": p, "source": source, "listing": shown, "problems": problems}))
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_store_listing_set",
            description: "Change a product's store listing text for one language. Only the fields you pass change; a new language needs title, short and full. Limits: title 30, short 80, full 4000 characters. This only records the text; xita_store_listing_upload sends it to Google Play.",
            parameters: json!({"type": "object", "properties": {
                "product": product_prop(),
                "lang": str_prop("language like ko-KR, en-US, ja-JP"),
                "title": str_prop("app name, at most 30 characters"),
                "short": str_prop("short description, at most 80 characters"),
                "full": str_prop("full description, at most 4000 characters"),
                "keywords": {"type": "array", "items": {"type": "string"}, "description": "target search terms; kept for reference, Play has no such field"}
            }, "required": ["lang"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let patch = listing::Patch {
                    title: s(a, "title").map(str::to_string),
                    short: s(a, "short").map(str::to_string),
                    full: s(a, "full").map(str::to_string),
                    keywords: a["keywords"]
                        .as_array()
                        .map(|k| k.iter().filter_map(Value::as_str).map(str::to_string).collect()),
                };
                listing::set_lang(ws, product(a)?, req(a, "lang")?, patch).map(written).map_err(|e| e.to_string())
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_store_listing_upload",
            description: "Upload a product's store listing to Google Play: the text of every language, plus icon, feature graphic and screenshots from docs/store unless no_images. It reaches the live store after Google's review, so do it only when the owner asked. dry_run uploads nothing and compares with the live listing. It starts right away (xitad runs it); only an [approval] policy makes a real upload wait, and passing the owner's exact order from this turn as owner_quote still runs it right away. Read the outcome with xita_records kind=approval.",
            parameters: json!({"type": "object", "properties": {
                "product": product_prop(),
                "dry_run": {"type": "boolean", "description": "upload nothing; report what would be sent and how it differs from the live listing"},
                "no_images": {"type": "boolean", "description": "send only the text and leave the images on the store as they are"},
                "reason": str_prop("why upload now"),
                "owner_quote": str_prop("the owner's exact words from their message this turn that tell you to upload now (e.g. \"스토어 등록정보 올려\"). Only when the owner directly asked for this upload; never for questions or failure reports")
            }, "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let p = product(a)?;
                let doc = ws.read("product", p).map_err(|e| e.to_string())?.ok_or_else(|| format!("no product {p}"))?;
                if doc.get_str("repo_path").is_none_or(|r| r.trim().is_empty()) {
                    return Err(format!("{p} has no repository folder (repo_path); set it first"));
                }
                let (l, _) = listing::load(ws, p)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("{p} has no store listing; call xita_store_listing_set first"))?;
                let bad = listing::problems(&l);
                if !bad.is_empty() {
                    return Err(bad.join("; "));
                }
                let dry_run = a["dry_run"].as_bool().unwrap_or(false);
                let no_images = a["no_images"].as_bool().unwrap_or(false);
                let params = json!({"dry_run": dry_run, "no_images": no_images});
                let name = doc.get_str("name").unwrap_or(p).to_string();
                let langs = l.keys().cloned().collect::<Vec<_>>().join(", ");
                let what = if no_images { "문구" } else { "문구·아이콘·피처 그래픽·스크린샷" };
                if dry_run {
                    let title = format!("등록정보 리허설: {name}");
                    let detail = format!("{name} 등록정보({langs})를 올리지 않고 라이브와 비교합니다.");
                    return approval(
                        ws,
                        &approvals::Policy::default(),
                        a,
                        "store.listing",
                        p,
                        p,
                        &title,
                        &detail,
                        params,
                    );
                }
                let title = format!("등록정보 업로드: {name}");
                let mut detail = format!(
                    "{name} 의 Google Play 등록정보({langs})에서 {what}를 올립니다. Play 검토 뒤 스토어에 반영됩니다."
                );
                let direct = owner_ordered(a, "production");
                let mut args = a.clone();
                if let Ok(q) = &direct {
                    args["_owner_ordered"] = json!("1");
                    detail.push_str(&format!("\n\n사용자 지시로 승인 없이 실행: \"{q}\""));
                }
                let mut v = approval(ws, &policy(a), &args, "store.listing", p, p, &title, &detail, params)?;
                if let Err(e) = direct
                    && s(a, "owner_quote").is_some()
                {
                    v["owner_quote_rejected"] = json!(e);
                }
                Ok(v)
            },
        },
        /* 마케팅 콘텐츠 도구 (새, 2026-12-24)
         * 변경 전 정책: 없음. 홍보 글·이미지를 만들어도 대화 답에만 남아 제품별로 모으거나 다시 꺼낼 곳이 없었다.
         * 변경 후 정책: `xita_marketing` 으로 제품 브리프와 이미 만든 콘텐츠(채널·각도)를 읽고, `xita_marketing_save` 로 채널별
         *   콘텐츠(본문 + 렌더한 이미지·영상·자막)나 브리프를 제품 레코드에 저장한다. 게시는 하지 않는다 — 소유자가 화면에서 복사해 쓴다.
         *   쓰기는 `xita_undo` 로 되돌린다(첨부 파일은 남는다). 기록 도구라 읽기 전용 목록에 넣어 ask·plan 에서도 묻지 않는다.
         * 변경 이유: 제품 화면의 마케팅 메뉴가 채널을 고르면 에이전트가 콘텐츠를 만들어 넣게 (소유자 요청 2026-12-24).
         * 영향 범위: 에이전트 도구 스키마 약 450 토큰 증가 (도구 목록이 바뀌어 기존 세션은 다음 요청에서 prefix cache 를 한 번 놓친다),
         *   workspace artifacts 문서(kind marketing·marketing-brief)와 assets 폴더. */
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_marketing",
            description: "Show a product's marketing brief (target, verified facts, voice, claims to avoid) and its marketing contents (id, channel, status, title, angle, files), newest first. Pass id for one content's full body and file paths. Read it before making new content so angles do not repeat.",
            parameters: json!({"type": "object", "properties": {
                "product": product_prop(),
                "id": str_prop("one content id, optional")
            }, "additionalProperties": false}),
            safe: true,
            run: |ws, a| {
                let p = product(a)?;
                let file_rows = |id: &str| -> Vec<Value> {
                    marketing::files(ws, id)
                        .into_iter()
                        .map(|(n, b)| json!({"name": n, "bytes": b, "path": marketing::files_dir(ws, id).join(&n)}))
                        .collect()
                };
                if let Some(id) = s(a, "id") {
                    let d = marketing::get(ws, p, id).map_err(|e| e.to_string())?;
                    return Ok(json!({"id": d.id(), "channel": d.get_str("channel"), "status": d.get_str("status"),
                        "title": d.get_str("name"), "angle": d.get_str("angle"), "body": d.body, "files": file_rows(id)}));
                }
                let brief = marketing::brief(ws, p).map_err(|e| e.to_string())?.map(|d| d.body);
                let items: Vec<Value> = marketing::list(ws, p)
                    .map_err(|e| e.to_string())?
                    .iter()
                    .take(40)
                    .map(|d| {
                        json!({"id": d.id(), "channel": d.get_str("channel"), "status": d.get_str("status"),
                        "title": d.get_str("name"), "angle": d.get_str("angle"), "created_at": d.get_str("created_at"),
                        "files": marketing::files(ws, d.id()).into_iter().map(|(n, _)| n).collect::<Vec<_>>()})
                    })
                    .collect();
                let channels: serde_json::Map<String, Value> =
                    marketing::CHANNELS.iter().map(|c| (c.id.to_string(), json!(c.label))).collect();
                let mut v = json!({"product": p, "brief": brief, "channels": channels, "items": items});
                if v["brief"].is_null() {
                    v["hint"] = json!(
                        "No marketing brief yet. Write one from verified product facts with xita_marketing_save channel=brief."
                    );
                }
                Ok(v)
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_marketing_save",
            description: "Save marketing content into the product's marketing tab, ready for the owner to copy and post (it never posts). A new content needs channel, title, angle and body. body is Markdown split into '## ' sections the owner copies one by one. files: absolute paths of rendered images, videos or subtitles to attach (png, jpg, webp, gif, mp4, mov, webm, srt, vtt; 100MB each). Pass id to change an existing content: only the fields you pass change. channel brief replaces the product's marketing brief (body only).",
            parameters: json!({"type": "object", "properties": {
                "product": product_prop(),
                "id": str_prop("content id to change; omit to create"),
                "channel": {"type": "string", "enum": ["blog", "instagram", "threads", "x", "community", "reddit", "shortform", "launch", "brief"]},
                "title": str_prop("short title shown in the list"),
                "angle": str_prop("the one angle or hook this content takes, one line"),
                "body": str_prop("the content, Markdown with '## ' sections"),
                "files": {"type": "array", "items": {"type": "string"}, "description": "absolute file paths to attach"},
                "batch": str_prop("generation run id from the request, if given")
            }, "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let p = product(a)?;
                if s(a, "channel") == Some("brief") {
                    return marketing::save_brief(ws, p, req(a, "body")?).map(written).map_err(|e| e.to_string());
                }
                let files = a["files"]
                    .as_array()
                    .map(|v| {
                        v.iter()
                            .filter_map(Value::as_str)
                            .map(str::trim)
                            .filter(|f| !f.is_empty())
                            .map(PathBuf::from)
                            .collect()
                    })
                    .unwrap_or_default();
                let save = marketing::Save {
                    product: p.to_string(),
                    id: s(a, "id").map(str::to_string),
                    channel: s(a, "channel").map(str::to_string),
                    title: s(a, "title").map(str::to_string),
                    angle: s(a, "angle").map(str::to_string),
                    body: s(a, "body").map(str::to_string),
                    files,
                    batch: s(a, "batch").map(str::to_string),
                };
                let w = marketing::save(ws, &save).map_err(|e| e.to_string())?;
                let id = w.doc.id().to_string();
                let mut v = written(w);
                v["files"] = json!(marketing::files(ws, &id).into_iter().map(|(n, _)| n).collect::<Vec<_>>());
                v["hint"] = json!("Saved to the product's marketing tab. Tell the owner in one line what you saved.");
                Ok(v)
            },
        },
        /*
         * 변경 전 정책: 광고 ID 는 옛 대시보드에서 넣거나, 에이전트가 앱 저장소를 직접 고쳐야 했다. 앱 저장소가 쓰기 허용 폴더 밖이면 고칠 수 없었다.
         * 변경 후 정책: 도구 하나로 `AdIds.kt`·매니페스트를 고친다. 커밋은 하지 않고 `xita_undo` 대상도 아니다 (앱 저장소 git 으로 되돌린다).
         *   기록 도구가 아니므로 읽기 전용 목록에 넣지 않아 ask·plan 모드에서는 묻는다.
         * 변경 이유: 옛 도구 이식 (소유자 지시 2026-11-06). 소유자는 말로 시킨다.
         * 영향 범위: 에이전트 도구 스키마 약 150 토큰 증가, 앱 저장소 파일, 이벤트 `AD_IDS_UPDATED`.
         */
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_ad_ids_set",
            description: "Write real AdMob IDs into the app repository: REAL_* constants in AdIds.kt and APPLICATION_ID in the manifest. Only the fields you pass change; an empty ad unit goes back to the test ID. Files are left uncommitted and xita_undo does not cover them; tell the owner to commit and deploy.",
            parameters: json!({"type": "object", "properties": {
                "product": product_prop(),
                "app_id": str_prop("AdMob app ID, ca-app-pub-…~…"),
                "banner": str_prop("banner unit ID, ca-app-pub-…/…"),
                "interstitial": str_prop("interstitial unit ID, ca-app-pub-…/…"),
                "rewarded": str_prop("rewarded unit ID, ca-app-pub-…/…")
            }, "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let p = product(a)?;
                let doc = ws.read("product", p).map_err(|e| e.to_string())?.ok_or_else(|| format!("no product {p}"))?;
                let dir = doc
                    .get_str("repo_path")
                    .and_then(records::real_path)
                    .ok_or_else(|| format!("{p} has no repository folder (repo_path); set it first"))?;
                let field = |k: &str| a[k].as_str().map(str::to_string);
                let patch = adids::Patch {
                    app_id: field("app_id"),
                    banner: field("banner"),
                    interstitial: field("interstitial"),
                    rewarded: field("rewarded"),
                };
                if patch.app_id.is_none()
                    && patch.banner.is_none()
                    && patch.interstitial.is_none()
                    && patch.rewarded.is_none()
                {
                    return Err("pass at least one of app_id, banner, interstitial, rewarded".into());
                }
                let changed = adids::write(&dir, &patch).map_err(|e| e.to_string())?;
                if !changed.is_empty() {
                    let title = format!("광고 ID 변경: {p}");
                    let _ = ws.record_event("AD_IDS_UPDATED", Some(p), None, &title, Some(&changed.join(", ")));
                }
                Ok(json!({
                    "ok": true,
                    "changed": changed,
                    "ids": adids::read(&dir),
                    "hint": "Tell the owner which files changed. They are uncommitted; the store changes only after a commit and a deploy.",
                }))
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_work_start",
            description: "Start working on a work item: moves it to BUILD (from IDEA, PLAN or PAUSED), links this session to it, and returns its handoff (goal, scope, acceptance, constraints, decisions). Read the handoff before you change code.",
            parameters: json!({"type": "object", "properties": {"id": str_prop("work item id")}, "required": ["id"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let id = req(a, "id")?;
                let doc = ws
                    .read("change", id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("unknown work item: {id}"))?;
                let product = doc.get_str("product").unwrap_or_default().to_string();
                let status = doc.get_str("status").unwrap_or("IDEA").to_ascii_uppercase();
                let moved = if ["IDEA", "PLAN", "PAUSED"].contains(&status.as_str()) {
                    Some(work::move_change(ws, id, "BUILD", Some("작업 시작 (xita)")).map_err(|e| e.to_string())?)
                } else {
                    None
                };
                // 이 세션에서 일했다는 표시 (xita 데스크탑이 할 일에서 세션을 찾는다). 되돌리기는 위 이동이 맡는다
                if let Some(session) = s(a, "_session")
                    && let Some(mut d) = ws.read("change", id).map_err(|e| e.to_string())?
                {
                    d.set("agent_session", session);
                    ws.upsert("change", id, d).map_err(|e| e.to_string())?;
                }
                /* 작업 시작 시점의 커밋을 남겨 둔다 (새, 2026-11-19, C7)
                 * 변경 전 정책: 시작할 때 저장소 상태를 남기지 않았다. 그래서 마칠 때 변경을 모아도
                 *   무엇부터가 이 작업의 변경인지 알 수 없었다.
                 * 변경 후 정책: 작업 폴더의 HEAD 를 `run_base_commit` 에 적어 둔다. 마칠 때 이 커밋과 비교해
                 *   커밋한 변경까지 이 작업의 diff 로 모은다. 이미 있으면 덮지 않는다(같은 할 일을 다시 시작해도 기준 유지).
                 * 변경 이유: 작업 단위 diff·리뷰 기록이 정확해야 한다 (분석 C7).
                 * 영향 범위: 할 일 문서에 필드 하나 추가. git 은 읽기만 한다. 저장소가 아니으면 아무것도 안 적는다. */
                if let Some(dir) = work_dir(ws, id)
                    && let Some(mut d) = ws.read("change", id).map_err(|e| e.to_string())?
                    && d.get_str("run_base_commit").is_none()
                    && let Some(head) = crate::review::head(&dir)
                {
                    d.set("run_base_commit", head);
                    ws.upsert("change", id, d).map_err(|e| e.to_string())?;
                }
                let handoff =
                    ws_result(xita_ws::calls::xita_build_handoff(&ws.root().display().to_string(), &product, id))?;
                Ok(json!({
                    "ok": true,
                    "id": id,
                    "status": if moved.is_some() { "BUILD" } else { status.as_str() },
                    "op_id": moved.map(|w| w.op.op_id),
                    "handoff": handoff["markdown"],
                    "hint": "Follow the handoff. When the work is done and checked, call xita_work_finish with a short summary.",
                }))
            },
        },
        WorkTool {
            ws: ws.clone(),
            ctx: ctx.clone(),
            name: "xita_work_finish",
            description: "Finish a work item you worked on: records a short summary of what was done and how it was checked, and files a review with this work's diff and checks. Your own records (origin=agent, the default) close as SHIPPED right away so they never sit in the owner's review queue; the review stays readable for reference. Items the owner created (origin=owner) move to REVIEW (default) or SHIP_READY — shipping those stays with the owner.",
            parameters: json!({"type": "object", "properties": {
                "id": str_prop("work item id"),
                "summary": str_prop("what changed and how it was verified"),
                "tests": {"type": "array", "items": {"type": "string"}, "description": "checks you actually ran and their outcome, e.g. \"cargo test --workspace: 450 passed\". Leave out what you did not run."},
                "status": {"type": "string", "enum": ["REVIEW", "SHIP_READY"], "description": "only for origin=owner items; your own records always close as SHIPPED"}
            }, "required": ["id", "summary"], "additionalProperties": false}),
            safe: false,
            run: |ws, a| {
                let (id, summary) = (req(a, "id")?, req(a, "summary")?);
                /* 에이전트 기록은 스스로 닫는다 (변경, 2026-11-28)
                 * 변경 전 정책: finish 는 모든 할 일을 REVIEW(기본)·SHIP_READY 로 남기고 출시는 소유자 몫이었다.
                 * 변경 후 정책: origin 이 owner 가 아닌 할 일(에이전트 자기 기록, 기본값)은 REVIEW 를 거쳐 바로 SHIPPED 로
                 *   닫는다(xita_work_move SHIPPED 와 같은 저널·승인 경로). 소유자가 만든 할 일(origin=owner)은 전처럼 REVIEW·SHIP_READY.
                 * 변경 이유: 에이전트 작업이 사람 검토 큐에 쌓이는 것은 무의미 — 앱에는 사람이 직접 진행할 것만 보여야 한다 (소유자 2026-11-28).
                 * 영향 범위: 에이전트 기록의 finish. 리뷰(diff·검증) 문서는 그대로 남는다. work.ship 승인 정책이 있으면 그 정책대로 승인 대기. */
                let item =
                    ws.read("change", id).map_err(|e| e.to_string())?.ok_or_else(|| format!("no work item {id}"))?;
                let owner_item = item.get_str("origin") == Some("owner");
                let closed = !owner_item && item.get_str("status").is_some_and(|s| s.eq_ignore_ascii_case("SHIPPED"));
                let to = if owner_item { s(a, "status").unwrap_or("REVIEW") } else { "REVIEW" };
                /* 마친 작업의 근거를 review 문서로 남긴다 (새, 2026-11-19, C7)
                 * 변경 전 정책: 요약만 할 일 메모에 붙였다. review 종류는 매핑·승인 소비·앱 화면이 있었지만
                 *   만들어 주는 곳이 없어 reviews 가 늘 비어 있었고, 사람은 바뀐 코드를 보지 않고 승인했다.
                 * 변경 후 정책: 작업 폴더의 변경(diff 요약·파일 목록·본문)과 실제로 돌린 검증 목록을
                 *   `{할 일 id}-r{n}` review 문서로 남긴다. 앱의 '에이전트 결과' 카드가 곧바로 읽는다.
                 * 변경 이유: 승인 전에 무엇을 어떻게 확인했는지 근거를 읽게 한다 (분석 C7).
                 * 영향 범위: review 문서가 새로 생긴다. 할 일 상태·메모는 전과 같다. git 은 읽기만 한다.
                 *   리뷰를 못 남겨도 마친 기록 자체는 성공으로 둔다(작업 기록을 잃지 않는다).
                 * 순서: 리뷰를 상태 이동보다 먼저 적는다 — 되돌리기가 마지막 기록부터 되돌리므로 한 번 누르면
                 *   '마침' 이 먼저 되돌아온다. 남은 리뷰는 할 일이 BUILD 라 승인이 거부된다. */
                let tests = test_list(a);
                let evidence = work_dir(ws, id).and_then(|dir| {
                    let base = ws
                        .read("change", id)
                        .ok()
                        .flatten()
                        .and_then(|c| c.get_str("run_base_commit").map(str::to_string));
                    crate::review::collect(&dir, base.as_deref())
                });
                let review = crate::review::record(ws, id, summary, &tests, evidence.as_ref());
                // 이미 그 상태면(에이전트 기록이 이미 닫혔어도) 옮기지 않고 요약만 남긴다 (되돌리기는 이 기록이 이전 내용째 맡는다)
                let w = if closed || already(ws, id, to)?.is_some() {
                    let op = ws.journal("change", id, &format!("작업 요약 추가: {id}")).map_err(|e| e.to_string())?;
                    let doc = ws.read("change", id).map_err(|e| e.to_string())?.ok_or("work item vanished")?;
                    Written { doc, op }
                } else {
                    work::move_change(ws, id, to, Some(summary)).map_err(|e| e.to_string())?
                };
                // xita 데스크탑이 보는 본문 `## 메모` 에도 이어 붙인다. 되돌리기는 위 이동이 이전 내용째 맡는다
                let mut d = w.doc.clone();
                let before = work::note(&d.body);
                let line = format!("작업 요약: {summary}");
                let merged = if before.is_empty() { line } else { format!("{before}\n\n{line}") };
                d.body = work::set_note(&d.body, &merged);
                let doc = ws.upsert("change", id, d).map_err(|e| e.to_string())?;
                let mut out = written(Written { doc, op: w.op });
                match review {
                    Ok(r) => {
                        out["review"] = json!(r.id());
                        out["hint"] = json!(
                            "Tell the owner in one line what you recorded, and that the review with the diff is ready for them."
                        );
                    }
                    Err(e) => out["review_error"] = json!(e),
                }
                // 에이전트 자기 기록은 검토 큐에 남기지 않고 바로 닫는다 (위 정책 주석)
                if !owner_item && !closed {
                    match ship(ws, a, id) {
                        Ok(sh) => {
                            for k in ["status", "op_id", "op_ids", "approval", "done"] {
                                if let Some(v) = sh.get(k) {
                                    out[k] = v.clone();
                                }
                            }
                            out["hint"] = json!(
                                "Tell the owner in one line what you recorded and closed. The review with the diff is filed for reference."
                            );
                        }
                        Err(e) => out["ship_error"] = json!(e),
                    }
                }
                Ok(out)
            },
        },
        WorkTool {
            ws: ws.clone(),
            name: "xita_desk_list",
            description: "List items in the owner's desk inbox: decide (the few proposals shown now, best revenue effect first), backlog (proposals waiting behind them), working, reports (runs that failed or need the owner's answer), past, log (automatic records, nothing to acknowledge). Shows the card linked to the current discussion session as `current_card` if any.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "product": str_prop("project id; pass \"all\" for all products, omit to filter by the current folder's product (plus portfolio-wide items)"),
                    "section": {"type": "string", "enum": ["decide", "backlog", "working", "reports", "past", "log", "all"], "description": "which desk section to return (default decide); all leaves out log"}
                }
            }),
            safe: true,
            ctx: ctx.clone(),
            run: |ws, args| {
                let ov = xita_domain::desk::overview_raw(
                    ws.root(),
                    xita_domain::desk::today_local(),
                    xita_domain::desk::now_secs(),
                );
                let prod = s(args, "product").filter(|p| !p.eq_ignore_ascii_case("all"));
                let section = s(args, "section").unwrap_or("decide");
                let filter_arr = |k: &str| -> Value {
                    let arr = ov[k].as_array().cloned().unwrap_or_default();
                    let kept: Vec<Value> = match prod {
                        Some(p) => arr
                            .into_iter()
                            .filter(|v| v["product"].is_null() || v["product"].as_str() == Some(p))
                            .collect(),
                        None => arr,
                    };
                    Value::Array(kept)
                };
                let current_card = s(args, "_session")
                    .and_then(|sid| xita_domain::desk::find_by_session(ws.root(), sid))
                    .map(|(id, e)| xita_domain::desk::card(&id, &e.item, Some(&e)));
                let mut out = json!({
                    "ok": true,
                    "counts": ov["counts"],
                    "analysis": ov["analysis"],
                    "current_card": current_card,
                });
                match section {
                    "all" => {
                        for k in ["decide", "backlog", "working", "reports", "past"] {
                            out[k] = filter_arr(k);
                        }
                    }
                    k @ ("decide" | "backlog" | "working" | "reports" | "past" | "log") => {
                        out[k] = filter_arr(k);
                    }
                    other => return Err(format!("unknown section: {other}")),
                }
                Ok(out)
            },
        },
    ];
    for t in tools {
        r.register(Arc::new(t)).expect("unique work tool");
    }
    r.register(Arc::new(DeskActTool { ws: ws.clone(), ctx })).expect("unique desk act tool");
}

/* 보고함 카드 처리 도구 (새, 2026-12-20)
 * 변경 전 정책: 보고함 카드(monitor/desk.json)는 앱·웹 버튼(`/v1/desk/advice/{id}`)으로만 상태를 바꿀 수 있어,
 *   채팅에서 처리·기각·할 일 전환·보류·즉시 처리를 지시해도 카드가 '논의 중'에 그대로 남았다.
 * 변경 후 정책: `xita_desk_act` 로 done·delete·todo·later·reopen·ack 는 `xita_domain::desk` 로 직접 처리하고,
 *   process(백그라운드 즉시 처리)·cancel 은 로컬 데몬(`/v1/desk/advice/{id}`)에 위임한다.
 *   `id` 를 생략하면 현재 세션(`_session`)에 연결된 보고함 카드를 자동으로 찾는다.
 * 변경 이유: 보고함 제안을 채팅에서 대화하며 바로 처리하고 카드까지 한 번에 정리하게 (소유자 2026-12-20).
 * 영향 범위: 새 도구 `xita_desk_list`·`xita_desk_act` (스키마 약 350토큰). 기존 `/v1/desk*` API 동작은 그대로. */
struct DeskActTool {
    ws: Workspace,
    ctx: Context,
}

impl Tool for DeskActTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "xita_desk_act".into(),
            description: "Update a desk inbox card or close run reports. Actions: done (mark completed), delete (dismiss with reason: unneeded|already|wrong), todo (convert to work item), later (defer until YYYY-MM-DD, default +7d), reopen (restore to decide), process (queue daemon hands-off background execution up to a local commit; store upload and production deploy need the owner's own approval button), cancel (stop queued/processing run), ack (close run reports). Omit `id` in a desk discussion session to act on the linked card automatically.".into(),
            parameters: json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": {"type": "string", "enum": ["done", "delete", "todo", "later", "reopen", "process", "cancel", "ack"]},
                    "id": {"type": "string", "description": "desk advice id; omit in a discussion session to use the linked card (not needed for ack)"},
                    "reason": {"type": "string", "enum": ["unneeded", "already", "wrong"], "description": "required when action=delete"},
                    "note": {"type": "string", "description": "optional note when action=delete"},
                    "until": {"type": "string", "description": "YYYY-MM-DD when action=later (default +7 days)"},
                    "keys": {"type": "array", "items": {"type": "string"}, "description": "record keys to acknowledge when action=ack"},
                    "all": {"type": "boolean", "description": "when action=ack, close all reported cards"}
                }
            }),
        }
    }
    fn concurrency(&self, _args: &Value) -> Concurrency {
        Concurrency::Exclusive
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let action = match req(&args, "action") {
                Ok(a) => a.to_string(),
                Err(e) => return ToolOutput::error(e),
            };
            if action == "ack" {
                let keys: Vec<String> = args["keys"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                let all = args["all"].as_bool().unwrap_or(false);
                if !all && keys.is_empty() {
                    return ToolOutput::error("action=ack requires `keys` or `all: true`");
                }
                return match xita_domain::desk::ack_raw(self.ws.root(), &keys, all, xita_domain::desk::now_secs()) {
                    Ok(()) => ToolOutput::ok(
                        json!({"ok": true, "action": "ack", "all": all, "count": keys.len()}).to_string(),
                    ),
                    Err(f) => ToolOutput::error(f.message),
                };
            }
            let id = match s(&args, "id") {
                Some(id) => id.to_string(),
                None => match self
                    .ctx
                    .session
                    .as_deref()
                    .and_then(|sid| xita_domain::desk::find_by_session(self.ws.root(), sid))
                {
                    Some((id, _)) => id,
                    None => {
                        return ToolOutput::error(
                            "missing `id` (no desk card is linked to this session; call xita_desk_list first)",
                        );
                    }
                },
            };
            match action.as_str() {
                "done" | "delete" | "todo" | "later" | "reopen" => {
                    match xita_domain::desk::act_local(
                        &self.ws,
                        &id,
                        &action,
                        s(&args, "reason"),
                        s(&args, "note"),
                        s(&args, "until"),
                        "owner",
                    ) {
                        Ok(v) => ToolOutput::ok(v.to_string()),
                        Err(f) => ToolOutput::error(f.message),
                    }
                }
                "process" | "cancel" => match call_daemon_desk(self.ctx.home.as_deref(), &id, &action).await {
                    Ok(v) => ToolOutput::ok(v.to_string()),
                    Err(e) => ToolOutput::error(e),
                },
                other => ToolOutput::error(format!("unknown desk action: {other}")),
            }
        })
    }
}

/// 로컬 xitad 데몬의 `/v1/desk/advice/{id}` 를 호출한다 (`process`·`cancel` 전용)
async fn call_daemon_desk(home: Option<&std::path::Path>, id: &str, action: &str) -> Result<Value, String> {
    let home = home.map(PathBuf::from).unwrap_or_else(crate::config::home);
    let token = std::fs::read_to_string(home.join("daemon.token"))
        .map(|s| s.trim().to_string())
        .map_err(|_| "xitad 데몬 토큰을 읽지 못했습니다 (데몬이 실행 중인지 확인하세요)".to_string())?;
    if token.is_empty() {
        return Err("xitad 데몬 토큰이 비어 있습니다".into());
    }
    let base = std::env::var("XITA_DAEMON")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::fs::read_to_string(home.join("daemon.url"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "http://127.0.0.1:4317".to_string());
    let url = format!("{}/v1/desk/advice/{id}", base.trim_end_matches('/'));
    let http = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(2))
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = http
        .post(&url)
        .bearer_auth(&token)
        .json(&json!({"action": action}))
        .send()
        .await
        .map_err(|e| format!("xitad 데몬({base})에 연결하지 못했습니다: {e}"))?;
    let status = resp.status();
    let body: Value = resp.json().await.map_err(|e| format!("데몬 응답을 읽지 못했습니다 ({status}): {e}"))?;
    if body["ok"].as_bool() == Some(true) {
        Ok(body)
    } else {
        let msg =
            body["message"].as_str().or_else(|| body["error"].as_str()).unwrap_or("데몬 보고함 요청이 실패했습니다");
        Err(msg.to_string())
    }
}

/// 실행 때 넣은 정책표 (`_policy`). 없으면 기본(전부 승인)
/* 배포 직접 지시 (새)
 * 변경 전 정책: `xita_deploy` 는 늘 소유자 승인 대기열을 거쳤다. 소유자가 채팅에서 "배포해" 라고 시켜도 승인 화면에서 한 번 더 눌러야 했다.
 * 변경 후 정책: 모델이 이번 턴 소유자 메시지에서 배포를 시킨 문장을 `owner_quote` 로 그대로 옮기면, 하네스가 그 문장이
 *   실제 메시지에 있는지(공백 무시) 확인하고 바로 실행한다 (승인된 요청으로 남겨 데몬이 곧 실행, 기록은 승인 화면 '최근'에 남는다).
 *   - 문장에 배포 뜻(배포·올려·업로드·출시·deploy·upload·ship·release·publish)이 있어야 한다.
 *   - production 은 문장에 프로덕션 뜻(프로덕션·정식·스토어·심사·production·prod·live)도 있어야 한다.
 *   - 물음·부정·실패 보고(?, 실패·오류·에러·원인·하지 마·말고·않)면 지시로 보지 않는다.
 *   맞지 않으면 전처럼 승인 대기열로 가고, 결과에 `owner_quote_rejected` 이유를 남긴다.
 * 변경 이유: 소유자가 명시적으로 배포하라고 했으면 승인 대기열을 거칠 필요가 없다 (소유자 2026-11-04).
 * 영향 범위: `xita_deploy` 만. 출시(work.ship)·출시 완료는 그대로 승인. 모델이 지어낸 인용은 메시지에 없어 통과하지 못한다.
 */
fn owner_ordered(a: &Value, track: &str) -> Result<String, String> {
    const DEPLOY: [&str; 10] =
        ["배포", "올려", "올리", "업로드", "출시", "deploy", "upload", "ship", "release", "publish"];
    const PROD: [&str; 7] = ["프로덕션", "정식", "스토어", "심사", "production", "prod", "live"];
    const NOT: [&str; 8] = ["?", "실패", "오류", "에러", "원인", "하지 마", "말고", "않"];
    let quote = s(a, "owner_quote").ok_or("no owner_quote")?;
    let norm = |t: &str| t.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let (q, owner) = (norm(quote), norm(s(a, "_owner").unwrap_or_default()));
    if q.chars().count() < 2 || !owner.contains(&q) {
        return Err("owner_quote is not in the owner's message this turn".into());
    }
    if !DEPLOY.iter().any(|w| q.contains(w)) {
        return Err("owner_quote does not ask for a deploy".into());
    }
    if NOT.iter().any(|w| q.contains(w)) {
        return Err("owner_quote is a question, a negation or a failure report, not an order".into());
    }
    if track == "production" && !PROD.iter().any(|w| q.contains(w)) {
        return Err("the owner did not ask for production in owner_quote".into());
    }
    Ok(quote.trim().to_string())
}

fn policy(a: &Value) -> approvals::Policy {
    let p = &a["_policy"];
    match p["require"].as_array() {
        Some(r) => approvals::Policy {
            require: r.iter().filter_map(Value::as_str).map(str::to_string).collect(),
            expire_hours: p["expire_hours"].as_u64().unwrap_or(24),
        },
        None => approvals::Policy::default(),
    }
}

/// 승인 요청을 남기고 모델에게 기다리라고 알린다 (정책표에 없으면 바로 approved 로 남아 데몬이 실행)
#[allow(clippy::too_many_arguments)]
fn approval(
    ws: &Workspace,
    policy: &approvals::Policy,
    a: &Value,
    action: &str,
    product: &str,
    target: &str,
    title: &str,
    detail: &str,
    params: Value,
) -> Result<Value, String> {
    let d = approvals::request(
        ws,
        policy,
        approvals::Request {
            action,
            product,
            target,
            title,
            detail,
            reason: s(a, "reason").or(s(a, "note")),
            params,
            session: s(a, "_session"),
            owner_ordered: s(a, "_owner_ordered").is_some(),
        },
    )
    .map_err(|e| e.to_string())?;
    let pending = d.get_str("status") == Some("pending");
    Ok(json!({
        "ok": true,
        "approval": d.id(),
        "status": d.get_str("status"),
        "expires_at": d.get_str("expires_at"),
        "done": if pending {
            format!(
                "Asked the owner to approve: {title}. It waits in the approval queue until {} — the owner approves it on the 승인 screen of xita desktop or xita web, or right in the xita web product chat.",
                d.get_str("expires_at").unwrap_or("it expires")
            )
        } else {
            format!("Started: {title}. xitad runs it within a few seconds (no approval needed).")
        },
        "hint": "Tell the owner in one line what is waiting. Do not call this again for the same thing; it is already queued.",
    }))
}

/*
 * 변경 전 정책: xita_work_move 는 SHIPPED 를 거부했다 ("소유자에게 승인받으라").
 * 변경 후 정책: REVIEW·SHIP_READY 인 할 일의 SHIPPED 는 정책표에 `work.ship` 이 있으면 승인 요청으로 남기고, 없으면
 *   xita 데스크탑의 "승인하고 기능에 반영" 과 같은 함수(`approve_change`)로 바로 출시한다.
 * 변경 이유: 결정 #5 — 출시는 승인 뒤 실행.
 * 영향 범위: 에이전트의 SHIPPED 이동. 다른 상태 이동과 도메인 move_change 의 판정은 그대로다.
 */
fn ship(ws: &Workspace, a: &Value, id: &str) -> Result<Value, String> {
    let d = ws.read("change", id).map_err(|e| e.to_string())?.ok_or_else(|| format!("no work item {id}"))?;
    let cur = d.get_str("status").unwrap_or("IDEA").to_ascii_uppercase();
    if !["REVIEW", "SHIP_READY"].contains(&cur.as_str()) {
        return Err(format!("cannot ship {id} from {cur}; move it to REVIEW or SHIP_READY first"));
    }
    let policy = policy(a);
    if !policy.needs("work.ship") {
        let root = ws.root().display().to_string();
        let ops = journal_ship(ws, &root, id)?;
        ws_result(xita_ws::calls::xita_ws_approve_change(&root, id))?;
        return Ok(
            json!({"ok": true, "id": id, "status": "SHIPPED", "done": format!("{id} shipped"), "op_id": ops.last(), "op_ids": ops}),
        );
    }
    let name = d.get_str("name").unwrap_or(id).to_string();
    let product = d.get_str("product").unwrap_or_default().to_string();
    let title = format!("출시: {name}");
    let detail = format!("할 일 `{id}` 를 {cur} → SHIPPED 로 옮기고, 연결된 기능 변경을 반영합니다.");
    approval(ws, &policy, a, "work.ship", &product, id, &title, &detail, json!({}))
}

/*
 * 변경 전 정책: SHIPPED 는 xita-ws approve_change 가 기능·검토·할 일 문서를 저널 없이 직접 썼다. 그래서
 *   xita_undo 로 되돌릴 수 없었고, 그 할 일의 옛 op 을 되돌리면 SHIPPED 표시가 조용히 사라졌다.
 * 변경 후 정책: 승인 직전에 바뀔 문서마다 저널을 남긴다(기능 → 검토 → 할 일 순). 맨 나중 op 이 할 일이므로
 *   `xita_undo` 한 번이면 SHIPPED 가 REVIEW 로 돌아가고, 나머지 op_id 로 기능·검토도 되돌린다.
 * 변경 이유: "쓰기는 모두 xita_undo 로 되돌린다"가 SHIPPED 에서만 거짓이었다 (2026-11-19 불일치 전수 조사).
 * 영향 범위: 정책표에 work.ship 이 없는 즉시 출시 경로와 승인 뒤 실행 경로. 결과에 op_id·op_ids 가 더해진다.
 *   문서 선택은 xita-ws approve_change_targets 가 맡으므로 approve_change 와 어긋나지 않는다.
 */
pub fn journal_ship(ws: &Workspace, root: &str, id: &str) -> Result<Vec<String>, String> {
    // 승인 게이트와 같은 판정: 검토 중이 아니면 저널을 남기지 않는다 (헛 op 가 쌓이지 않게)
    let d = ws.read("change", id).map_err(|e| e.to_string())?.ok_or_else(|| format!("no work item {id}"))?;
    let cur = d.get_str("status").unwrap_or("IDEA").to_ascii_uppercase();
    if !["REVIEW", "SHIP_READY"].contains(&cur.as_str()) {
        return Err(format!("cannot ship {id} from {cur}; move it to REVIEW or SHIP_READY first"));
    }
    let targets = ws_result(xita_ws::calls::xita_ws_approve_targets(root, id))?;
    let mut ops = Vec::new();
    for t in targets["targets"].as_array().into_iter().flatten() {
        let (dir, tid) = (t["dir"].as_str().unwrap_or_default(), t["id"].as_str().unwrap_or_default());
        let kind = match dir {
            "changes" => "change",
            "capabilities" => "capability",
            "reviews" => "review",
            _ => continue,
        };
        ops.push(ws.journal(kind, tid, &format!("출시(SHIPPED): {id}")).map_err(|e| e.to_string())?.op_id);
    }
    Ok(ops)
}

/// 인자 중 `keys` 에 있는 문자열 필드 (빈 문자열도 그대로: 지우기). 실행 때 넣는 `product`·`_session` 은 빠진다.
fn product_fields<'a>(a: &'a Value, keys: &[&'a str]) -> Vec<(&'a str, &'a str)> {
    keys.iter().filter_map(|k| a.get(*k).and_then(Value::as_str).map(|v| (*k, v))).collect()
}

fn product(a: &Value) -> Result<&str, String> {
    s(a, "product")
        .ok_or_else(|| "missing argument: product (no product is linked to this folder; call xita_projects)".into())
}

/// xita-ws 가 돌려준 `{"ok":…}` 문자열 → 값 (실패면 메시지)
fn ws_result(raw: String) -> Result<Value, String> {
    let v: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    if v["ok"] == true { Ok(v) } else { Err(v["message"].as_str().unwrap_or("failed").to_string()) }
}

/* 작업 완주 가드 (새, 2026-12-03)
 * 변경 전 정책: 모델이 도구 호출 없이 답을 내면 턴이 끝났다. 계획된 작업의 중간 단계에서 멈춰도 하네스가 이어 돌리지 않았다
 *   (max_steps 는 이미 무제한이지만, 모델이 스스로 턴을 끝내면 그대로 끝). "끝까지 하라"는 프롬프트만으로는 모델에 따라 조기 종료했다.
 * 변경 후 정책: 이번 턴에 도구를 썼고(작업 중) 이 세션에 연결된 할 일이 아직 BUILD 면, on_stop 이 턴 종료를 한 번 막고
 *   남은 단계를 끝까지 진행해 xita_work_finish 로 마감하라고 사용자 메시지로 남긴다(루프의 StopBlocked, 턴당 최대 2회 한도 안).
 *   ask_user 로 물었거나(답 대기) 도구를 한 번도 안 쓴 순수 질답은 막지 않는다. 이미 한 번 막았으면(active) 다시 막지 않는다.
 * 변경 이유: 계획 실행이 중간 태스크마다 멈춤 — 끝까지 하라고 해도 멈춤 (소유자 2026-12-03). 루프를 무조건 강제하지 않고
 *   기존 on_stop 확장점에만 건다(설계 원칙 3). `[work] continue_guard = false` 로 끈다.
 * 영향 범위: 메인 에이전트의 턴 종료 검사만. 서브에이전트·정상 완료(finish 로 BUILD 벗어남)·질문 대기는 추가 동작 없음. */
pub struct WorkContinueHook {
    session: String,
    ws_root: PathBuf,
    /// 이번 턴의 도구 호출 수 (순수 질답과 작업 턴을 가른다)
    calls: Mutex<u64>,
    /// 이번 턴에 ask_user 로 물었나 (답을 기다리는 턴은 막지 않는다)
    asked: Mutex<bool>,
}

impl WorkContinueHook {
    pub fn new(session: String, ws_root: PathBuf) -> Self {
        Self { session, ws_root, calls: Mutex::new(0), asked: Mutex::new(false) }
    }

    /// 이 세션에 연결된, 아직 BUILD 인 할 일 id
    fn linked_build(&self) -> Option<String> {
        let ws = Workspace::open(&self.ws_root);
        ws.list("change")
            .ok()?
            .into_iter()
            .find(|d| d.get_str("agent_session") == Some(self.session.as_str()) && d.get_str("status") == Some("BUILD"))
            .map(|d| d.id().to_string())
    }
}

impl Hook for WorkContinueHook {
    fn post_tool<'a>(&'a self, call: &'a ToolCall, output: ToolOutput) -> BoxFuture<'a, ToolOutput> {
        *self.calls.lock().unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
        if call.name == "ask_user" {
            *self.asked.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        }
        Box::pin(async move { output })
    }

    fn on_stop<'a>(&'a self, active: bool, _last_text: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let calls = {
                let mut c = self.calls.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                std::mem::take(&mut *c)
            };
            let asked = {
                let mut a = self.asked.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                std::mem::take(&mut *a)
            };
            // 이미 막았거나 · 질문 답 대기거나 · 도구 없는 순수 질답이면 그대로 끝낸다
            if active || asked || calls == 0 {
                return None;
            }
            let id = self.linked_build()?;
            Some(crate::tr!(
                "작업 {id}이(가) 아직 BUILD 상태다. 계획된 남은 단계를 중간에 멈추지 말고 한 턴에서 끝까지 진행한 뒤 검증하고 xita_work_finish로 마감하라. 소유자의 결정·권한·정보가 꼭 필요해 멈추는 경우라면 그 사유를 분명히 보고하라. 앞에서 한 보고는 이미 전달됐으니 되풀이하지 말고 새로 한 일만 적어라.",
                "Work item {id} is still BUILD. Do not stop between planned steps: carry the remaining steps through to the end in this turn, verify, then close with xita_work_finish. If you must stop because you genuinely need the owner's decision, permission, or information, report that reason plainly. Your previous message was already delivered: do not repeat it, add only what is new."
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xita_domain::Doc;

    fn setup(tag: &str) -> (Registry, Workspace) {
        let root = std::env::temp_dir().join(format!("xita-wt-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = Workspace::open(&root);
        let mut p = Doc::default();
        p.set("name", "Novel");
        ws.upsert("product", "novel", p).unwrap();
        let mut r = Registry::default();
        register(
            &mut r,
            &ws,
            Context { product: Some("novel".into()), session: Some("s-1".into()), ..Default::default() },
        );
        (r, ws)
    }

    async fn call(r: &Registry, name: &str, args: Value) -> Value {
        let out = r.get(name).unwrap().execute(args).await;
        assert!(!out.is_error, "{name}: {}", out.content);
        serde_json::from_str(&out.content).unwrap()
    }

    #[tokio::test]
    async fn omitted_product_uses_the_linked_one() {
        let (r, ws) = setup("default");
        let added = call(&r, "xita_work_add", json!({"title": "Dark mode"})).await;
        let id = added["id"].as_str().unwrap().to_string();
        assert_eq!(ws.read("change", &id).unwrap().unwrap().get_str("product"), Some("novel"));
        let d = call(&r, "xita_decision_add", json!({"title": "Use Stripe", "decision": "Stripe for payments"})).await;
        assert!(d["id"].as_str().unwrap().starts_with("novel-d-"));
        let list = call(&r, "xita_records", json!({"kind": "decision"})).await;
        assert_eq!(list["items"].as_array().unwrap().len(), 1);
        let other = r.get("xita_work").unwrap().execute(json!({"product": "ghost"})).await;
        assert!(other.is_error, "직접 준 product 가 먼저");
    }

    /// 기록 편집 도구: 결정·인사이트 본문과 할 일의 이동 사유·기준 커밋을 고치고 되돌린다
    #[tokio::test]
    async fn records_can_be_corrected_through_the_edit_tools() {
        let (r, ws) = setup("edit-records");
        let d =
            call(&r, "xita_decision_add", json!({"title": "Use Stripe", "decision": "Stripe", "reason": "fees"})).await;
        let did = d["id"].as_str().unwrap().to_string();
        let fixed = call(&r, "xita_decision_edit", json!({"id": did, "decision": "Paddle", "reason": ""})).await;
        assert_eq!(fixed["ok"], json!(true));
        let d_op = fixed["op_id"].as_str().unwrap().to_string();
        let doc = ws.read("decision", &did).unwrap().unwrap();
        assert_eq!(doc.get_str("decision"), Some("Paddle"));
        assert!(doc.get_str("reason").is_none());
        assert!(doc.body.contains("Paddle"), "본문도 함께 고쳐진다: {}", doc.body);
        assert_eq!(doc.get_str("status"), Some("ACTIVE"));

        let i = call(&r, "xita_insight_add", json!({"title": "Churn", "body": "오타가 있는 본문"})).await;
        let iid = i["id"].as_str().unwrap().to_string();
        let ie = call(&r, "xita_insight_edit", json!({"id": iid, "body": "고친 본문"})).await;
        let i_op = ie["op_id"].as_str().unwrap().to_string();
        assert_eq!(ws.read("insight", &iid).unwrap().unwrap().body, "고친 본문\n");

        let w = call(&r, "xita_work_add", json!({"title": "Widget"})).await;
        let wid = w["id"].as_str().unwrap().to_string();
        call(&r, "xita_work_move", json!({"id": wid, "status": "BUILD", "note": "오타 사유"})).await;
        let we =
            call(&r, "xita_work_edit", json!({"id": wid, "last_note": "고친 사유", "base_commit": "2134f5e"})).await;
        let w_op = we["op_id"].as_str().unwrap().to_string();
        let wd = ws.read("change", &wid).unwrap().unwrap();
        assert_eq!(wd.get_str("last_note"), Some("고친 사유"));
        assert_eq!(wd.get_str("run_base_commit"), Some("2134f5e"));
        let bad = r.get("xita_work_edit").unwrap().execute(json!({"id": wid, "base_commit": "nope"})).await;
        assert!(bad.is_error, "sha 모양이 아니면 거부");
        // 묻지 않는 기록 도구로 등록돼 있다 (되돌릴 수 있으므로)
        for t in ["xita_decision_edit", "xita_insight_edit"] {
            assert!(!crate::permissions::mutating(t, &json!({})), "{t} 는 기록 도구");
        }
        // 각 편집을 그 op_id 로 되돌린다 (저널이 편집마다 남는다)
        call(&r, "xita_undo", json!({"op_id": w_op})).await;
        let back = ws.read("change", &wid).unwrap().unwrap();
        assert_eq!(back.get_str("last_note"), Some("오타 사유"));
        assert!(back.get_str("run_base_commit").is_none());
        call(&r, "xita_undo", json!({"op_id": i_op})).await;
        assert_eq!(ws.read("insight", &iid).unwrap().unwrap().body, "오타가 있는 본문\n");
        call(&r, "xita_undo", json!({"op_id": d_op})).await;
        let dback = ws.read("decision", &did).unwrap().unwrap();
        assert_eq!(dback.get_str("decision"), Some("Stripe"));
        assert_eq!(dback.get_str("reason"), Some("fees"));
    }

    /// 메모·출시·기능·마일스톤 편집 도구: 고치고 op_id 로 되돌린다
    #[tokio::test]
    async fn the_remaining_record_kinds_can_be_corrected_through_tools() {
        let (r, ws) = setup("edit-rest");
        let m = call(&r, "xita_memo_add", json!({"title": "나중에 볼 것", "body": "오타 본문"})).await;
        let mid = m["id"].as_str().unwrap().to_string();
        // 터미널 세션이 담은 메모는 늘 agent — 앱·웹 메모함에서 숨는다. owner 옵션은 없다 (2026-12-12)
        assert_eq!(ws.read("workbench", &mid).unwrap().unwrap().get_str("origin"), Some("agent"));
        let o = call(&r, "xita_memo_add", json!({"title": "사용자 아이디어", "origin": "owner"})).await;
        assert_eq!(
            ws.read("workbench", o["id"].as_str().unwrap()).unwrap().unwrap().get_str("origin"),
            Some("agent"),
            "owner 를 넘겨도 agent 로 적는다"
        );
        let me = call(&r, "xita_memo_edit", json!({"id": mid, "body": "고친 본문"})).await;
        assert_eq!(ws.read("workbench", &mid).unwrap().unwrap().body, "고친 본문\n");

        let rel = call(&r, "xita_release_add", json!({"name": "1.0 출시", "version": "1.0.0"})).await;
        let rid = rel["id"].as_str().unwrap().to_string();
        let re = call(&r, "xita_release_edit", json!({"id": rid, "version": "1.0.1", "notes": ""})).await;
        assert_eq!(ws.read("release", &rid).unwrap().unwrap().get_str("version_label"), Some("1.0.1"));

        let cap = call(&r, "xita_capability_add", json!({"name": "결제", "status": "planned"})).await;
        let cid = cap["id"].as_str().unwrap().to_string();
        let ce = call(&r, "xita_capability_edit", json!({"id": cid, "status": "shipped"})).await;
        assert_eq!(ws.read("capability", &cid).unwrap().unwrap().get_str("status"), Some("shipped"));

        let ms = call(&r, "xita_milestone_add", json!({"name": "내부 테스트", "target_date": "2026-11-01"})).await;
        let msid = ms["id"].as_str().unwrap().to_string();
        let mse = call(&r, "xita_milestone_edit", json!({"id": msid, "target_date": "2026-12-01"})).await;
        assert_eq!(ws.read("milestone", &msid).unwrap().unwrap().get_str("target_date"), Some("2026-12-01"));

        // 할 일의 세션 연결·확인 신호도 도구로 고친다
        let w = call(&r, "xita_work_add", json!({"title": "Widget"})).await;
        let wid = w["id"].as_str().unwrap().to_string();
        call(&r, "xita_work_edit", json!({"id": wid, "agent_session": "s-9", "run_attention": "failed"})).await;
        let we = call(&r, "xita_work_edit", json!({"id": wid, "agent_session": "", "run_attention": ""})).await;
        let w_op = we["op_id"].as_str().unwrap().to_string();
        let doc = ws.read("change", &wid).unwrap().unwrap();
        assert!(doc.get_str("agent_session").is_none());
        assert!(doc.get_str("run_attention").is_none(), "빈 신호는 확인 필요를 없앤다");

        for t in ["xita_memo_edit", "xita_release_edit", "xita_capability_edit", "xita_milestone_edit"] {
            assert!(!crate::permissions::mutating(t, &json!({})), "{t} 는 기록 도구");
        }
        for (op, kind, id) in [
            (me["op_id"].as_str().unwrap(), "workbench", mid.as_str()),
            (re["op_id"].as_str().unwrap(), "release", rid.as_str()),
            (ce["op_id"].as_str().unwrap(), "capability", cid.as_str()),
            (mse["op_id"].as_str().unwrap(), "milestone", msid.as_str()),
        ] {
            call(&r, "xita_undo", json!({"op_id": op})).await;
            assert!(ws.read(kind, id).unwrap().is_some(), "{kind} 문서는 남는다");
        }
        assert_eq!(ws.read("workbench", &mid).unwrap().unwrap().body, "오타 본문\n");
        assert_eq!(ws.read("release", &rid).unwrap().unwrap().get_str("version_label"), Some("1.0.0"));
        assert_eq!(ws.read("capability", &cid).unwrap().unwrap().get_str("status"), Some("planned"));
        assert_eq!(ws.read("milestone", &msid).unwrap().unwrap().get_str("target_date"), Some("2026-11-01"));
        call(&r, "xita_undo", json!({"op_id": w_op})).await;
        let back = ws.read("change", &wid).unwrap().unwrap();
        assert_eq!(back.get_str("agent_session"), Some("s-9"));
        assert_eq!(back.get_str("run_attention"), Some("failed"));
    }

    /// SHIPPED 도 저널에 남는다: 되돌리면 REVIEW 로 돌아가고 기능·검토 문서도 함께 복원된다
    #[tokio::test]
    async fn shipping_is_journalled_so_undo_puts_it_back() {
        let (r, ws) = setup("ship-undo");
        let w = call(&r, "xita_work_add", json!({"title": "Widget"})).await;
        let id = w["id"].as_str().unwrap().to_string();
        let cap = call(&r, "xita_capability_add", json!({"name": "결제", "status": "planned"})).await;
        let cid = cap["id"].as_str().unwrap().to_string();
        let mut d = ws.read("change", &id).unwrap().unwrap();
        d.set("capability_changes", format!("{cid}|DEPRECATE"));
        ws.upsert("change", &id, d).unwrap();
        let mut rv = Doc::default();
        rv.set("change", id.as_str());
        rv.set("status", "open");
        ws.upsert("review", "rv-1", rv).unwrap();
        call(&r, "xita_work_move", json!({"id": id, "status": "BUILD"})).await;
        // 검토 중이 아니면 출시도 저널도 없다 (헛 op 방지)
        let before = ws.ops().len();
        let refused = r.get("xita_work_move").unwrap().execute(json!({"id": id, "status": "SHIPPED"})).await;
        assert!(refused.is_error, "BUILD 에서는 출시 불가");
        assert_eq!(ws.ops().len(), before, "거부된 출시는 저널을 남기지 않는다");
        call(&r, "xita_work_move", json!({"id": id, "status": "REVIEW"})).await;

        let shipped = call(&r, "xita_work_move", json!({"id": id, "status": "SHIPPED"})).await;
        assert_eq!(shipped["status"], json!("SHIPPED"));
        let op = shipped["op_id"].as_str().unwrap().to_string();
        assert_eq!(shipped["op_ids"].as_array().unwrap().len(), 3, "기능·검토·할 일 세 문서");
        assert_eq!(ws.read("change", &id).unwrap().unwrap().get_str("status"), Some("SHIPPED"));
        assert_eq!(ws.read("capability", &cid).unwrap().unwrap().get_str("status"), Some("deprecated"));
        assert_eq!(ws.read("review", "rv-1").unwrap().unwrap().get_str("status"), Some("approved"));

        // 인자 없는 되돌리기가 SHIPPED 를 잡는다 (할 일 저널이 맨 나중)
        call(&r, "xita_undo", json!({})).await;
        assert_eq!(ws.read("change", &id).unwrap().unwrap().get_str("status"), Some("REVIEW"));
        for rest in shipped["op_ids"].as_array().unwrap().iter().take(2) {
            call(&r, "xita_undo", json!({"op_id": rest.as_str().unwrap()})).await;
        }
        assert_eq!(ws.read("capability", &cid).unwrap().unwrap().get_str("status"), Some("planned"));
        assert_eq!(ws.read("review", "rv-1").unwrap().unwrap().get_str("status"), Some("open"));
        assert!(ws.undo(Some(&op)).is_err(), "이미 되돌린 것");
    }

    #[tokio::test]
    async fn products_and_insight_status_from_the_agent() {
        let (r, ws) = setup("product");
        let repo = ws.root().join("repo-x");
        std::fs::create_dir_all(&repo).unwrap();
        let added = call(
            &r,
            "xita_product_add",
            json!({"name": "Habit Coach", "app_type": "android", "repo_path": repo.display().to_string()}),
        )
        .await;
        let id = added["id"].as_str().unwrap().to_string();
        assert_eq!(id, "habit-coach");
        let p = ws.read("product", &id).unwrap().unwrap();
        assert_eq!(p.get_str("status"), Some("production"));
        assert_eq!(p.get_str("app_type"), Some("ANDROID"));
        // product 를 생략하면 연결된 제품(novel)을 고친다. 빈 값은 지운다
        call(&r, "xita_product_edit", json!({"current_goal": "1k DAU", "vision": ""})).await;
        let n = ws.read("product", "novel").unwrap().unwrap();
        assert_eq!(n.get_str("current_goal"), Some("1k DAU"));
        assert!(n.get_str("vision").is_none());
        // 연동 키·보관·없는 폴더·빈 이름은 거부
        for bad in [
            json!({"package": "com.x"}),
            json!({"archived": "true"}),
            json!({"repo_path": "/no/such/folder/xita"}),
            json!({"name": "  "}),
            json!({"production_status": "LIVE"}),
            json!({}),
        ] {
            let out = r.get("xita_product_edit").unwrap().execute(bad.clone()).await;
            assert!(out.is_error, "{bad}");
        }
        assert_eq!(ws.read("product", "novel").unwrap().unwrap().get_str("current_goal"), Some("1k DAU"));
        let ins = call(&r, "xita_insight_add", json!({"title": "Users drop at signup"})).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let set = call(&r, "xita_insight_set", json!({"id": ins, "status": "validated"})).await;
        assert_eq!(set["status"], "VALIDATED");
        let bad = r.get("xita_insight_set").unwrap().execute(json!({"id": ins, "status": "DONE"})).await;
        assert!(bad.is_error);
        call(&r, "xita_undo", json!({})).await;
        assert_eq!(ws.read("insight", &ins).unwrap().unwrap().get_str("status"), Some("OPEN"));
        call(&r, "xita_undo", json!({})).await;
        call(&r, "xita_undo", json!({})).await;
        assert!(ws.read("product", "novel").unwrap().unwrap().get_str("current_goal").is_none());
        call(&r, "xita_undo", json!({})).await;
        assert!(ws.read("product", &id).unwrap().is_none());
    }

    #[tokio::test]
    async fn ship_release_and_deploy_wait_for_the_owner() {
        // 기본은 승인 없음 — 정책표에 셋 다 적었을 때의 흐름을 본다
        let (_, ws) = setup("approval");
        let mut r = Registry::default();
        let approval =
            approvals::Policy { require: approvals::ACTIONS.iter().map(|a| a.to_string()).collect(), expire_hours: 24 };
        register(
            &mut r,
            &ws,
            Context { product: Some("novel".into()), session: Some("s-1".into()), approval, ..Default::default() },
        );
        let id = call(&r, "xita_work_add", json!({"title": "Offline mode", "status": "BUILD"})).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let early = r.get("xita_work_move").unwrap().execute(json!({"id": id, "status": "SHIPPED"})).await;
        assert!(early.is_error && early.content.contains("REVIEW"), "{}", early.content);
        call(&r, "xita_work_move", json!({"id": id, "status": "REVIEW"})).await;
        let asked = call(&r, "xita_work_move", json!({"id": id, "status": "SHIPPED", "note": "QA done"})).await;
        assert_eq!(asked["status"], "pending");
        let again = call(&r, "xita_work_move", json!({"id": id, "status": "SHIPPED"})).await;
        assert_eq!(again["approval"], asked["approval"], "one open request per target");
        assert_eq!(ws.read("change", &id).unwrap().unwrap().get_str("status"), Some("REVIEW"), "not shipped yet");
        let req = approvals::get(&ws, asked["approval"].as_str().unwrap()).unwrap();
        assert_eq!(req.get_str("session"), Some("s-1"));
        assert_eq!(req.get_str("reason"), Some("QA done"));

        let rel = call(&r, "xita_release_add", json!({"name": "v2", "version": "2.0.0"})).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let asked = call(&r, "xita_release_complete", json!({"id": rel})).await;
        assert_eq!(asked["status"], "pending");
        assert_eq!(ws.read("release", &rel).unwrap().unwrap().get_str("status"), Some("PLANNED"));

        let no_repo = r.get("xita_deploy").unwrap().execute(json!({"track": "internal"})).await;
        assert!(no_repo.is_error, "{}", no_repo.content);
        call(&r, "xita_product_edit", json!({"repo_path": ws.root().display().to_string()})).await;
        let dep = call(&r, "xita_deploy", json!({"track": "production", "notes": "버그 수정"})).await;
        assert_eq!(dep["status"], "pending");
        let d = approvals::get(&ws, dep["approval"].as_str().unwrap()).unwrap();
        assert!(d.get_str("proposal").unwrap().contains("프로덕션"));
        assert_eq!(approvals::params(&d)["track"], "production");
        assert_eq!(approvals::params(&d)["bump"], true);
        assert_eq!(approvals::params(&d)["submit"], false);
        // 트랙을 말하지 않았으면 internal, submit 은 프로덕션에서만
        let plain = call(&r, "xita_deploy", json!({"notes": "수정", "notes_ja": "修正", "submit": true})).await;
        let d = approvals::get(&ws, plain["approval"].as_str().unwrap()).unwrap();
        assert_eq!(approvals::params(&d)["track"], "internal");
        assert_eq!(approvals::params(&d)["submit"], false);
        assert_eq!(approvals::params(&d)["notes_ja"], "修正");
    }

    #[tokio::test]
    async fn without_approval_in_the_policy_ship_and_release_apply_at_once() {
        let root = std::env::temp_dir().join(format!("xita-wt-auto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = Workspace::open(&root);
        let mut p = Doc::default();
        p.set("name", "Novel");
        ws.upsert("product", "novel", p).unwrap();
        let mut r = Registry::default();
        let approval = approvals::Policy { require: vec!["deploy".into()], expire_hours: 24 };
        register(&mut r, &ws, Context { product: Some("novel".into()), session: None, approval, ..Default::default() });
        let rel = call(&r, "xita_release_add", json!({"name": "v3", "version": "3.0.0"})).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        call(&r, "xita_release_complete", json!({"id": rel})).await;
        assert_eq!(ws.read("release", &rel).unwrap().unwrap().get_str("status"), Some("RELEASED"));
        assert_eq!(ws.read("product", "novel").unwrap().unwrap().get_str("version"), Some("3.0.0"));
        call(&r, "xita_undo", json!({})).await;
        call(&r, "xita_undo", json!({})).await;
        assert_eq!(ws.read("release", &rel).unwrap().unwrap().get_str("status"), Some("PLANNED"));
        assert!(ws.read("product", "novel").unwrap().unwrap().get_str("version").is_none());
    }

    #[tokio::test]
    async fn by_default_ship_release_and_deploy_need_no_approval() {
        let (r, ws) = setup("noapproval");
        let id = call(&r, "xita_work_add", json!({"title": "Dark", "status": "BUILD"})).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        call(&r, "xita_work_move", json!({"id": id, "status": "REVIEW"})).await;
        call(&r, "xita_work_move", json!({"id": id, "status": "SHIPPED"})).await;
        assert_eq!(ws.read("change", &id).unwrap().unwrap().get_str("status"), Some("SHIPPED"));
        let mut p = ws.read("product", "novel").unwrap().unwrap();
        p.set("repo_path", "/tmp/novel");
        ws.upsert("product", "novel", p).unwrap();
        let v = call(&r, "xita_deploy", json!({"track": "production", "notes": "x"})).await;
        let d = approvals::get(&ws, v["approval"].as_str().unwrap()).unwrap();
        assert_eq!(d.get_str("status"), Some("approved"), "production deploy starts without approval: {v}");
    }

    #[tokio::test]
    async fn a_deploy_the_owner_ordered_skips_the_queue() {
        let root = std::env::temp_dir().join(format!("xita-wt-direct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = Workspace::open(&root);
        let mut p = Doc::default();
        p.set("name", "Novel");
        p.set("repo_path", "/tmp/novel");
        ws.upsert("product", "novel", p).unwrap();
        let mut r = Registry::default();
        let owner = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let approval = approvals::Policy { require: vec!["deploy".into()], expire_hours: 24 };
        let ctx = Context { product: Some("novel".into()), approval, owner: owner.clone(), ..Default::default() };
        register(&mut r, &ws, ctx);
        let status = |v: &Value| {
            approvals::get(&ws, v["approval"].as_str().unwrap()).unwrap().get_str("status").unwrap().to_string()
        };
        *owner.lock().unwrap() = "테스트 다 됐으면   프로덕션까지 배포해".into();
        let v = call(&r, "xita_deploy", json!({"track": "production", "owner_quote": "프로덕션까지 배포해"})).await;
        assert_eq!(status(&v), "approved", "runs without the queue: {v}");
        // 지어낸 인용·물음·실패 보고·프로덕션을 말하지 않은 지시는 전처럼 대기열
        *owner.lock().unwrap() = "배포 실패 원인 봐".into();
        let v = call(&r, "xita_deploy", json!({"track": "internal", "owner_quote": "배포해"})).await;
        assert_eq!(status(&v), "pending");
        assert!(v["owner_quote_rejected"].as_str().unwrap().contains("not in"));
        let v = call(&r, "xita_deploy", json!({"track": "internal", "owner_quote": "배포 실패 원인"})).await;
        assert!(v["owner_quote_rejected"].as_str().unwrap().contains("failure"));
        *owner.lock().unwrap() = "배포해".into();
        let v = call(&r, "xita_deploy", json!({"track": "production", "notes": "b", "owner_quote": "배포해"})).await;
        assert_eq!(status(&v), "pending", "배포해 alone is not production");
        // 모델이 하네스 값을 꾸며 넣어도 지운다
        let v = call(&r, "xita_deploy", json!({"track": "internal", "notes": "c", "_owner_ordered": "1"})).await;
        assert_eq!(status(&v), "pending", "forged _owner_ordered is stripped");
        let v = call(&r, "xita_deploy", json!({"track": "internal", "notes": "d", "owner_quote": "배포해"})).await;
        assert_eq!(status(&v), "approved");
    }

    #[tokio::test]
    async fn ad_ids_are_written_to_the_app_repository() {
        let root = std::env::temp_dir().join(format!("xita-wt-adids-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("app-repo");
        let ads = repo.join("app/src/main/java/com/x/ads");
        std::fs::create_dir_all(&ads).unwrap();
        std::fs::write(ads.join("AdIds.kt"), "private const val REAL_BANNER = \"\"\n").unwrap();
        let ws = Workspace::open(root.join("ws"));
        let mut p = Doc::default();
        p.set("name", "Novel");
        p.set("repo_path", repo.display().to_string());
        ws.upsert("product", "novel", p).unwrap();
        let mut r = Registry::default();
        register(&mut r, &ws, Context { product: Some("novel".into()), ..Default::default() });

        let unit = "ca-app-pub-9999999999999999/1234567890";
        let v = call(&r, "xita_ad_ids_set", json!({"banner": unit})).await;
        assert_eq!(v["changed"], json!(["AdIds.kt"]), "{v}");
        assert_eq!(v["ids"]["banner"], unit);
        let tool = r.get("xita_ad_ids_set").unwrap();
        assert!(tool.execute(json!({})).await.is_error, "바꿀 칸이 없으면 오류");
        assert!(tool.execute(json!({"banner": "nope"})).await.is_error, "형식 오류");
        assert!(tool.execute(json!({"rewarded": unit})).await.is_error, "없는 상수");
        let _ = std::fs::remove_dir_all(&root);
    }

    /* 마케팅 콘텐츠 도구 (새, 2026-12-24): 브리프·콘텐츠 저장 → 목록·본문 읽기 → 고치기 → 되돌리기, 첨부 복사 */
    #[tokio::test]
    async fn marketing_content_is_saved_read_edited_and_undone() {
        let (r, ws) = setup("marketing");
        let empty = call(&r, "xita_marketing", json!({})).await;
        assert!(empty["brief"].is_null() && empty["hint"].is_string(), "{empty}");
        assert_eq!(empty["channels"]["shortform"], "숏폼");

        let brief = call(&r, "xita_marketing_save", json!({"channel": "brief", "body": "## 타깃\n웹소설 독자"})).await;
        assert_eq!(brief["id"], "novel-marketing-brief");

        let render = ws.root().join("render");
        std::fs::create_dir_all(&render).unwrap();
        std::fs::write(render.join("cover.png"), b"png").unwrap();
        let saved = call(
            &r,
            "xita_marketing_save",
            json!({
                "channel": "instagram", "title": "캐러셀 1", "angle": "출근길 독자",
                "body": "## 캡션\n오늘도 한 화", "files": [render.join("cover.png")], "batch": "run-1"
            }),
        )
        .await;
        let id = saved["id"].as_str().unwrap().to_string();
        assert_eq!(saved["status"], "DRAFT");
        assert_eq!(saved["files"], json!(["cover.png"]));

        let listed = call(&r, "xita_marketing", json!({})).await;
        assert!(listed["brief"].as_str().unwrap().contains("웹소설"));
        assert_eq!(listed["items"][0]["angle"], "출근길 독자");
        let one = call(&r, "xita_marketing", json!({"id": id})).await;
        assert!(one["body"].as_str().unwrap().contains("오늘도 한 화"));
        assert!(one["files"][0]["path"].as_str().unwrap().ends_with("cover.png"));

        let edited = call(&r, "xita_marketing_save", json!({"id": id, "title": "캐러셀 1 (수정)"})).await;
        call(&r, "xita_undo", json!({"op_id": edited["op_id"]})).await;
        let back = call(&r, "xita_marketing", json!({"id": id})).await;
        assert_eq!(back["title"], "캐러셀 1");

        let tool = r.get("xita_marketing_save").unwrap();
        assert!(tool.execute(json!({"channel": "blog", "title": "t"})).await.is_error, "본문 없는 새 콘텐츠");
        assert!(tool.execute(json!({"channel": "brief"})).await.is_error, "본문 없는 브리프");
        let _ = std::fs::remove_dir_all(ws.root());
    }

    #[tokio::test]
    async fn store_listing_is_recorded_undone_and_uploaded_by_request() {
        let root = std::env::temp_dir().join(format!("xita-wt-listing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = Workspace::open(&root);
        let mut p = Doc::default();
        p.set("name", "Sample App");
        p.set("repo_path", "/tmp/sample-app");
        ws.upsert("product", "sample-app", p).unwrap();
        let mut r = Registry::default();
        let owner = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let approval = approvals::Policy { require: vec!["store.listing".into()], expire_hours: 24 };
        let ctx = Context { product: Some("sample-app".into()), approval, owner: owner.clone(), ..Default::default() };
        register(&mut r, &ws, ctx);

        // 레코드가 없으면 비어 있음을 안내
        let empty = call(&r, "xita_store_listing", json!({"lang": "ko-KR"})).await;
        assert!(empty["hint"].is_string(), "{empty}");

        // 새로 기록하고, 고친 뒤 되돌리면 이전 레코드로 돌아간다
        let init = call(
            &r,
            "xita_store_listing_set",
            json!({"lang": "ko-KR", "title": "샘플 앱", "short": "첫 짧은 설명", "full": "자세한 설명"}),
        )
        .await;
        assert!(init["op_id"].is_string(), "{init}");
        assert_eq!(call(&r, "xita_store_listing", json!({})).await["source"], "record");

        let set = call(&r, "xita_store_listing_set", json!({"lang": "ko-KR", "short": "새 짧은 설명"})).await;
        assert!(set["op_id"].is_string(), "{set}");
        assert_eq!(
            call(&r, "xita_store_listing", json!({"lang": "ko-KR"})).await["listing"]["ko-KR"]["short"],
            "새 짧은 설명"
        );
        let too_long =
            r.get("xita_store_listing_set").unwrap().execute(json!({"lang": "ko-KR", "title": "가".repeat(31)})).await;
        assert!(too_long.is_error, "Play 가 거부할 문구는 저장하지 않는다");
        call(&r, "xita_undo", json!({})).await;
        assert_eq!(
            call(&r, "xita_store_listing", json!({"lang": "ko-KR"})).await["listing"]["ko-KR"]["short"],
            "첫 짧은 설명"
        );

        // 리허설은 정책표와 상관없이 바로, 실제 업로드는 정책표대로 기다린다
        let status = |v: &Value| {
            approvals::get(&ws, v["approval"].as_str().unwrap()).unwrap().get_str("status").unwrap().to_string()
        };
        let dry = call(&r, "xita_store_listing_upload", json!({"dry_run": true})).await;
        assert_eq!(status(&dry), "approved", "{dry}");
        let real = call(&r, "xita_store_listing_upload", json!({})).await;
        assert_eq!(status(&real), "pending", "{real}");
        // 소유자가 직접 시키면 바로 (문구만 올리는 다른 요청)
        *owner.lock().unwrap() = "스토어 등록정보 올려".into();
        let ordered =
            call(&r, "xita_store_listing_upload", json!({"no_images": true, "owner_quote": "스토어 등록정보 올려"}))
                .await;
        assert_eq!(status(&ordered), "approved", "{ordered}");

        // 결과는 approval 로 읽고, 다른 제안 문서는 섞이지 않는다
        let mut other = Doc::default();
        other.set("kind", "DIRECTION");
        other.set("product", "sample-app");
        ws.upsert("proposal", "not-an-action", other).unwrap();
        let list = call(&r, "xita_records", json!({"kind": "approval"})).await;
        let items = list["items"].as_array().unwrap();
        assert_eq!(items.len(), 3, "{list}");
        assert!(items.iter().all(|i| i["action"] == "store.listing"), "{list}");

        // 공용 문서(제품 없음)와 이 제품 문서는 보이고, 다른 제품 문서는 빠진다
        for (id, product) in [("planner-doc-x", None), ("a-spec", Some("sample-app")), ("b-spec", Some("other"))] {
            let mut d = Doc::default();
            d.set("name", id);
            if let Some(p) = product {
                d.set("product", p);
            }
            ws.upsert("artifact", id, d).unwrap();
        }
        let docs = call(&r, "xita_records", json!({"kind": "document"})).await;
        let ids: Vec<&str> = docs["items"].as_array().unwrap().iter().filter_map(|d| d["id"].as_str()).collect();
        assert_eq!(ids, ["a-spec", "planner-doc-x", "sample-app-store-listing"], "{docs}");
        assert!(docs["items"][0]["path"].as_str().unwrap().ends_with("artifacts/a-spec.md"), "{docs}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 앱·웹·보고함에서 사용자가 만든 할 일 (도구는 늘 agent 라, 만든 뒤 출처를 owner 로 고쳐 쓴다)
    async fn owner_item(r: &Registry, ws: &Workspace, title: &str, status: &str) -> String {
        let id = call(r, "xita_work_add", json!({"title": title, "status": status})).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let mut d = ws.read("change", &id).unwrap().unwrap();
        d.set("origin", "owner");
        ws.upsert("change", &id, d).unwrap();
        id
    }

    /// 터미널 세션 도구가 만든 할 일은 늘 agent — owner 를 넘기면 받지 않는다 (사용자 2026-12-12)
    #[tokio::test]
    async fn session_records_are_always_agent() {
        let (r, ws) = setup("always-agent");
        let id = call(&r, "xita_work_add", json!({"title": "사용자 조치: 키 교체", "status": "PLAN"})).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(ws.read("change", &id).unwrap().unwrap().get_str("origin"), Some("agent"));
        let o = call(&r, "xita_work_add", json!({"title": "x", "origin": "owner"})).await;
        assert_eq!(
            ws.read("change", o["id"].as_str().unwrap()).unwrap().unwrap().get_str("origin"),
            Some("agent"),
            "owner 를 넘겨도 agent 로 적는다"
        );
    }

    #[tokio::test]
    async fn moving_to_the_current_status_is_a_quiet_success() {
        let (r, ws) = setup("same");
        let id = owner_item(&r, &ws, "Ship it", "PLAN").await;
        let same = call(&r, "xita_work_move", json!({"id": id, "status": "plan"})).await;
        assert_eq!((same["unchanged"].as_bool(), same["status"].as_str()), (Some(true), Some("PLAN")), "{same}");
        call(&r, "xita_work_move", json!({"id": id, "status": "BUILD"})).await;
        call(&r, "xita_work_move", json!({"id": id, "status": "REVIEW"})).await;
        // finish 가 이미 REVIEW 면 상태는 두고 요약만 남긴다
        let fin = call(&r, "xita_work_finish", json!({"id": id, "summary": "tests pass"})).await;
        assert_eq!(fin["status"].as_str(), Some("REVIEW"));
        assert!(work::note(&ws.read("change", &id).unwrap().unwrap().body).contains("tests pass"));
        let ghost = r.get("xita_work_move").unwrap().execute(json!({"id": "ghost", "status": "PLAN"})).await;
        assert!(ghost.is_error, "없는 할 일은 여전히 오류");
    }

    #[tokio::test]
    async fn start_and_finish_a_work_item() {
        let (r, ws) = setup("flow");
        let id = call(&r, "xita_work_add", json!({"title": "Offline sync", "status": "PLAN"})).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let started = call(&r, "xita_work_start", json!({"id": id})).await;
        assert_eq!(started["status"], "BUILD");
        assert!(started["handoff"].as_str().unwrap().contains("# Agent Handoff"), "{started}");
        let doc = ws.read("change", &id).unwrap().unwrap();
        assert_eq!((doc.get_str("status"), doc.get_str("agent_session")), (Some("BUILD"), Some("s-1")));

        let done = call(&r, "xita_work_finish", json!({"id": id, "summary": "synced; tests pass"})).await;
        // 에이전트 자기 기록(origin 기본값)은 검토 큐에 남지 않고 바로 닫힌다 (소유자 2026-11-28)
        assert_eq!(done["status"], "SHIPPED");
        assert!(ws.read("change", &id).unwrap().unwrap().body.contains("synced; tests pass"));
        call(&r, "xita_undo", json!({})).await;
        assert_eq!(
            ws.read("change", &id).unwrap().unwrap().get_str("status"),
            Some("REVIEW"),
            "출시가 먼저 되돌아온다"
        );
        for _ in 0..3 {
            call(&r, "xita_undo", json!({})).await;
        }
        assert_eq!(ws.read("change", &id).unwrap().unwrap().get_str("status"), Some("BUILD"), "마친 것까지 되돌린다");
    }

    /// 소유자가 만든 할 일(origin=owner)은 전처럼 finish 가 REVIEW 로 남긴다 — 출시는 소유자 몫
    #[tokio::test]
    async fn finishing_an_owner_item_stays_in_review() {
        let (r, ws) = setup("owner-finish");
        let id = owner_item(&r, &ws, "Owner task", "BUILD").await;
        let done = call(&r, "xita_work_finish", json!({"id": id, "summary": "did it"})).await;
        assert_eq!(done["status"], "REVIEW");
        assert_eq!(ws.read("change", &id).unwrap().unwrap().get_str("status"), Some("REVIEW"));
        let ready = call(&r, "xita_work_finish", json!({"id": id, "summary": "ready", "status": "SHIP_READY"})).await;
        assert_eq!(ready["status"], "SHIP_READY", "owner 항목은 status 인자를 따른다");
    }

    #[tokio::test]
    async fn finishing_files_a_review_with_this_works_diff() {
        let (r, ws) = setup("review");
        // 이 할 일에 실제 작업 폴더(시험용 git 저장소)를 연결한다 — 실제 저장소는 건드리지 않는다
        let repo = std::env::temp_dir().join(format!("xita-wt-repo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        let g = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&repo).args(args).output().unwrap();
        g(&["init", "-q"]);
        g(&["config", "user.email", "t@t"]);
        g(&["config", "user.name", "t"]);
        std::fs::write(repo.join("code.swift"), "let a = 1\n").unwrap();
        g(&["add", "."]);
        g(&["commit", "-qm", "base"]);
        let mut p = ws.read("product", "novel").unwrap().unwrap();
        p.set("repo_path", repo.display().to_string());
        ws.upsert("product", "novel", p).unwrap();

        let id = call(&r, "xita_work_add", json!({"title": "Fix the bug", "status": "PLAN"})).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        call(&r, "xita_work_start", json!({"id": id})).await;
        let base = ws.read("change", &id).unwrap().unwrap().get_str("run_base_commit").map(str::to_string);
        assert!(base.is_some(), "시작할 때 기준 커밋을 남긴다");
        // 작업: 파일을 고치고 커밋까지 한다
        std::fs::write(repo.join("code.swift"), "let a = 2\n").unwrap();
        std::fs::write(repo.join("Added.swift"), "struct Added {}\n").unwrap();
        g(&["add", "code.swift"]);
        g(&["commit", "-qm", "fix"]);

        let done = call(
            &r,
            "xita_work_finish",
            json!({"id": id, "summary": "버그 수정", "tests": ["swift test: 117 passed", "빌드: 통과"]}),
        )
        .await;
        assert_eq!(done["status"], "SHIPPED", "에이전트 기록은 finish 가 바로 닫는다");
        let rid = done["review"].as_str().unwrap_or_default().to_string();
        assert!(rid.starts_with(&format!("{id}-")), "앱이 찾는 접두사: {done}");
        let rv = ws.read("review", &rid).unwrap().unwrap();
        assert_eq!(rv.get_str("status"), Some("approved"), "닫히면서 리뷰도 승인 상태로 — 내용은 그대로 읽힌다");
        assert_eq!(rv.get_str("base"), base.as_deref(), "시작 시점 커밋과 비교");
        assert!(rv.body.contains("+let a = 2"), "커밋한 변경도 이 작업의 diff 로: {}", rv.body);
        assert!(rv.body.contains("Added.swift"), "새 파일 목록");
        assert!(rv.body.contains("+struct Added {}"), "새 파일 내용도 리뷰에 보인다 (c7-diff): {}", rv.body);
        assert_eq!(
            String::from_utf8_lossy(&g(&["status", "--porcelain"]).stdout).trim(),
            "?? Added.swift",
            "리뷰를 남겨도 색인·작업 트리는 그대로"
        );
        let tests: Vec<String> = serde_json::from_str(rv.get_str("tests").unwrap()).unwrap();
        assert_eq!(tests.len(), 2, "앱이 읽을 JSON 배열");
        // 되돌리기 한 번에 출시가 되돌아온다 (리뷰 기록이 먼저 쌓여도)
        call(&r, "xita_undo", json!({})).await;
        assert_eq!(ws.read("change", &id).unwrap().unwrap().get_str("status"), Some("REVIEW"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn readiness_without_a_template_explains_itself() {
        let (r, ws) = setup("ready");
        let out = r
            .get("xita_readiness_set")
            .unwrap()
            .execute(json!({"kind": "QA", "item": "Smoke test", "status": "DONE"}))
            .await;
        assert!(out.is_error && out.content.contains("ship template"), "{}", out.content);

        let root = ws.root().display().to_string();
        assert!(ws_result(xita_ws::calls::xita_apply_ship_template(&root, "novel", "MOBILE_SAAS")).is_ok());
        let items = ws.read("readiness", "novel-qa").unwrap().unwrap();
        let first: String = items
            .meta
            .get("items")
            .and_then(|v| v.as_sequence())
            .and_then(|l| l.first())
            .and_then(|v| v.as_str())
            .unwrap()
            .split('|')
            .next()
            .unwrap()
            .to_string();
        let done = call(&r, "xita_readiness_set", json!({"kind": "QA", "item": first, "status": "DONE"})).await;
        assert_eq!(done["ok"], true);
        let after = ws.read("readiness", "novel-qa").unwrap().unwrap();
        assert!(
            format!("{:?}", after.meta.get("items")).contains(&format!("{first}|DONE|100")),
            "{:?}",
            after.meta.get("items")
        );
        call(&r, "xita_undo", json!({})).await;
        let undone = ws.read("readiness", "novel-qa").unwrap().unwrap();
        assert!(!format!("{:?}", undone.meta.get("items")).contains("|DONE|"), "되돌리기");
    }

    #[tokio::test]
    async fn work_continue_hook_blocks_mid_work_stop_only_when_a_build_item_is_linked() {
        let root = std::env::temp_dir().join(format!("xita-wt-continue-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = Workspace::open(&root);
        let mut d = Doc::default();
        d.set("title", "plan item");
        d.set("status", "BUILD");
        d.set("agent_session", "s-test");
        ws.upsert("change", "c1", d).unwrap();

        let hook = WorkContinueHook::new("s-test".into(), root.clone());
        let call = ToolCall { id: "t1".into(), name: "read_file".into(), arguments: "{}".into() };
        // 도구 없는 순수 질답 → 막지 않음
        assert!(hook.on_stop(false, "그냥 답").await.is_none());
        // 작업 턴(도구 사용) + 연결된 BUILD → 한 번 막음
        hook.post_tool(&call, ToolOutput::ok("x")).await;
        assert!(hook.on_stop(false, "1단계 했습니다").await.is_some());
        // 이미 막았으면(active) 다시 막지 않음
        hook.post_tool(&call, ToolOutput::ok("x")).await;
        assert!(hook.on_stop(true, "또 보고").await.is_none());

        // ask_user 로 물은 턴(답 대기)은 막지 않음
        let h2 = WorkContinueHook::new("s-test".into(), root.clone());
        let ask = ToolCall { id: "t2".into(), name: "ask_user".into(), arguments: "{}".into() };
        h2.post_tool(&ask, ToolOutput::ok("x")).await;
        assert!(h2.on_stop(false, "질문").await.is_none());

        // finish 로 BUILD 를 벗어나면 막지 않음
        let mut done = ws.read("change", "c1").unwrap().unwrap();
        done.set("status", "SHIPPED");
        ws.upsert("change", "c1", done).unwrap();
        let h3 = WorkContinueHook::new("s-test".into(), root.clone());
        h3.post_tool(&call, ToolOutput::ok("x")).await;
        assert!(h3.on_stop(false, "마침").await.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn desk_tools_list_and_act_with_session_binding() {
        let root = std::env::temp_dir().join(format!("xita-wt-desk-{}", xita_domain::store::uniq_suffix()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = Workspace::open(&root);
        let mut prod = Doc::default();
        prod.set("name", "Sample App");
        ws.upsert("product", "app", prod).unwrap();
        let latest = json!({
            "at": "2026-12-20T00:00:00.000Z",
            "source": "test",
            "advice": [
                {"id": "adv1", "product": "app", "kind": "revenue", "impact": "high", "title": "광고 위치 개선", "why": "근거", "action": "하단 이동"},
                {"id": "adv2", "product": "app", "kind": "work", "impact": "medium", "title": "불필요 제안", "why": "근거2", "action": "정리"}
            ]
        });
        std::fs::create_dir_all(root.join("monitor")).unwrap();
        std::fs::write(root.join("monitor/latest.json"), serde_json::to_string_pretty(&latest).unwrap()).unwrap();
        // adv1 을 현재 논의 세션 s-desk 에 연결
        xita_domain::desk::update_raw(&root, |d| {
            xita_domain::desk::apply(
                d,
                "adv1",
                Some(&latest["advice"][0]),
                xita_domain::desk::Step::Discuss { session: "s-desk".into() },
                "owner",
                "2026-12-20T01:00:00.000Z",
            )
        })
        .unwrap();

        let mut reg = Registry::default();
        let ctx = Context { product: Some("app".into()), session: Some("s-desk".into()), ..Default::default() };
        register(&mut reg, &ws, ctx);

        // 1) xita_desk_list 가 current_card 와 decide 목록을 돌려준다
        let list = reg.get("xita_desk_list").unwrap().execute(json!({})).await;
        assert!(!list.is_error, "{}", list.content);
        let lv: Value = serde_json::from_str(&list.content).unwrap();
        assert_eq!(lv["current_card"]["id"], "adv1");
        // 진행 관리(work·medium) 제안은 결정할 것에 올리지 않는다. id 로는 여전히 다룰 수 있다 (아래 3·4)
        assert_eq!(lv["decide"].as_array().unwrap().len(), 1);
        for k in ["backlog", "log"] {
            let one = reg.get("xita_desk_list").unwrap().execute(json!({"section": k})).await;
            assert!(!one.is_error, "{}", one.content);
            assert_eq!(serde_json::from_str::<Value>(&one.content).unwrap()[k], json!([]));
        }

        // 2) id 생략 시 현재 세션 연결 카드(adv1)를 바로 done 처리한다
        let act = reg.get("xita_desk_act").unwrap();
        let done = act.execute(json!({"action": "done"})).await;
        assert!(!done.is_error, "{}", done.content);
        let dv: Value = serde_json::from_str(&done.content).unwrap();
        assert_eq!(dv["card"]["id"], "adv1");
        assert_eq!(dv["card"]["status"], "done");

        // 3) delete 는 reason 필수, 성공 시 dismissed 에도 동기화
        let bad_del = act.execute(json!({"action": "delete", "id": "adv2"})).await;
        assert!(bad_del.is_error);
        let del =
            act.execute(json!({"action": "delete", "id": "adv2", "reason": "unneeded", "note": "보스 기각"})).await;
        assert!(!del.is_error, "{}", del.content);
        assert!(xita_domain::desk::load_state(&root)["dismissed"].get("adv2").is_some());

        // 4) reopen 으로 되살린 뒤 todo 로 할 일 생성
        let re = act.execute(json!({"action": "reopen", "id": "adv2"})).await;
        assert!(!re.is_error, "{}", re.content);
        let td = act.execute(json!({"action": "todo", "id": "adv2"})).await;
        assert!(!td.is_error, "{}", td.content);
        let tv: Value = serde_json::from_str(&td.content).unwrap();
        assert_eq!(tv["card"]["status"], "todo");
        assert!(tv["change"].as_str().is_some_and(|c| !c.is_empty()));

        let _ = std::fs::remove_dir_all(&root);
    }
}
