//! `/v1/portfolio/guides`·`/v1/portfolio/assets` — 기획을 시작할 때 골라 쓰는 가이드 문서와 에셋 보관소.
//!
//! - 가이드: workspace 문서(`artifact`, kind `guide`). 게임 개발 가이드·앱 개발 가이드처럼 한 번 올려 두고
//!   기획을 시작할 때 고른다. 고른 가이드는 그 기획의 모든 단계 AI 호출에 본문으로 실려 간다 (`planning::guide_block`).
//! - 에셋: 파일은 `<workspace>/assets/<id>/` 에 두고 이름·종류·크기는 문서(`artifact`, kind `asset`)에 둔다.
//!   그림은 기획 AI 에 그림으로 실려 간다 (`planning::asset_images`). 그 밖의 파일은 경로만 기획서에 남는다.
//! - 읽기·쓰기 모두 데몬 토큰만 맞으면 받는다 — 기획 변경 API 와 같은 규칙이다 (다른 기기에서도 기획을 시작할 수 있어야 한다).

use std::path::PathBuf;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path as UrlPath, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use serde::Deserialize;
use serde_json::{Value, json};
use xita_domain::store::uniq_suffix;
use xita_domain::{Doc, Workspace};

use super::fail;
use crate::Shared;

pub const GUIDE_KIND: &str = "guide";
pub const ASSET_KIND: &str = "asset";

/// 가이드 한 편의 본문 상한 (기획 첨부 글과 같다)
const MAX_GUIDE_CHARS: usize = 200_000;
/// 에셋 하나의 원본 크기 상한
const MAX_ASSET_BYTES: usize = 8_000_000;
/// 에셋 올리기 요청 본문 상한 (base64 로 약 4/3 늘어난다)
const BODY_MAX: usize = MAX_ASSET_BYTES * 2;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/v1/portfolio/guides", get(guides_req).post(guide_create_req))
        .route("/v1/portfolio/guides/{id}", post(guide_update_req))
        .route("/v1/portfolio/assets", get(assets_req).post(asset_create_req).layer(DefaultBodyLimit::max(BODY_MAX)))
        .route("/v1/portfolio/assets/{id}/file", get(asset_file_req))
        .route("/v1/portfolio/assets/{id}/delete", post(asset_delete_req))
}

fn assets_dir(root: &std::path::Path) -> PathBuf {
    root.join("assets")
}

