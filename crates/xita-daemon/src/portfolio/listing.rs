//! `/v1/store-listing/*` — Google Play 스토어 등록정보 (옛 `portfolio/tools/upload-store-listing.py` 이식).
//!
//! - 문구는 `xita_domain::listing` (제품 레코드 → 저장소 기본값). 이미지는 앱 저장소 `docs/store/` 의 파일이다.
//! - 순서: 점검 → edit → 언어별 문구 PUT → 아이콘·피처 그래픽 재등록 → 스크린샷 전량 삭제·재업로드 → commit.
//! - `dry_run` 은 아무것도 올리지 않는다. 올릴 내용을 로그로 보이고, Play 키가 있으면 라이브 문구와 비교한다 (edit 을 열어 읽고 커밋 없이 버린다).
//! - 카테고리·태그는 Play API 에 없어 Play Console 에서 직접 한다.
//! - 작업은 배포와 같은 작업표를 쓴다 (`/v1/deploy/jobs/{id}`, 제품마다 한 번에 하나, `track: "listing"`).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::extract::{ConnectInfo, Path as UrlPath, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use xita_domain::listing::{self, Listing, Text};

use super::{deploy, fail, google, keys};
use crate::Shared;

/// 작업표의 `track` 자리에 넣는 이름
pub const JOB_TRACK: &str = "listing";
/// Play 가 받는 휴대전화 스크린샷 수
const SCREENSHOTS_MIN: usize = 2;
const SCREENSHOTS_MAX: usize = 8;
/// 이미지 한 장 업로드 시간 상한
const IMAGE_SECS: u64 = 5 * 60;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/v1/store-listing/{product}", get(get_req).put(put_req))
        .route("/v1/store-listing/{product}/live", get(live_req))
        .route("/v1/store-listing/{product}/upload", post(upload_req))
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Opts {
    /// 올리지 않고 올릴 내용과 라이브 차이만 본다
    #[serde(default)]
    pub dry_run: bool,
    /// 문구만 올리고 이미지는 건드리지 않는다
    #[serde(default)]
    pub no_images: bool,
    /// 스토어에 실제로 올리는 것을 사람이 확인했다 (승인된 요청은 승인이 확인이다)
    #[serde(default)]
    pub confirmed: bool,
}

// ---- 이미지 파일 ---------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
struct LangAssets {
    feature: Option<PathBuf>,
    screenshots: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Assets {
    icon: Option<PathBuf>,
    langs: BTreeMap<String, LangAssets>,
}

fn short_lang(lang: &str) -> &str {
    lang.split('-').next().unwrap_or(lang)
}

/// `phone-screenshot-<한 자리>.png` 를 번호순으로 (옛 도구와 같은 규칙)
fn screenshots_in(dir: &Path) -> Vec<PathBuf> {
    let mut rows: Vec<(u32, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let n = name.strip_prefix("phone-screenshot-")?.strip_suffix(".png")?;
            if n.len() != 1 {
                return None;
            }
            Some((n.parse().ok()?, e.path()))
        })
        .collect();
    rows.sort();
    rows.into_iter().map(|(_, p)| p).collect()
}

/// 언어 폴더(`docs/store/<ko>/`)·언어 파일(`feature-graphic-<ko>.png`)이 있으면 그것, 없으면 기본 세트를 상속한다
fn assets(dir: &Path, l: &Listing) -> Assets {
    let store = dir.join("docs/store");
    let file = |name: &str| Some(store.join(name)).filter(|p| p.is_file());
    let langs = l
        .keys()
        .map(|lang| {
            let short = short_lang(lang);
            let localized = screenshots_in(&store.join(short));
            let screenshots = if localized.is_empty() { screenshots_in(&store) } else { localized };
            let feature = file(&format!("feature-graphic-{short}.png")).or_else(|| file("feature-graphic.png"));
            (lang.clone(), LangAssets { feature, screenshots })
        })
        .collect();
    Assets { icon: file("app-icon-512.png"), langs }
}

/*
 * 변경 전 정책: 옛 도구는 스크린샷이 없어도 기존 것을 전부 지운 뒤 0장을 올렸고, 기본 피처 그래픽 파일이 없으면 언어별 파일이 있어도 멈췄다.
 * 변경 후 정책: 이미지를 올릴 때는 아이콘·언어별 피처 그래픽·언어별 스크린샷 2~8장을 먼저 확인하고, 하나라도 어긋나면 edit 을 열기 전에 멈춘다.
 * 변경 이유: 스토어의 스크린샷이 지워지는 사고를 막고, 언어별 파일만 있는 앱도 올릴 수 있게 (2026-11-06).
 * 영향 범위: 이미지를 포함한 업로드. 문구만 올릴 때(`no_images`)는 보지 않는다.
 */
