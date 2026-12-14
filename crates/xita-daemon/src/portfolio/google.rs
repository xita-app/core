//! 바깥 조회 (모두 읽기 전용): Google Play(트랙·리뷰), Play Developer Reporting(크래시·ANR·오류), iTunes lookup, AdMob.
//!
//! - Play 는 서비스 계정 키로 JWT(RS256)를 서명해 액세스 토큰을 받는다. 서명은 `ring` 으로 한다.
//! - Play 트랙은 edit 을 만들어 읽고 커밋 없이 지운다 (스토어에 영향 없음). 배포가 그 앱의 edit 을 쓰는 동안은 읽지 않는다 ([`edit_lock`]).
//! - AdMob 리포팅은 서비스 계정을 받지 않아 OAuth 동의로 받은 refresh token 을 쓴다.
//! - 키·토큰 내용은 오류 문장에도 싣지 않는다 (HTTP 상태와 응답 앞부분만).

use std::path::Path;
use std::time::Duration;

use base64::Engine;
use serde_json::{Value, json};

use super::dates;

const PLAY_API: &str = "https://androidpublisher.googleapis.com/androidpublisher/v3";
const REPORTING_API: &str = "https://playdeveloperreporting.googleapis.com/v1beta1";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
// devstorage.read_only: Play 판매 보고서(Cloud Storage 버킷)를 읽는다
const PLAY_SCOPES: &str = "https://www.googleapis.com/auth/androidpublisher https://www.googleapis.com/auth/playdeveloperreporting https://www.googleapis.com/auth/devstorage.read_only";
pub const ADMOB_SCOPE: &str = "https://www.googleapis.com/auth/admob.readonly";

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .build()
        .expect("reqwest client")
}

/// 실패 문장: 403·401 은 사람이 알아들을 말로, 나머지는 상태 + 응답 앞부분
pub(super) fn http_error(status: reqwest::StatusCode, body: &str) -> String {
    let short: String = body.chars().take(160).collect();
    match status.as_u16() {
        401 => "인증 실패 (401)".into(),
        // 403 은 둘로 갈린다: Cloud 프로젝트에서 API 가 꺼짐(SERVICE_DISABLED) / 계정 권한 없음
        403 if body.contains("SERVICE_DISABLED") || body.contains("has not been used in project") => {
            "API 꺼짐 (403) — Google Cloud 에서 이 API 를 사용 설정하세요".into()
        }
        403 => "권한 없음 (403)".into(),
        404 => "찾을 수 없음 (404)".into(),
        code => format!("HTTP {code} {}", short.replace('\n', " ")),
    }
}

pub(super) async fn send_json(req: reqwest::RequestBuilder) -> Result<Value, String> {
    let res = req.send().await.map_err(|e| format!("연결 실패: {}", e.without_url()))?;
    let status = res.status();
    let text = res.text().await.map_err(|e| e.without_url().to_string())?;
    if !status.is_success() {
        return Err(http_error(status, &text));
    }
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&text).map_err(|e| format!("응답 해석 실패: {e}"))
}

// ---- 서비스 계정 토큰 -------------------------------------------------------------

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// PKCS#8 PEM(`-----BEGIN PRIVATE KEY-----`) → DER
fn pem_der(pem: &str) -> Result<Vec<u8>, String> {
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).map(str::trim).collect();
    base64::engine::general_purpose::STANDARD.decode(body).map_err(|_| "키 형식이 PEM 이 아닙니다".to_string())
}

/// 서명된 JWT (`header.claims.signature`)
pub fn signed_jwt(private_key_pem: &str, claims: &Value) -> Result<String, String> {
    use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
    let der = pem_der(private_key_pem)?;
    let key = RsaKeyPair::from_pkcs8(&der).map_err(|_| "서비스 계정 키를 읽지 못했습니다".to_string())?;
    let header = b64url(br#"{"alg":"RS256","typ":"JWT"}"#);
    let input = format!("{header}.{}", b64url(claims.to_string().as_bytes()));
    let mut sig = vec![0; key.public().modulus_len()];
    key.sign(&RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), input.as_bytes(), &mut sig)
        .map_err(|_| "서명 실패".to_string())?;
    Ok(format!("{input}.{}", b64url(&sig)))
}

