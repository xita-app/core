//! `/v1/marketing/*` — 제품 마케팅 메뉴 (계약: `docs/PORTFOLIO.md` › 마케팅).
//!
//! - 콘텐츠·브리프는 `xita_domain::marketing` (artifact `kind: marketing`·`marketing-brief`, 첨부는 `assets/<콘텐츠 id>/`).
//! - 만들기(`generate`)는 제품 저장소에서 무인 세션(auto·hands-off)을 열어 `marketing` 스킬로 콘텐츠를 만들게 한다.
//!   에이전트가 `xita_marketing_save` 로 저장하면 이 화면 목록에 바로 보인다. 게시는 하지 않는다.
//! - 진행 중인 만들기는 데몬 메모리에만 둔다 (재시작하면 목록에서 사라지고, 이미 저장한 콘텐츠는 남는다).

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use axum::body::Body;
use axum::extract::{Path as UrlPath, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use xita_domain::marketing::{self, CHANNELS};
use xita_domain::store::{now_iso, uniq_suffix};
use xita_domain::{Doc, Workspace};
use xita_harness::{config, settings};
use xita_loop::Cancel;

use super::{fail, layers, models};
use crate::Shared;

/// 만들기 턴의 `origin` (지켜보는 화면이 누가 보낸 턴인지 안다)
const ORIGIN: &str = "marketing";
/// 설정 › 섹션별 모델의 섹션 id (`models::SECTIONS`)
const SECTION: &str = "marketing";
/// 채널 하나에 만들 수 있는 콘텐츠 수
const COUNT_MAX: u64 = 3;
/// 요청 한 줄의 길이 상한 (글자)
const NOTE_MAX: usize = 2_000;
/// 데몬이 기억하는 지난 만들기 수 (제품마다)
const RUNS_KEPT: usize = 10;
/// 보고 글을 남기는 길이 (글자, 뒤쪽)
const REPORT_CHARS: usize = 4_000;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/v1/marketing/{product}", get(list_req))
        .route("/v1/marketing/{product}/brief", put(brief_req))
        .route("/v1/marketing/{product}/generate", post(generate_req))
        .route("/v1/marketing/{product}/runs/{run}/cancel", post(cancel_req))
        .route("/v1/marketing/{product}/items/{id}", put(edit_req))
        .route("/v1/marketing/{product}/items/{id}/delete", post(delete_req))
        .route("/v1/marketing/{product}/items/{id}/files/{name}", get(file_req))
}

// ---- 만들기 진행 ---------------------------------------------------------------------

#[derive(Clone)]
struct Run {
    id: String,
    /// workspace 폴더 (테스트처럼 workspace 가 여럿이어도 섞이지 않게)
    root: PathBuf,
    product: String,
    channels: Vec<String>,
    count: u64,
    note: String,
    session: Option<String>,
    /// 쓴 모델 `provider/model` (빈 값 = xita 기본 모델)
    model: String,
    /// 쓴 생각 깊이 (빈 값 = xita 기본)
    effort: String,
    /// running · done · failed · stopped
    state: &'static str,
    started_at: String,
    finished_at: Option<String>,
    report: String,
    cancel: Cancel,
}

static RUNS: Mutex<Vec<Run>> = Mutex::new(Vec::new());

fn runs() -> std::sync::MutexGuard<'static, Vec<Run>> {
    RUNS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn run_json(r: &Run) -> Value {
    json!({
        "id": r.id, "channels": r.channels, "count": r.count, "note": r.note, "session": r.session,
        "model": r.model, "effort": r.effort, "state": r.state, "started_at": r.started_at, "finished_at": r.finished_at, "report": r.report,
    })
}

fn product_runs(root: &std::path::Path, product: &str) -> Vec<Value> {
    runs().iter().rev().filter(|r| r.root == root && r.product == product).map(run_json).collect()
}

