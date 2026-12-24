//! 작업 항목 밖의 기록: 결정·인사이트·메모함(workbench)·출시·기능. 그리고 작업 폴더 → 제품 연결.
//!
//! 필드 이름·id 모양·첫 상태는 xita 데스크탑이 만드는 것과 같다 (그래야 xita 데스크탑이 같은 화면에 보여 준다).
//! 쓰기마다 [`Workspace::journal`] 에 이전 내용을 남겨 `xita_undo` 로 되돌릴 수 있다.

use std::path::{Path, PathBuf};

use serde_json::{Value as Json, json};

use crate::doc::Doc;
use crate::store::{DomainError, Result, Workspace, now_iso, slugify, uniq_suffix};
use crate::work::Written;

/// 인사이트 종류 (xita 데스크탑과 같은 값)
pub const INSIGHT_KINDS: &[&str] =
    &["OBSERVATION", "INTERVIEW", "FOCUS_GROUP", "SECONDARY", "DERIVED", "RETRO", "OPPORTUNITY", "ASSUMPTION"];
/// 기능 상태 (xita 데스크탑과 같은 값)
pub const CAPABILITY_STATUSES: &[&str] = &["active", "shipped", "planned", "experiment", "deprecated"];

fn require_product(ws: &Workspace, product: &str) -> Result<Doc> {
    ws.read("product", product)?.ok_or_else(|| DomainError::NotFound("product", product.into()))
}

fn non_empty<'a>(what: &str, s: &'a str) -> Result<&'a str> {
    let t = s.trim();
    if t.is_empty() { Err(DomainError::Invalid(format!("{what} is empty"))) } else { Ok(t) }
}

/// `<prefix>-<slug>`. 한글처럼 slug 가 안 나오거나 이미 있으면 뒤에 고유 꼬리를 붙인다.
fn new_id(ws: &Workspace, kind: &str, prefix: &str, title: &str) -> Result<String> {
    let slug = slugify(title);
    let base = if prefix.is_empty() { slug.clone() } else { format!("{prefix}-{slug}") };
    if slug == "item" || ws.read(kind, &base)?.is_some() {
        return Ok(format!("{base}-{}", uniq_suffix()));
    }
    Ok(base)
}

fn today() -> String {
    now_iso().chars().take(10).collect()
}

pub(crate) fn write(ws: &Workspace, kind: &str, id: &str, d: Doc, summary: &str) -> Result<Written> {
    let op = ws.journal(kind, id, summary)?;
    let doc = ws.upsert(kind, id, d)?;
    Ok(Written { doc, op })
}

/// 결정 기록. `supersedes` 가 있으면 그 결정을 SUPERSEDED 로 바꾼다 (되돌리기는 결정마다 따로).
pub fn add_decision(
    ws: &Workspace,
    product: &str,
    title: &str,
    decision: &str,
    reason: Option<&str>,
    supersedes: Option<&str>,
) -> Result<Written> {
    require_product(ws, product)?;
    let title = non_empty("title", title)?;
    let decision = non_empty("decision", decision)?;
    let old = match supersedes {
        Some(s) => Some(ws.read("decision", s)?.ok_or_else(|| DomainError::NotFound("decision", s.into()))?),
        None => None,
    };
    let id = new_id(ws, "decision", &format!("{product}-d"), title)?;
    let mut d = Doc::default();
    d.set("product", product);
    d.set("title", title);
    d.set("name", title);
    d.set("decision", decision);
    d.set("reason", reason.map(str::trim).unwrap_or_default());
    d.set("status", "ACTIVE");
    d.set("decided_at", today());
    if let Some(s) = supersedes {
        d.set("supersedes", s);
    }
    d.body = format!("# {title}\n\n{decision}\n");
    let w = write(ws, "decision", &id, d, &format!("결정 기록: {title}"))?;
    if let (Some(mut o), Some(s)) = (old, supersedes) {
        o.set("status", "SUPERSEDED");
        o.set("superseded_by", id.as_str());
        write(ws, "decision", s, o, &format!("결정 대체: {s} → {id}"))?;
    }
    ws.record_event("MAJOR_DECISION", Some(product), None, &format!("결정: {title}"), Some(decision))?;
    Ok(w)
}

pub fn add_insight(
    ws: &Workspace,
    product: &str,
    title: &str,
    kind: Option<&str>,
    body: Option<&str>,
    change: Option<&str>,
) -> Result<Written> {
    require_product(ws, product)?;
    let title = non_empty("title", title)?;
    let kind = kind.unwrap_or("OBSERVATION").to_ascii_uppercase();
    if !INSIGHT_KINDS.contains(&kind.as_str()) {
        return Err(DomainError::Invalid(format!("insight kind must be one of {}", INSIGHT_KINDS.join(", "))));
    }
    if let Some(c) = change
        && ws.read("change", c)?.is_none()
    {
        return Err(DomainError::NotFound("change", c.into()));
    }
    let id = new_id(ws, "insight", &format!("{product}-i"), title)?;
    let mut d = Doc::default();
    d.set("product", product);
    d.set("name", title);
    d.set("kind", kind.as_str());
    d.set("status", "OPEN");
    d.set("source", "xita-cli");
    if let Some(c) = change {
        d.set("change", c);
    }
    d.body = body.map(str::trim).filter(|b| !b.is_empty()).map_or_else(|| format!("# {title}\n"), |b| format!("{b}\n"));
    let w = write(ws, "insight", &id, d, &format!("인사이트 기록: {title}"))?;
    ws.record_event("INSIGHT_CREATED", Some(product), change, &format!("인사이트: {title}"), Some(&kind))?;
    Ok(w)
}

