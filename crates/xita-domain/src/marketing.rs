//! 제품 마케팅 콘텐츠 — 채널(블로그·SNS·커뮤니티·숏폼 …)마다 바로 가져다 쓰는 글·이미지·영상 초안.
//!
//! - 콘텐츠 하나 = artifact `<제품 id>-mk-<날짜>-<uniq>` (`kind: marketing`). 본문은 `## ` 구역으로 나눈 마크다운이고,
//!   화면은 구역마다 복사 단추를 단다. 첨부(렌더한 이미지·영상·자막)는 `<workspace>/assets/<콘텐츠 id>/` 의 파일이다.
//! - 제품 브리프 = artifact `<제품 id>-marketing-brief` (`kind: marketing-brief`): 타깃·확인된 사실·말투·금지 주장. 콘텐츠를
//!   만들 때마다 먼저 읽어 같은 제품을 같은 목소리로 말하게 한다.
//! - 쓰기는 모두 journal 에 남아 `xita_undo` 로 되돌린다 (첨부 파일은 되돌리지 않는다).

use std::fs;
use std::path::{Path, PathBuf};

use crate::doc::Doc;
use crate::journal::Op;
use crate::records;
use crate::store::{DomainError, Result, Workspace, now_iso, uniq_suffix};
use crate::work::Written;

/// 콘텐츠 artifact 의 `kind`
pub const KIND: &str = "marketing";
/// 브리프 artifact 의 `kind`
pub const BRIEF_KIND: &str = "marketing-brief";
/// 초안 → 사용함(게시함) / 보관
pub const STATUSES: &[&str] = &["DRAFT", "USED", "ARCHIVED"];

/// 제목·본문·각도 길이 상한 (글자)
const TITLE_MAX: usize = 200;
const ANGLE_MAX: usize = 300;
const BODY_MAX: usize = 60_000;
const BRIEF_MAX: usize = 30_000;
/// 첨부 하나의 크기 상한과 콘텐츠 하나의 첨부 수 상한
pub const FILE_MAX_BYTES: u64 = 100 * 1024 * 1024;
pub const FILES_MAX: usize = 16;
/// 받는 첨부 종류 (이미지·영상·자막)
const FILE_EXTS: &[&str] = &["png", "jpg", "jpeg", "webp", "gif", "mp4", "mov", "webm", "srt", "vtt"];

/// 홍보 채널 하나 — id 는 저장 값, label·hint 는 화면과 모델이 같이 본다
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Channel {
    pub id: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
}

pub const CHANNELS: &[Channel] = &[
    Channel {
        id: "blog",
        label: "블로그",
        hint: "네이버 블로그·티스토리·브런치용 검색형 긴 글 — 제목·본문·태그·대표 이미지",
    },
    Channel {
        id: "instagram", label: "인스타그램", hint: "카드뉴스 캐러셀 이미지와 캡션·해시태그"
    },
    Channel { id: "threads", label: "스레드", hint: "첫 글로 멈추게 하고 이어지는 짧은 글 묶음" },
    Channel { id: "x", label: "X", hint: "한 개 글 또는 스레드와 이미지 한 장" },
    Channel {
        id: "community",
        label: "국내 커뮤니티",
        hint: "클리앙·뽐뿌·디시·더쿠 같은 곳의 후기형 소개 글 (게시판 규칙 준수)",
    },
    Channel {
        id: "reddit", label: "레딧", hint: "영어권 서브레딧 소개 글 — 규칙 확인, 만든 사람임을 밝힘"
    },
    Channel {
        id: "shortform", label: "숏폼", hint: "릴스·쇼츠·틱톡 대본·자막과 초안 영상·썸네일"
    },
    Channel {
        id: "launch",
        label: "런칭 플랫폼",
        hint: "Product Hunt·디스콰이엇 같은 출시 소개 — 태그라인·설명·첫 댓글",
    },
];

pub fn channel(id: &str) -> Option<&'static Channel> {
    CHANNELS.iter().find(|c| c.id == id)
}

fn channel_ids() -> String {
    CHANNELS.iter().map(|c| c.id).collect::<Vec<_>>().join(", ")
}

pub fn brief_id(product: &str) -> String {
    format!("{product}-marketing-brief")
}

/// 첨부 파일 폴더 (`<workspace>/assets/<콘텐츠 id>/`)
pub fn files_dir(ws: &Workspace, id: &str) -> PathBuf {
    ws.root().join("assets").join(id)
}