/// 서비스 계정 키 파일로 Play 토큰을 받는다
pub async fn play_token(http: &reqwest::Client, key_file: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(key_file).map_err(|_| "Play 키 파일을 읽지 못했습니다".to_string())?;
    let sa: Value = serde_json::from_str(&text).map_err(|_| "Play 키 파일이 JSON 이 아닙니다".to_string())?;
    let (Some(email), Some(pem)) = (sa["client_email"].as_str(), sa["private_key"].as_str()) else {
        return Err("Play 키 파일에 client_email·private_key 가 없습니다".into());
    };
    let now = dates::now_secs();
    let claims = json!({"iss": email, "scope": PLAY_SCOPES, "aud": TOKEN_URL, "iat": now, "exp": now + 3600});
    let jwt = signed_jwt(pem, &claims)?;
    let v = send_json(
        http.post(TOKEN_URL)
            .form(&[("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"), ("assertion", &jwt)]),
    )
    .await?;
    v["access_token"].as_str().map(str::to_string).ok_or_else(|| "토큰 응답에 access_token 이 없습니다".into())
}

// ---- Cloud Storage (Play 판매 보고서) -------------------------------------------------

/// 버킷의 객체 하나. 없으면 None
pub async fn gcs_object(
    http: &reqwest::Client,
    token: &str,
    bucket: &str,
    object: &str,
) -> Result<Option<Vec<u8>>, String> {
    let enc: String = object
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    let url = format!("https://storage.googleapis.com/storage/v1/b/{bucket}/o/{enc}?alt=media");
    let res = http.get(url).bearer_auth(token).send().await.map_err(|e| format!("연결 실패: {}", e.without_url()))?;
    let status = res.status();
    if status.as_u16() == 404 {
        return Ok(None);
    }
    let bytes = res.bytes().await.map_err(|e| e.without_url().to_string())?;
    if !status.is_success() {
        return Err(http_error(status, &String::from_utf8_lossy(&bytes)));
    }
    Ok(Some(bytes.to_vec()))
}

// ---- Play: 트랙·리뷰 -------------------------------------------------------------

/* 앱마다 edit 하나 (새)
 * 변경 전 정책: 현황 수집·배포 탭 상태 조회(`play_tracks`)가 배포 중에도 같은 앱에 edit 을 새로 열었다.
 *   Play 는 같은 계정이 새 edit 을 열면 이전 edit 을 무효로 만들어, 배포가 업로드할 때 "This edit has expired" 로 실패했다.
 * 변경 후 정책: 앱(패키지)마다 잠금 하나. 배포·노트 갱신은 edit 을 열기 전부터 commit 까지 잡고,
 *   트랙 조회는 잡혀 있으면 edit 을 열지 않고 건너뛴다 (지난 값은 그대로, 다음 수집 때 다시 읽는다).
 * 변경 이유: xita 에서 한 production 배포가 두 번 "edit has expired" 로 실패 (2026-11-03).
 * 영향 범위: 같은 데몬 안의 Play edit 만. 다른 도구(직접 배포·Play Console)가 연 edit 은 막지 못한다 (배포가 한 번 다시 연다).
 */
pub fn edit_lock(pkg: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    static L: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    L.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(pkg.to_string())
        .or_default()
        .clone()
}

/// 트랙별 최신 versionCode (`{"production":104,"internal":105}`)
pub async fn play_tracks(http: &reqwest::Client, token: &str, pkg: &str) -> Result<Value, String> {
    let Ok(_edit) = edit_lock(pkg).try_lock_owned() else {
        return Err("배포 중이라 트랙 조회를 건너뜁니다".into());
    };
    let edit = send_json(http.post(format!("{PLAY_API}/applications/{pkg}/edits")).bearer_auth(token).json(&json!({})))
        .await?;
    let eid = edit["id"].as_str().ok_or("edit id 없음")?.to_string();
    let tracks =
        send_json(http.get(format!("{PLAY_API}/applications/{pkg}/edits/{eid}/tracks")).bearer_auth(token)).await;
    // 조회일 뿐이라 커밋하지 않고 버린다
    let _ = http.delete(format!("{PLAY_API}/applications/{pkg}/edits/{eid}")).bearer_auth(token).send().await;
    Ok(tracks_map(&tracks?))
}

