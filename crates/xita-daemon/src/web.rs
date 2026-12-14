//! `/app/…` — xita 웹 정적 파일 (데몬에 내장, `web/`).
//!
//! 정적 파일이라 토큰 없이 준다. 페이지는 주소 `#token=…` 으로 받은 토큰을 sessionStorage 에 두고 API 를 부른다
//! (`xita web`·xita 데스크탑 "웹에서 열기"가 붙여 연다). 데이터는 모두 Bearer 토큰이 필요한 API 로만 오간다.

use std::path::Path;

use axum::extract::{Path as UrlPath, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use xita_harness::settings;

use crate::{ApiResult, Shared, err};

mod brand;

const INDEX: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const APP_CSS: &str = include_str!("../web/app.css");
// 제품 채팅 터미널 (xterm.js 5.5.0 · addon-fit 0.10.0, MIT — web/vendor/XTERM-LICENSE). 오프라인에서도 되게 내장한다
const XTERM_JS: &str = include_str!("../web/vendor/xterm.js");
const XTERM_CSS: &str = include_str!("../web/vendor/xterm.css");
const XTERM_FIT_JS: &str = include_str!("../web/vendor/addon-fit.js");
// 다이어그램 (mermaid 12.3.0, MIT — web/vendor/MERMAID-LICENSE). 오프라인에서도 되게 내장한다
const MERMAID_JS: &str = include_str!("../web/vendor/mermaid.min.js");
// 탐색기 코드 에디터 (CodeMirror 5.65.20, MIT — web/vendor/CODEMIRROR-LICENSE). 모드 21종·애드온 7종을 각각 한 파일로 묶었다
const CM_JS: &str = include_str!("../web/vendor/cm.js");
const CM_CSS: &str = include_str!("../web/vendor/cm.css");
const CM_MODES_JS: &str = include_str!("../web/vendor/cm-modes.js");
const CM_ADDONS_JS: &str = include_str!("../web/vendor/cm-addons.js");
const EDITOR_HTML: &str = include_str!("../web/editor.html");
const EDITOR_JS: &str = include_str!("../web/editor.js");
const EDITOR_CSS: &str = include_str!("../web/editor.css");

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/", get(|| async { Redirect::temporary("/app/") }))
        .route("/app", get(|| async { Redirect::permanent("/app/") }))
        .route("/app/", get(index))
        // 아이콘은 화면 주소(`/app/{*path}`)보다 먼저 잡힌다 (고정 경로가 우선)
        .route("/app/icon", get(brand::icon))
        .route("/app/icon.png", get(brand::icon_png))
        .route("/favicon.ico", get(brand::icon))
        .route("/app/{*path}", get(app_path))
        .route("/v1/web", get(web_get).put(web_put))
        .route(
            "/v1/web/brand",
            get(brand::get).put(brand::put).layer(axum::extract::DefaultBodyLimit::max(brand::BODY_MAX)),
        )
}

/* xita 웹 켜기·끄기
 * 변경 전 정책: 데몬이 떠 있으면 xita 웹(`/app`)과 사이드바 API(`/v1/dev`, 터미널 포함)가 늘 열려 있었다.
 * 변경 후 정책: settings.toml `web = false` 면 둘 다 막는다 (`/app` 은 꺼져 있다는 안내 페이지, `/v1/dev` 는 403).
 *   끌 때 열려 있던 웹 터미널도 모두 닫는다. xita 데스크탑 설정이 `PUT /v1/web` 로 바꾼다. 적지 않았으면 켬(이전과 같음).
 * 변경 이유: 웹 터미널이 생겨 토큰이 곧 셸 권한이 되었으니, 웹을 안 쓰면 아예 닫아 둘 수 있게 (사용자 요청).
 * 영향 범위: `/app/…`·`/v1/dev/…` 요청과 `xita web`. 데몬의 다른 API(xita cli·xita 데스크탑이 쓰는)는 그대로. */