fn update_run(id: &str, f: impl FnOnce(&mut Run)) {
    if let Some(r) = runs().iter_mut().find(|r| r.id == id) {
        f(r);
    }
}

// ---- 응답 모양 -----------------------------------------------------------------------

fn file_url(product: &str, id: &str, name: &str) -> String {
    format!("/v1/marketing/{product}/items/{id}/files/{name}")
}

fn item_json(ws: &Workspace, product: &str, d: &Doc) -> Value {
    let id = d.id();
    let ch = d.get_str("channel").unwrap_or_default();
    let files: Vec<Value> = marketing::files(ws, id)
        .into_iter()
        .map(|(n, b)| {
            let mime = marketing::mime_of(&n);
            json!({"name": n, "bytes": b, "mime": mime, "url": file_url(product, id, &n)})
        })
        .collect();
    let sections: Vec<Value> =
        marketing::sections(&d.body).into_iter().map(|(h, t)| json!({"title": h, "text": t})).collect();
    json!({
        "id": id,
        "channel": ch,
        "channel_label": marketing::channel(ch).map_or(ch, |c| c.label),
        "status": d.get_str("status").unwrap_or("DRAFT"),
        "title": d.get_str("name").unwrap_or(id),
        "angle": d.get_str("angle"),
        "batch": d.get_str("batch"),
        "created_at": d.get_str("created_at"),
        "updated_at": d.get_str("updated_at"),
        "used_at": d.get_str("used_at"),
        "body": d.body.trim_end(),
        "sections": sections,
        "files": files,
    })
}

fn channels_json() -> Vec<Value> {
    CHANNELS.iter().map(|c| json!({"id": c.id, "label": c.label, "hint": c.hint})).collect()
}

fn view(st: &Shared, product: &str) -> Result<Value, String> {
    let p = st.ws.read("product", product).map_err(|e| e.to_string())?.ok_or("제품을 찾을 수 없습니다")?;
    let items: Vec<Value> = marketing::list(&st.ws, product)
        .map_err(|e| e.to_string())?
        .iter()
        .map(|d| item_json(&st.ws, product, d))
        .collect();
    let brief = marketing::brief(&st.ws, product)
        .map_err(|e| e.to_string())?
        .map(|d| json!({"body": d.body.trim_end(), "updated_at": d.get_str("updated_at")}));
    let repo = p.get_str("repo_path").map(super::repo::expand).filter(|d| d.is_dir());
    let section = settings::load(&st.home).portfolio;
    Ok(json!({
        "ok": true,
        "product": product,
        "name": p.get_str("name").unwrap_or(product),
        "has_repo": repo.is_some(),
        "channels": channels_json(),
        // 만들기 모델 선택기: 비워 두면 쓰는 값(설정 › 섹션별 모델의 마케팅 콘텐츠, 그것도 없으면 xita 기본)과 고를 수 있는 깊이
        "model": {
            "section": SECTION,
            "value": section.models.get(SECTION).cloned().unwrap_or_default(),
            "effort": section.efforts.get(SECTION).cloned().unwrap_or_default(),
            "efforts": models::SECTION_EFFORTS,
        },
        "statuses": marketing::STATUSES,
        "brief": brief,
        "items": items,
        "runs": product_runs(st.ws.root(), product),
    }))
}

async fn list_req(State(st): State<Shared>, UrlPath(product): UrlPath<String>) -> Json<Value> {
    match view(&st, &product) {
        Ok(v) => Json(v),
        Err(e) => fail("MARKETING", e),
    }
}

// ---- 브리프·콘텐츠 고치기 ---------------------------------------------------------------

#[derive(Deserialize)]
struct BriefReq {
    body: String,
}

async fn brief_req(
    State(st): State<Shared>,
    UrlPath(product): UrlPath<String>,
    body: Option<Json<BriefReq>>,
) -> Json<Value> {
    let Some(Json(b)) = body else { return fail("MARKETING", "브리프 본문이 필요합니다") };
    if let Err(e) = marketing::save_brief(&st.ws, &product, &b.body) {
        return fail("MARKETING", e.to_string());
    }
    list_req(State(st), UrlPath(product)).await
}