fn asset_problems(a: &Assets) -> Vec<String> {
    let mut out = Vec::new();
    if a.icon.is_none() {
        out.push("아이콘이 없습니다 (docs/store/app-icon-512.png)".to_string());
    }
    for (lang, x) in &a.langs {
        if x.feature.is_none() {
            out.push(format!("{lang} 피처 그래픽이 없습니다 (docs/store/feature-graphic.png)"));
        }
        let n = x.screenshots.len();
        if !(SCREENSHOTS_MIN..=SCREENSHOTS_MAX).contains(&n) {
            out.push(format!("{lang} 스크린샷이 {n}장입니다 ({SCREENSHOTS_MIN}~{SCREENSHOTS_MAX}장이어야 합니다)"));
        }
    }
    out
}

/// 아이콘을 올리는 언어: 기본 언어인 ko-KR, 없으면 첫 언어
fn icon_lang(l: &Listing) -> Option<&str> {
    if l.contains_key("ko-KR") { Some("ko-KR") } else { l.keys().next().map(String::as_str) }
}

fn rel(dir: &Path, p: &Path) -> String {
    p.strip_prefix(dir).unwrap_or(p).display().to_string()
}

fn assets_json(dir: &Path, a: &Assets) -> Value {
    let langs: serde_json::Map<String, Value> = a
        .langs
        .iter()
        .map(|(lang, x)| {
            let shots: Vec<String> = x.screenshots.iter().map(|p| rel(dir, p)).collect();
            (lang.clone(), json!({"feature": x.feature.as_deref().map(|p| rel(dir, p)), "screenshots": shots}))
        })
        .collect();
    json!({"icon": a.icon.as_deref().map(|p| rel(dir, p)), "langs": langs})
}

// ---- 라이브 문구 ---------------------------------------------------------------------

fn live_from(v: &Value) -> Listing {
    let text = |x: &Value, k: &str| x[k].as_str().unwrap_or_default().to_string();
    v["listings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| {
            let lang = x["language"].as_str()?.to_string();
            let t = Text {
                title: text(x, "title"),
                short: text(x, "shortDescription"),
                full: text(x, "fullDescription"),
                keywords: vec![],
            };
            Some((lang, t))
        })
        .collect()
}

/// 스토어의 지금 문구. edit 을 열어 읽고 커밋 없이 버린다 (스토어에 영향 없음)
async fn read_live(http: &reqwest::Client, token: &str, pkg: &str) -> Result<Listing, String> {
    let Ok(_edit) = google::edit_lock(pkg).try_lock_owned() else {
        return Err("이 앱의 배포·업로드가 돌고 있어 라이브 문구를 읽지 않습니다".into());
    };
    let base = format!("{}/applications/{pkg}/edits", deploy::PLAY_API);
    let edit = google::send_json(http.post(&base).bearer_auth(token).json(&json!({}))).await?;
    let eid = edit["id"].as_str().ok_or("edit id 없음")?.to_string();
    let listings = google::send_json(http.get(format!("{base}/{eid}/listings")).bearer_auth(token)).await;
    let _ = http.delete(format!("{base}/{eid}")).bearer_auth(token).send().await;
    Ok(live_from(&listings?))
}

fn norm(s: &str) -> String {
    s.replace("\r\n", "\n").trim().to_string()
}

fn clip(s: &str) -> String {
    s.chars().take(120).collect()
}

/// 처음 다른 줄 (우리 쪽, 라이브 쪽). 같으면 None
fn first_diff(ours: &str, live: &str) -> Option<(String, String)> {
    let (a, b) = (norm(ours), norm(live));
    if a == b {
        return None;
    }
    let (mut x, mut y) = (a.lines(), b.lines());
    loop {
        match (x.next(), y.next()) {
            (Some(p), Some(q)) if p == q => {}
            (p, q) => return Some((clip(p.unwrap_or_default()), clip(q.unwrap_or_default()))),
        }
    }
}

/// 언어별 차이. `state`: same | changed | new(스토어에 없음) | live_only(스토어에만 있음, 올려도 그대로)
fn diff(ours: &Listing, live: &Listing) -> Vec<Value> {
    let langs: std::collections::BTreeSet<&String> = ours.keys().chain(live.keys()).collect();
    langs
        .into_iter()
        .map(|lang| match (ours.get(lang), live.get(lang)) {
            (Some(a), Some(b)) => {
                let fields: Vec<Value> =
                    [("title", &a.title, &b.title), ("short", &a.short, &b.short), ("full", &a.full, &b.full)]
                        .into_iter()
                        .filter_map(|(field, x, y)| {
                            first_diff(x, y).map(|(o, l)| json!({"field": field, "ours": o, "live": l}))
                        })
                        .collect();
                json!({"lang": lang, "state": if fields.is_empty() { "same" } else { "changed" }, "fields": fields})
            }
            (Some(_), None) => json!({"lang": lang, "state": "new", "fields": []}),
            _ => json!({"lang": lang, "state": "live_only", "fields": []}),
        })
        .collect()
}