/* 파비콘도 함께 닫기 (변경)
 * 변경 전 정책: 웹을 끄면 `/app/…`·`/v1/dev/…` 만 막았다 (`/favicon.ico` 경로는 없었다).
 * 변경 후 정책: 새로 생긴 `/favicon.ico`(웹 아이콘)도 같이 막는다. 이름·아이콘 설정 API(`/v1/web/brand`)는 막지 않아
 *   꺼 둔 채로도 xita 데스크탑에서 바꿀 수 있다.
 * 변경 이유: 웹 이름·아이콘 기능 (소유자 2026-11-13) — 꺼 두면 웹에 딸린 것은 모두 닫는다.
 * 영향 범위: `/favicon.ico` 하나. */
pub fn gated(path: &str) -> bool {
    path == "/app" || path.starts_with("/app/") || path.starts_with("/v1/dev/") || path == "/favicon.ico"
}

pub fn enabled(home: &Path) -> bool {
    settings::load(home).web_enabled()
}

/// 꺼져 있을 때의 응답. 안내 페이지 제목은 설정한 웹 이름 (데몬은 `config::home()` 을 `$XITA_HOME` 으로 띄운다)
pub fn off(path: &str) -> Response {
    if path.starts_with("/v1/") {
        return err(StatusCode::FORBIDDEN, "xita web is turned off (xita 데스크탑 설정 › xita 웹)").into_response();
    }
    (
        StatusCode::FORBIDDEN,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")],
        off_page(&brand::title(&xita_harness::config::home())),
    )
        .into_response()
}

/* 꺼짐 안내 페이지 이름 (변경)
 * 변경 전 정책: 탭 이름이 'Xita' 로 고정이었다.
 * 변경 후 정책: 설정한 웹 이름(HTML 이스케이프)을 탭 이름으로 쓴다. 안내 문구는 그대로.
 * 변경 이유: 웹 이름·아이콘 기능 (소유자 2026-11-13) — 웹의 모든 화면이 같은 이름을 쓰게.
 * 영향 범위: 웹을 꺼 두었을 때의 `/app/…` 안내 페이지. */
