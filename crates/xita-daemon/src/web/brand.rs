//! xita 웹 이름·아이콘 — `GET/PUT /v1/web/brand`(토큰 필요), `/app/icon`·`/app/icon.png`·`/favicon.ico`(토큰 없이).
//!
//! 이름·아이콘 방식은 settings.toml `[web_brand]`, 아이콘 바이트는 `$XITA_HOME/web-icon.{svg,png,jpg}`(원본)과
//! `web-icon-512.png`(홈 화면용 512px). 512 PNG 는 화면(xita 웹 canvas·xita 데스크탑)이 그려 보낸다 — 데몬은 이미지
//! 라이브러리 없이 형식만 확인한다. PNG 가 없으면 SVG(원본·글자·기본)를 그대로 준다.

use std::path::{Path, PathBuf};

use axum::Json;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use serde_json::{Value, json};
use xita_harness::settings::{self, WebBrand};

use crate::{ApiResult, Shared, err};

pub const DEFAULT_TITLE: &str = "Xita";
const TITLE_MAX: usize = 40;
/// 올리는 원본 이미지 상한
const IMAGE_MAX: usize = 1024 * 1024;
/// 화면이 그려 보낸 512 PNG 상한 (사진은 원본보다 커질 수 있다)
const PNG_MAX: usize = 2 * 1024 * 1024;
/// PUT 본문 상한: base64(원본 1MB + PNG 2MB) ≈ 4MB + 여유
pub const BODY_MAX: usize = 5 * 1024 * 1024;
const PNG_FILE: &str = "web-icon-512.png";
const IMAGE_EXTS: [&str; 3] = ["svg", "png", "jpg"];
const DEFAULT_COLOR: &str = "#0A84FF";
const SVG: &str = "image/svg+xml";
const PNG: &str = "image/png";

/// 내장 기본 아이콘 — 사이드바 브랜드 마크(강조색 그라데이션 바탕에 흰 'X', 26px 에 모서리 7px)와 같은 모양.
/// 모서리 반지름은 한 변 × 0.27 (512 → 138). 글자 아이콘도 같은 비율로 그린다 (xita 웹·데스크탑도 같은 값)
const DEFAULT_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="512" height="512" viewBox="0 0 512 512"><defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#5E5CE6"/><stop offset="1" stop-color="#0A84FF"/></linearGradient></defs><rect width="512" height="512" rx="138" fill="url(#g)"/><text x="256" y="256" dominant-baseline="central" text-anchor="middle" font-family="-apple-system,BlinkMacSystemFont,'Segoe UI',Helvetica,Arial,sans-serif" font-weight="700" font-size="256" fill="#FFFFFF">X</text></svg>"##;
const FONT: &str =
    "-apple-system,BlinkMacSystemFont,'Apple Color Emoji','Segoe UI Emoji','Segoe UI',Helvetica,Arial,sans-serif";

fn image_path(home: &Path, ext: &str) -> PathBuf {
    home.join(format!("web-icon.{ext}"))
}

fn png_path(home: &Path) -> PathBuf {
    home.join(PNG_FILE)
}

/// 지금 이름 (적지 않았으면 'Xita')
pub fn title(home: &Path) -> String {
    title_of(&settings::load(home).web_brand)
}

fn title_of(b: &WebBrand) -> String {
    if b.title.trim().is_empty() { DEFAULT_TITLE.into() } else { b.title.clone() }
}

#[derive(Debug, PartialEq)]
enum Kind {
    Default,
    /// 원본 확장자
    Image(String),
    Text,
}

/// 적힌 방식이 쓸 수 있는 상태가 아니면(원본 파일이 없어짐·글자가 비었음) 기본 아이콘
fn kind(home: &Path, b: &WebBrand) -> Kind {
    match b.icon.as_str() {
        "image" if IMAGE_EXTS.contains(&b.image.as_str()) && image_path(home, &b.image).is_file() => {
            Kind::Image(b.image.clone())
        }
        "text" if !b.text.is_empty() && is_color(&b.color) => Kind::Text,
        _ => Kind::Default,
    }
}