fn invalid(msg: impl Into<String>) -> DomainError {
    DomainError::Invalid(msg.into())
}

fn require_product(ws: &Workspace, product: &str) -> Result<Doc> {
    ws.read("product", product)?.ok_or_else(|| DomainError::NotFound("product", product.into()))
}

/// 저장하는 첨부 이름 — 글자·숫자·`-`·`_`·`.` 만 남긴다 (경로 조각·`..` 제거)
pub fn safe_name(name: &str) -> String {
    let kept: String =
        name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' }).collect();
    let kept = kept.trim_matches('.');
    if kept.is_empty() { "file".to_string() } else { kept.chars().take(120).collect() }
}

fn ext_of(name: &str) -> Option<String> {
    name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase())
}

/// 첨부 종류 (화면 표시용)
pub fn mime_of(name: &str) -> &'static str {
    match ext_of(name).as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("mp4") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("srt" | "vtt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// 콘텐츠 하나 (제품이 맞는 마케팅 문서만)
pub fn get(ws: &Workspace, product: &str, id: &str) -> Result<Doc> {
    let d = ws.read("artifact", id)?.ok_or_else(|| DomainError::NotFound("marketing content", id.into()))?;
    if d.get_str("kind") != Some(KIND) || d.get_str("product") != Some(product) {
        return Err(DomainError::NotFound("marketing content", id.into()));
    }
    Ok(d)
}

/// 제품의 콘텐츠 — 새것부터
pub fn list(ws: &Workspace, product: &str) -> Result<Vec<Doc>> {
    let mut v: Vec<Doc> = ws
        .list("artifact")?
        .into_iter()
        .filter(|d| d.get_str("kind") == Some(KIND) && d.get_str("product") == Some(product))
        .collect();
    v.sort_by(|a, b| b.get_str("created_at").cmp(&a.get_str("created_at")).then_with(|| b.id().cmp(a.id())));
    Ok(v)
}

/// 첨부 목록 (이름, 바이트) — 이름순. 폴더가 없으면 빈 목록
pub fn files(ws: &Workspace, id: &str) -> Vec<(String, u64)> {
    let mut out: Vec<(String, u64)> = fs::read_dir(files_dir(ws, id))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let meta = e.metadata().ok().filter(fs::Metadata::is_file)?;
            Some((e.file_name().to_string_lossy().into_owned(), meta.len()))
        })
        .filter(|(n, _)| !n.starts_with('.'))
        .collect();
    out.sort();
    out
}

/// 첨부 하나의 경로. 이름이 안전하지 않거나 파일이 없으면 None
pub fn file_path(ws: &Workspace, id: &str, name: &str) -> Option<PathBuf> {
    if name.is_empty() || safe_name(name) != name || id.contains('/') || id.contains("..") {
        return None;
    }
    let p = files_dir(ws, id).join(name);
    p.is_file().then_some(p)
}

/// 저장할 콘텐츠. `id` 가 있으면 그 콘텐츠를 고친다 (준 칸만)
#[derive(Debug, Clone, Default)]
pub struct Save {
    pub product: String,
    pub id: Option<String>,
    pub channel: Option<String>,
    pub title: Option<String>,
    /// 이 콘텐츠가 노린 각도 한 줄 (같은 각도를 다시 쓰지 않게)
    pub angle: Option<String>,
    pub body: Option<String>,
    /// 붙일 파일 (이 맥의 절대 경로). 같은 이름이 있으면 바꾼다
    pub files: Vec<PathBuf>,
    /// 한 번에 만든 묶음 (생성 실행 id)
    pub batch: Option<String>,
}

fn check_len(label: &str, text: &str, max: usize) -> Result<()> {
    let n = text.chars().count();
    if n > max { Err(invalid(format!("{label}이 너무 깁니다 ({n}자, 최대 {max}자)"))) } else { Ok(()) }
}