fn off_page(title: &str) -> String {
    format!(
        r#"<!doctype html><html lang="ko"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><meta name="color-scheme" content="light dark"><title>{}</title>
<style>body{{font:15px/1.5 -apple-system,BlinkMacSystemFont,sans-serif;max-width:440px;margin:18vh auto;padding:0 16px;text-align:center}}p{{color:#888}}</style></head>
<body><h1>xita 웹이 꺼져 있습니다</h1><p>xita 데스크탑 › 설정 › xita 웹에서 켜면 이 화면을 쓸 수 있습니다.</p></body></html>"#,
        brand::html_escape(title)
    )
}

/// `remote`: 다른 기기에서 열 주소 (Tailscale 에 붙어 있을 때, 토큰은 싣지 않는다)
async fn web_get(State(st): State<Shared>, req: axum::http::Request<axum::body::Body>) -> Json<Value> {
    let port =
        req.headers().get("host").and_then(|h| h.to_str().ok()).and_then(|h| h.rsplit(':').next()).unwrap_or("4317");
    let remote = (settings::load(&st.home).tailscale != Some(false))
        .then(crate::tailscale_ip)
        .flatten()
        .map(|ip| format!("http://{ip}:{port}/app/"));
    Json(json!({"enabled": enabled(&st.home), "remote": remote}))
}

#[derive(Deserialize)]
struct WebPut {
    enabled: bool,
}

async fn web_put(State(st): State<Shared>, Json(body): Json<WebPut>) -> ApiResult<Json<Value>> {
    settings::update(&st.home, |s| s.web = if body.enabled { None } else { Some(false) })
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if !body.enabled {
        crate::devtools::close_all();
    }
    Ok(Json(json!({"enabled": enabled(&st.home)})))
}

/// 파일 이름 → 응답. 모르는 경로는 화면 주소일 수 있어 index 를 준다 (점이 있으면 404)
/// `gzip` 은 요청이 gzip 을 받는지, `etag` 는 브라우저가 들고 온 값(같으면 304).
pub fn asset(path: &str, gzip: bool, etag: Option<&str>) -> Response {
    let (body, ctype) = match path {
        "" | "index.html" => (INDEX, "text/html; charset=utf-8"),
        "app.js" => (APP_JS, "text/javascript; charset=utf-8"),
        "app.css" => (APP_CSS, "text/css; charset=utf-8"),
        "vendor/xterm.js" => (XTERM_JS, "text/javascript; charset=utf-8"),
        "vendor/xterm.css" => (XTERM_CSS, "text/css; charset=utf-8"),
        "vendor/addon-fit.js" => (XTERM_FIT_JS, "text/javascript; charset=utf-8"),
        "vendor/mermaid.min.js" => (MERMAID_JS, "text/javascript; charset=utf-8"),
        "vendor/cm.js" => (CM_JS, "text/javascript; charset=utf-8"),
        "vendor/cm.css" => (CM_CSS, "text/css; charset=utf-8"),
        "vendor/cm-modes.js" => (CM_MODES_JS, "text/javascript; charset=utf-8"),
        "vendor/cm-addons.js" => (CM_ADDONS_JS, "text/javascript; charset=utf-8"),
        "editor.html" => (EDITOR_HTML, "text/html; charset=utf-8"),
        "editor.js" => (EDITOR_JS, "text/javascript; charset=utf-8"),
        "editor.css" => (EDITOR_CSS, "text/css; charset=utf-8"),
        p if p.contains('.') => return (StatusCode::NOT_FOUND, "not found").into_response(),
        _ => (INDEX, "text/html; charset=utf-8"),
    };
    /* 큰 자산 전송 (새, 2026-11-18)
     * 변경 전 정책: 자산을 늘 원문 그대로, Cache-Control: no-cache 로 보냈다. mermaid(5.3MB)를 그냥 넣으면
     *   화면을 열 때마다 5.3MB 가 나간다(특히 원격 접속).
     * 변경 후 정책: gzip 을 받는 요청에는 압축해서 보내고(한 번 압축해 메모리에 둔다), ETag 가 같으면 304 로 끝낸다.
     *   ETag 는 내용 해시라 빌드가 바뀌면 저절로 바뀐다. 압축을 못 받는 요청은 전처럼 원문을 받는다.
     * 변경 이유: 다이어그램을 오프라인 내장으로 넣되 전송 비용을 낮춘다 (소유자 승인 2026-11-18).
     * 영향 범위: `/app/` 정적 자산 응답만. API·index 응답은 그대로다. */
    let tag = asset_tag(path, body);
    let mut res = if etag == Some(tag.as_str()) {
        StatusCode::NOT_MODIFIED.into_response()
    } else if gzip && body.len() > 1024 && !asset_gzip(path, body).is_empty() {
        let packed = asset_gzip(path, body);
        res_headers(
            packed.into_response(),
            &[(header::CONTENT_ENCODING, "gzip".to_string()), (header::CONTENT_TYPE, ctype.to_string())],
        )
    } else {
        res_headers(body.into_response(), &[(header::CONTENT_TYPE, ctype.to_string())])
    };
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-cache"));
    h.insert(header::VARY, header::HeaderValue::from_static("Accept-Encoding"));
    if let Ok(v) = header::HeaderValue::from_str(&tag) {
        h.insert(header::ETAG, v);
    }
    res
}

/// 응답에 머리칸을 덧씌운다 (값이 잘못되면 그 칸만 건너뛴다)
fn res_headers(mut res: Response, pairs: &[(header::HeaderName, String)]) -> Response {
    for (k, v) in pairs {
        if let Ok(v) = header::HeaderValue::from_str(v) {
            res.headers_mut().insert(k, v);
        }
    }
    res
}

/// 자산 내용으로 만든 ETag (경로 + 길이 + 해시 — 빌드가 바뀌면 바뀐다)
fn asset_tag(path: &str, body: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    body.hash(&mut h);
    format!("\"{}-{:x}-{:x}\"", path.replace('/', "-"), body.len(), h.finish())
}

/// 압축해 둔 자산 (처음 부를 때 한 번만 압축한다). 실패하면 빈 값 — 부르는 쪽이 원문으로 보낸다.
fn asset_gzip(path: &str, body: &str) -> &'static [u8] {
    use std::io::Write;
    use std::sync::OnceLock;
    // 정해진 자산 몇 개만 담으므로 프로세스가 살아 있는 동안 두면 된다
    static PACKED: OnceLock<std::sync::Mutex<std::collections::HashMap<String, &'static [u8]>>> = OnceLock::new();
    let map = PACKED.get_or_init(Default::default);
    let mut map = map.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(v) = map.get(path) {
        return v;
    }
    let packed: &'static [u8] = (|| {
        let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(body.as_bytes()).ok()?;
        Some(Box::leak(z.finish().ok()?.into_boxed_slice()) as &'static [u8])
    })()
    .unwrap_or(&[]);
    map.insert(path.to_string(), packed);
    packed
}