/// `GET /v1/web/brand` 모양
pub fn view(home: &Path) -> Value {
    let b = settings::load(home).web_brand;
    let icon = match kind(home, &b) {
        Kind::Default => json!({"kind": "default", "version": b.version}),
        Kind::Image(_) => json!({"kind": "image", "version": b.version}),
        Kind::Text => json!({"kind": "text", "text": b.text, "color": b.color, "version": b.version}),
    };
    json!({"title": title_of(&b), "icon": icon})
}

enum Icon {
    Default,
    Image { ext: &'static str, data: Vec<u8>, png: Option<Vec<u8>> },
    Text { text: String, color: String, png: Option<Vec<u8>> },
}

/* 웹 이름·아이콘 바꾸기 (새)
 * 변경 전 정책: xita 웹 탭 이름은 'Xita' 로 고정이었고, 파비콘·홈 화면 아이콘은 없었다 (사이드바는 'X' 마크와 'Xita' 글자).
 * 변경 후 정책: `title`(없으면 그대로, null·빈 글자면 'Xita', 앞뒤 공백 정리, 40자까지)과 `icon`(없으면 그대로,
 *   default·image·text)을 받아 settings.toml `[web_brand]` 와 `$XITA_HOME/web-icon*` 파일에 저장한다.
 *   이미지는 PNG·JPEG·SVG 원본 1MB 까지, 파일 머리(시그니처)로 형식을 확인하고, SVG 는 `<script`·`on…=`·`javascript:`·
 *   `<foreignObject` 가 있으면 거절한다. 글자는 1~2자(이모지 하나 포함), 색은 `#RRGGBB`. 아이콘이 바뀔 때마다 version 이 커진다.
 *   모든 값을 먼저 확인하고 나서 쓰므로, 틀린 요청은 지금 아이콘을 건드리지 않는다.
 * 변경 이유: 설정에서 xita 웹 이름과 아이콘을 바꾸게 (소유자 2026-11-13). xita 웹·데스크탑 설정이 같은 API 를 쓴다.
 * 영향 범위: settings.toml `[web_brand]`, `$XITA_HOME/web-icon.{svg,png,jpg}`·`web-icon-512.png`. 데스크탑 앱 자체 이름·Dock 아이콘은 그대로. */
pub fn update(home: &Path, body: &Value) -> ApiResult<Value> {
    let bad = |m: String| err(StatusCode::BAD_REQUEST, m);
    let mut b = settings::load(home).web_brand;
    match body.get("title") {
        None => {}
        Some(Value::Null) => b.title.clear(),
        Some(Value::String(s)) => b.title = check_title(s).map_err(bad)?,
        Some(_) => return Err(bad("title 은 글자나 null 이어야 합니다".into())),
    }
    let icon = match body.get("icon") {
        None | Some(Value::Null) => None,
        Some(v) => Some(parse_icon(v).map_err(bad)?),
    };
    if let Some(icon) = icon {
        write_icon(home, &icon).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        (b.icon, b.image, b.text, b.color) = match icon {
            Icon::Default => Default::default(),
            Icon::Image { ext, .. } => ("image".into(), ext.into(), String::new(), String::new()),
            Icon::Text { text, color, .. } => ("text".into(), String::new(), text, color),
        };
        b.version = next_version(b.version);
    }
    settings::update(home, |s| s.web_brand = b).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(view(home))
}

/// 이전보다 크고, 설정 파일을 지웠다 다시 만들어도 옛 캐시와 겹치지 않게 지금 시각(ms) 이상
fn next_version(prev: u64) -> u64 {
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    now.max(prev + 1)
}

fn check_title(s: &str) -> Result<String, String> {
    let t = s.trim();
    if t.chars().any(char::is_control) {
        return Err("이름에 줄바꿈·제어 문자는 쓸 수 없습니다".into());
    }
    if t.chars().count() > TITLE_MAX {
        return Err(format!("이름은 {TITLE_MAX}자까지입니다"));
    }
    Ok(t.to_string())
}

fn parse_icon(v: &Value) -> Result<Icon, String> {
    let s = |k: &str| v.get(k).and_then(Value::as_str);
    match s("kind") {
        Some("default") => Ok(Icon::Default),
        Some("image") => {
            let ext = match s("mime") {
                Some("image/png") => "png",
                Some("image/jpeg") => "jpg",
                Some("image/svg+xml") => "svg",
                _ => return Err("mime 은 image/png·image/jpeg·image/svg+xml 중 하나여야 합니다".into()),
            };
            let data = decode(s("data").ok_or("이미지 data(base64) 가 없습니다")?, IMAGE_MAX, "이미지")?;
            check_image(ext, &data)?;
            Ok(Icon::Image { ext, data, png: png_field(v)? })
        }
        Some("text") => {
            let text = check_text(s("text").unwrap_or(""))?;
            let color = match s("color") {
                None => DEFAULT_COLOR.to_string(),
                Some(c) if is_color(c) => c.to_ascii_uppercase(),
                Some(_) => return Err("색은 #RRGGBB 형식이어야 합니다".into()),
            };
            Ok(Icon::Text { text, color, png: png_field(v)? })
        }
        _ => Err("icon.kind 는 default·image·text 중 하나여야 합니다".into()),
    }
}

/// 화면이 그려 보낸 512 PNG (없거나 빈 글자면 None — 그러면 SVG 를 그대로 쓴다)
fn png_field(v: &Value) -> Result<Option<Vec<u8>>, String> {
    match v.get("png") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(p)) if p.is_empty() => Ok(None),
        Some(Value::String(p)) => {
            let d = decode(p, PNG_MAX, "512 PNG")?;
            check_png(&d)?;
            Ok(Some(d))
        }
        Some(_) => Err("png 는 base64 글자여야 합니다".into()),
    }
}