/// 붙일 파일을 미리 검사한다 — 하나라도 틀리면 아무것도 쓰지 않는다
fn check_files(ws: &Workspace, id: Option<&str>, srcs: &[PathBuf]) -> Result<Vec<(PathBuf, String)>> {
    let mut out: Vec<(PathBuf, String)> = Vec::new();
    for src in srcs {
        if !src.is_absolute() {
            return Err(invalid(format!("파일은 절대 경로로 주세요: {}", src.display())));
        }
        let meta = fs::metadata(src).map_err(|e| invalid(format!("{}: {e}", src.display())))?;
        if !meta.is_file() {
            return Err(invalid(format!("파일이 아닙니다: {}", src.display())));
        }
        if meta.len() == 0 {
            return Err(invalid(format!("빈 파일입니다: {}", src.display())));
        }
        if meta.len() > FILE_MAX_BYTES {
            return Err(invalid(format!("파일이 너무 큽니다 (100MB 까지): {}", src.display())));
        }
        let raw = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let name = safe_name(&raw);
        if !ext_of(&name).is_some_and(|e| FILE_EXTS.contains(&e.as_str())) {
            return Err(invalid(format!("붙일 수 없는 종류입니다 ({}): {}", FILE_EXTS.join(", "), src.display())));
        }
        out.retain(|(_, n)| *n != name);
        out.push((src.clone(), name));
    }
    let existing = id.map(|id| files(ws, id)).unwrap_or_default();
    let total = existing.iter().filter(|(n, _)| !out.iter().any(|(_, m)| m == n)).count() + out.len();
    if total > FILES_MAX {
        return Err(invalid(format!("첨부는 콘텐츠 하나에 {FILES_MAX}개까지입니다")));
    }
    Ok(out)
}

/* 마케팅 콘텐츠 저장 (새, 2026-12-24)
 * 변경 전 정책: 없음 (새 기능). 홍보 글·이미지는 대화 답이나 저장소 바깥 파일로만 남아 제품별로 모을 곳이 없었다.
 * 변경 후 정책: 채널을 정해 콘텐츠를 제품 레코드(artifact kind marketing)로 저장하고, 렌더한 이미지·영상·자막은
 *   `assets/<콘텐츠 id>/` 로 복사한다. 새 콘텐츠는 DRAFT 이고 채널·제목·각도·본문이 모두 있어야 한다(각도는 다음 만들기가
 *   같은 말을 되풀이하지 않게 하는 기준). `id` 를 주면 준 칸만 고친다(첨부는 더하거나 같은 이름을 바꾼다).
 *   파일을 하나라도 받을 수 없으면 아무것도 쓰지 않는다.
 * 변경 이유: 제품마다 홍보 채널을 고르면 바로 쓸 글·이미지·영상이 만들어지고 제품 안에 쌓이게 (소유자 요청 2026-12-24).
 * 영향 범위: workspace artifacts 문서와 assets 폴더. 다른 문서 종류는 건드리지 않는다. */
pub fn save(ws: &Workspace, s: &Save) -> Result<Written> {
    let product = s.product.trim();
    require_product(ws, product)?;
    let clean = |v: &Option<String>| v.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);
    let (title, angle, body, ch) = (clean(&s.title), clean(&s.angle), clean(&s.body), clean(&s.channel));
    if let Some(c) = ch.as_deref()
        && channel(c).is_none()
    {
        return Err(invalid(format!("모르는 채널입니다: {c} (가능: {})", channel_ids())));
    }
    for (label, v, max) in [("제목", &title, TITLE_MAX), ("각도", &angle, ANGLE_MAX), ("본문", &body, BODY_MAX)] {
        if let Some(t) = v {
            check_len(label, t, max)?;
        }
    }
    let existing = match s.id.as_deref().map(str::trim).filter(|i| !i.is_empty()) {
        Some(id) => Some(get(ws, product, id)?),
        None => None,
    };
    let mut d = match &existing {
        Some(d) => d.clone(),
        None => {
            // 각도는 다음 만들기가 같은 말을 되풀이하지 않게 하는 기준이라 새 콘텐츠에는 꼭 받는다
            if ch.is_none() || title.is_none() || body.is_none() || angle.is_none() {
                return Err(invalid(
                    "새 콘텐츠에는 channel·title·angle·body 가 모두 필요합니다 (angle: 이 콘텐츠가 노린 각도 한 줄)",
                ));
            }
            let mut d = Doc::default();
            d.set("product", product);
            d.set("kind", KIND);
            d.set("status", "DRAFT");
            d
        }
    };
    let id = match &existing {
        Some(d) => d.id().to_string(),
        None => format!("{product}-mk-{}-{}", now_iso()[..10].replace('-', ""), uniq_suffix()),
    };
    let picked = check_files(ws, existing.as_ref().map(|_| id.as_str()), &s.files)?;
    if let Some(c) = &ch {
        d.set("channel", c.as_str());
    }
    if let Some(t) = &title {
        d.set("name", t.as_str());
    }
    if let Some(a) = &angle {
        d.set("angle", a.as_str());
    }
    if let Some(b) = &body {
        d.body = format!("{b}\n");
    }
    if let Some(b) = clean(&s.batch) {
        d.set("batch", b);
    }
    if existing.is_some() && title.is_none() && angle.is_none() && body.is_none() && ch.is_none() && picked.is_empty() {
        return Err(invalid("바꿀 것이 없습니다"));
    }
    let label = channel(d.get_str("channel").unwrap_or_default()).map_or("", |c| c.label);
    let name = d.get_str("name").unwrap_or(&id).to_string();
    let verb = if existing.is_some() { "고침" } else { "만듦" };
    let w = records::write(ws, "artifact", &id, d, &format!("마케팅 콘텐츠 {verb} ({label}): {name}"))?;
    if !picked.is_empty() {
        let dir = files_dir(ws, &id);
        fs::create_dir_all(&dir).map_err(|e| DomainError::Io { path: dir.display().to_string(), source: e })?;
        for (src, name) in &picked {
            let to = dir.join(name);
            fs::copy(src, &to).map_err(|e| DomainError::Io { path: to.display().to_string(), source: e })?;
        }
    }
    Ok(w)
}