pub fn tracks_map(v: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for t in v["tracks"].as_array().into_iter().flatten() {
        let codes = t["releases"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|r| r["versionCodes"].as_array().cloned().unwrap_or_default())
            .filter_map(|c| c.as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| c.as_u64()));
        if let (Some(name), Some(max)) = (t["track"].as_str(), codes.max()) {
            out.insert(name.to_string(), json!(max));
        }
    }
    Value::Object(out)
}

/// 최근 리뷰 (작성자 이름은 싣지 않는다). `{recent, avg_recent}`
pub async fn play_reviews(http: &reqwest::Client, token: &str, pkg: &str) -> Result<Value, String> {
    let v = send_json(
        http.get(format!("{PLAY_API}/applications/{pkg}/reviews")).query(&[("maxResults", "20")]).bearer_auth(token),
    )
    .await?;
    Ok(reviews_summary(&v))
}

pub fn reviews_summary(v: &Value) -> Value {
    let mut rows: Vec<(i64, Value)> = v["reviews"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let c = r["comments"].as_array()?.iter().find_map(|c| c.get("userComment"))?;
            let secs = c["lastModified"]["seconds"].as_str().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
            Some((
                secs,
                json!({
                    "stars": c["starRating"].as_u64().unwrap_or(0),
                    "text": c["text"].as_str().unwrap_or_default().trim(),
                    "date": dates::ymd_from_secs(secs.max(0) as u64),
                    "lang": c["reviewerLanguage"].as_str(),
                }),
            ))
        })
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.0));
    let recent: Vec<Value> = rows.into_iter().take(10).map(|(_, v)| v).collect();
    let stars: Vec<u64> = recent.iter().filter_map(|r| r["stars"].as_u64()).filter(|s| *s > 0).collect();
    let avg =
        (!stars.is_empty()).then(|| (stars.iter().sum::<u64>() as f64 / stars.len() as f64 * 10.0).round() / 10.0);
    json!({"recent": recent, "avg_recent": avg})
}

// ---- Play Developer Reporting: 크래시·ANR·오류 ---------------------------------------

/// Reporting API 의 날짜 (시간대는 API 가 받는 하나뿐)
fn la_date(days: i64) -> Value {
    let (y, m, d) = dates::civil(days);
    json!({"year": y, "month": m, "day": d, "timeZone": {"id": "America/Los_Angeles"}})
}

/// 최신 데이터 날짜 (freshnessInfo). 없으면 이틀 전
async fn fresh_day(http: &reqwest::Client, token: &str, pkg: &str, set: &str) -> Result<i64, String> {
    let v = send_json(http.get(format!("{REPORTING_API}/apps/{pkg}/{set}")).bearer_auth(token)).await?;
    let day = v["freshnessInfo"]["freshnesses"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|f| f["aggregationPeriod"] == "DAILY")
        .and_then(|f| {
            let t = &f["latestEndTime"];
            Some(dates::days_from_civil(t["year"].as_i64()?, t["month"].as_u64()? as u32, t["day"].as_u64()? as u32))
        });
    // latestEndTime 은 그 날 0시(끝)를 가리킨다 → 마지막 완전한 날은 하루 전
    Ok(day.map(|d| d - 1).unwrap_or_else(|| dates::today() - 2))
}