fn asset_dir(root: &std::path::Path, id: &str) -> PathBuf {
    assets_dir(root).join(id)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// 저장하는 파일 이름 — 글자·숫자·`-`·`_`·`.` 만 남기고 경로 구분·`..` 는 뺀다
fn safe_name(name: &str) -> String {
    let kept: String =
        name.chars().map(|c| if c.is_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' }).collect();
    let kept = kept.trim_matches('.');
    if kept.is_empty() { "file".to_string() } else { kept.chars().take(120).collect() }
}

/// `data:<mime>;base64,…` → 원본 바이트
pub fn decode_data_url(data_url: &str) -> Result<Vec<u8>, String> {
    let data = data_url
        .strip_prefix("data:")
        .and_then(|r| r.split_once(";base64,"))
        .map(|(_, d)| d)
        .ok_or("파일은 data:<종류>;base64 형식이어야 합니다")?;
    base64::engine::general_purpose::STANDARD.decode(data).map_err(|_| "파일의 base64 를 읽지 못했습니다".to_string())
}

/// 바이트에서 그림 종류를 알아내고, 아니면 확장자로 추정한다
fn mime_of(name: &str, bytes: &[u8]) -> (String, bool) {
    if let Some(mt) = xita_harness::attach::media_type(bytes) {
        return (mt.to_string(), true);
    }
    let mt = match name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).as_deref() {
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("ogg") => "audio/ogg",
        Some("json") => "application/json",
        Some("pdf") => "application/pdf",
        Some("zip") => "application/zip",
        Some("txt" | "md") => "text/plain",
        _ => "application/octet-stream",
    };
    (mt.to_string(), false)
}

fn guide_row(d: &Doc) -> Value {
    json!({
        "id": d.id(),
        "name": d.get_str("name").unwrap_or(d.id()),
        "kind": GUIDE_KIND,
        "updated_at": d.get_str("updated_at"),
        "chars": d.body.chars().count(),
    })
}

fn asset_row(d: &Doc) -> Value {
    json!({
        "id": d.id(),
        "name": d.get_str("name").unwrap_or(d.id()),
        "kind": ASSET_KIND,
        "file": d.get_str("file"),
        "mime": d.get_str("mime"),
        "image": matches!(d.meta.get("image"), Some(v) if v.as_bool() == Some(true)),
        "size": d.get_u64("size"),
        "updated_at": d.get_str("updated_at"),
    })
}

/// 가이드 목록 — 이름순
pub fn guides(ws: &Workspace) -> Result<Vec<Value>, String> {
    let mut rows: Vec<Value> = ws
        .list("artifact")
        .map_err(|e| e.to_string())?
        .iter()
        .filter(|d| d.get_str("kind") == Some(GUIDE_KIND))
        .map(guide_row)
        .collect();
    rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(rows)
}

/// 에셋 목록 — 최신 것부터
pub fn assets(ws: &Workspace) -> Result<Vec<Value>, String> {
    let mut rows: Vec<Value> = ws
        .list("artifact")
        .map_err(|e| e.to_string())?
        .iter()
        .filter(|d| d.get_str("kind") == Some(ASSET_KIND))
        .map(asset_row)
        .collect();
    rows.sort_by(|a, b| b["updated_at"].as_str().cmp(&a["updated_at"].as_str()));
    Ok(rows)
}

/// 가이드 본문 (없거나 가이드가 아니면 None)
pub fn guide_doc(ws: &Workspace, id: &str) -> Option<Doc> {
    let d = ws.read("artifact", id).ok()??;
    (d.get_str("kind") == Some(GUIDE_KIND)).then_some(d)
}

/// 에셋 파일 경로 (에셋이 아니거나 파일 이름이 없으면 None)
pub fn asset_file(ws: &Workspace, id: &str) -> Option<PathBuf> {
    let d = ws.read("artifact", id).ok()??;
    if d.get_str("kind") != Some(ASSET_KIND) {
        return None;
    }
    let name = d.get_str("file")?;
    Some(asset_dir(ws.root(), id).join(safe_name(name)))
}

async fn guides_req(State(st): State<Shared>) -> Json<Value> {
    match guides(&st.ws) {
        Ok(rows) => Json(json!({"ok": true, "guides": rows})),
        Err(e) => fail("LIBRARY", e),
    }
}

#[derive(Deserialize)]
struct GuideReq {
    name: String,
    body: String,
}

/* 가이드 올리기 (새, 2026-12-21)
 * 변경 전 정책: 문서 화면은 읽기만 했다 — 운영 문서는 옛 저장소에서 옮겨온 것만 있었고 새로 올릴 길이 없었다.
 * 변경 후 정책: 이름과 본문으로 가이드 문서(`artifact`, kind guide)를 만든다. xita-domain 으로 쓴다 — 기획 AI 가
 *   바로 읽어야 하기 때문이다. 목록은 이름순.
 * 변경 이유: 게임 개발 가이드·앱 개발 가이드 같은 지침을 한 번 올려 두고 기획을 시작할 때마다 고르게 (소유자 2026-12-21).
 * 영향 범위: workspace artifacts 문서 하나. 기존 문서는 건드리지 않는다. */
async fn guide_create_req(State(st): State<Shared>, body: Option<Json<GuideReq>>) -> Json<Value> {
    let Some(Json(req)) = body else { return fail("LIBRARY", "이름과 본문이 필요합니다") };
    let (name, body) = match check_guide(&req.name, &req.body) {
        Ok(v) => v,
        Err(e) => return fail("LIBRARY", e),
    };
    let id = format!("guide-{}-{}", now_ymd(), uniq_suffix());
    let mut d = Doc::default();
    d.set("name", name.as_str());
    d.set("kind", GUIDE_KIND);
    d.set("status", "ACTIVE");
    d.body = body;
    let saved =
        st.ws.journal("artifact", &id, &format!("가이드 올림: {name}")).and_then(|_| st.ws.upsert("artifact", &id, d));
    match saved {
        Ok(d) => Json(json!({"ok": true, "guide": guide_row(&d)})),
        Err(e) => fail("LIBRARY", e.to_string()),
    }
}

/// 가이드 이름·본문 검사 — 앞뒤 공백을 떼고 돌려준다 (올리기·수정이 같은 규칙)
fn check_guide(name: &str, body: &str) -> Result<(String, String), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("가이드 이름을 적어 주세요".into());
    }
    if name.chars().count() > 200 {
        return Err("가이드 이름이 너무 깁니다 (200자까지)".into());
    }
    let body = body.trim();
    if body.is_empty() {
        return Err("가이드 본문이 비었습니다".into());
    }
    if body.chars().count() > MAX_GUIDE_CHARS {
        return Err(format!("가이드가 너무 깁니다 ({MAX_GUIDE_CHARS}자까지)"));
    }
    Ok((name.to_string(), body.to_string()))
}