fn decode(b64: &str, max: usize, what: &str) -> Result<Vec<u8>, String> {
    let raw = b64.split_once(";base64,").map_or(b64, |(_, d)| d).trim();
    let too_big = || format!("{what} 크기가 너무 큽니다 (최대 {}MB)", max / (1024 * 1024));
    // 다 풀기 전에 길이로 먼저 거른다
    if raw.len() / 4 * 3 > max + 3 {
        return Err(too_big());
    }
    let d = base64::engine::general_purpose::STANDARD
        .decode(raw)
        .map_err(|_| format!("{what} base64 를 풀지 못했습니다"))?;
    if d.is_empty() {
        return Err(format!("{what} 가 비어 있습니다"));
    }
    if d.len() > max {
        return Err(too_big());
    }
    Ok(d)
}

fn check_image(ext: &str, d: &[u8]) -> Result<(), String> {
    match ext {
        "png" => check_png(d),
        "jpg" if d.starts_with(&[0xFF, 0xD8, 0xFF]) => Ok(()),
        "jpg" => Err("JPEG 파일이 아닙니다".into()),
        _ => check_svg(d),
    }
}

fn check_png(d: &[u8]) -> Result<(), String> {
    if d.len() > 24 && d.starts_with(b"\x89PNG\r\n\x1a\n") && &d[12..16] == b"IHDR" {
        Ok(())
    } else {
        Err("PNG 파일이 아닙니다".into())
    }
}

/// SVG 는 데몬과 같은 주소에서 나가므로 스크립트가 될 만한 것은 받지 않는다 (응답에도 CSP sandbox 를 붙인다)
fn check_svg(d: &[u8]) -> Result<(), String> {
    let s = std::str::from_utf8(d).map_err(|_| "SVG 가 UTF-8 글자가 아닙니다".to_string())?;
    let low = s.to_ascii_lowercase();
    if !low.contains("<svg") {
        return Err("SVG 파일이 아닙니다 (<svg 가 없음)".into());
    }
    if low.contains("<script") || low.contains("javascript:") || low.contains("<foreignobject") || event_attr(&low) {
        return Err("스크립트가 든 SVG 는 받지 않습니다 (<script>·on…= 속성·javascript:·foreignObject)".into());
    }
    Ok(())
}

/// `onload=` 같은 이벤트 속성 (공백·따옴표·`/` 뒤의 `on` + 글자 + `=`)
fn event_attr(low: &str) -> bool {
    let b = low.as_bytes();
    (0..b.len().saturating_sub(2)).any(|i| {
        if &b[i..i + 2] != b"on" || (i > 0 && !matches!(b[i - 1], b' ' | b'\t' | b'\n' | b'\r' | b'/' | b'"' | b'\'')) {
            return false;
        }
        let mut j = i + 2;
        while j < b.len() && b[j].is_ascii_alphabetic() {
            j += 1;
        }
        if j == i + 2 {
            return false;
        }
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        j < b.len() && b[j] == b'='
    })
}