/// 28일 사용자 가중 비율(마지막 날 값)과 일평균 사용자
async fn metric_set(
    http: &reqwest::Client,
    token: &str,
    pkg: &str,
    set: &str,
    rate: &str,
) -> Result<(Option<f64>, Option<u64>), String> {
    let end = fresh_day(http, token, pkg, set).await?;
    let body = json!({
        "timelineSpec": {"aggregationPeriod": "DAILY", "startTime": la_date(end - 27), "endTime": la_date(end + 1)},
        "metrics": [rate, "distinctUsers"],
    });
    let v =
        send_json(http.post(format!("{REPORTING_API}/apps/{pkg}/{set}:query")).bearer_auth(token).json(&body)).await?;
    Ok(metric_rows(&v, rate))
}

pub fn metric_rows(v: &Value, rate: &str) -> (Option<f64>, Option<u64>) {
    let mut rows: Vec<&Value> = v["rows"].as_array().into_iter().flatten().collect();
    let key = |r: &Value| {
        let t = &r["startTime"];
        (t["year"].as_i64().unwrap_or(0), t["month"].as_i64().unwrap_or(0), t["day"].as_i64().unwrap_or(0))
    };
    rows.sort_by_key(|r| key(r));
    let value = |r: &Value, name: &str| {
        r["metrics"].as_array()?.iter().find(|m| m["metric"] == name).and_then(|m| {
            m["decimalValue"]["value"]
                .as_str()
                .and_then(|s| s.parse::<f64>().ok())
                .or_else(|| m["decimalValue"]["value"].as_f64())
        })
    };
    let last_rate = rows.iter().rev().find_map(|r| value(r, rate));
    let users: Vec<f64> = rows.iter().filter_map(|r| value(r, "distinctUsers")).collect();
    let avg_users = (!users.is_empty()).then(|| (users.iter().sum::<f64>() / users.len() as f64).round() as u64);
    (last_rate, avg_users)
}

/// `{crash_rate, anr_rate, users, issues}` — 비율은 0~1
pub async fn play_vitals(http: &reqwest::Client, token: &str, pkg: &str) -> Result<Value, String> {
    let (crash, users) = metric_set(http, token, pkg, "crashRateMetricSet", "crashRate28dUserWeighted").await?;
    let anr =
        metric_set(http, token, pkg, "anrRateMetricSet", "anrRate28dUserWeighted").await.ok().and_then(|(r, _)| r);
    let issues = send_json(
        http.get(format!("{REPORTING_API}/apps/{pkg}/errorIssues:search"))
            .query(&[("pageSize", "20")])
            .bearer_auth(token),
    )
    .await
    .map(|v| top_issues(&v, 5))
    .unwrap_or_default();
    /* 변경 전 정책: 행이 없으면 비율·사용자가 null 인 채로 아무 설명이 없었다.
     * 변경 후 정책: 크래시·ANR·사용자·오류가 모두 비면 `note` 에 "사용자가 적어 집계가 없다"고 적는다.
     * 변경 이유: Play 는 사용자가 적은 앱에 바이탈 행을 주지 않는다 (API 는 200, rows 없음). 권한 문제로 오해하지 않게.
     * 영향 범위: vitals 응답에 `note` 필드 하나. */
    let note = (crash.is_none() && anr.is_none() && users.is_none() && issues.is_empty())
        .then_some("집계 없음 — 사용자가 적으면 Play 가 바이탈을 내주지 않습니다");
    Ok(json!({"crash_rate": crash, "anr_rate": anr, "users": users, "issues": issues, "note": note}))
}

pub fn top_issues(v: &Value, n: usize) -> Vec<Value> {
    let num = |x: &Value| x.as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| x.as_u64()).unwrap_or(0);
    let mut rows: Vec<Value> = v["errorIssues"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| {
            json!({
                "type": i["type"].as_str(),
                "cause": i["cause"].as_str().unwrap_or_default(),
                "location": i["location"].as_str().unwrap_or_default(),
                "reports": num(&i["errorReportCount"]),
                "users": num(&i["distinctUsers"]),
            })
        })
        .collect();
    rows.sort_by(|a, b| b["reports"].as_u64().cmp(&a["reports"].as_u64()));
    rows.truncate(n);
    rows
}

// ---- App Store (iTunes lookup, 공개 API) --------------------------------------------