#[derive(Deserialize, Default)]
struct EditReq {
    title: Option<String>,
    body: Option<String>,
    status: Option<String>,
}

/// 소유자가 고친 제목·본문·상태. 준 것만 바꾸고 바뀐 콘텐츠를 돌려준다
fn edit(ws: &Workspace, product: &str, id: &str, req: &EditReq) -> Result<Value, String> {
    let text = |v: &Option<String>| v.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);
    let (title, body, status) = (text(&req.title), text(&req.body), text(&req.status));
    if title.is_none() && body.is_none() && status.is_none() {
        return Err("바꿀 것이 없습니다".into());
    }
    if title.is_some() || body.is_some() {
        marketing::edit(ws, product, id, title.as_deref(), body.as_deref()).map_err(|e| e.to_string())?;
    }
    if let Some(s) = status {
        marketing::set_status(ws, product, id, &s).map_err(|e| e.to_string())?;
    }
    let d = marketing::get(ws, product, id).map_err(|e| e.to_string())?;
    Ok(item_json(ws, product, &d))
}

async fn edit_req(
    State(st): State<Shared>,
    UrlPath((product, id)): UrlPath<(String, String)>,
    body: Option<Json<EditReq>>,
) -> Json<Value> {
    let req = body.map(|b| b.0).unwrap_or_default();
    match edit(&st.ws, &product, &id, &req) {
        Ok(item) => Json(json!({"ok": true, "item": item})),
        Err(e) => fail("MARKETING", e),
    }
}

async fn delete_req(State(st): State<Shared>, UrlPath((product, id)): UrlPath<(String, String)>) -> Json<Value> {
    match marketing::remove(&st.ws, &product, &id) {
        Ok(op) => Json(json!({"ok": true, "op_id": op.op_id})),
        Err(e) => fail("MARKETING", e.to_string()),
    }
}

/// 첨부 원본 (미리보기·저장). 웹의 `<img>` 는 토큰을 못 붙이므로 화면이 토큰으로 받아 붙인다
async fn file_req(
    State(st): State<Shared>,
    UrlPath((product, id, name)): UrlPath<(String, String, String)>,
) -> axum::response::Response {
    if marketing::get(&st.ws, &product, &id).is_err() {
        return (StatusCode::NOT_FOUND, "no content").into_response();
    }
    let Some(path) = marketing::file_path(&st.ws, &id, &name) else {
        return (StatusCode::NOT_FOUND, "no file").into_response();
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return (StatusCode::NOT_FOUND, "no file").into_response();
    };
    let disposition = format!("inline; filename=\"{name}\"");
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, marketing::mime_of(&name).to_string()),
            (header::CACHE_CONTROL, "private, max-age=3600".to_string()),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        Body::from(bytes),
    )
        .into_response()
}

// ---- 만들기 -------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct GenerateReq {
    #[serde(default)]
    channels: Vec<String>,
    /// 채널마다 만들 수 (1~3, 기본 1)
    count: Option<u64>,
    /// 이번에 노릴 것·말투·이벤트 같은 소유자 요청 (선택)
    note: Option<String>,
    /// 이번에 쓸 모델 `provider/model` (빈 값 = 섹션 설정 → xita 기본)
    model: Option<String>,
    /// 이번에 쓸 생각 깊이 (빈 값 = 섹션 설정 → 섹션 기본값)
    effort: Option<String>,
}