/* 메모 출처 (변경, 2026-12-12)
 * 변경 전 정책: 메모에는 누가 담았는지가 없어 에이전트의 작업 일지 메모도 앱·웹 메모함에 사용자 메모처럼 보였다.
 * 변경 후 정책: `origin`(owner|agent)을 받아 적는다. 없으면 적지 않고 사람 몫(owner)으로 본다 — 앱·웹·보고함이 담는 메모가 그렇다.
 *   앱·웹 메모함·보관함은 origin=agent 를 기본으로 숨긴다(할 일과 같은 규칙).
 * 변경 이유: 메모함에는 사람이 보고 결정·관리할 것만 (사용자 2026-12-12).
 * 영향 범위: workbench 문서의 origin 필드. 에이전트 도구 xita_memo_add 는 기본 agent 로 적는다. */
/// 메모함(workbench)에 담기. 제품에 묶이지 않는다. `origin`: owner | agent (없으면 owner 로 본다)
pub fn add_memo(ws: &Workspace, title: &str, body: Option<&str>, origin: Option<&str>) -> Result<Written> {
    let title = non_empty("title", title)?;
    let id = new_id(ws, "workbench", "", title)?;
    let mut d = Doc::default();
    d.set("name", title);
    d.set("status", "captured");
    if let Some(o) = origin.filter(|o| matches!(*o, "owner" | "agent")) {
        d.set("origin", o);
    }
    d.body = body.map(str::trim).filter(|b| !b.is_empty()).map_or_else(|| format!("# {title}\n"), |b| format!("{b}\n"));
    let w = write(ws, "workbench", &id, d, &format!("메모 담기: {title}"))?;
    ws.record_event("WORKBENCH_CAPTURED", None, None, &format!("메모: {title}"), None)?;
    Ok(w)
}

/// 출시 계획 (PLANNED). 실제 출시(RELEASED) 표시는 사람이 xita 데스크탑에서 한다.
pub fn add_release(
    ws: &Workspace,
    product: &str,
    name: &str,
    version: Option<&str>,
    notes: Option<&str>,
    changes: &[String],
) -> Result<Written> {
    require_product(ws, product)?;
    let name = non_empty("name", name)?;
    for c in changes {
        if ws.read("change", c)?.is_none() {
            return Err(DomainError::NotFound("change", c.clone()));
        }
    }
    let id = new_id(ws, "release", product, name)?;
    let mut d = Doc::default();
    d.set("product", product);
    d.set("name", name);
    d.set("version_label", version.map(str::trim).unwrap_or_default());
    d.set("status", "PLANNED");
    d.set("notes", notes.map(str::trim).unwrap_or_default());
    if !changes.is_empty() {
        d.set("change_ids", changes.join(";"));
    }
    let w = write(ws, "release", &id, d, &format!("출시 계획: {name}"))?;
    ws.record_event("RELEASE_PLANNED", Some(product), None, &format!("출시 계획: {name}"), version)?;
    Ok(w)
}

pub fn add_capability(ws: &Workspace, product: &str, name: &str, status: Option<&str>) -> Result<Written> {
    require_product(ws, product)?;
    let name = non_empty("name", name)?;
    let status = status.unwrap_or("active").to_ascii_lowercase();
    if !CAPABILITY_STATUSES.contains(&status.as_str()) {
        return Err(DomainError::Invalid(format!(
            "capability status must be one of {}",
            CAPABILITY_STATUSES.join(", ")
        )));
    }
    let id = new_id(ws, "capability", product, name)?;
    let mut d = Doc::default();
    d.set("product", product);
    d.set("name", name);
    d.set("status", status.as_str());
    let w = write(ws, "capability", &id, d, &format!("기능 기록: {name}"))?;
    ws.record_event("CAPABILITY_ADDED", Some(product), None, &format!("기능: {name}"), Some(&status))?;
    Ok(w)
}

/*
 * 변경 전 정책: 출시 완료(RELEASED)는 xita 데스크탑의 출시 상태 선택에서만 했다(출시 문서 status·released_at, 제품 version·current_release_id).
 * 변경 후 정책: 승인된 `release.complete` 요청을 데몬이 이 함수로 실행한다. 쓰는 필드는 xita 데스크탑과 같고, 두 문서 모두 journal 에
 *   남겨 `xita_undo` 로 되돌릴 수 있다. 이벤트 `RELEASED` 를 남긴다(타임라인 라벨이 이미 있다).
 * 변경 이유: 결정 #5 — 출시 완료는 승인 뒤에 에이전트 요청으로도 할 수 있게.
 * 영향 범위: 승인된 요청의 출시·제품 문서. 이미 RELEASED 인 출시는 바꾸지 않고 오류.
 */
pub fn complete_release(ws: &Workspace, release: &str) -> Result<Written> {
    let mut r = ws.read("release", release)?.ok_or_else(|| DomainError::NotFound("release", release.into()))?;
    if r.get_str("status") == Some("RELEASED") {
        return Err(DomainError::Invalid(format!("{release} is already RELEASED")));
    }
    let product = r.get_str("product").unwrap_or_default().to_string();
    let mut p = require_product(ws, &product)?;
    let name = r.get_str("name").unwrap_or(release).to_string();
    let label = r.get_str("version_label").filter(|v| !v.trim().is_empty()).unwrap_or(&name).to_string();
    r.set("status", "RELEASED");
    if r.get_str("released_at").is_none() {
        r.set("released_at", now_iso());
    }
    let w = write(ws, "release", release, r, &format!("출시 완료: {name}"))?;
    p.set("version", label.as_str());
    p.set("current_release_id", release);
    write(ws, "product", &product, p, &format!("제품 버전 {label}: {product}"))?;
    ws.record_event("RELEASED", Some(&product), None, &format!("출시: {name}"), Some(&label))?;
    Ok(w)
}