/// 소유자가 화면에서 고친 제목·본문 (준 칸만)
pub fn edit(ws: &Workspace, product: &str, id: &str, title: Option<&str>, body: Option<&str>) -> Result<Written> {
    let s = Save {
        product: product.into(),
        id: Some(id.into()),
        title: title.map(str::to_string),
        body: body.map(str::to_string),
        ..Save::default()
    };
    save(ws, &s)
}

/// 상태 바꾸기 (DRAFT·USED·ARCHIVED). USED 로 바꾸면 그 날짜를 남긴다
pub fn set_status(ws: &Workspace, product: &str, id: &str, status: &str) -> Result<Written> {
    let to = status.trim().to_ascii_uppercase();
    if !STATUSES.contains(&to.as_str()) {
        return Err(invalid(format!("status must be one of {}", STATUSES.join(", "))));
    }
    let mut d = get(ws, product, id)?;
    d.set("status", to.as_str());
    if to == "USED" && d.get_str("used_at").is_none() {
        d.set("used_at", now_iso());
    }
    let name = d.get_str("name").unwrap_or(id).to_string();
    records::write(ws, "artifact", id, d, &format!("마케팅 콘텐츠 상태 {to}: {name}"))
}

/// 콘텐츠 삭제 — 문서는 journal 에 남아 되돌릴 수 있고, 첨부 파일은 함께 지운다
pub fn remove(ws: &Workspace, product: &str, id: &str) -> Result<Op> {
    let d = get(ws, product, id)?;
    let name = d.get_str("name").unwrap_or(id).to_string();
    let op = ws.journal("artifact", id, &format!("마케팅 콘텐츠 삭제: {name}"))?;
    ws.remove("artifact", id)?;
    let dir = files_dir(ws, id);
    if dir.is_dir() {
        fs::remove_dir_all(&dir).map_err(|e| DomainError::Io { path: dir.display().to_string(), source: e })?;
    }
    Ok(op)
}

/// 제품 브리프 (없으면 None)
pub fn brief(ws: &Workspace, product: &str) -> Result<Option<Doc>> {
    Ok(ws.read("artifact", &brief_id(product))?.filter(|d| d.get_str("kind") == Some(BRIEF_KIND)))
}

/// 제품 브리프를 통째로 바꾼다
pub fn save_brief(ws: &Workspace, product: &str, body: &str) -> Result<Written> {
    let p = require_product(ws, product)?;
    let body = body.trim();
    if body.is_empty() {
        return Err(invalid("브리프가 비었습니다"));
    }
    check_len("브리프", body, BRIEF_MAX)?;
    let id = brief_id(product);
    let mut d = ws.read("artifact", &id)?.unwrap_or_default();
    d.set("product", product);
    d.set("name", format!("{} 마케팅 브리프", p.get_str("name").unwrap_or(product)));
    d.set("kind", BRIEF_KIND);
    d.set("status", "ACTIVE");
    d.body = format!("{body}\n");
    records::write(ws, "artifact", &id, d, &format!("마케팅 브리프 저장: {product}"))
}