/* API 응답 압축 (새, 2026-12-11)
 * 변경 전 정책: API(JSON) 응답은 늘 원문으로 나갔다. `/v1/ws/pull` 하나가 1.4MB 라 원격(Tailscale)으로 열면 첫 화면이 느렸다.
 * 변경 후 정책: 요청이 gzip 을 받고 응답이 1KB 넘는 JSON(200)이면 빠른 gzip 으로 보낸다. 스트림(text/event-stream)·웹소켓·
 *   이미 압축한 응답·오류 응답은 건드리지 않는다. gzip 을 요청하지 않는 클라이언트(xita cli)는 전처럼 원문을 받는다.
 * 변경 이유: 웹 새로고침 첫 화면 개선 (사용자 2026-12-11).
 * 영향 범위: 모든 API 의 JSON 응답 전송 방식. 내용·상태 코드는 그대로다. */
pub async fn gzip_json(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    use std::io::Write;
    let gzip =
        req.headers().get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).is_some_and(|v| v.contains("gzip"));
    let res = next.run(req).await;
    let json = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.starts_with("application/json"));
    if !gzip || !json || res.status() != StatusCode::OK || res.headers().contains_key(header::CONTENT_ENCODING) {
        return res;
    }
    let (mut parts, body) = res.into_parts();
    let raw = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(b) => b,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("response body: {e}")).into_response(),
    };
    parts.headers.insert(header::VARY, header::HeaderValue::from_static("Accept-Encoding"));
    if raw.len() <= 1024 {
        return Response::from_parts(parts, axum::body::Body::from(raw));
    }
    let mut z = flate2::write::GzEncoder::new(Vec::with_capacity(raw.len() / 4), flate2::Compression::fast());
    let packed = match z.write_all(&raw).and_then(|()| z.finish()) {
        Ok(p) => p,
        // 압축에 실패하면 원문 그대로
        Err(_) => return Response::from_parts(parts, axum::body::Body::from(raw)),
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(header::CONTENT_ENCODING, header::HeaderValue::from_static("gzip"));
    Response::from_parts(parts, axum::body::Body::from(packed))
}

async fn app_path(
    st: State<Shared>,
    addr: axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: axum::http::HeaderMap,
    UrlPath(p): UrlPath<String>,
) -> Response {
    // 화면 주소(점 없는 경로)는 index 를 준다
    if p.is_empty() || p == "index.html" || !p.contains('.') {
        return index(st, addr, headers).await;
    }
    let gzip = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).is_some_and(|v| v.contains("gzip"));
    let etag = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok());
    asset(&p, gzip, etag)
}