/// `{version, rating, ratings}`. 미국 스토어에 없으면 한국 스토어를 본다
pub async fn appstore(http: &reqwest::Client, bundle_id: &str) -> Result<Value, String> {
    for country in [None, Some("kr")] {
        let mut q = vec![("bundleId", bundle_id)];
        if let Some(c) = country {
            q.push(("country", c));
        }
        let v = send_json(http.get("https://itunes.apple.com/lookup").query(&q)).await?;
        if let Some(r) = v["results"].as_array().and_then(|a| a.first()) {
            return Ok(json!({
                "version": r["version"].as_str(),
                "rating": r["averageUserRating"].as_f64().map(|x| (x * 10.0).round() / 10.0),
                "ratings": r["userRatingCount"].as_u64(),
            }));
        }
    }
    Err("App Store 에서 찾지 못했습니다".into())
}

// ---- AdMob -------------------------------------------------------------------------

/// OAuth 클라이언트 파일: `{client_id, client_secret}` 또는 Google 콘솔이 주는 `{"installed": {...}}`·`{"web": {...}}`
pub fn oauth_client(file: &Path) -> Result<(String, String), String> {
    let text = std::fs::read_to_string(file).map_err(|_| "AdMob 클라이언트 파일을 읽지 못했습니다".to_string())?;
    let v: Value = serde_json::from_str(&text).map_err(|_| "AdMob 클라이언트 파일이 JSON 이 아닙니다".to_string())?;
    let c = if v.get("installed").is_some() {
        &v["installed"]
    } else if v.get("web").is_some() {
        &v["web"]
    } else {
        &v
    };
    match (c["client_id"].as_str(), c["client_secret"].as_str()) {
        (Some(id), Some(secret)) => Ok((id.to_string(), secret.to_string())),
        _ => Err("AdMob 클라이언트 파일에 client_id·client_secret 이 없습니다".into()),
    }
}

pub fn auth_url(client_id: &str, redirect: &str, state: &str) -> String {
    let mut u = reqwest::Url::parse("https://accounts.google.com/o/oauth2/v2/auth").expect("url");
    u.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect)
        .append_pair("response_type", "code")
        .append_pair("scope", ADMOB_SCOPE)
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent")
        .append_pair("state", state);
    u.to_string()
}

/// 동의 코드 → refresh token. 토큰 파일 내용(`{client_id, client_secret, refresh_token}`)을 돌려준다
pub async fn exchange_code(
    http: &reqwest::Client,
    client: (&str, &str),
    code: &str,
    redirect: &str,
) -> Result<Value, String> {
    let v = send_json(http.post(TOKEN_URL).form(&[
        ("code", code),
        ("client_id", client.0),
        ("client_secret", client.1),
        ("redirect_uri", redirect),
        ("grant_type", "authorization_code"),
    ]))
    .await?;
    let refresh = v["refresh_token"].as_str().ok_or("refresh_token 을 받지 못했습니다 (동의 화면에서 다시 시도)")?;
    Ok(json!({"client_id": client.0, "client_secret": client.1, "refresh_token": refresh}))
}

async fn admob_access(http: &reqwest::Client, token_file: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(token_file).map_err(|_| "AdMob 토큰 파일을 읽지 못했습니다".to_string())?;
    let t: Value = serde_json::from_str(&text).map_err(|_| "AdMob 토큰 파일이 JSON 이 아닙니다".to_string())?;
    let (Some(id), Some(secret), Some(refresh)) =
        (t["client_id"].as_str(), t["client_secret"].as_str(), t["refresh_token"].as_str())
    else {
        return Err("AdMob 토큰 파일 형식이 맞지 않습니다".into());
    };
    let v = send_json(http.post(TOKEN_URL).form(&[
        ("client_id", id),
        ("client_secret", secret),
        ("refresh_token", refresh),
        ("grant_type", "refresh_token"),
    ]))
    .await
    .map_err(|e| format!("AdMob 동의가 만료됐을 수 있습니다 — {e}"))?;
    v["access_token"].as_str().map(str::to_string).ok_or_else(|| "토큰 응답에 access_token 이 없습니다".into())
}