fn check_text(s: &str) -> Result<String, String> {
    let t = s.trim();
    if t.is_empty() {
        return Err("아이콘 글자를 적으세요".into());
    }
    if t.chars().any(char::is_control) {
        return Err("아이콘 글자에 줄바꿈·제어 문자는 쓸 수 없습니다".into());
    }
    if t.chars().count() > 16 || glyphs(t) > 2 {
        return Err("아이콘 글자는 1~2자(또는 이모지 하나)까지입니다".into());
    }
    Ok(t.to_string())
}

/// 눈에 보이는 글자 수 (대략): 이모지 잇기(ZWJ)·피부색·변형 선택자·결합 문자는 앞 글자에 붙이고, 국기(지역 표시 두 개)는 하나로
fn glyphs(s: &str) -> usize {
    let (mut n, mut join, mut flag) = (0, false, false);
    for c in s.chars() {
        let u = c as u32;
        if u == 0x200D {
            join = true;
            continue;
        }
        if matches!(u, 0xFE00..=0xFE0F | 0x1F3FB..=0x1F3FF | 0x0300..=0x036F | 0x20E3 | 0xE0020..=0xE007F) {
            continue;
        }
        if std::mem::take(&mut join) {
            continue;
        }
        if (0x1F1E6..=0x1F1FF).contains(&u) {
            flag = !flag;
            if !flag {
                continue;
            }
        } else {
            flag = false;
        }
        n += 1;
    }
    n
}

fn is_color(c: &str) -> bool {
    c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|x| x.is_ascii_hexdigit())
}

/// 배경 밝기에 맞춘 글자색: 밝으면 검정, 어두우면 흰색 (YIQ 160 기준 — xita 웹·데스크탑도 같은 기준으로 그린다)
fn ink(color: &str) -> &'static str {
    let ch = |i: usize| color.get(i..i + 2).and_then(|h| u32::from_str_radix(h, 16).ok()).unwrap_or(0);
    if (ch(1) * 299 + ch(3) * 587 + ch(5) * 114) / 1000 >= 160 { "#111111" } else { "#FFFFFF" }
}

/// 글자 아이콘 SVG: 둥근 사각형 바탕 + 가운데 글자 (두 글자면 조금 작게)
fn text_svg(text: &str, color: &str) -> String {
    let size = if glyphs(text) >= 2 { 220 } else { 300 };
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="512" height="512" viewBox="0 0 512 512"><rect width="512" height="512" rx="138" fill="{color}"/><text x="256" y="256" dominant-baseline="central" text-anchor="middle" font-family="{FONT}" font-weight="700" font-size="{size}" fill="{ink}">{text}</text></svg>"#,
        ink = ink(color),
        text = html_escape(text),
    )
}

fn remove_quiet(p: &Path) {
    let _ = std::fs::remove_file(p);
}

fn write_icon(home: &Path, icon: &Icon) -> Result<(), String> {
    std::fs::create_dir_all(home).map_err(|e| e.to_string())?;
    let keep = match icon {
        Icon::Image { ext, .. } => Some(*ext),
        _ => None,
    };
    for ext in IMAGE_EXTS.into_iter().filter(|e| Some(*e) != keep) {
        remove_quiet(&image_path(home, ext));
    }
    let png = match icon {
        Icon::Default => None,
        Icon::Image { ext, data, png } => {
            std::fs::write(image_path(home, ext), data).map_err(|e| e.to_string())?;
            png.as_ref()
        }
        Icon::Text { png, .. } => png.as_ref(),
    };
    match png {
        Some(d) => std::fs::write(png_path(home), d).map_err(|e| e.to_string()),
        None => {
            remove_quiet(&png_path(home));
            Ok(())
        }
    }
}