// ---- 업로드 ---------------------------------------------------------------------------

/// Play 주소 (테스트는 가짜 서버로 바꾼다)
struct Endpoints {
    api: String,
    upload: String,
}

impl Endpoints {
    fn play() -> Self {
        Self { api: deploy::PLAY_API.into(), upload: deploy::PLAY_UPLOAD.into() }
    }
}

fn listing_body(lang: &str, t: &Text) -> Value {
    json!({"language": lang, "title": t.title, "fullDescription": t.full, "shortDescription": t.short})
}

/// 지운다. 지울 것이 없으면(404) 그대로 넘어간다
async fn delete_allow_missing(http: &reqwest::Client, token: &str, url: String) -> Result<(), String> {
    let res =
        http.delete(url).bearer_auth(token).send().await.map_err(|e| format!("연결 실패: {}", e.without_url()))?;
    let status = res.status();
    if status.is_success() || status.as_u16() == 404 {
        return Ok(());
    }
    let body = res.text().await.unwrap_or_default();
    Err(google::http_error(status, &body))
}

async fn post_png(http: &reqwest::Client, token: &str, url: String, file: &Path) -> Result<(), String> {
    let bytes = tokio::fs::read(file).await.map_err(|e| format!("{}: {e}", file.display()))?;
    google::send_json(http.post(url).bearer_auth(token).header(reqwest::header::CONTENT_TYPE, "image/png").body(bytes))
        .await
        .map(|_| ())
}

/// commit. 앱 상태 때문에 자동 검토 제출을 거부하면 제출 없이 다시 commit 한다. 검토로 보냈으면 true
async fn commit(http: &reqwest::Client, token: &str, edit_url: &str) -> Result<bool, String> {
    match google::send_json(deploy::commit_req(http, format!("{edit_url}:commit"), token)).await {
        Ok(_) => Ok(true),
        Err(e) if e.contains("changesNotSentForReview") || e.contains("cannot be sent for review") => {
            google::send_json(deploy::commit_req(
                http,
                format!("{edit_url}:commit?changesNotSentForReview=true"),
                token,
            ))
            .await
            .map_err(|e| format!("commit 실패: {e}"))?;
            Ok(false)
        }
        Err(e) => Err(format!("commit 실패: {e}")),
    }
}

/// edit 하나에 문구·이미지를 넣고 commit 한다. 검토로 보냈으면 true
#[allow(clippy::too_many_arguments)]
async fn fill_and_commit(
    job: &str,
    http: &reqwest::Client,
    ep: &Endpoints,
    token: &str,
    pkg: &str,
    eid: &str,
    l: &Listing,
    a: &Assets,
    no_images: bool,
) -> Result<bool, String> {
    let edit_url = format!("{}/applications/{pkg}/edits/{eid}", ep.api);
    let api = format!("{edit_url}/listings");
    let up = format!("{}/applications/{pkg}/edits/{eid}/listings", ep.upload);
    for (lang, t) in l {
        google::send_json(http.put(format!("{api}/{lang}")).bearer_auth(token).json(&listing_body(lang, t)))
            .await
            .map_err(|e| format!("{lang} 문구 등록 실패: {e}"))?;
        deploy::log(job, format!("{lang} 문구 등록"));
    }
    if !no_images {
        let images = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(IMAGE_SECS))
            .build()
            .map_err(|e| e.to_string())?;
        if let (Some(lang), Some(icon)) = (icon_lang(l), &a.icon) {
            delete_allow_missing(http, token, format!("{api}/{lang}/icon")).await?;
            post_png(&images, token, format!("{up}/{lang}/icon?uploadType=media"), icon)
                .await
                .map_err(|e| format!("아이콘 등록 실패: {e}"))?;
            deploy::log(job, "아이콘 등록");
        }
        for (lang, x) in &a.langs {
            if let Some(feature) = &x.feature {
                delete_allow_missing(http, token, format!("{api}/{lang}/featureGraphic")).await?;
                post_png(&images, token, format!("{up}/{lang}/featureGraphic?uploadType=media"), feature)
                    .await
                    .map_err(|e| format!("{lang} 피처 그래픽 등록 실패: {e}"))?;
                deploy::log(job, format!("{lang} 피처 그래픽 등록"));
            }
            // 여러 장 이미지는 image id 로만 지운다 (옛 도구와 같다)
            let shots = format!("{api}/{lang}/phoneScreenshots");
            let existing = google::send_json(http.get(&shots).bearer_auth(token))
                .await
                .map_err(|e| format!("{lang} 스크린샷 조회 실패: {e}"))?;
            for img in existing["images"].as_array().into_iter().flatten() {
                if let Some(id) = img["id"].as_str() {
                    delete_allow_missing(http, token, format!("{shots}/{id}")).await?;
                }
            }
            for shot in &x.screenshots {
                post_png(&images, token, format!("{up}/{lang}/phoneScreenshots?uploadType=media"), shot)
                    .await
                    .map_err(|e| format!("{lang} 스크린샷 등록 실패: {e}"))?;
            }
            deploy::log(job, format!("{lang} 스크린샷 {}장 등록", x.screenshots.len()));
        }
    }
    commit(http, token, &edit_url).await
}