/* 만들기 모델·생각 깊이 (새, 2026-12-24)
 * 변경 전 정책: 만들기 세션은 늘 xita 기본 모델(마지막에 쓴 값)로 열렸다.
 * 변경 후 정책: 요청에 고른 모델·깊이 → 설정 › 섹션별 모델의 '마케팅 콘텐츠' → xita 기본 순서로 정한다. 모델은 연결된 provider 의
 *   목록에 있어야 하고 깊이는 하네스가 아는 값이어야 한다 — 틀리면 만들기를 시작하지 않고 오류를 낸다(몰래 다른 모델로 바꾸지 않는다).
 * 변경 이유: 콘텐츠 질과 비용에 맞춰 모델·깊이를 고르게 (소유자 요청 2026-12-24).
 * 영향 범위: 만들기 세션의 모델·깊이와 진행 기록의 `model`·`effort`. 다른 세션의 선택은 바꾸지 않는다. */
/// (세션에 넘길 선택, 기록할 모델, 기록할 깊이)
fn pick_model(home: &Path, model: &str, effort: &str) -> Result<(crate::Choice, String, String), String> {
    let ps = settings::load(home).portfolio;
    let model = Some(model.trim()).filter(|m| !m.is_empty()).map(str::to_string);
    let model = model.or_else(|| ps.models.get(SECTION).cloned()).unwrap_or_default();
    let effort = Some(effort.trim()).filter(|e| !e.is_empty()).map(str::to_string);
    let effort = effort.unwrap_or_else(|| models::effort_name(home, SECTION));
    let mut choice = crate::Choice::default();
    if !model.is_empty() {
        let (p, m) = model
            .split_once('/')
            .filter(|(p, m)| !p.is_empty() && !m.is_empty())
            .ok_or("모델은 provider/model 형식이어야 합니다")?;
        let cfg = config::load(&layers(home)).map_err(|e| e.to_string())?;
        let section = xita_harness::provider_section(&cfg, p).map_err(|e| e.to_string())?;
        if !section.models.iter().any(|x| x == m) {
            return Err(format!("{p} 에 {m} 모델이 없습니다"));
        }
        choice.provider = Some(p.to_string());
        choice.model = Some(m.to_string());
    }
    if !effort.is_empty() {
        if xita_llm::Effort::parse(&effort).is_none() {
            return Err(format!("모르는 생각 깊이입니다: {effort}"));
        }
        choice.effort = Some(effort.clone());
    }
    Ok((choice, model, effort))
}

/// 만들기 턴에 주는 글. 첫 줄이 세션 제목이 된다
fn generate_prompt(
    product: &str,
    name: &str,
    repo: Option<&str>,
    channels: &[&marketing::Channel],
    count: u64,
    note: &str,
    run: &str,
) -> String {
    let labels: Vec<&str> = channels.iter().map(|c| c.label).collect();
    let list: String =
        channels.iter().map(|c| format!("- {} ({}): {}\n", c.label, c.id, c.hint)).collect::<Vec<_>>().join("");
    let ask = if note.is_empty() {
        String::new()
    } else {
        format!("\n## 사용자 요청\n{note}\n위 요청을 우선해 따르세요.\n")
    };
    format!(
        "마케팅 콘텐츠 만들기: {name} · {}\n\n\
         사용자가 xita 마케팅 메뉴에서 아래 채널의 홍보 콘텐츠를 지금 만들어 달라고 했습니다. 결과 보고만 받습니다.\n\n\
         - 제품: {name} ({product})\n\
         - 저장소: {}\n\
         - 채널마다 만들 콘텐츠 수: {count} (각도를 서로 다르게)\n\
         - 생성 묶음 id: {run} (xita_marketing_save 의 batch 에 넣으세요)\n\n\
         ## 채널\n{list}{ask}\n\
         ## 할 일\n\
         1. skill 도구로 marketing 스킬을 불러 그 절차와 채널 지침을 따르세요. 스킬이 없으면 아래 규칙만으로 진행합니다.\n\
         2. xita_marketing 으로 브리프와 이미 만든 콘텐츠를 읽으세요. 브리프가 없거나 제품과 맞지 않으면 저장소·스토어 문구\
          (xita_store_listing)·기록(xita_records)에서 확인한 사실로 브리프를 먼저 쓰세요 (channel=brief).\n\
         3. 채널마다 콘텐츠를 만들어 xita_marketing_save 로 하나씩 저장하세요. 이미 쓴 각도는 피하세요.\n\
         4. 이미지·영상은 저장소에 있는 실제 화면·아이콘으로 만들고 임시 폴더에서 렌더해 files 로 붙이세요.\n\n\
         ## 규칙\n\
         - 저장소 파일을 고치거나 커밋하지 마세요. 작업 파일은 임시 폴더에만 둡니다.\n\
         - 어디에도 게시·전송·업로드하지 마세요. 사용자가 화면에서 복사해 씁니다.\n\
         - 확인하지 않은 수치·후기·수상·순위·가격을 쓰지 마세요. 모르는 것은 빼고 보고의 확인할 것에 적습니다.\n\n\
         끝나면 이 형식으로 보고:\n## 결과 (한 줄)\n## 만든 콘텐츠 (채널마다 한 줄)\n## 확인할 것",
        labels.join("·"),
        repo.unwrap_or("없음 (기록과 스토어 문구만으로 만듭니다)"),
    )
}