/* 가이드 수정 (새, 2026-12-23)
 * 변경 전 정책: 가이드는 올리기만 했고 이름·본문을 고칠 수 없었다 — 바꾸려면 지우고 다시 올려야 했고, 다시 올리면 문서 id 가
 *   새로 생겨 그 가이드를 골라 둔 기획은 그것을 잃었다.
 * 변경 후 정책: 같은 id 의 가이드 문서에서 이름·본문만 바꾼다(검사 규칙은 올리기와 같다). 가이드가 아니거나 없으면 거절한다.
 *   updated_at·revision 은 upsert 가 갱신하고 created_at·id 는 그대로다.
 * 변경 이유: 등록해 둔 가이드의 내용·오타를 고칠 수 있게 (소유자 요청 2026-12-23).
 * 영향 범위: workspace artifact 문서 하나. 그 가이드를 고른 기획은 같은 id 를 계속 본다(수정 시각부터 새 본문). */
fn update_guide(ws: &Workspace, id: &str, name: &str, body: &str) -> Result<Doc, String> {
    let (name, body) = check_guide(name, body)?;
    let Some(mut d) = guide_doc(ws, id) else {
        return Err("가이드를 찾을 수 없습니다".into());
    };
    d.set("name", name.as_str());
    d.body = body;
    ws.journal("artifact", id, &format!("가이드 수정: {name}"))
        .and_then(|_| ws.upsert("artifact", id, d))
        .map_err(|e| e.to_string())
}

async fn guide_update_req(
    State(st): State<Shared>,
    UrlPath(id): UrlPath<String>,
    body: Option<Json<GuideReq>>,
) -> Json<Value> {
    let Some(Json(req)) = body else { return fail("LIBRARY", "이름과 본문이 필요합니다") };
    if !valid_id(&id) {
        return fail("LIBRARY", "가이드를 찾을 수 없습니다");
    }
    match update_guide(&st.ws, &id, &req.name, &req.body) {
        Ok(d) => Json(json!({"ok": true, "guide": guide_row(&d)})),
        Err(e) => fail("LIBRARY", e),
    }
}

async fn assets_req(State(st): State<Shared>) -> Json<Value> {
    match assets(&st.ws) {
        Ok(rows) => Json(json!({"ok": true, "assets": rows})),
        Err(e) => fail("LIBRARY", e),
    }
}

#[derive(Deserialize)]
struct AssetReq {
    name: String,
    data_url: String,
}

fn now_ymd() -> String {
    xita_domain::store::now_iso()[..10].replace('-', "")
}

/* 에셋 올리기 (새, 2026-12-21)
 * 변경 전 정책: 기획에 쓸 참고 그림·파일을 둘 자리가 없었다 — 그림은 workspace 폴더 바깥에 흩어져 있었다.
 * 변경 후 정책: 파일을 `<workspace>/assets/<id>/<이름>` 에 두고 이름·종류·크기를 문서(kind asset)에 남긴다.
 *   파일 이름은 글자·숫자·`-`·`_`·`.` 만 쓴다(경로 조각·`..` 제거). 크기는 8MB 까지.
 * 변경 이유: 참고할 그림·파일을 한 번 올려 두고 기획을 시작할 때마다 고르게 (소유자 2026-12-21).
 * 영향 범위: workspace assets 폴더와 artifacts 문서 하나씩. */
async fn asset_create_req(State(st): State<Shared>, body: Option<Json<AssetReq>>) -> Json<Value> {
    let Some(Json(req)) = body else { return fail("LIBRARY", "파일이 필요합니다") };
    let bytes = match decode_data_url(&req.data_url) {
        Ok(b) if b.is_empty() => return fail("LIBRARY", "파일이 비었습니다"),
        Ok(b) if b.len() > MAX_ASSET_BYTES => return fail("LIBRARY", "파일이 너무 큽니다 (8MB 까지)"),
        Ok(b) => b,
        Err(e) => return fail("LIBRARY", e),
    };
    let file = safe_name(req.name.trim());
    let name: String = if req.name.trim().is_empty() { file.clone() } else { req.name.trim().to_string() };
    let (mime, image) = mime_of(&file, &bytes);
    let id = format!("asset-{}-{}", now_ymd(), uniq_suffix());
    let dir = asset_dir(st.ws.root(), &id);
    if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(dir.join(&file), &bytes)) {
        return fail("LIBRARY", format!("파일을 저장하지 못했습니다: {e}"));
    }
    let mut d = Doc::default();
    d.set("name", name.chars().take(200).collect::<String>());
    d.set("kind", ASSET_KIND);
    d.set("file", file);
    d.set("mime", mime);
    d.set("image", image);
    d.set("size", bytes.len() as u64);
    let saved =
        st.ws.journal("artifact", &id, &format!("에셋 올림: {name}")).and_then(|_| st.ws.upsert("artifact", &id, d));
    match saved {
        Ok(d) => Json(json!({"ok": true, "asset": asset_row(&d)})),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            fail("LIBRARY", e.to_string())
        }
    }
}