/// 새 edit 으로 한 번 올린다. 실패하면 edit 을 버린다 (commit 전에는 스토어에 영향 없음)
#[allow(clippy::too_many_arguments)]
async fn upload_once(
    job: &str,
    http: &reqwest::Client,
    ep: &Endpoints,
    token: &str,
    pkg: &str,
    l: &Listing,
    a: &Assets,
    no_images: bool,
) -> Result<bool, String> {
    let base = format!("{}/applications/{pkg}/edits", ep.api);
    let edit = google::send_json(http.post(&base).bearer_auth(token).json(&json!({}))).await?;
    let eid = edit["id"].as_str().ok_or("edit id 없음")?.to_string();
    let out = fill_and_commit(job, http, ep, token, pkg, &eid, l, a, no_images).await;
    if out.is_err() {
        let _ = http.delete(format!("{base}/{eid}")).bearer_auth(token).send().await;
    }
    out
}

struct Plan {
    dir: PathBuf,
    pkg: String,
    key: Option<PathBuf>,
    listing: Listing,
    source: &'static str,
    assets: Assets,
    problems: Vec<String>,
}

fn plan(st: &Shared, product: &str, o: &Opts) -> Result<Plan, String> {
    let dir = deploy::android_dir(&st.ws, product)?;
    let (listing, source) = listing::load(&st.ws, product)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{product} 의 등록정보가 없습니다"))?;
    let pkg = deploy::package_of(&dir).ok_or("applicationId 를 읽지 못했습니다")?;
    let assets = assets(&dir, &listing);
    let mut problems = listing::problems(&listing);
    if !o.no_images {
        problems.extend(asset_problems(&assets));
    }
    let key = deploy::play_key_for(&dir, keys(&st.home).play);
    Ok(Plan { dir, pkg, key, listing, source, assets, problems })
}

fn log_plan(job: &str, p: &Plan, o: &Opts) {
    deploy::log(job, format!("앱 {} · {} · 문구 출처 {}", p.pkg, p.dir.display(), p.source));
    for (lang, t) in &p.listing {
        deploy::log(
            job,
            format!(
                "{lang} 앱 이름 {}/{} · 짧은 설명 {}/{} · 자세한 설명 {}/{}",
                t.title.chars().count(),
                listing::TITLE_MAX,
                t.short.chars().count(),
                listing::SHORT_MAX,
                t.full.chars().count(),
                listing::FULL_MAX
            ),
        );
    }
    if o.no_images {
        deploy::log(job, "이미지는 올리지 않습니다");
        return;
    }
    deploy::log(job, format!("아이콘 {}", if p.assets.icon.is_some() { "있음" } else { "없음" }));
    for (lang, x) in &p.assets.langs {
        let feature = x.feature.as_deref().map_or("없음".to_string(), |f| rel(&p.dir, f));
        deploy::log(job, format!("{lang} 피처 그래픽 {feature} · 스크린샷 {}장", x.screenshots.len()));
    }
}

/// 올리지 않고 올릴 내용과 라이브 차이만 남긴다
async fn rehearse(job: &str, p: &Plan) -> Value {
    for problem in &p.problems {
        deploy::log(job, format!("! {problem}"));
    }
    let mut out = json!({"dry_run": true, "package": p.pkg, "source": p.source, "problems": p.problems});
    let Some(key) = &p.key else {
        deploy::log(job, "Play 키가 없어 라이브 비교는 건너뜁니다");
        out["live"] = json!({"checked": false, "error": "Play 키 없음"});
        return out;
    };
    let http = google::client();
    let live = match google::play_token(&http, key).await {
        Ok(token) => read_live(&http, &token, &p.pkg).await,
        Err(e) => Err(e),
    };
    out["live"] = match live {
        Ok(live) => {
            let rows = diff(&p.listing, &live);
            for r in &rows {
                let fields: Vec<&str> =
                    r["fields"].as_array().into_iter().flatten().filter_map(|f| f["field"].as_str()).collect();
                let lang = r["lang"].as_str().unwrap_or_default();
                deploy::log(
                    job,
                    match r["state"].as_str() {
                        Some("same") => format!("{lang} 라이브와 같음"),
                        Some("changed") => format!("{lang} 라이브와 다름: {}", fields.join(", ")),
                        Some("new") => format!("{lang} 스토어에 없는 언어"),
                        _ => format!("{lang} 스토어에만 있는 언어 (올려도 그대로 둡니다)"),
                    },
                );
            }
            let changed = rows.iter().filter(|r| r["state"] == "changed" || r["state"] == "new").count();
            json!({"checked": true, "changed": changed, "langs": rows})
        }
        Err(e) => {
            deploy::log(job, format!("! 라이브 문구를 읽지 못했습니다: {e}"));
            json!({"checked": false, "error": e})
        }
    };
    out
}