/// 지금 아이콘 바이트와 Content-Type. `png`: 홈 화면용 512 PNG 를 먼저 찾는다 (없으면 원본·SVG)
fn icon_bytes(home: &Path, png: bool) -> (Vec<u8>, &'static str) {
    let b = settings::load(home).web_brand;
    let kind = kind(home, &b);
    let drawn = || std::fs::read(png_path(home)).ok();
    if png
        && kind != Kind::Default
        && let Some(d) = drawn()
    {
        return (d, PNG);
    }
    match kind {
        Kind::Default => (DEFAULT_SVG.as_bytes().to_vec(), SVG),
        Kind::Text => (text_svg(&b.text, &b.color).into_bytes(), SVG),
        Kind::Image(ext) => {
            // 래스터 원본은 정사각형으로 맞춘 512 PNG 를 먼저 (원본은 크기·비율이 제각각이다)
            if ext != "svg"
                && let Some(d) = drawn()
            {
                return (d, PNG);
            }
            let ctype = match ext.as_str() {
                "png" => PNG,
                "jpg" => "image/jpeg",
                _ => SVG,
            };
            match std::fs::read(image_path(home, &ext)) {
                Ok(d) => (d, ctype),
                Err(_) => (DEFAULT_SVG.as_bytes().to_vec(), SVG),
            }
        }
    }
}

fn icon_response(home: &Path, png: bool) -> Response {
    let (body, ctype) = icon_bytes(home, png);
    (
        [
            (header::CONTENT_TYPE, ctype),
            // 바뀌면 주소의 `?v=` 가 달라진다. `?v=` 없는 /favicon.ico 도 5분이면 따라온다
            (header::CACHE_CONTROL, "max-age=300"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            // 주소창에 SVG 를 바로 열어도 스크립트가 돌지 않게
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'; style-src 'unsafe-inline'; img-src data:; sandbox"),
        ],
        body,
    )
        .into_response()
}

pub async fn get(State(st): State<Shared>) -> Json<Value> {
    Json(view(&st.home))
}

pub async fn put(State(st): State<Shared>, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    update(&st.home, &body).map(Json)
}

/// `/app/icon`·`/favicon.ico`: 원본 (SVG 면 SVG, 래스터면 512 PNG)
pub async fn icon(State(st): State<Shared>) -> Response {
    icon_response(&st.home, false)
}

/// `/app/icon.png`: 홈 화면용 512 PNG (없으면 원본·SVG, Content-Type 은 실제 형식)
pub async fn icon_png(State(st): State<Shared>) -> Response {
    icon_response(&st.home, true)
}

pub fn html_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            _ => o.push(c),
        }
    }
    o
}

/* index 에 이름·아이콘 넣기 (새)
 * 변경 전 정책: index.html 은 `<title>Xita</title>` 고정이고 파비콘·홈 화면 아이콘 링크가 없었다.
 * 변경 후 정책: 데몬이 index 를 줄 때 저장된 이름(HTML 이스케이프)을 `<title>`·홈 화면 이름·사이드바 이름에 넣고,
 *   아이콘 주소(`/app/icon`·`/app/icon.png`)에 `?v=버전` 을 붙인다. 화면이 뜨기 전부터 탭에 이름·아이콘이 보인다.
 * 변경 이유: 설정에서 바꾼 xita 웹 이름·아이콘이 탭·즐겨찾기·홈 화면에 보이게 (소유자 2026-11-13).
 * 영향 범위: `/app/` index 응답 (토큰을 넣는지와 상관없이). index.html 의 해당 줄 모양이 바뀌면 테스트가 잡는다. */