/// 인사이트 상태 (xita 데스크탑이 OPEN → VALIDATED → OUTDATED 로 돌리는 값)
pub const INSIGHT_STATUSES: &[&str] = &["OPEN", "VALIDATED", "OUTDATED"];
/// 제품 종류 (xita 데스크탑 제품 정보의 `app_type`)
pub const APP_TYPES: &[&str] = &["ANDROID", "IOS", "MACOS", "WEB", "SERVER", "CLI", "LIBRARY", "OTHER"];
/// 제품 운영 상태 (xita 데스크탑 제품 정보의 `production_status`)
pub const PRODUCTION_STATUSES: &[&str] = &["DEVELOPMENT", "BETA", "PRODUCTION", "MAINTENANCE", "RETIRED"];
/// 에이전트가 말로 고칠 수 있는 제품 필드. 스토어·수익·저장소 연동 키(package·bundle_id·admob_app_id·web_url·
/// github_repo·linear_project·deployments)와 보관(archived)은 바깥 수집 대상이 바뀌므로 xita 데스크탑에서만 고친다.
pub const PRODUCT_EDIT_FIELDS: &[&str] = &[
    "name",
    "description",
    "current_goal",
    "vision",
    "monetization",
    "platforms",
    "portfolio",
    "production_status",
    "app_type",
    "repo_path",
];

/// 고칠 값 검사: 열거형 필드는 허용 값으로 대문자화, `repo_path` 는 있는 폴더(절대 경로 또는 `~/`)만
fn product_field(key: &str, value: &str) -> Result<String> {
    let v = value.trim();
    let pick = |allowed: &[&str]| {
        let up = v.to_ascii_uppercase();
        if v.is_empty() || allowed.contains(&up.as_str()) {
            Ok(up)
        } else {
            Err(DomainError::Invalid(format!("{key} must be one of {}", allowed.join(", "))))
        }
    };
    match key {
        "name" => Ok(non_empty("name", v)?.to_string()),
        "app_type" => pick(APP_TYPES),
        "production_status" => pick(PRODUCTION_STATUSES),
        "repo_path" if v.is_empty() => Ok(String::new()),
        "repo_path" => match real_path(v) {
            Some(p) if p.is_absolute() && p.is_dir() => Ok(v.to_string()),
            _ => Err(DomainError::Invalid(format!("repo_path is not an existing folder: {v}"))),
        },
        _ => Ok(v.to_string()),
    }
}

/*
 * 변경 전 정책: 제품을 만들고 제품 필드를 고치는 일은 xita 데스크탑(새 제품·제품 정보 시트)에서만 했다.
 * 변경 후 정책: 에이전트도 제품을 만들고(`add_product`) 정해진 필드만 고친다(`edit_product`). 필드·첫 값은 xita 데스크탑과
 *   같다(status "production"). 연동 키와 보관은 [`PRODUCT_EDIT_FIELDS`] 밖이라 거부한다. 쓰기마다 journal 에 남겨 되돌린다.
 * 변경 이유: "xita cli 가 정리하고 xita 데스크탑이 보여 준다" 에서 제품만 말로 다룰 수 없었다 (AGENTS.md 남은 일 1).
 * 영향 범위: workspace products 문서와 events.jsonl. 출시 템플릿(product_type)은 적용하지 않는다(xita 데스크탑에서).
 */
pub fn add_product(ws: &Workspace, name: &str, fields: &[(&str, &str)]) -> Result<Written> {
    let name = non_empty("name", name)?;
    let mut d = Doc::default();
    d.set("name", name);
    d.set("status", "production");
    for (k, v) in fields {
        if *k == "name" {
            continue;
        }
        if !PRODUCT_EDIT_FIELDS.contains(k) {
            return Err(DomainError::Invalid(format!("cannot set product field {k}")));
        }
        let v = product_field(k, v)?;
        if !v.is_empty() {
            d.set(k, v);
        }
    }
    let id = new_id(ws, "product", "", name)?;
    let w = write(ws, "product", &id, d, &format!("제품 추가: {name}"))?;
    ws.record_event("PRODUCT_CREATED", Some(&id), None, &format!("제품 추가: {name}"), None)?;
    Ok(w)
}

/* 결정·인사이트 기록도 고칠 수 있게 한다 (새)
 * 변경 전 정책: 결정·인사이트는 add 만 있고 본문을 고치는 도구가 없었다. 오타를 바로잡으려면 xita_undo 로
 *   그 뒤의 기록까지 되돌리거나, workspace 가 허용 폴더인 세션에서 파일을 직접 고쳐야 했다(저널 밖이라 undo 가 유실시킴).
 * 변경 후 정책: `edit_decision`(제목·내용·이유)·`edit_insight`(제목·본문)을 둔다. 둘 다 write() 로 저널에 남긴다.
 *   결정 본문은 제목·내용에서 만들어진 형태일 때만 함께 다시 만들고, 사람이 덧붙인 본문은 그대로 둔다.
 * 변경 이유: 기록을 고칠 길이 없는 종류가 있었다 (2026-11-19 불일치 전수 조사, 소유자가 편집 도구 추가를 결정).
 * 영향 범위: workspace decisions·insights 문서. 상태(ACTIVE·SUPERSEDED·OPEN·VALIDATED·OUTDATED)는 그대로 두고
 *   상태 변경은 기존 경로(decision_add 의 supersedes, insight_set)가 맡는다.
 */