async fn run(job: &str, p: &Plan, o: &Opts) -> Result<Value, String> {
    log_plan(job, p, o);
    if o.dry_run {
        deploy::log(job, "리허설: 아무것도 올리지 않습니다");
        return Ok(rehearse(job, p).await);
    }
    let key = p.key.as_deref().ok_or("Play 키가 없습니다")?;
    let http = google::client();
    let token = google::play_token(&http, key).await?;
    // edit 을 여는 순간부터 commit 까지 이 앱의 다른 edit(트랙 조회)을 막는다
    let _edit = google::edit_lock(&p.pkg).lock_owned().await;
    let ep = Endpoints::play();
    let mut attempt = 0;
    let sent = loop {
        attempt += 1;
        match upload_once(job, &http, &ep, &token, &p.pkg, &p.listing, &p.assets, o.no_images).await {
            Err(e) if attempt == 1 && deploy::edit_expired(&e) => {
                deploy::log(job, "edit 이 만료돼 처음부터 다시 올립니다 (다른 곳에서 같은 앱의 edit 을 열었습니다)");
            }
            other => break other?,
        }
    };
    deploy::log(
        job,
        if sent {
            "✓ commit 완료 · Play 검토 뒤 스토어에 반영됩니다"
        } else {
            "✓ commit 완료 · 자동 검토 제출이 안 되는 상태라 Play Console 에서 검토로 보내야 합니다"
        },
    );
    let langs: Vec<&String> = p.listing.keys().collect();
    Ok(
        json!({"package": p.pkg, "source": p.source, "languages": langs, "images": !o.no_images, "sent_for_review": sent}),
    )
}

/*
 * 변경 전 정책: 등록정보 업로드는 옛 저장소의 `upload-store-listing.py` 에만 있었고 문구도 그 저장소 파일에서 읽었다. 확인 없이 바로 올렸다.
 * 변경 후 정책: 데몬이 작업 하나로 올린다. 실제 업로드는 `confirmed`(사람 확인 또는 승인된 요청)가 있어야 시작하고, 문구·이미지 점검에 걸리면
 *   edit 을 열기 전에 멈춘다. `dry_run` 은 올리지 않고 올릴 내용과 라이브 차이를 남긴다.
 * 변경 이유: 포트폴리오 도구 이식의 본체 (소유자 2026-11-05 지시, 핸드오프 P0).
 * 영향 범위: Play 스토어 등록정보(문구·아이콘·피처 그래픽·스크린샷). 이벤트 `STORE_LISTING_UPDATED`. 스토어에는 Play 검토 뒤 반영된다.
 */
pub fn start(st: &Shared, product: &str, o: Opts, approval: Option<String>) -> Result<String, String> {
    if !o.dry_run && !o.confirmed {
        return Err("스토어 등록정보 업로드는 확인(confirmed)이 필요합니다".into());
    }
    let p = plan(st, product, &o)?;
    if !o.dry_run {
        if !p.problems.is_empty() {
            return Err(p.problems.join(" · "));
        }
        if p.key.is_none() {
            return Err(
                "Play 키(서비스 계정)를 찾지 못했습니다 — 앱 폴더의 play-account.json 이나 설정의 play_key 를 지정하세요"
                    .into(),
            );
        }
    }
    let id = deploy::begin(product, JOB_TRACK, o.dry_run)?;
    deploy::mark_approval_running(st, approval.as_deref(), &id, "등록정보 작업");
    let (st, product, job) = (st.clone(), product.to_string(), id.clone());
    tokio::spawn(async move {
        let out = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(run(&job, &p, &o)))
            .await
            .unwrap_or_else(|_| Err("등록정보 작업이 비정상 종료했습니다 (xita 버그)".into()));
        let ok = out.is_ok();
        let result = out.unwrap_or_else(|e| json!({"error": e}));
        if let Some(e) = result["error"].as_str() {
            deploy::log(&job, format!("✗ {e}"));
        }
        if ok && !o.dry_run {
            let title = format!("스토어 등록정보 업로드: {product}");
            let _ = st.ws.record_event("STORE_LISTING_UPDATED", Some(&product), None, &title, None);
        }
        deploy::finish(&job, ok, result.clone());
        if let Some(a) = approval {
            let note = if ok {
                format!("{} {result}", if o.dry_run { "리허설 완료" } else { "업로드 완료" })
            } else {
                result["error"].as_str().unwrap_or("실패").to_string()
            };
            let status = if ok { "applied" } else { "failed" };
            let _ = xita_domain::approvals::set_status(&st.ws, &a, status, Some(&note));
        }
    });
    Ok(id)
}