/// 최근 `days` 일의 날짜×앱 수익 (`{"YYYY-MM-DD": {"<app id>": {"e","i"}}}`). 조회 범위 날짜는 0 이어도 남긴다
pub async fn admob_days(http: &reqwest::Client, token_file: &Path, days: i64) -> Result<Value, String> {
    let access = admob_access(http, token_file).await?;
    let accounts = send_json(http.get("https://admob.googleapis.com/v1/accounts").bearer_auth(&access)).await?;
    let pubs: Vec<String> = accounts["account"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["name"].as_str()?.rsplit('/').next().map(str::to_string))
        .collect();
    if pubs.is_empty() {
        return Err("연결된 AdMob 계정이 없습니다".into());
    }
    let today = dates::today();
    let start = today - (days - 1);
    let ymd = |d: i64| {
        let (y, m, dd) = dates::civil(d);
        json!({"year": y, "month": m, "day": dd})
    };
    let spec = json!({"reportSpec": {
        "dateRange": {"startDate": ymd(start), "endDate": ymd(today)},
        "dimensions": ["DATE", "APP"],
        "metrics": ["ESTIMATED_EARNINGS", "IMPRESSIONS"],
    }});
    let mut fresh = serde_json::Map::new();
    for d in start..=today {
        fresh.insert(dates::ymd(d), json!({}));
    }
    for p in pubs {
        let rep = send_json(
            http.post(format!("https://admob.googleapis.com/v1/accounts/{p}/networkReport:generate"))
                .bearer_auth(&access)
                .json(&spec),
        )
        .await?;
        merge_report(&mut fresh, &rep);
    }
    Ok(Value::Object(fresh))
}