pub fn index_html(home: &Path, index: &str) -> String {
    let b = settings::load(home).web_brand;
    let t = html_escape(&title_of(&b));
    let v = b.version;
    index
        .replacen("<title>Xita</title>", &format!("<title>{t}</title>"), 1)
        .replacen(
            r#"<meta name="apple-mobile-web-app-title" content="Xita">"#,
            &format!(r#"<meta name="apple-mobile-web-app-title" content="{t}">"#),
            1,
        )
        .replace(r#""/app/icon""#, &format!(r#""/app/icon?v={v}""#))
        .replace(r#""/app/icon.png""#, &format!(r#""/app/icon.png?v={v}""#))
        .replacen(r#"id="brand-name">Xita<"#, &format!(r#"id="brand-name">{t}<"#), 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD as B64;

    fn home(tag: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let h = std::env::temp_dir().join(format!("xita-brand-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&h);
        std::fs::create_dir_all(&h).unwrap();
        h
    }

    /// 형식 검사만 통과하는 작은 PNG (시그니처 + IHDR)
    fn png_bytes() -> Vec<u8> {
        let mut d = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        d.extend_from_slice(&[0, 0, 2, 0, 0, 0, 2, 0, 8, 6, 0, 0, 0, 1, 2, 3, 4]);
        d
    }

    fn code(r: ApiResult<Value>) -> StatusCode {
        r.map(|_| StatusCode::OK).unwrap_or_else(|e| e.0)
    }

    #[test]
    fn default_brand_is_xita_with_the_builtin_icon() {
        let h = home("default");
        assert_eq!(view(&h), json!({"title": "Xita", "icon": {"kind": "default", "version": 0}}));
        let (body, ctype) = icon_bytes(&h, true);
        assert_eq!(ctype, "image/svg+xml", "기본은 PNG 가 없어 SVG");
        assert!(String::from_utf8(body).unwrap().contains(">X</text>"));
        let _ = std::fs::remove_dir_all(&h);
    }

    #[test]
    fn title_and_text_icon_roundtrip() {
        let h = home("text");
        let png = B64.encode(png_bytes());
        let out = update(
            &h,
            &json!({"title": "  내 관리판  ", "icon": {"kind": "text", "text": "원", "color": "#ffcc00", "png": png}}),
        )
        .unwrap();
        assert_eq!(out["title"], "내 관리판", "앞뒤 공백 정리");
        assert_eq!(out["icon"]["kind"], "text");
        assert_eq!(out["icon"]["text"], "원");
        assert_eq!(out["icon"]["color"], "#FFCC00");
        let v1 = out["icon"]["version"].as_u64().unwrap();
        assert!(v1 > 0);
        assert_eq!(view(&h), out, "GET 은 PUT 결과와 같다");
        // 저장 위치: settings.toml [web_brand] + 512 PNG 파일
        let text = std::fs::read_to_string(settings::path(&h)).unwrap();
        assert!(text.contains("[web_brand]"), "{text}");
        assert_eq!(icon_bytes(&h, true), (png_bytes(), "image/png"));
        let (svg, ctype) = icon_bytes(&h, false);
        assert_eq!(ctype, "image/svg+xml");
        let svg = String::from_utf8(svg).unwrap();
        assert!(svg.contains("fill=\"#FFCC00\"") && svg.contains("fill=\"#111111\""), "밝은 바탕엔 검은 글자: {svg}");

        // icon 이 없으면 그대로, title null 이면 기본
        let out = update(&h, &json!({"title": null})).unwrap();
        assert_eq!(out["title"], "Xita");
        assert_eq!(out["icon"]["version"].as_u64(), Some(v1), "아이콘은 그대로");
        // 글자 아이콘을 PNG 없이 보내면 홈 화면 주소도 SVG
        let out = update(&h, &json!({"icon": {"kind": "text", "text": "🇰🇷", "color": "#102030"}})).unwrap();
        assert!(out["icon"]["version"].as_u64().unwrap() > v1);
        assert_eq!(icon_bytes(&h, true).1, "image/svg+xml");
        assert!(
            String::from_utf8(icon_bytes(&h, false).0).unwrap().contains("fill=\"#FFFFFF\""),
            "어두운 바탕엔 흰 글자"
        );
        // 기본으로
        let out = update(&h, &json!({"icon": {"kind": "default"}})).unwrap();
        assert_eq!(out["icon"]["kind"], "default");
        assert!(!png_path(&h).exists(), "그려 둔 PNG 도 지운다");
        let _ = std::fs::remove_dir_all(&h);
    }

    #[test]
    fn image_icons_keep_the_original_and_the_drawn_png() {
        let h = home("image");
        let jpg = [0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10, b'J', b'F', b'I', b'F'];
        let out = update(
            &h,
            &json!({"icon": {"kind": "image", "mime": "image/jpeg", "data": B64.encode(jpg), "png": B64.encode(png_bytes())}}),
        )
        .unwrap();
        assert_eq!(out["icon"], json!({"kind": "image", "version": out["icon"]["version"]}));
        assert!(image_path(&h, "jpg").is_file());
        assert_eq!(icon_bytes(&h, false).1, "image/png", "래스터 원본은 512 PNG 로");
        // SVG 로 바꾸면 jpg 원본은 지우고, /app/icon 은 SVG 원본
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><circle cx="5" cy="5" r="4" fill="red"/></svg>"#;
        update(&h, &json!({"icon": {"kind": "image", "mime": "image/svg+xml", "data": B64.encode(svg)}})).unwrap();
        assert!(!image_path(&h, "jpg").exists());
        assert_eq!(icon_bytes(&h, false), (svg.as_bytes().to_vec(), "image/svg+xml"));
        assert_eq!(icon_bytes(&h, true), (svg.as_bytes().to_vec(), "image/svg+xml"), "PNG 없으면 원본 SVG");
        // 원본 파일이 없어지면 기본 아이콘
        std::fs::remove_file(image_path(&h, "svg")).unwrap();
        assert_eq!(view(&h)["icon"]["kind"], "default");
        let _ = std::fs::remove_dir_all(&h);
    }

    #[test]
    fn rejects_bad_input_without_touching_the_saved_icon() {
        let h = home("reject");
        update(&h, &json!({"title": "A", "icon": {"kind": "text", "text": "A", "color": "#000000"}})).unwrap();
        let before = view(&h);
        let img = |mime: &str, data: &[u8]| json!({"icon": {"kind": "image", "mime": mime, "data": B64.encode(data)}});
        let cases = [
            ("PNG 아님", img("image/png", b"GIF89a............................")),
            ("JPEG 아님", img("image/jpeg", &png_bytes())),
            ("지원 안 함", img("image/gif", b"GIF89a")),
            ("SVG 아님", img("image/svg+xml", b"<html></html>")),
            ("script", img("image/svg+xml", b"<svg><SCRIPT>alert(1)</SCRIPT></svg>")),
            ("onload", img("image/svg+xml", b"<svg onload =\"alert(1)\"></svg>")),
            ("on 속성", img("image/svg+xml", b"<svg><rect\nonClick='x()'/></svg>")),
            ("javascript:", img("image/svg+xml", b"<svg><a href=\"javascript:x()\"/></svg>")),
            ("1MB 넘음", img("image/jpeg", &[&[0xFF, 0xD8, 0xFF][..], &vec![0u8; IMAGE_MAX]].concat())),
            ("base64 깨짐", json!({"icon": {"kind": "image", "mime": "image/png", "data": "@@@"}})),
            (
                "PNG 필드가 PNG 아님",
                json!({"icon": {"kind": "text", "text": "A", "color": "#000000", "png": B64.encode(b"nope-nope-nope-nope-nope-nope")}}),
            ),
            ("세 글자", json!({"icon": {"kind": "text", "text": "ABC", "color": "#000000"}})),
            ("빈 글자", json!({"icon": {"kind": "text", "text": "  ", "color": "#000000"}})),
            ("색 형식", json!({"icon": {"kind": "text", "text": "A", "color": "red"}})),
            ("모르는 종류", json!({"icon": {"kind": "gif"}})),
            ("이름 41자", json!({"title": "가".repeat(41)})),
            ("이름 줄바꿈", json!({"title": "a\nb"})),
            ("이름 숫자", json!({"title": 3})),
        ];
        for (what, body) in cases {
            assert_eq!(code(update(&h, &body)), StatusCode::BAD_REQUEST, "{what}");
        }
        assert_eq!(view(&h), before, "거절한 요청은 아무것도 바꾸지 않는다");
        assert_eq!(code(update(&h, &json!({"title": "가".repeat(40)}))), StatusCode::OK, "40자는 된다");
        assert!(check_svg(br#"<svg><text>onion = tasty</text></svg>"#).is_ok(), "태그 바로 뒤 본문은 속성이 아니다");
        assert!(
            check_svg(br#"<svg font-family="Monaco"><text>bonjour=1</text></svg>"#).is_ok(),
            "단어 중간의 on 은 괜찮다"
        );
        assert!(
            check_svg(br#"<svg><text>a onion= b</text></svg>"#).is_err(),
            "공백 뒤 'on…=' 은 본문이라도 막는다 (보수적)"
        );
        let _ = std::fs::remove_dir_all(&h);
    }

    #[test]
    fn counts_visible_glyphs() {
        for (s, n) in
            [("X", 1), ("가나", 2), ("ABC", 3), ("👍🏽", 1), ("👨‍👩‍👧", 1), ("🇰🇷", 1), ("🇰🇷🇯🇵", 2), ("❤️", 1), ("é", 1)]
        {
            assert_eq!(glyphs(s), n, "{s}");
        }
        assert!(check_text("👨‍👩‍👧").is_ok());
        assert!(check_text("A😀").is_ok());
    }

    #[test]
    fn index_gets_the_escaped_title_and_icon_links() {
        let h = home("index");
        update(&h, &json!({"title": "<b>\"대장\"&</b>", "icon": {"kind": "text", "text": "X", "color": "#000000"}}))
            .unwrap();
        let v = view(&h)["icon"]["version"].as_u64().unwrap();
        let html = index_html(&h, super::super::INDEX);
        let t = "&lt;b&gt;&quot;대장&quot;&amp;&lt;/b&gt;";
        assert!(html.contains(&format!("<title>{t}</title>")), "{html}");
        assert!(html.contains(&format!(r#"<meta name="apple-mobile-web-app-title" content="{t}">"#)));
        assert!(html.contains(&format!(r#"<link rel="icon" href="/app/icon?v={v}">"#)));
        assert!(html.contains(&format!(r#"<link rel="apple-touch-icon" href="/app/icon.png?v={v}">"#)));
        assert!(html.contains(&format!(r#"src="/app/icon?v={v}""#)), "사이드바 아이콘");
        assert!(html.contains(&format!(r#"id="brand-name">{t}<"#)), "사이드바 이름");
        assert!(!html.contains("<b>"), "이스케이프");
        let _ = std::fs::remove_dir_all(&h);
    }

    /// 실제 데몬 라우터(토큰 검사 포함)를 띄워 본다
    #[tokio::test]
    async fn public_icon_paths_skip_the_token_and_the_api_needs_it() {
        let h = home("router");
        let state: Shared = std::sync::Arc::new(crate::AppState {
            home: h.clone(),
            token: "tok".into(),
            ws: xita_domain::Workspace::open(h.join("ws")),
            live: Default::default(),
            portfolio: Default::default(),
        });
        let app = crate::router(state);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(l, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
        });
        let base = format!("http://{addr}");
        let c = reqwest::Client::new();

        for p in ["/favicon.ico", "/app/icon", "/app/icon?v=3", "/app/icon.png"] {
            let r = c.get(format!("{base}{p}")).send().await.unwrap();
            assert_eq!(r.status(), 200, "{p}");
            assert_eq!(r.headers()["content-type"], "image/svg+xml", "{p}");
            assert!(r.headers()["content-security-policy"].to_str().unwrap().contains("sandbox"));
        }
        let r = c.get(format!("{base}/v1/web/brand")).send().await.unwrap();
        assert_eq!(r.status(), 401, "API 는 토큰 필요");
        let r = c
            .put(format!("{base}/v1/web/brand"))
            .bearer_auth("tok")
            .json(&json!({"title": "내 & 웹", "icon": {"kind": "image", "mime": "image/png", "data": B64.encode(png_bytes())}}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let put: Value = r.json().await.unwrap();
        let got: Value =
            c.get(format!("{base}/v1/web/brand")).bearer_auth("tok").send().await.unwrap().json().await.unwrap();
        assert_eq!(put, got);
        assert_eq!(got["title"], "내 & 웹");
        let r = c.get(format!("{base}/app/icon.png")).send().await.unwrap();
        assert_eq!(r.headers()["content-type"], "image/png");
        assert_eq!(r.bytes().await.unwrap().to_vec(), png_bytes(), "PNG 원본이면 그것");
        // 1MB 넘는 원본은 본문 상한 안이라도 거절 (400)
        let big = [&png_bytes()[..], &vec![0u8; IMAGE_MAX]].concat();
        let r = c
            .put(format!("{base}/v1/web/brand"))
            .bearer_auth("tok")
            .json(&json!({"icon": {"kind": "image", "mime": "image/png", "data": B64.encode(big)}}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400);
        // index: 이 맥에서 연 화면에 이름이 들어간다
        let html = c.get(format!("{base}/app/")).send().await.unwrap().text().await.unwrap();
        assert!(html.contains("<title>내 &amp; 웹</title>"), "{html}");
        assert!(html.contains("window.XITA_TOKEN"));
        // 웹을 끄면 아이콘도 닫힌다
        settings::update(&h, |s| s.web = Some(false)).unwrap();
        let r = c.get(format!("{base}/favicon.ico")).send().await.unwrap();
        assert_eq!(r.status(), 403);
        assert_eq!(c.get(format!("{base}/app/icon.png")).send().await.unwrap().status(), 403);
        let _ = std::fs::remove_dir_all(&h);
    }
}