/// 결정 기록 고치기. 제목·내용은 비울 수 없고, 이유는 빈 값으로 지운다.
pub fn edit_decision(
    ws: &Workspace,
    id: &str,
    title: Option<&str>,
    decision: Option<&str>,
    reason: Option<&str>,
) -> Result<Written> {
    let mut d = ws.read("decision", id)?.ok_or_else(|| DomainError::NotFound("decision", id.into()))?;
    let old_title = d.get_str("title").or_else(|| d.get_str("name")).unwrap_or(id).to_string();
    let old_decision = d.get_str("decision").unwrap_or_default().to_string();
    let mut what = Vec::new();
    if let Some(t) = title {
        let t = non_empty("title", t)?;
        d.set("title", t);
        d.set("name", t);
        what.push("제목");
    }
    if let Some(v) = decision {
        d.set("decision", non_empty("decision", v)?);
        what.push("내용");
    }
    if let Some(r) = reason {
        let r = r.trim();
        if r.is_empty() {
            d.meta.remove("reason");
        } else {
            d.set("reason", r);
        }
        what.push("이유");
    }
    if what.is_empty() {
        return Err(DomainError::Invalid("nothing to change".into()));
    }
    let name = d.get_str("title").unwrap_or(id).to_string();
    let body = d.get_str("decision").unwrap_or_default().to_string();
    // 본문이 원래 만들던 모양 그대로면 함께 다시 만든다 (사람이 덧붙인 본문은 건드리지 않는다)
    if d.body.trim_end() == format!("# {old_title}\n\n{old_decision}").trim_end() {
        d.body = format!("# {name}\n\n{body}\n");
    } else if let Some(t) = title {
        d.body = retitle(&d.body, t);
    }
    write(ws, "decision", id, d, &format!("결정 수정({}): {name}", what.join("·")))
}

/// 인사이트 기록 고치기. 제목은 비울 수 없고, 본문은 빈 값으로 지운다(제목만 남는다).
pub fn edit_insight(ws: &Workspace, id: &str, title: Option<&str>, body: Option<&str>) -> Result<Written> {
    let mut d = ws.read("insight", id)?.ok_or_else(|| DomainError::NotFound("insight", id.into()))?;
    let mut what = Vec::new();
    if let Some(t) = title {
        let t = non_empty("title", t)?;
        d.set("name", t);
        d.body = retitle(&d.body, t);
        what.push("제목");
    }
    if let Some(b) = body {
        let name = d.get_str("name").unwrap_or(id).to_string();
        let b = b.trim();
        d.body = if b.is_empty() { format!("# {name}\n") } else { format!("{b}\n") };
        what.push("본문");
    }
    if what.is_empty() {
        return Err(DomainError::Invalid("nothing to change".into()));
    }
    let name = d.get_str("name").unwrap_or(id).to_string();
    write(ws, "insight", id, d, &format!("인사이트 수정({}): {name}", what.join("·")))
}

/* 메모·출시·기능 기록도 고칠 수 있게 한다 (새)
 * 변경 전 정책: memo(workbench)·release·capability 는 add 만 있어 이름·본문·버전을 바로잡을 길이 없었다.
 *   xita_undo 로 그 뒤의 기록까지 되돌리거나, 저널 밖에서 파일을 직접 고쳐야 했다(undo 가 유실시킴).
 * 변경 후 정책: `edit_memo`(제목·본문)·`edit_release`(이름·버전·노트)·`edit_capability`(이름·상태)를 둔다.
 *   셋 다 write() 로 저널에 남기고, 넘긴 필드만 바꾼다. 빈 값은 선택 필드를 지운다(제목·이름은 비울 수 없다).
 * 변경 이유: 기록 편집 도구가 결정·인사이트에만 있어 나머지 종류는 고칠 수 없었다 (2026-11-19 전수 조사).
 * 영향 범위: workspace workbench·releases·capabilities 문서. 출시 상태(PLANNED→RELEASED)는 complete_release 가,
 *   메모 상태(captured)는 그대로 둔다. 기능 상태는 다른 경로가 없으므로 여기서 바꾼다.
 */
/// 메모 고치기. 제목은 비울 수 없고, 본문은 빈 값으로 지운다(제목만 남는다).
pub fn edit_memo(ws: &Workspace, id: &str, title: Option<&str>, body: Option<&str>) -> Result<Written> {
    let mut d = ws.read("workbench", id)?.ok_or_else(|| DomainError::NotFound("workbench", id.into()))?;
    let mut what = Vec::new();
    if let Some(t) = title {
        let t = non_empty("title", t)?;
        d.set("name", t);
        d.body = retitle(&d.body, t);
        what.push("제목");
    }
    if let Some(b) = body {
        let name = d.get_str("name").unwrap_or(id).to_string();
        let b = b.trim();
        d.body = if b.is_empty() { format!("# {name}\n") } else { format!("{b}\n") };
        what.push("본문");
    }
    if what.is_empty() {
        return Err(DomainError::Invalid("nothing to change".into()));
    }
    let name = d.get_str("name").unwrap_or(id).to_string();
    write(ws, "workbench", id, d, &format!("메모 수정({}): {name}", what.join("·")))
}