/// 요청 검사 → (채널들, 수, 요청 글)
fn check_generate(req: &GenerateReq) -> Result<(Vec<&'static marketing::Channel>, u64, String), String> {
    let mut picked: Vec<&'static marketing::Channel> = Vec::new();
    for id in &req.channels {
        let c = marketing::channel(id.trim()).ok_or_else(|| format!("모르는 채널입니다: {id}"))?;
        if !picked.contains(&c) {
            picked.push(c);
        }
    }
    if picked.is_empty() {
        return Err("채널을 하나 이상 고르세요".into());
    }
    let count = req.count.unwrap_or(1);
    if !(1..=COUNT_MAX).contains(&count) {
        return Err(format!("채널마다 1~{COUNT_MAX}개까지 만들 수 있습니다"));
    }
    let note = req.note.as_deref().map(str::trim).unwrap_or_default().to_string();
    if note.chars().count() > NOTE_MAX {
        return Err(format!("요청이 너무 깁니다 ({NOTE_MAX}자까지)"));
    }
    Ok((picked, count, note))
}

/* 마케팅 콘텐츠 만들기 (새, 2026-12-24)
 * 변경 전 정책: 없음 (새 기능). 홍보 콘텐츠는 소유자가 채팅으로 따로 시켜야 했고 결과가 대화에만 남았다.
 * 변경 후 정책: 고른 채널·수·요청으로 제품 저장소(없으면 workspace)에서 무인 세션(auto·hands-off: 게시·push 금지)을 열고
 *   `marketing` 스킬을 따르는 만들기 턴을 돌린다. 콘텐츠는 에이전트가 `xita_marketing_save` 로 저장한다.
 *   제품마다 한 번에 하나만 돈다(겹치면 거절). 진행·끝·보고는 데몬 메모리에 제품마다 10개까지 남는다.
 * 변경 이유: 채널을 고르면 실제 제품을 바탕으로 글·이미지·영상이 한 번에 만들어지게 (소유자 요청 2026-12-24).
 * 영향 범위: 새 세션 하나와 그 턴, workspace 의 마케팅 콘텐츠. 저장소 파일·바깥 게시는 프롬프트와 hands-off 가 막는다. */