/// 본문을 `## ` 구역으로 나눈다 (구역 이름, 내용). 첫 구역 앞의 글은 이름 없는 구역이다
pub fn sections(body: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut head = String::new();
    let mut buf = String::new();
    let mut in_code = false;
    let flush = |out: &mut Vec<(String, String)>, head: &str, buf: &str| {
        let text = buf.trim_matches('\n').trim_end();
        if !text.trim().is_empty() || !head.is_empty() {
            out.push((head.to_string(), text.to_string()));
        }
    };
    for line in body.lines() {
        if line.trim_start().starts_with("```") {
            in_code = !in_code;
        }
        if !in_code && let Some(h) = line.strip_prefix("## ") {
            flush(&mut out, &head, &buf);
            head = h.trim().to_string();
            buf.clear();
            continue;
        }
        buf.push_str(line);
        buf.push('\n');
    }
    flush(&mut out, &head, &buf);
    out
}

/// 첨부 경로 검사용 (테스트·호출부에서 같은 규칙을 쓴다)
pub fn is_allowed_file(path: &Path) -> bool {
    path.file_name()
        .map(|n| safe_name(&n.to_string_lossy()))
        .and_then(|n| ext_of(&n))
        .is_some_and(|e| FILE_EXTS.contains(&e.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::tmp_ws;

    fn with_product(id: &str) -> Workspace {
        let ws = tmp_ws();
        let mut p = Doc::default();
        p.set("name", "Sample App");
        ws.upsert("product", id, p).unwrap();
        ws
    }

    /// 실패해야 하는 저장의 오류 문구
    fn err(r: Result<Written>) -> String {
        match r {
            Err(e) => e.to_string(),
            Ok(w) => panic!("should fail, wrote {}", w.doc.id()),
        }
    }

    fn new_content(product: &str, ch: &str) -> Save {
        Save {
            product: product.into(),
            channel: Some(ch.into()),
            title: Some("출근길 3분 요약".into()),
            angle: Some("출근길에 읽는 사람".into()),
            body: Some("## 제목\n출근길 3분\n\n## 본문\n첫 줄\n둘째 줄".into()),
            ..Save::default()
        }
    }

    #[test]
    fn saves_lists_edits_and_undo_restores() {
        let ws = with_product("app");
        let w = save(&ws, &new_content("app", "blog")).unwrap();
        let id = w.doc.id().to_string();
        assert!(id.starts_with("app-mk-"), "{id}");
        assert_eq!(w.doc.get_str("status"), Some("DRAFT"));
        assert_eq!(w.doc.get_str("channel"), Some("blog"));
        assert_eq!(list(&ws, "app").unwrap().len(), 1);
        assert!(list(&ws, "other").unwrap().is_empty());

        let e = edit(&ws, "app", &id, Some("새 제목"), None).unwrap();
        assert_eq!(e.doc.get_str("name"), Some("새 제목"));
        assert!(e.doc.body.contains("첫 줄"), "준 칸만 바꾼다");
        ws.undo(Some(&e.op.op_id)).unwrap();
        assert_eq!(get(&ws, "app", &id).unwrap().get_str("name"), Some("출근길 3분 요약"));

        let used = set_status(&ws, "app", &id, "used").unwrap();
        assert_eq!(used.doc.get_str("status"), Some("USED"));
        assert!(used.doc.get_str("used_at").is_some());
        assert!(set_status(&ws, "app", &id, "PUBLISHED").is_err());
        let _ = fs::remove_dir_all(ws.root());
    }

    #[test]
    fn rejects_unknown_channel_missing_fields_and_other_products() {
        let ws = with_product("app");
        assert!(err(save(&ws, &new_content("app", "tiktok"))).contains("모르는 채널"));
        let mut s = new_content("app", "x");
        s.body = None;
        assert!(save(&ws, &s).is_err(), "새 콘텐츠는 본문이 필요하다");
        let mut s = new_content("app", "x");
        s.angle = None;
        assert!(err(save(&ws, &s)).contains("angle"), "새 콘텐츠는 각도가 필요하다 (되풀이 막기)");
        assert!(matches!(save(&ws, &new_content("ghost", "x")), Err(DomainError::NotFound("product", _))));
        let id = save(&ws, &new_content("app", "x")).unwrap().doc.id().to_string();
        let mut p = Doc::default();
        p.set("name", "Other");
        ws.upsert("product", "other", p).unwrap();
        assert!(get(&ws, "other", &id).is_err(), "다른 제품 id 로는 못 고친다");
        let mut nothing = Save { product: "app".into(), id: Some(id.clone()), ..Save::default() };
        assert!(err(save(&ws, &nothing)).contains("바꿀 것"));
        nothing.angle = Some("x".repeat(ANGLE_MAX + 1));
        assert!(err(save(&ws, &nothing)).contains("너무 깁니다"));
        let _ = fs::remove_dir_all(ws.root());
    }

    #[test]
    fn files_are_copied_checked_and_removed_with_the_content() {
        let ws = with_product("app");
        let src = ws.root().join("render");
        fs::create_dir_all(&src).unwrap();
        let png = src.join("card 1.png");
        fs::write(&png, b"\x89PNG fake").unwrap();
        let mp4 = src.join("short.mp4");
        fs::write(&mp4, b"fake video").unwrap();
        let html = src.join("card.html");
        fs::write(&html, b"<p>").unwrap();

        let mut s = new_content("app", "instagram");
        s.files = vec![png.clone(), html.clone()];
        assert!(err(save(&ws, &s)).contains("붙일 수 없는 종류"));
        assert!(list(&ws, "app").unwrap().is_empty(), "틀린 파일이 있으면 문서도 쓰지 않는다");
        s.files = vec![PathBuf::from("relative.png")];
        assert!(err(save(&ws, &s)).contains("절대 경로"));

        s.files = vec![png, mp4];
        let id = save(&ws, &s).unwrap().doc.id().to_string();
        let names: Vec<String> = files(&ws, &id).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["card_1.png", "short.mp4"]);
        assert!(file_path(&ws, &id, "card_1.png").is_some());
        assert!(file_path(&ws, &id, "../card_1.png").is_none());
        assert!(file_path(&ws, &id, "missing.png").is_none());

        remove(&ws, "app", &id).unwrap();
        assert!(list(&ws, "app").unwrap().is_empty());
        assert!(!files_dir(&ws, &id).exists(), "첨부도 함께 지운다");
        let _ = fs::remove_dir_all(ws.root());
    }

    #[test]
    fn brief_is_one_per_product_and_replaced_whole() {
        let ws = with_product("app");
        assert!(brief(&ws, "app").unwrap().is_none());
        save_brief(&ws, "app", "## 타깃\n출근하는 직장인").unwrap();
        let w = save_brief(&ws, "app", "## 타깃\n대학생").unwrap();
        assert_eq!(w.doc.id(), "app-marketing-brief");
        assert_eq!(w.doc.get_str("name"), Some("Sample App 마케팅 브리프"));
        assert!(brief(&ws, "app").unwrap().unwrap().body.contains("대학생"));
        assert!(save_brief(&ws, "app", "  ").is_err());
        assert!(list(&ws, "app").unwrap().is_empty(), "브리프는 콘텐츠 목록에 들지 않는다");
        save(&ws, &new_content("app", "x")).unwrap();
        let docs = records::list(&ws, "document", Some("app")).unwrap();
        let kinds: Vec<&str> = docs["items"].as_array().unwrap().iter().filter_map(|d| d["kind"].as_str()).collect();
        assert_eq!(kinds, [BRIEF_KIND], "문서 목록에는 브리프만, 콘텐츠는 빠진다");
        let _ = fs::remove_dir_all(ws.root());
    }

    #[test]
    fn body_splits_into_copyable_sections() {
        let s = sections("머리말\n\n## 제목\n좋은 제목\n\n## 본문\n```\n## 코드 안 제목은 구역이 아니다\n```\n끝\n");
        assert_eq!(s.len(), 3);
        assert_eq!(s[0], (String::new(), "머리말".to_string()));
        assert_eq!(s[1], ("제목".to_string(), "좋은 제목".to_string()));
        assert!(s[2].1.contains("## 코드 안 제목") && s[2].1.ends_with("끝"));
        assert!(is_allowed_file(Path::new("/tmp/a.MP4")) && !is_allowed_file(Path::new("/tmp/a.html")));
    }
}