/// 에셋 원본 파일 (그림 미리보기·다운로드). 문서가 바뀌면 주소가 달라지도록 수정 시각을 쓴다
async fn asset_file_req(State(st): State<Shared>, UrlPath(id): UrlPath<String>) -> axum::response::Response {
    let Some(path) = valid_id(&id).then(|| asset_file(&st.ws, &id)).flatten() else {
        return (StatusCode::NOT_FOUND, "no asset").into_response();
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return (StatusCode::NOT_FOUND, "no asset file").into_response();
    };
    let mime = st
        .ws
        .read("artifact", &id)
        .ok()
        .flatten()
        .and_then(|d| d.get_str("mime").map(str::to_string))
        .unwrap_or_else(|| "application/octet-stream".into());
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, "private, max-age=3600".to_string())],
        Body::from(bytes),
    )
        .into_response()
}

/// 에셋 삭제 — 문서와 파일을 함께 지운다 (되돌리기 저널에는 문서가 남는다)
async fn asset_delete_req(State(st): State<Shared>, UrlPath(id): UrlPath<String>) -> Json<Value> {
    if !valid_id(&id) || asset_file(&st.ws, &id).is_none() {
        return fail("LIBRARY", "에셋을 찾을 수 없습니다");
    }
    let name = st
        .ws
        .read("artifact", &id)
        .ok()
        .flatten()
        .and_then(|d| d.get_str("name").map(str::to_string))
        .unwrap_or_default();
    let done = st
        .ws
        .journal("artifact", &id, &format!("에셋 삭제: {name}"))
        .and_then(|_| st.ws.remove("artifact", &id))
        .map_err(|e| e.to_string());
    match done {
        Ok(_) => {
            let _ = std::fs::remove_dir_all(asset_dir(st.ws.root(), &id));
            Json(json!({"ok": true, "id": id}))
        }
        Err(e) => fail("LIBRARY", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

    #[test]
    fn safe_file_name_drops_path_parts() {
        assert_eq!(safe_name("../../etc/passwd"), "_.._etc_passwd", "경로 구분은 _ 로, 끝의 점은 뗀다");
        assert_eq!(safe_name("레퍼런스 01.png"), "레퍼런스_01.png");
        assert_eq!(safe_name("..."), "file");
    }

    #[test]
    fn mime_sniffs_images_and_guesses_the_rest() {
        let bytes = decode_data_url(PNG).unwrap();
        assert_eq!(mime_of("a.bin", &bytes), ("image/png".into(), true));
        assert_eq!(mime_of("loop.mp3", b"id3".as_slice()), ("audio/mpeg".into(), false));
        assert_eq!(mime_of("x.unknown", b"abc".as_slice()), ("application/octet-stream".into(), false));
    }

    #[test]
    fn updating_a_guide_keeps_its_id_and_rejects_bad_input() {
        let root = std::env::temp_dir().join(format!("xita-guide-{}", uniq_suffix()));
        let ws = Workspace::open(&root);
        let mut d = Doc::default();
        d.set("name", "옛 이름");
        d.set("kind", GUIDE_KIND);
        d.set("status", "ACTIVE");
        d.body = "옛 본문".into();
        ws.upsert("artifact", "guide-1", d).unwrap();

        let up = update_guide(&ws, "guide-1", " 새 이름 ", " 새 본문 ").unwrap();
        assert_eq!(up.get_str("name"), Some("새 이름"));
        assert_eq!(up.body, "새 본문");
        assert_eq!(up.id(), "guide-1", "id 는 그대로");
        let back = guide_doc(&ws, "guide-1").unwrap();
        assert_eq!(back.body.trim(), "새 본문", "다시 읽어도 새 본문");

        assert!(update_guide(&ws, "guide-1", " ", "본문").is_err(), "빈 이름 거절");
        assert!(update_guide(&ws, "guide-1", "이름", "  ").is_err(), "빈 본문 거절");
        assert!(update_guide(&ws, "guide-1", &"가".repeat(201), "본문").is_err(), "긴 이름 거절");
        assert!(update_guide(&ws, "guide-없음", "이름", "본문").is_err(), "없는 가이드 거절");

        let mut other = Doc::default();
        other.set("name", "운영 문서");
        other.set("kind", "runbook");
        other.body = "본문".into();
        ws.upsert("artifact", "runbook", other).unwrap();
        assert!(update_guide(&ws, "runbook", "이름", "본문").is_err(), "가이드가 아닌 문서는 고치지 않는다");
        assert_eq!(ws.read("artifact", "runbook").unwrap().unwrap().body.trim(), "본문", "그 문서는 그대로");
        let _ = std::fs::remove_dir_all(&root);
    }
}