/// 출시 계획 고치기. 이름은 비울 수 없고, 버전·노트는 빈 값으로 지운다. 상태는 complete_release 가 맡는다.
pub fn edit_release(
    ws: &Workspace,
    id: &str,
    name: Option<&str>,
    version: Option<&str>,
    notes: Option<&str>,
) -> Result<Written> {
    let mut d = ws.read("release", id)?.ok_or_else(|| DomainError::NotFound("release", id.into()))?;
    let mut what = Vec::new();
    if let Some(n) = name {
        d.set("name", non_empty("name", n)?);
        d.body = retitle(&d.body, non_empty("name", n)?);
        what.push("이름");
    }
    for (key, val, label) in [("version_label", version, "버전"), ("notes", notes, "노트")] {
        if let Some(v) = val {
            let v = v.trim();
            if v.is_empty() {
                d.meta.remove(key);
            } else {
                d.set(key, v);
            }
            what.push(label);
        }
    }
    if what.is_empty() {
        return Err(DomainError::Invalid("nothing to change".into()));
    }
    let name = d.get_str("name").unwrap_or(id).to_string();
    write(ws, "release", id, d, &format!("출시 계획 수정({}): {name}", what.join("·")))
}

/// 기능 기록 고치기. 이름은 비울 수 없고, 상태는 정해진 값만 받는다.
pub fn edit_capability(ws: &Workspace, id: &str, name: Option<&str>, status: Option<&str>) -> Result<Written> {
    let mut d = ws.read("capability", id)?.ok_or_else(|| DomainError::NotFound("capability", id.into()))?;
    let mut what = Vec::new();
    if let Some(n) = name {
        let n = non_empty("name", n)?;
        d.set("name", n);
        d.body = retitle(&d.body, n);
        what.push("이름");
    }
    if let Some(s) = status {
        let s = s.trim().to_ascii_lowercase();
        if !CAPABILITY_STATUSES.contains(&s.as_str()) {
            return Err(DomainError::Invalid(format!(
                "capability status must be one of {}",
                CAPABILITY_STATUSES.join(", ")
            )));
        }
        d.set("status", s.as_str());
        what.push("상태");
    }
    if what.is_empty() {
        return Err(DomainError::Invalid("nothing to change".into()));
    }
    let name = d.get_str("name").unwrap_or(id).to_string();
    write(ws, "capability", id, d, &format!("기능 수정({}): {name}", what.join("·")))
}

/// 본문의 맨 앞 `# 제목` 한 줄만 바꾼다 (없으면 붙이지 않는다)
pub(crate) fn retitle(body: &str, title: &str) -> String {
    match body.find("# ") {
        Some(0) => {
            let end = body.find('\n').unwrap_or(body.len());
            format!("# {title}{}", &body[end..])
        }
        _ => body.to_string(),
    }
}

/// 제품 필드 고치기. 빈 값은 그 필드를 지운다 (`name` 은 비울 수 없다).
pub fn edit_product(ws: &Workspace, product: &str, fields: &[(&str, &str)]) -> Result<Written> {
    let mut d = require_product(ws, product)?;
    if fields.is_empty() {
        return Err(DomainError::Invalid("nothing to change".into()));
    }
    let mut what = Vec::new();
    for (k, v) in fields {
        if !PRODUCT_EDIT_FIELDS.contains(k) {
            return Err(DomainError::Invalid(format!(
                "cannot change product field {k}; allowed: {} (store/revenue/repo links and archiving are edited in xita desktop)",
                PRODUCT_EDIT_FIELDS.join(", ")
            )));
        }
        let v = product_field(k, v)?;
        if v.is_empty() {
            d.meta.remove(*k);
        } else {
            d.set(k, v);
        }
        what.push(*k);
    }
    let name = d.get_str("name").unwrap_or(product).to_string();
    write(ws, "product", product, d, &format!("제품 수정({}): {name}", what.join("·")))
}

/// 인사이트 상태 바꾸기 (OPEN·VALIDATED·OUTDATED)
pub fn set_insight_status(ws: &Workspace, id: &str, status: &str) -> Result<Written> {
    let mut d = ws.read("insight", id)?.ok_or_else(|| DomainError::NotFound("insight", id.into()))?;
    let to = status.trim().to_ascii_uppercase();
    if !INSIGHT_STATUSES.contains(&to.as_str()) {
        return Err(DomainError::Invalid(format!("insight status must be one of {}", INSIGHT_STATUSES.join(", "))));
    }
    let from = d.get_str("status").unwrap_or("OPEN").to_ascii_uppercase();
    let name = d.get_str("name").unwrap_or(id).to_string();
    let product = d.get_str("product").map(str::to_string);
    d.set("status", to.as_str());
    let w = write(ws, "insight", id, d, &format!("인사이트 {from}→{to}: {name}"))?;
    ws.record_event("INSIGHT_UPDATED", product.as_deref(), None, &format!("인사이트: {name} → {to}"), Some(&to))?;
    Ok(w)
}

/// 한 제품의 기록 목록 (`decision`·`insight`·`release`·`capability`), 또는 메모함(`workbench`, 제품 무시)
/*
 * 변경 전 정책: 결정·인사이트·출시·기능·메모만 읽었다. 배포 요청 결과와 workspace 문서는 에이전트 도구로 볼 수 없었다.
 * 변경 후 정책: `approval`(승인 대기열 요청과 결과)과 `document`(제품 문서 + 어느 제품에도 속하지 않은 포트폴리오 공용 문서, 파일 경로 포함)도 읽는다.
 * 변경 이유: 등록정보 리허설 결과를 에이전트가 읽고, 이미 workspace 로 옮긴 planner 문서를 찾을 수 있게 (포트폴리오 도구 이식, 2026-11-06).
 * 영향 범위: `xita_records` 결과만. 쓰기 없음.
 */