// ---- HTTP ---------------------------------------------------------------------

fn view(st: &Shared, product: &str) -> Result<Value, String> {
    let loaded = listing::load(&st.ws, product).map_err(|e| e.to_string())?;
    let (l, source) = match loaded {
        Some((l, s)) => (l, Some(s)),
        None => (Listing::new(), None),
    };
    let mut out = json!({
        "ok": true, "product": product, "source": source, "listing": l, "problems": listing::problems(&l),
        "limits": {"title": listing::TITLE_MAX, "short": listing::SHORT_MAX, "full": listing::FULL_MAX},
    });
    let dir = match deploy::android_dir(&st.ws, product) {
        Ok(d) => d,
        Err(e) => {
            out["android"] = json!(false);
            out["message"] = json!(e);
            return Ok(out);
        }
    };
    let a = assets(&dir, &l);
    out["android"] = json!(true);
    out["package"] = json!(deploy::package_of(&dir));
    out["assets"] = assets_json(&dir, &a);
    out["asset_problems"] = json!(asset_problems(&a));
    out["play_key"] = json!(deploy::play_key_for(&dir, keys(&st.home).play).is_some());
    out["last_job"] = deploy::last_job(product, true).unwrap_or(Value::Null);
    Ok(out)
}

async fn get_req(State(st): State<Shared>, UrlPath(product): UrlPath<String>) -> Json<Value> {
    match view(&st, &product) {
        Ok(v) => Json(v),
        Err(e) => fail("STORE_LISTING", e),
    }
}

#[derive(Deserialize)]
struct PutReq {
    listing: Listing,
}

async fn put_req(State(st): State<Shared>, UrlPath(product): UrlPath<String>, Json(b): Json<PutReq>) -> Json<Value> {
    let summary = format!("스토어 등록정보 수정: {product}");
    if let Err(e) = listing::save(&st.ws, &product, &b.listing, &summary) {
        return fail("STORE_LISTING", e.to_string());
    }
    match view(&st, &product) {
        Ok(v) => Json(v),
        Err(e) => fail("STORE_LISTING", e),
    }
}

/// 스토어의 지금 문구 (읽기 전용)
async fn live_req(State(st): State<Shared>, UrlPath(product): UrlPath<String>) -> Json<Value> {
    let dir = match deploy::android_dir(&st.ws, &product) {
        Ok(d) => d,
        Err(e) => return fail("STORE_LISTING", e),
    };
    let Some(pkg) = deploy::package_of(&dir) else {
        return fail("STORE_LISTING", "applicationId 를 읽지 못했습니다");
    };
    let Some(key) = deploy::play_key_for(&dir, keys(&st.home).play) else {
        return fail("STORE_LISTING", "Play 키가 없습니다");
    };
    let http = google::client();
    let live = match google::play_token(&http, &key).await {
        Ok(token) => read_live(&http, &token, &pkg).await,
        Err(e) => Err(e),
    };
    match live {
        Ok(l) => Json(json!({"ok": true, "product": product, "package": pkg, "listing": l})),
        Err(e) => fail("STORE_LISTING", e),
    }
}