async fn generate_req(
    State(st): State<Shared>,
    UrlPath(product): UrlPath<String>,
    body: Option<Json<GenerateReq>>,
) -> Json<Value> {
    let req = body.map(|b| b.0).unwrap_or_default();
    let (picked, count, note) = match check_generate(&req) {
        Ok(x) => x,
        Err(e) => return fail("MARKETING", e),
    };
    let Ok(Some(p)) = st.ws.read("product", &product) else {
        return fail("MARKETING", "제품을 찾을 수 없습니다");
    };
    let (choice, model, effort) =
        match pick_model(&st.home, req.model.as_deref().unwrap_or_default(), req.effort.as_deref().unwrap_or_default())
        {
            Ok(x) => x,
            Err(e) => return fail("MARKETING", e),
        };
    let name = p.get_str("name").unwrap_or(&product).to_string();
    let repo = p.get_str("repo_path").map(super::repo::expand).filter(|d| d.is_absolute() && d.is_dir());
    let cwd = repo.clone().unwrap_or_else(|| st.ws.root().to_path_buf());
    let root = st.ws.root().to_path_buf();
    let run_id = format!("mk-run-{}", uniq_suffix());
    let cancel = Cancel::default();
    {
        let mut all = runs();
        if all.iter().any(|r| r.root == root && r.product == product && r.state == "running") {
            return fail("MARKETING_BUSY", "이 제품은 이미 콘텐츠를 만드는 중입니다. 끝난 뒤 다시 시작하세요");
        }
        all.push(Run {
            id: run_id.clone(),
            root: root.clone(),
            product: product.clone(),
            channels: picked.iter().map(|c| c.id.to_string()).collect(),
            count,
            note: note.clone(),
            session: None,
            model,
            effort,
            state: "running",
            started_at: now_iso(),
            finished_at: None,
            report: String::new(),
            cancel: cancel.clone(),
        });
        // 제품마다 최근 것만 남긴다 (돌고 있는 것은 지우지 않는다)
        let mine: Vec<String> = all
            .iter()
            .filter(|r| r.root == root && r.product == product && r.state != "running")
            .map(|r| r.id.clone())
            .collect();
        let drop = mine.len().saturating_sub(RUNS_KEPT - 1);
        let gone: Vec<String> = mine.into_iter().take(drop).collect();
        all.retain(|r| !gone.contains(&r.id));
    }
    let repo_text = repo.as_ref().map(|r| r.display().to_string());
    let input = generate_prompt(&product, &name, repo_text.as_deref(), &picked, count, &note, &run_id);
    let id = run_id.clone();
    tokio::spawn(async move {
        let rid = id.clone();
        let end = crate::desk::unattended_turn(&st, cwd, choice, input, ORIGIN, &cancel, |sid| {
            update_run(&rid, |r| r.session = Some(sid.to_string()));
        })
        .await;
        let tail: String = {
            let skip = end.text.chars().count().saturating_sub(REPORT_CHARS);
            end.text.chars().skip(skip).collect()
        };
        update_run(&id, |r| {
            r.state = if cancel.is_cancelled() {
                "stopped"
            } else if end.ok {
                "done"
            } else {
                "failed"
            };
            r.finished_at = Some(now_iso());
            r.report = tail.trim().to_string();
        });
    });
    let run = runs().iter().find(|r| r.id == run_id).map(run_json).unwrap_or(Value::Null);
    Json(json!({"ok": true, "run": run}))
}