/* 문서 목록에서 마케팅 콘텐츠 빼기 (변경, 2026-12-24)
 * 변경 전 정책: `document` 는 제품에 붙은 artifact 를 종류와 상관없이 모두 돌려줬다.
 * 변경 후 정책: 마케팅 콘텐츠(kind marketing)는 뺀다 — `xita_marketing` 이 채널·각도·첨부까지 따로 보여 준다. 브리프는 제품 설명이라 남긴다.
 * 변경 이유: 콘텐츠가 쌓이면 문서 목록이 홍보 초안으로 가득 차 실제 기획 문서를 찾기 어렵다.
 * 영향 범위: `xita_records kind=document` 결과만. */
pub fn list(ws: &Workspace, kind: &str, product: Option<&str>) -> Result<Json> {
    if !["decision", "insight", "release", "capability", "workbench", "approval", "document"].contains(&kind) {
        return Err(DomainError::Invalid(
            "kind must be decision, insight, release, capability, workbench, approval or document".into(),
        ));
    }
    let store_kind = match kind {
        "approval" => "proposal",
        "document" => "artifact",
        other => other,
    };
    let rows: Vec<Json> = ws
        .list(store_kind)?
        .into_iter()
        .filter(|d| match kind {
            "workbench" => true,
            "document" => {
                d.get_str("kind") != Some(crate::marketing::KIND)
                    && (d.get_str("product").is_none() || product.is_none() || d.get_str("product") == product)
            }
            "approval" => crate::approvals::is_action(d) && (product.is_none() || d.get_str("product") == product),
            _ => product.is_none() || d.get_str("product") == product,
        })
        .map(|d| {
            if kind == "approval" {
                return json!({
                    "id": d.id(),
                    "name": d.get_str("name"),
                    "action": d.get_str("action"),
                    "status": d.get_str("status"),
                    "result": d.get_str("result"),
                    "updated_at": d.get_str("updated_at"),
                });
            }
            if kind == "document" {
                return json!({
                    "id": d.id(),
                    "name": d.get_str("name"),
                    "kind": d.get_str("kind"),
                    "product": d.get_str("product"),
                    "updated_at": d.get_str("updated_at"),
                    "path": ws.path("artifact", d.id()).ok().map(|p| p.display().to_string()),
                });
            }
            let body: String = d.body.trim().chars().take(300).collect();
            json!({
                "id": d.id(),
                "name": d.get_str("title").or(d.get_str("name")),
                "status": d.get_str("status"),
                "kind": d.get_str("kind"),
                "decision": d.get_str("decision"),
                "version": d.get_str("version_label"),
                "updated_at": d.get_str("updated_at"),
                "body": (!body.is_empty()).then_some(body),
            })
        })
        .collect();
    Ok(json!({"kind": kind, "product": product, "items": rows}))
}

pub fn real_path(p: &str) -> Option<PathBuf> {
    let p = p.trim();
    if p.is_empty() || p == "null" || p == "~" {
        return None;
    }
    let p = match p.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var_os("HOME")?).join(rest),
        None => PathBuf::from(p),
    };
    Some(p.canonicalize().unwrap_or(p))
}

/// 작업 폴더가 들어 있는 제품 (`repo_path` 가 그 폴더이거나 위 폴더). 여럿이면 가장 깊은 것. 보관한 제품은 뺀다.
pub fn product_for_dir(ws: &Workspace, dir: &Path) -> Option<Doc> {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    ws.list("product")
        .ok()?
        .into_iter()
        .filter(|p| p.meta.get("archived").and_then(|v| v.as_bool()) != Some(true))
        .filter_map(|p| {
            let repo = real_path(p.get_str("repo_path")?)?;
            dir.starts_with(&repo).then(|| (repo.components().count(), p))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, p)| p)
}