/// 응답은 `[{header}, {row}…, {footer}]` 청크 배열
pub fn merge_report(days: &mut serde_json::Map<String, Value>, rep: &Value) {
    let metric = |m: &Value| -> f64 {
        m["decimalValue"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .or_else(|| m["microsValue"].as_str().and_then(|s| s.parse::<f64>().ok()).map(|x| x / 1e6))
            .or_else(|| m["integerValue"].as_str().and_then(|s| s.parse().ok()))
            .unwrap_or(0.0)
    };
    for chunk in rep.as_array().into_iter().flatten() {
        let Some(row) = chunk.get("row") else { continue };
        let raw = row["dimensionValues"]["DATE"]["value"].as_str().unwrap_or_default();
        let date = if raw.len() == 8 { format!("{}-{}-{}", &raw[..4], &raw[4..6], &raw[6..]) } else { raw.to_string() };
        let app = row["dimensionValues"]["APP"]["value"].as_str().unwrap_or_default().to_string();
        let day = days.entry(date).or_insert_with(|| json!({}));
        let cur = &mut day[&app];
        let e = cur["e"].as_f64().unwrap_or(0.0) + metric(&row["metricValues"]["ESTIMATED_EARNINGS"]);
        let i = cur["i"].as_u64().unwrap_or(0) + metric(&row["metricValues"]["IMPRESSIONS"]) as u64;
        *cur = json!({"e": (e * 1e6).round() / 1e6, "i": i});
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 테스트 때마다 새로 만드는 키 (저장소에 개인키를 두지 않는다). openssl 이 없으면 None
    fn test_key() -> Option<String> {
        let out = std::process::Command::new("openssl")
            .args(["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048"])
            .output()
            .ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    #[test]
    fn signs_a_verifiable_rs256_jwt() {
        use ring::signature::{KeyPair, RSA_PKCS1_2048_8192_SHA256, RsaKeyPair, UnparsedPublicKey};
        let Some(key_pem) = test_key() else { return };
        let jwt = signed_jwt(&key_pem, &json!({"iss": "a@b", "iat": 1})).unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(parts[0]).unwrap();
        assert_eq!(header, br#"{"alg":"RS256","typ":"JWT"}"#);
        let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        let key = RsaKeyPair::from_pkcs8(&pem_der(&key_pem).unwrap()).unwrap();
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, key.public_key().as_ref())
            .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig)
            .expect("서명이 맞는다");
        assert!(signed_jwt("not a key", &json!({})).is_err());
    }

    #[test]
    fn picks_max_version_code_per_track() {
        let v = json!({"tracks": [
            {"track": "production", "releases": [{"versionCodes": ["101", "104"]}, {"versionCodes": ["99"]}]},
            {"track": "internal", "releases": [{"versionCodes": ["105"]}]},
            {"track": "alpha", "releases": []},
        ]});
        assert_eq!(tracks_map(&v), json!({"production": 104, "internal": 105}));
    }

    #[test]
    fn summarizes_reviews_newest_first_without_author() {
        let v = json!({"reviews": [
            {"authorName": "someone", "comments": [{"userComment": {"text": " old ", "starRating": 5, "lastModified": {"seconds": "1000"}}}]},
            {"authorName": "someone", "comments": [{"userComment": {"text": "new", "starRating": 2, "lastModified": {"seconds": "2000"}, "reviewerLanguage": "ko"}}]},
        ]});
        let s = reviews_summary(&v);
        assert_eq!(s["recent"][0]["text"], "new");
        assert_eq!(s["recent"][1]["text"], "old");
        assert_eq!(s["avg_recent"], 3.5);
        assert!(!s.to_string().contains("someone"));
    }

    #[test]
    fn reads_latest_weighted_rate_and_average_users() {
        let row = |day: i64, rate: &str, users: &str| {
            json!({"startTime": {"year": 2026, "month": 10, "day": day}, "metrics": [
                {"metric": "crashRate28dUserWeighted", "decimalValue": {"value": rate}},
                {"metric": "distinctUsers", "decimalValue": {"value": users}},
            ]})
        };
        let v = json!({"rows": [row(2, "0.02", "30"), row(1, "0.01", "10")]});
        assert_eq!(metric_rows(&v, "crashRate28dUserWeighted"), (Some(0.02), Some(20)));
        assert_eq!(metric_rows(&json!({}), "x"), (None, None));
    }

    #[test]
    fn sorts_error_issues_by_reports() {
        let v = json!({"errorIssues": [
            {"type": "CRASH", "cause": "a", "errorReportCount": "3", "distinctUsers": "1"},
            {"type": "ANR", "cause": "b", "location": "Main.kt", "errorReportCount": "9", "distinctUsers": "4"},
        ]});
        let top = top_issues(&v, 1);
        assert_eq!(top.len(), 1);
        assert_eq!(top[0]["cause"], "b");
        assert_eq!(top[0]["users"], 4);
    }

    #[test]
    fn merges_admob_report_rows() {
        let mut days = serde_json::Map::new();
        days.insert("2026-10-01".into(), json!({}));
        let rep = json!([
            {"header": {}},
            {"row": {"dimensionValues": {"DATE": {"value": "20261001"}, "APP": {"value": "ca-app-pub-1~2"}},
                     "metricValues": {"ESTIMATED_EARNINGS": {"microsValue": "12345"}, "IMPRESSIONS": {"integerValue": "7"}}}},
            {"footer": {}}
        ]);
        merge_report(&mut days, &rep);
        assert_eq!(days["2026-10-01"]["ca-app-pub-1~2"], json!({"e": 0.012345, "i": 7}));
    }

    #[test]
    fn reads_oauth_client_in_both_shapes() {
        let dir = std::env::temp_dir().join(format!("xita-oauth-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.json");
        std::fs::write(&a, r#"{"installed":{"client_id":"id","client_secret":"s"}}"#).unwrap();
        assert_eq!(oauth_client(&a).unwrap(), ("id".into(), "s".into()));
        std::fs::write(&a, r#"{"client_id":"id2","client_secret":"s2"}"#).unwrap();
        assert_eq!(oauth_client(&a).unwrap().0, "id2");
        let url = auth_url("id", "http://127.0.0.1:4317/v1/portfolio/admob/callback", "nonce");
        assert!(url.contains("state=nonce") && url.contains("admob.readonly") && url.contains("access_type=offline"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