async fn cancel_req(State(st): State<Shared>, UrlPath((product, run)): UrlPath<(String, String)>) -> Json<Value> {
    let found = runs()
        .iter()
        .find(|r| r.id == run && r.product == product && r.root == st.ws.root())
        .map(|r| (r.state, r.cancel.clone()));
    match found {
        Some(("running", c)) => {
            c.cancel();
            Json(json!({"ok": true}))
        }
        Some(_) => fail("MARKETING", "이미 끝난 만들기입니다"),
        None => fail("MARKETING", "만들기를 찾을 수 없습니다"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("xita-mk-{tag}-{}", uniq_suffix()));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn prompt_names_channels_rules_and_the_batch() {
        let ch: Vec<&marketing::Channel> = ["blog", "shortform"].iter().filter_map(|c| marketing::channel(c)).collect();
        let p = generate_prompt("app", "샘플 앱", Some("/r/app"), &ch, 2, "연말 이벤트 강조", "mk-run-1");
        assert_eq!(p.lines().next(), Some("마케팅 콘텐츠 만들기: 샘플 앱 · 블로그·숏폼"));
        for want in [
            "/r/app",
            "mk-run-1",
            "marketing 스킬",
            "xita_marketing_save",
            "게시·전송·업로드하지",
            "연말 이벤트 강조",
            "수: 2",
        ] {
            assert!(p.contains(want), "{want} 없음\n{p}");
        }
        let bare = generate_prompt("app", "샘플 앱", None, &ch, 1, "", "mk-run-2");
        assert!(bare.contains("저장소: 없음") && !bare.contains("사용자 요청"));
    }

    /* 만들기 모델 고르기 (새, 2026-12-24): 요청 → 섹션 설정 → 기본, 틀린 값은 시작 전에 거절 */
    #[test]
    fn model_comes_from_request_then_section_setting() {
        assert!(models::SECTIONS.iter().any(|(id, ..)| *id == SECTION), "설정 화면에 마케팅 섹션이 있다");
        let home = tmp("pick");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            "[[providers]]\nid = \"mine\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"a\", \"b\"]\ntimeout_secs = 5\n",
        )
        .unwrap();
        let (c, m, e) = pick_model(&home, "", "").unwrap();
        assert_eq!(
            (c.provider, c.model, c.effort, m.as_str(), e.as_str()),
            (None, None, Some(models::DEFAULT_EFFORT.to_string()), "", models::DEFAULT_EFFORT),
            "아무것도 없으면 xita 기본 모델과 섹션 기본 생각 깊이"
        );
        models::apply(&home, &json!({"section": SECTION, "value": "mine/a"})).unwrap();
        models::apply(&home, &json!({"section": SECTION, "effort": "medium"})).unwrap();
        let (c, m, e) = pick_model(&home, "", "").unwrap();
        assert_eq!(
            (c.provider.as_deref(), c.model.as_deref(), m.as_str(), e.as_str()),
            (Some("mine"), Some("a"), "mine/a", "medium")
        );
        let (c, m, e) = pick_model(&home, "mine/b", "high").unwrap();
        assert_eq!(
            (c.model.as_deref(), c.effort.as_deref(), m.as_str(), e.as_str()),
            (Some("b"), Some("high"), "mine/b", "high"),
            "요청이 먼저"
        );
        let err = |m: &str, e: &str| pick_model(&home, m, e).err().unwrap_or_default();
        assert!(err("mine/zz", "").contains("모델이 없습니다"));
        assert!(!err("ghost/a", "").is_empty(), "연결 안 된 provider");
        assert!(err("mine", "").contains("provider/model"));
        assert!(err("", "turbo").contains("생각 깊이"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn generate_requests_are_checked() {
        let req = |channels: &[&str], count: Option<u64>| GenerateReq {
            channels: channels.iter().map(|c| c.to_string()).collect(),
            count,
            ..GenerateReq::default()
        };
        assert!(check_generate(&req(&[], None)).unwrap_err().contains("하나 이상"));
        assert!(check_generate(&req(&["tiktok"], None)).unwrap_err().contains("모르는 채널"));
        assert!(check_generate(&req(&["blog"], Some(4))).is_err());
        let (picked, count, _) = check_generate(&req(&["blog", "blog", "x"], None)).unwrap();
        assert_eq!((picked.len(), count), (2, 1), "같은 채널은 한 번");
    }

    async fn get_json(c: &reqwest::Client, base: &str, path: &str) -> Value {
        c.get(format!("{base}{path}")).bearer_auth("tok").send().await.unwrap().json::<Value>().await.unwrap()
    }

    /// 실제 데몬 라우터(토큰 포함)로 목록·브리프·수정·상태·파일·삭제·만들기 거절을 본다
    #[tokio::test]
    async fn routes_answer_through_the_daemon_router() {
        let root = tmp("http");
        let ws = Workspace::open(&root);
        let mut p = Doc::default();
        p.set("name", "Sample App");
        ws.upsert("product", "app", p).unwrap();
        let render = root.join("render");
        std::fs::create_dir_all(&render).unwrap();
        std::fs::write(render.join("card.png"), b"\x89PNG fake").unwrap();
        let saved = marketing::save(
            &ws,
            &marketing::Save {
                product: "app".into(),
                channel: Some("instagram".into()),
                title: Some("카드뉴스".into()),
                angle: Some("출근길 독자".into()),
                body: Some("## 캡션\n첫 줄\n\n## 해시태그\n#앱".into()),
                files: vec![render.join("card.png")],
                ..Default::default()
            },
        )
        .unwrap();
        let id = saved.doc.id().to_string();
        let st = Arc::new(crate::AppState {
            home: root.join("home"),
            token: "tok".into(),
            ws,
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
        assert_eq!(c.get(format!("{base}/v1/marketing/app")).send().await.unwrap().status(), 401, "토큰 필요");
        let send = |m: reqwest::Method, path: &str, body: Value| {
            c.request(m, format!("{base}{path}")).bearer_auth("tok").json(&body).send()
        };
        let v = get_json(&c, &base, "/v1/marketing/app").await;
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["channels"].as_array().unwrap().len(), CHANNELS.len());
        assert!(v["brief"].is_null());
        let item = &v["items"][0];
        assert_eq!((item["channel_label"].as_str(), item["status"].as_str()), (Some("인스타그램"), Some("DRAFT")));
        assert_eq!(item["sections"][1], json!({"title": "해시태그", "text": "#앱"}));
        let url = item["files"][0]["url"].as_str().unwrap().to_string();
        let file = c.get(format!("{base}{url}")).bearer_auth("tok").send().await.unwrap();
        assert_eq!(file.status(), 200);
        assert_eq!(file.headers()["content-type"], "image/png");
        let missing = c.get(format!("{base}/v1/marketing/app/items/{id}/files/nope.png")).bearer_auth("tok").send();
        assert_eq!(missing.await.unwrap().status(), 404);

        let v: Value = send(reqwest::Method::PUT, "/v1/marketing/app/brief", json!({"body": "## 타깃\n직장인"}))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(v["brief"]["body"].as_str().unwrap().contains("직장인"), "{v}");

        let path = format!("/v1/marketing/app/items/{id}");
        let v: Value =
            send(reqwest::Method::PUT, &path, json!({"status": "USED"})).await.unwrap().json().await.unwrap();
        assert_eq!((v["item"]["status"].as_str(), v["item"]["used_at"].is_string()), (Some("USED"), true), "{v}");
        let v: Value =
            send(reqwest::Method::PUT, &path, json!({"body": "## 캡션\n고친 줄"})).await.unwrap().json().await.unwrap();
        assert_eq!(v["item"]["sections"][0]["text"], "고친 줄");
        let v: Value = send(reqwest::Method::PUT, &path, json!({})).await.unwrap().json().await.unwrap();
        assert_eq!((v["ok"].clone(), v["code"].clone()), (json!(false), json!("MARKETING")));

        let v: Value = send(reqwest::Method::POST, "/v1/marketing/app/generate", json!({"channels": []}))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(v["ok"], false);
        let v: Value = send(reqwest::Method::POST, "/v1/marketing/ghost/generate", json!({"channels": ["blog"]}))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(v["message"].as_str().unwrap().contains("제품"), "{v}");

        let v: Value =
            send(reqwest::Method::POST, &format!("{path}/delete"), json!({})).await.unwrap().json().await.unwrap();
        assert!(v["op_id"].is_string(), "{v}");
        let v = get_json(&c, &base, "/v1/marketing/app").await;
        assert!(v["items"].as_array().unwrap().is_empty());
        assert!(!root.join("assets").join(&id).exists(), "첨부도 지운다");
        let _ = std::fs::remove_dir_all(&root);
    }
}