async fn upload_req(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(product): UrlPath<String>,
    Json(o): Json<Opts>,
) -> Json<Value> {
    if !addr.ip().is_loopback() {
        return fail("STORE_LISTING", "store listing upload can only be started from this machine");
    }
    match start(&st, &product, o, None) {
        Ok(id) => Json(json!({"ok": true, "job": id})),
        Err(e) => fail("STORE_LISTING", e),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    use super::*;

    fn text(title: &str, short: &str, full: &str) -> Text {
        Text { title: title.into(), short: short.into(), full: full.into(), keywords: vec![] }
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xita-listing-{tag}-{}", xita_domain::store::uniq_suffix()));
        std::fs::create_dir_all(d.join("docs/store")).unwrap();
        d
    }

    fn listing_of(langs: &[&str]) -> Listing {
        langs.iter().map(|l| (l.to_string(), text("이름", "짧은 설명", "자세한 설명"))).collect()
    }

    #[test]
    fn language_files_win_and_others_inherit_the_default_set() {
        let d = tmp("assets");
        let store = d.join("docs/store");
        std::fs::create_dir_all(store.join("en")).unwrap();
        for f in ["app-icon-512.png", "feature-graphic.png", "feature-graphic-en.png"] {
            std::fs::write(store.join(f), b"png").unwrap();
        }
        for f in ["phone-screenshot-2.png", "phone-screenshot-1.png", "phone-screenshot-10.png", "other.png"] {
            std::fs::write(store.join(f), b"png").unwrap();
        }
        for f in ["phone-screenshot-1.png", "phone-screenshot-2.png", "phone-screenshot-3.png"] {
            std::fs::write(store.join("en").join(f), b"png").unwrap();
        }
        let a = assets(&d, &listing_of(&["ko-KR", "en-US", "ja-JP"]));
        let names = |lang: &str| -> Vec<String> { a.langs[lang].screenshots.iter().map(|p| rel(&d, p)).collect() };
        assert_eq!(names("ko-KR"), ["docs/store/phone-screenshot-1.png", "docs/store/phone-screenshot-2.png"]);
        assert_eq!(names("ja-JP"), names("ko-KR"), "언어 폴더가 없으면 기본 세트");
        assert_eq!(a.langs["en-US"].screenshots.len(), 3, "언어 폴더가 있으면 그것");
        assert!(a.langs["en-US"].feature.as_ref().unwrap().ends_with("feature-graphic-en.png"));
        assert!(a.langs["ko-KR"].feature.as_ref().unwrap().ends_with("feature-graphic.png"));
        assert_eq!(asset_problems(&a), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_images_stop_the_upload_before_anything_is_wiped() {
        let d = tmp("missing");
        let p = asset_problems(&assets(&d, &listing_of(&["ko-KR"])));
        assert!(p.iter().any(|x| x.contains("아이콘")), "{p:?}");
        assert!(p.iter().any(|x| x.contains("피처")), "{p:?}");
        assert!(p.iter().any(|x| x.contains("스크린샷이 0장")), "{p:?}");
        let store = d.join("docs/store");
        for n in 1..=9 {
            std::fs::write(store.join(format!("phone-screenshot-{n}.png")), b"png").unwrap();
        }
        let p = asset_problems(&assets(&d, &listing_of(&["ko-KR"])));
        assert!(p.iter().any(|x| x.contains("스크린샷이 9장")), "{p:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn diff_reports_each_field_and_language() {
        let ours: Listing = [
            ("ko-KR".to_string(), text("이름", "짧은", "첫 줄\n둘째 줄")),
            ("en-US".to_string(), text("Name", "Short", "Full")),
            ("ja-JP".to_string(), text("名前", "短い", "詳細")),
        ]
        .into();
        let live: Listing = [
            ("ko-KR".to_string(), text("이름", "짧은", "첫 줄\r\n바뀐 줄\n")),
            ("en-US".to_string(), text("Name", "Short", "Full\n")),
            ("de-DE".to_string(), text("Name", "Kurz", "Voll")),
        ]
        .into();
        let rows = diff(&ours, &live);
        let state =
            |lang: &str| rows.iter().find(|r| r["lang"] == lang).unwrap()["state"].as_str().unwrap().to_string();
        assert_eq!(state("en-US"), "same", "끝 줄바꿈은 차이가 아니다");
        assert_eq!(state("ko-KR"), "changed");
        assert_eq!(state("ja-JP"), "new");
        assert_eq!(state("de-DE"), "live_only");
        let ko = rows.iter().find(|r| r["lang"] == "ko-KR").unwrap();
        assert_eq!(ko["fields"][0], json!({"field": "full", "ours": "둘째 줄", "live": "바뀐 줄"}));
    }

    #[test]
    fn live_listings_are_read_from_the_play_response() {
        let v = json!({"listings": [{"language": "ko-KR", "title": "이름", "shortDescription": "짧은", "fullDescription": "자세히"}, {"title": "언어 없음"}]});
        let l = live_from(&v);
        assert_eq!(l.len(), 1);
        assert_eq!(l["ko-KR"], text("이름", "짧은", "자세히"));
    }

    /// 가짜 Play: 받은 요청을 순서대로 적고, `reject_commit` 이면 일반 commit 을 거부한다
    #[derive(Clone, Default)]
    struct Fake {
        seen: Arc<Mutex<Vec<String>>>,
        reject_commit: bool,
    }

    async fn fake_play(
        State(f): State<Fake>,
        uri: axum::http::Uri,
        method: axum::http::Method,
        headers: axum::http::HeaderMap,
        body: axum::body::Bytes,
    ) -> axum::response::Response {
        let pq = uri.path_and_query().map(ToString::to_string).unwrap_or_default();
        let ctype = headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("");
        let line = if ctype == "image/png" {
            format!("{method} {pq} png:{}", String::from_utf8_lossy(&body))
        } else {
            format!("{method} {pq}")
        };
        f.seen.lock().unwrap().push(line);
        if method == axum::http::Method::POST && pq.ends_with(":commit") && f.reject_commit {
            let msg = r#"{"error":{"code":400,"message":"Changes cannot be sent for review automatically. Please set the query parameter changesNotSentForReview to true."}}"#;
            return (StatusCode::BAD_REQUEST, msg).into_response();
        }
        if method == axum::http::Method::POST && pq.ends_with("/edits") {
            return Json(json!({"id": "e1"})).into_response();
        }
        if method == axum::http::Method::GET && pq.ends_with("/phoneScreenshots") {
            return Json(json!({"images": [{"id": "old1"}, {"id": "old2"}]})).into_response();
        }
        if method == axum::http::Method::DELETE && pq.ends_with("/icon") {
            return (StatusCode::NOT_FOUND, "no icon yet").into_response();
        }
        Json(json!({})).into_response()
    }

    async fn serve(f: Fake) -> Endpoints {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let app = Router::new().fallback(fake_play).with_state(f);
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        Endpoints { api: format!("http://{addr}/api"), upload: format!("http://{addr}/up") }
    }

    fn job() -> String {
        deploy::begin(&format!("test-{}", xita_domain::store::uniq_suffix()), JOB_TRACK, false).unwrap()
    }

    fn sample_assets(d: &Path) -> Assets {
        let png = |name: &str, body: &str| {
            let p = d.join(name);
            std::fs::write(&p, body).unwrap();
            p
        };
        let lang = LangAssets {
            feature: Some(png("f.png", "feature")),
            screenshots: vec![png("s1.png", "shot1"), png("s2.png", "shot2")],
        };
        Assets { icon: Some(png("i.png", "icon")), langs: [("ko-KR".to_string(), lang)].into() }
    }

    #[tokio::test]
    async fn upload_sends_text_images_then_commit_in_order() {
        let d = tmp("order");
        let f = Fake::default();
        let ep = serve(f.clone()).await;
        let a = sample_assets(&d);
        let l = listing_of(&["ko-KR"]);
        let sent = upload_once(&job(), &google::client(), &ep, "t", "app.x", &l, &a, false).await.unwrap();
        assert!(sent);
        let e = "/api/applications/app.x/edits";
        let u = "/up/applications/app.x/edits/e1/listings/ko-KR";
        let want = vec![
            format!("POST {e}"),
            format!("PUT {e}/e1/listings/ko-KR"),
            format!("DELETE {e}/e1/listings/ko-KR/icon"),
            format!("POST {u}/icon?uploadType=media png:icon"),
            format!("DELETE {e}/e1/listings/ko-KR/featureGraphic"),
            format!("POST {u}/featureGraphic?uploadType=media png:feature"),
            format!("GET {e}/e1/listings/ko-KR/phoneScreenshots"),
            format!("DELETE {e}/e1/listings/ko-KR/phoneScreenshots/old1"),
            format!("DELETE {e}/e1/listings/ko-KR/phoneScreenshots/old2"),
            format!("POST {u}/phoneScreenshots?uploadType=media png:shot1"),
            format!("POST {u}/phoneScreenshots?uploadType=media png:shot2"),
            format!("POST {e}/e1:commit"),
        ];
        assert_eq!(*f.seen.lock().unwrap(), want);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn no_images_touches_only_the_text() {
        let d = tmp("text");
        let f = Fake::default();
        let ep = serve(f.clone()).await;
        let a = sample_assets(&d);
        let l = listing_of(&["ko-KR"]);
        upload_once(&job(), &google::client(), &ep, "t", "app.x", &l, &a, true).await.unwrap();
        let seen = f.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert!(seen[1].starts_with("PUT ") && seen[2].ends_with(":commit"), "{seen:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn commit_falls_back_when_play_refuses_auto_review() {
        let f = Fake { reject_commit: true, ..Default::default() };
        let ep = serve(f.clone()).await;
        let l = listing_of(&["ko-KR"]);
        let sent =
            upload_once(&job(), &google::client(), &ep, "t", "app.x", &l, &Assets::default(), true).await.unwrap();
        assert!(!sent, "검토로 보내지 못했다");
        let seen = f.seen.lock().unwrap().clone();
        assert!(seen.last().unwrap().ends_with(":commit?changesNotSentForReview=true"), "{seen:?}");
    }

    #[tokio::test]
    async fn a_failed_upload_discards_the_edit() {
        // 파일이 없어 이미지 단계에서 실패한다 (commit 은 가지 않는다)
        let f = Fake::default();
        let ep = serve(f.clone()).await;
        let l = listing_of(&["ko-KR"]);
        let a = Assets { icon: Some(PathBuf::from("/nonexistent/icon.png")), ..Default::default() };
        let e = upload_once(&job(), &google::client(), &ep, "t", "app.x", &l, &a, false).await.unwrap_err();
        assert!(e.contains("아이콘 등록 실패"), "{e}");
        let seen = f.seen.lock().unwrap().clone();
        assert_eq!(seen.last().unwrap(), "DELETE /api/applications/app.x/edits/e1", "{seen:?}");
        assert!(!seen.iter().any(|s| s.contains(":commit")), "{seen:?}");
    }
}