/// 새 세션 system 끝에 붙일 제품 요약 (세션 시작 시점). 진행 중인 할 일·마일스톤·유효한 결정을 `max` 개까지.
pub fn product_brief(ws: &Workspace, p: &Doc, max: usize) -> String {
    let id = p.id();
    let field = |k: &str| p.get_str(k).filter(|v| !v.is_empty() && *v != "null");
    let mut out = format!(
        "# Current product\nThis working folder belongs to the XITA product `{id}` ({}). Use this id for the xita_* tools; \
         call xita_work for the live board. Snapshot at session start:",
        field("name").or(field("codename")).unwrap_or(id)
    );
    for (label, key) in [
        ("Status", "production_status"),
        ("Stage", "status"),
        ("Version", "version"),
        ("Goal", "current_goal"),
        ("Direction", "direction"),
        ("Summary", "summary"),
    ] {
        if let Some(v) = field(key) {
            out.push_str(&format!("\n- {label}: {}", v.lines().next().unwrap_or_default()));
        }
    }
    let open: Vec<Doc> = ws
        .list("change")
        .unwrap_or_default()
        .into_iter()
        .filter(|c| c.get_str("product") == Some(id))
        .filter(|c| !matches!(c.get_str("status"), Some("SHIPPED" | "CANCELLED")))
        .collect();
    if !open.is_empty() {
        out.push_str(&format!("\n\n## Open work ({})", open.len()));
        for c in open.iter().take(max) {
            out.push_str(&format!(
                "\n- {} [{}] {}",
                c.id(),
                c.get_str("status").unwrap_or("IDEA"),
                c.get_str("name").unwrap_or_default()
            ));
        }
    }
    let milestones: Vec<Doc> = ws
        .list("milestone")
        .unwrap_or_default()
        .into_iter()
        .filter(|m| m.get_str("product") == Some(id) && m.get_str("status") != Some("done"))
        .collect();
    if !milestones.is_empty() {
        out.push_str("\n\n## Milestones");
        for m in milestones.iter().take(max) {
            out.push_str(&format!(
                "\n- {} {}{}",
                m.id(),
                m.get_str("name").unwrap_or_default(),
                m.get_str("target_date").filter(|d| *d != "null").map(|d| format!(" (target {d})")).unwrap_or_default()
            ));
        }
    }
    let decisions: Vec<Doc> = ws
        .list("decision")
        .unwrap_or_default()
        .into_iter()
        .filter(|d| d.get_str("product") == Some(id) && d.get_str("status") == Some("ACTIVE"))
        .collect();
    if !decisions.is_empty() {
        out.push_str("\n\n## Active decisions");
        for d in decisions.iter().take(max) {
            out.push_str(&format!(
                "\n- {}: {}",
                d.get_str("title").or(d.get_str("name")).unwrap_or_default(),
                d.get_str("decision").unwrap_or_default().lines().next().unwrap_or_default()
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::tmp_ws;

    fn ws_with_product(repo: Option<&Path>) -> Workspace {
        let ws = tmp_ws();
        let mut p = Doc::default();
        p.set("name", "Novel");
        p.set("production_status", "PRODUCTION");
        if let Some(r) = repo {
            p.set("repo_path", r.display().to_string());
        }
        ws.upsert("product", "novel", p).unwrap();
        ws
    }

    #[test]
    fn a_decision_and_an_insight_can_be_corrected_and_undone() {
        let ws = ws_with_product(None);
        let d = add_decision(&ws, "novel", "결제는 Stripe", "Stripe 로 간다", Some("수수료"), None).unwrap();
        let id = d.doc.id().to_string();
        let e = edit_decision(&ws, &id, Some("결제는 Paddle"), Some("Paddle 로 간다"), Some("정산 주기")).unwrap();
        assert_eq!(e.doc.get_str("title"), Some("결제는 Paddle"));
        assert_eq!(e.doc.get_str("name"), Some("결제는 Paddle"));
        assert_eq!(e.doc.get_str("decision"), Some("Paddle 로 간다"));
        assert_eq!(e.doc.get_str("reason"), Some("정산 주기"));
        assert_eq!(e.doc.body, "# 결제는 Paddle\n\nPaddle 로 간다\n", "만들어진 본문은 함께 다시 만든다");
        assert_eq!(e.doc.get_str("status"), Some("ACTIVE"), "상태는 그대로");
        // 사람이 덧붙인 본문은 제목 줄만 바뀐다
        let mut manual = ws.read("decision", &id).unwrap().unwrap();
        manual.body = format!("{}\n## 근거\n수동 메모\n", manual.body);
        ws.upsert("decision", &id, manual).unwrap();
        let e2 = edit_decision(&ws, &id, Some("결제는 Paddle v2"), None, Some("")).unwrap();
        assert!(e2.doc.body.contains("수동 메모"), "덧붙인 본문은 남는다");
        assert!(e2.doc.body.starts_with("# 결제는 Paddle v2\n"));
        assert!(e2.doc.get_str("reason").is_none(), "빈 이유는 지운다");
        assert!(edit_decision(&ws, &id, None, None, None).is_err(), "아무것도 안 주면 거부");
        assert!(edit_decision(&ws, &id, Some("  "), None, None).is_err(), "빈 제목은 거부");
        assert!(edit_decision(&ws, "novel-d-nope", Some("x"), None, None).is_err());
        ws.undo(Some(&e2.op.op_id)).unwrap();
        assert_eq!(
            ws.read("decision", &id).unwrap().unwrap().get_str("title"),
            Some("결제는 Paddle"),
            "저널로 되돌린다"
        );

        let i = add_insight(&ws, "novel", "Users churn", Some("observation"), Some("seen in logs"), None).unwrap();
        let iid = i.doc.id().to_string();
        let ei = edit_insight(&ws, &iid, Some("Users churn at paywall"), Some("로그에서 확인\n재현 3회")).unwrap();
        assert_eq!(ei.doc.get_str("name"), Some("Users churn at paywall"));
        assert_eq!(ei.doc.body, "로그에서 확인\n재현 3회\n");
        assert_eq!(ei.doc.get_str("status"), Some("OPEN"), "상태는 insight_set 이 맡는다");
        let cleared = edit_insight(&ws, &iid, None, Some("")).unwrap();
        assert_eq!(cleared.doc.body, "# Users churn at paywall\n");
        assert!(edit_insight(&ws, &iid, None, None).is_err());
        ws.undo(Some(&ei.op.op_id)).unwrap();
        assert_eq!(ws.read("insight", &iid).unwrap().unwrap().body, "seen in logs\n");
    }

    /// 메모·출시·기능 기록도 편집으로 고치고 저널로 되돌린다
    #[test]
    fn a_memo_a_release_and_a_capability_can_be_corrected_and_undone() {
        let ws = ws_with_product(None);
        let m = add_memo(&ws, "나중에 볼 것", Some("오타가 있는 본문"), None).unwrap();
        let mid = m.doc.id().to_string();
        let em = edit_memo(&ws, &mid, Some("나중에 볼 것 v2"), Some("고친 본문")).unwrap();
        assert_eq!(em.doc.get_str("name"), Some("나중에 볼 것 v2"));
        assert_eq!(em.doc.body, "고친 본문\n");
        assert_eq!(em.doc.get_str("status"), Some("captured"), "메모 상태는 그대로");
        assert!(edit_memo(&ws, &mid, None, None).is_err(), "아무것도 안 주면 거부");
        assert!(edit_memo(&ws, &mid, Some("  "), None).is_err(), "빈 제목은 거부");
        assert!(edit_memo(&ws, "nope", Some("x"), None).is_err());
        ws.undo(Some(&em.op.op_id)).unwrap();
        assert_eq!(ws.read("workbench", &mid).unwrap().unwrap().body, "오타가 있는 본문\n");

        let r = add_release(&ws, "novel", "1.0 출시", Some("1.0.0"), Some("오타 노트"), &[]).unwrap();
        let rid = r.doc.id().to_string();
        let er = edit_release(&ws, &rid, Some("1.0 정식 출시"), Some("1.0.1"), Some("고친 노트")).unwrap();
        assert_eq!(er.doc.get_str("name"), Some("1.0 정식 출시"));
        assert_eq!(er.doc.get_str("version_label"), Some("1.0.1"));
        assert_eq!(er.doc.get_str("notes"), Some("고친 노트"));
        assert_eq!(er.doc.get_str("status"), Some("PLANNED"), "출시 상태는 complete_release 가 맡는다");
        let cleared = edit_release(&ws, &rid, None, Some(""), Some("")).unwrap();
        assert!(cleared.doc.get_str("version_label").is_none(), "빈 버전은 지운다");
        assert!(cleared.doc.get_str("notes").is_none());
        assert!(edit_release(&ws, &rid, None, None, None).is_err());
        ws.undo(Some(&er.op.op_id)).unwrap();
        assert_eq!(ws.read("release", &rid).unwrap().unwrap().get_str("version_label"), Some("1.0.0"));

        let c = add_capability(&ws, "novel", "결제", Some("planned")).unwrap();
        let cid = c.doc.id().to_string();
        let ec = edit_capability(&ws, &cid, Some("결제 v2"), Some("shipped")).unwrap();
        assert_eq!(ec.doc.get_str("name"), Some("결제 v2"));
        assert_eq!(ec.doc.get_str("status"), Some("shipped"));
        assert!(edit_capability(&ws, &cid, None, Some("nope")).is_err(), "정해진 상태만");
        assert!(edit_capability(&ws, &cid, None, None).is_err());
        ws.undo(Some(&ec.op.op_id)).unwrap();
        let back = ws.read("capability", &cid).unwrap().unwrap();
        assert_eq!((back.get_str("name"), back.get_str("status")), (Some("결제"), Some("planned")));
    }

    #[test]
    fn records_use_desktop_fields_and_undo() {
        let ws = ws_with_product(None);
        let d = add_decision(&ws, "novel", "결제는 Stripe", "Stripe 로 간다", Some("수수료"), None).unwrap();
        let id = d.doc.id().to_string();
        assert!(id.starts_with("novel-d-"), "{id}");
        assert_eq!(d.doc.get_str("status"), Some("ACTIVE"));
        let newer = add_decision(&ws, "novel", "결제는 Paddle", "Paddle 로", None, Some(&id)).unwrap();
        assert_eq!(ws.read("decision", &id).unwrap().unwrap().get_str("status"), Some("SUPERSEDED"));
        assert_eq!(newer.doc.get_str("supersedes"), Some(id.as_str()));

        let i = add_insight(&ws, "novel", "Users churn at paywall", Some("observation"), Some("seen in logs"), None)
            .unwrap();
        assert_eq!((i.doc.get_str("kind"), i.doc.get_str("status")), (Some("OBSERVATION"), Some("OPEN")));
        assert!(add_insight(&ws, "novel", "x", Some("rumor"), None, None).is_err());

        let m = add_memo(&ws, "dark mode idea", None, None).unwrap();
        assert_eq!(m.doc.get_str("status"), Some("captured"));
        assert_eq!(m.doc.get_str("origin"), None, "출처를 주지 않으면 적지 않는다 (사람 몫으로 본다)");
        let a = add_memo(&ws, "작업 일지", None, Some("agent")).unwrap();
        assert_eq!(a.doc.get_str("origin"), Some("agent"));
        assert_eq!(add_memo(&ws, "엉뚱한 출처", None, Some("bot")).unwrap().doc.get_str("origin"), None);
        ws.undo(Some(&m.op.op_id)).unwrap();
        assert!(ws.read("workbench", m.doc.id()).unwrap().is_none(), "되돌리면 없어진다");

        let r = add_release(&ws, "novel", "1.2", Some("1.2.0"), None, &[]).unwrap();
        assert_eq!(r.doc.get_str("status"), Some("PLANNED"));
        assert!(add_release(&ws, "novel", "1.3", None, None, &["nope".into()]).is_err());
        assert!(add_capability(&ws, "novel", "Offline", Some("bogus")).is_err());
        add_capability(&ws, "novel", "Offline", None).unwrap();
        assert!(add_decision(&ws, "ghost", "t", "d", None, None).is_err(), "없는 제품");

        let l = list(&ws, "decision", Some("novel")).unwrap();
        assert_eq!(l["items"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn finds_product_by_repo_path_and_briefs_it() {
        let repo = std::env::temp_dir().join(format!("xita-repo-{}", std::process::id()));
        let sub = repo.join("src/app");
        std::fs::create_dir_all(&sub).unwrap();
        let ws = ws_with_product(Some(&repo));
        assert_eq!(product_for_dir(&ws, &sub).map(|p| p.id().to_string()).as_deref(), Some("novel"));
        assert!(product_for_dir(&ws, &std::env::temp_dir()).is_none(), "위 폴더는 아니다");
        add_decision(&ws, "novel", "Ship weekly", "every friday", None, None).unwrap();
        let brief = product_brief(&ws, &product_for_dir(&ws, &sub).unwrap(), 10);
        assert!(brief.starts_with("# Current product") && brief.contains("`novel` (Novel)"), "{brief}");
        assert!(brief.contains("Status: PRODUCTION") && brief.contains("- Ship weekly: every friday"), "{brief}");
        let _ = std::fs::remove_dir_all(repo);
    }
}