/*
 * 변경 전 정책: 페이지는 주소 `#token=` 으로만 토큰을 받았다. 주소만 치고 들어오면 "xita web 으로 여세요" 안내만 보였다.
 * 변경 후 정책: 이 맥(loopback)이나 Tailscale 기기(100.64.0.0/10)에서, 주소 이름(Host)도 127.0.0.1·localhost·[::1]·이 맥의 Tailscale IP 일 때
 *   index 에 토큰을 넣어 준다 (`window.XITA_TOKEN`). 주소만 열면 바로 xita 웹이 뜬다. 그 밖(다른 이름으로 온 요청·다른 대역)은 전과 같다.
 *   Host 를 보는 것은 다른 사이트가 DNS 를 이 맥으로 돌려 페이지를 같은 출처로 읽는 공격(DNS rebinding)을 막기 위해서다.
 * 변경 이유: 웹은 바로 떠야 한다 (소유자 요청 2026-11-03). 다른 기기는 내 Tailscale 기기만 닿는다 (소유자 결정).
 * 영향 범위: `/app/` index 응답 (no-store). API 의 토큰 검사는 그대로다.
 */
async fn index(
    State(st): State<Shared>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: axum::http::HeaderMap,
) -> Response {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    // 저장된 웹 이름·아이콘 (`brand::index_html`)
    let page = brand::index_html(&st.home, INDEX);
    if !trusted(addr.ip(), host) {
        return ([(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")], page)
            .into_response();
    }
    let script = format!(
        "<script>window.XITA_TOKEN={}</script></head>",
        serde_json::to_string(&st.token).unwrap_or_else(|_| "null".into())
    );
    let body = page.replacen("</head>", &script, 1);
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], body).into_response()
}

/// 토큰을 넣어 줄 요청: 이 맥이나 Tailscale 에서, 주소 이름도 그 주소 그대로
fn trusted(peer: std::net::IpAddr, host: &str) -> bool {
    let name =
        host.rsplit_once(':').map_or(host, |(h, port)| if port.chars().all(|c| c.is_ascii_digit()) { h } else { host });
    let peer_ok = peer.is_loopback() || matches!(peer, std::net::IpAddr::V4(v4) if crate::is_tailscale(v4));
    let name_ok = matches!(name, "127.0.0.1" | "localhost" | "[::1]")
        || name.parse::<std::net::Ipv4Addr>().is_ok_and(crate::is_tailscale);
    peer_ok && name_ok
}

/* 파비콘 토큰 없이 (변경)
 * 변경 전 정책: 토큰 없이 받는 경로는 `/`·`/health`·`/app/…`(정적 파일)·AdMob 동의 콜백이었다.
 * 변경 후 정책: `/favicon.ico` 도 토큰 없이 준다 (지금 웹 아이콘). `/app/icon`·`/app/icon.png` 는 원래 `/app/…` 라 열려 있다.
 *   아이콘에는 데이터가 없고, 이름·아이콘을 바꾸는 `/v1/web/brand` 는 그대로 토큰이 필요하다.
 * 변경 이유: 브라우저는 파비콘·홈 화면 아이콘을 Bearer 헤더 없이 받는다 (소유자 2026-11-13 웹 이름·아이콘).
 * 영향 범위: `/favicon.ico` 하나. */
/// 토큰 없이 통과하는 경로 (정적 웹 파일·아이콘, AdMob 동의 콜백)
pub fn is_public(path: &str) -> bool {
    path == "/"
        || path == "/health"
        || path == "/app"
        || path.starts_with("/app/")
        || path == "/favicon.ico"
        || path == "/v1/portfolio/admob/callback"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_goes_only_to_this_mac_and_tailscale_by_their_own_address() {
        let lo: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let ts: std::net::IpAddr = "100.101.2.3".parse().unwrap();
        let lan: std::net::IpAddr = "192.168.0.5".parse().unwrap();
        assert!(trusted(lo, "127.0.0.1:4317"));
        assert!(trusted(lo, "localhost:4317"));
        assert!(trusted(ts, "100.101.2.3:4317"));
        assert!(!trusted(lo, "evil.example:4317"), "DNS rebinding");
        assert!(!trusted(lan, "192.168.0.5:4317"), "LAN is not trusted");
        assert!(!trusted(ts, "my-mac.tail1234.ts.net:4317"), "only the bare IP");
    }

    #[test]
    fn serves_assets_with_types() {
        let r = asset("app.js", false, None);
        assert_eq!(r.headers()[header::CONTENT_TYPE], "text/javascript; charset=utf-8");
        assert_eq!(asset("app.css", false, None).headers()[header::CONTENT_TYPE], "text/css; charset=utf-8");
        assert_eq!(asset("vendor/xterm.js", false, None).status(), StatusCode::OK);
        assert_eq!(asset("vendor/xterm.css", false, None).headers()[header::CONTENT_TYPE], "text/css; charset=utf-8");
        assert_eq!(asset("vendor/mermaid.min.js", false, None).status(), StatusCode::OK, "다이어그램 자산도 내장");
        // 탐색기 코드 에디터 (CodeMirror 벤더링 + 에디터 페이지)
        assert_eq!(asset("vendor/cm.js", false, None).status(), StatusCode::OK);
        assert_eq!(asset("vendor/cm-modes.js", false, None).status(), StatusCode::OK);
        assert_eq!(asset("vendor/cm-addons.js", false, None).status(), StatusCode::OK);
        assert_eq!(asset("vendor/cm.css", false, None).headers()[header::CONTENT_TYPE], "text/css; charset=utf-8");
        assert_eq!(asset("editor.html", false, None).headers()[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert_eq!(asset("editor.js", false, None).status(), StatusCode::OK);
        assert_eq!(asset("editor.css", false, None).status(), StatusCode::OK);
        assert_eq!(asset("", false, None).headers()[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert_eq!(asset("products/x", false, None).status(), StatusCode::OK, "화면 주소는 index");
        assert_eq!(asset("secret.txt", false, None).status(), StatusCode::NOT_FOUND);
    }

    /// 큰 자산은 gzip 으로 보내고, 같은 ETag 면 다시 보내지 않는다
    #[tokio::test]
    async fn big_assets_go_compressed_and_revalidate() {
        use axum::body::to_bytes;
        let plain = asset("vendor/mermaid.min.js", false, None);
        let tag = plain.headers()[header::ETAG].to_str().unwrap().to_string();
        assert!(plain.headers().get(header::CONTENT_ENCODING).is_none(), "gzip 을 못 받으면 원문");
        let raw = to_bytes(plain.into_body(), usize::MAX).await.unwrap();
        assert_eq!(raw.len(), MERMAID_JS.len());

        let gz = asset("vendor/mermaid.min.js", true, None);
        assert_eq!(gz.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(gz.headers()[header::ETAG].to_str().unwrap(), tag, "압축해도 ETag 는 같다");
        let packed = to_bytes(gz.into_body(), usize::MAX).await.unwrap();
        assert!(packed.len() < raw.len() / 2, "압축이 실제로 줄어야 한다: {} → {}", raw.len(), packed.len());
        // gzip 매직 넘버
        assert_eq!(&packed[..2], &[0x1f, 0x8b]);
        // 압축을 푼 결과가 원문과 같은지
        use std::io::Read;
        let mut out = String::new();
        flate2::read::GzDecoder::new(&packed[..]).read_to_string(&mut out).unwrap();
        assert_eq!(out, MERMAID_JS);

        let again = asset("vendor/mermaid.min.js", true, Some(&tag));
        assert_eq!(again.status(), StatusCode::NOT_MODIFIED);
        assert!(to_bytes(again.into_body(), usize::MAX).await.unwrap().is_empty(), "304 는 본문이 없다");
        // 1KB 넘는 자산은 모두 압축 대상이다 (addon-fit 1.4KB 도)
        assert_eq!(asset("vendor/addon-fit.js", true, None).headers()[header::CONTENT_ENCODING], "gzip");
    }

    /// 큰 JSON 만 gzip 으로, 작은 JSON·스트림·오류·gzip 안 받는 요청은 원문으로
    #[tokio::test]
    async fn api_json_goes_gzipped_only_when_asked_and_big() {
        use std::io::Read;
        let big = json!({"items": (0..400).map(|i| format!("항목 {i}")).collect::<Vec<_>>()});
        let big_text = big.to_string();
        let b = big.clone();
        let app = Router::new()
            .route("/big", get(move || async move { Json(b) }))
            .route("/small", get(|| async { Json(json!({"ok": true})) }))
            .route(
                "/stream",
                get(|| async { ([(header::CONTENT_TYPE, "text/event-stream")], "data: x\n\n".repeat(500)) }),
            )
            .route("/missing", get(|| async { err(StatusCode::NOT_FOUND, "x".repeat(2000)) }))
            .layer(axum::middleware::from_fn(gzip_json));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(l, app).await;
        });
        let c = reqwest::Client::new();
        let get_gz = |p: &str| c.get(format!("{base}{p}")).header("accept-encoding", "gzip").send();

        let r = get_gz("/big").await.unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["content-encoding"], "gzip");
        assert_eq!(r.headers()["vary"], "Accept-Encoding");
        assert_eq!(r.headers()["content-type"], "application/json");
        let packed = r.bytes().await.unwrap();
        assert!(packed.len() < big_text.len() / 2, "{} → {}", big_text.len(), packed.len());
        let mut out = String::new();
        flate2::read::GzDecoder::new(&packed[..]).read_to_string(&mut out).unwrap();
        assert_eq!(out, big_text, "풀면 원문과 같다");

        let r = c.get(format!("{base}/big")).send().await.unwrap();
        assert!(r.headers().get("content-encoding").is_none(), "gzip 을 요청하지 않으면 원문");
        assert_eq!(r.text().await.unwrap(), big_text);

        for p in ["/small", "/stream", "/missing"] {
            let r = get_gz(p).await.unwrap();
            assert!(r.headers().get("content-encoding").is_none(), "{p} 는 원문");
        }
        assert_eq!(get_gz("/missing").await.unwrap().status(), 404, "상태 코드는 그대로");
    }

    #[test]
    fn web_switch_gates_app_and_dev_only() {
        for p in ["/app", "/app/", "/app/app.js", "/app/icon", "/v1/dev/term", "/v1/dev/files", "/favicon.ico"] {
            assert!(gated(p), "{p}");
        }
        for p in ["/v1/web", "/v1/web/brand", "/v1/portfolio", "/v1/sessions", "/health", "/application"] {
            assert!(!gated(p), "{p}");
        }
        assert_eq!(off("/app/").status(), StatusCode::FORBIDDEN);
        assert_eq!(off("/v1/dev/files").status(), StatusCode::FORBIDDEN);
        let page = off_page("<내 웹>");
        assert!(page.contains("<title>&lt;내 웹&gt;</title>"), "{page}");
        assert!(page.contains("body{font:15px/1.5"), "CSS 중괄호가 그대로");
    }

    #[test]
    fn only_static_and_callback_skip_the_token() {
        for p in
            ["/health", "/app", "/app/", "/app/app.js", "/app/icon.png", "/favicon.ico", "/v1/portfolio/admob/callback"]
        {
            assert!(is_public(p), "{p}");
        }
        for p in [
            "/v1/portfolio",
            "/v1/providers",
            "/application",
            "/v1/portfolio/admob/auth",
            "/v1/ws/pull",
            "/v1/web/brand",
            "/favicon.ico.bak",
        ] {
            assert!(!is_public(p), "{p}");
        }
    }
}
