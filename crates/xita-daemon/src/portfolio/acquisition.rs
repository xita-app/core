//! 스토어 유입 — Google Play 월별 보고서(Cloud Storage)의 스토어 방문·설치·검색어.
//!
//! /* 스토어 유입 (새, 2026-12-22)
//!  * 변경 전 정책: 판매 보고서 버킷에서 판매만 읽었다. 사용자가 들어오지 않는 앱인지, 들어와도 설치하지 않는 앱인지 알 수 없었다.
//!  * 변경 후 정책: 같은 버킷에서 앱마다 `stats/store_performance/…_traffic_source.csv`(방문·설치·유입 경로·검색어)와
//!  *   `stats/installs/…_country.csv`(설치·삭제·활성 기기)를 읽어 `<workspace>/revenue/acquisition.json` 에 날짜별로 쌓는다.
//!  *   받은 달은 통째로 바꾼다. 보고서가 없는 앱·달은 건너뛰고, 권한이 없으면 오류 하나만 남긴다.
//!  * 변경 이유: 매출 병목(유입·전환·결제)을 가려 성장 제안의 근거로 쓴다 (사용자 요청 2026-12-22).
//!  * 영향 범위: 현황 제품 행의 새 칸 `acquisition`, 신호·분석·성장 담당·성적표의 입력. */
//!
//! 보고서는 며칠 늦게 올라온다. 그래서 기간은 오늘이 아니라 기록된 마지막 날부터 센다.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{dates, google, sales};

/// 요약 기간 (일)
const WINDOW: i64 = 28;
/// 요약에 싣는 유입 경로 수
const TOP_SOURCES: usize = 8;

/// 하루 값
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Day {
    pub visitors: u64,
    pub acquisitions: u64,
    pub installs: u64,
    pub uninstalls: u64,
    pub active: u64,
}

/// 한 달의 유입 경로 하나 (검색이면 검색어까지)
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Source {
    pub source: String,
    pub term: String,
    pub visitors: u64,
    pub acquisitions: u64,
}

/// 패키지 → 날짜 → 값, 패키지 → 달(`YYYY-MM`) → 유입 경로
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Book {
    pub updated_at: Option<String>,
    pub days: BTreeMap<String, BTreeMap<String, Day>>,
    pub sources: BTreeMap<String, BTreeMap<String, Vec<Source>>>,
}

pub fn path(ws_root: &Path) -> PathBuf {
    ws_root.join("revenue").join("acquisition.json")
}

pub fn load(ws_root: &Path) -> Book {
    std::fs::read_to_string(path(ws_root)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save(ws_root: &Path, b: &Book) -> Result<(), String> {
    let p = path(ws_root);
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(b).map_err(|e| e.to_string())? + "\n";
    xita_domain::store::atomic_write(&p, &text).map_err(|e| e.to_string())
}

fn performance_object(pkg: &str, y: i64, m: u32) -> String {
    format!("stats/store_performance/store_performance_{pkg}_{y:04}{m:02}_traffic_source.csv")
}

fn installs_object(pkg: &str, y: i64, m: u32) -> String {
    format!("stats/installs/installs_{pkg}_{y:04}{m:02}_country.csv")
}

/// 머리줄 이름으로 칸을 찾아 줄마다 읽는다. `names` 중 하나라도 없으면 빈 목록
fn rows(csv: &str, required: &[&[&str]], optional: &[&str]) -> Vec<(Vec<String>, Vec<String>)> {
    let mut lines = csv.lines().filter(|l| !l.trim().is_empty());
    let Some(head) = lines.next() else { return Vec::new() };
    let head: Vec<String> = sales::split_csv(head).into_iter().map(|h| h.trim().to_lowercase()).collect();
    let col = |names: &[&str]| head.iter().position(|h| names.contains(&h.as_str()));
    let Some(need) = required.iter().map(|n| col(n)).collect::<Option<Vec<usize>>>() else { return Vec::new() };
    let extra: Vec<Option<usize>> = optional.iter().map(|n| col(&[n])).collect();
    lines
        .map(|l| {
            let f = sales::split_csv(l);
            let get = |i: usize| f.get(i).map(|s| s.trim().to_string()).unwrap_or_default();
            (need.iter().map(|i| get(*i)).collect(), extra.iter().map(|i| i.map(get).unwrap_or_default()).collect())
        })
        .filter(|(n, _): &(Vec<String>, Vec<String>)| dates::parse_day(&n[0]).is_some())
        .collect()
}

fn count(s: &str) -> u64 {
    s.replace(',', "").parse::<f64>().map_or(0, |x| x.max(0.0) as u64)
}

/// 스토어 방문 보고서 → (날짜별 방문·설치, 유입 경로 합계)
pub fn parse_performance(csv: &str) -> (BTreeMap<String, (u64, u64)>, Vec<Source>) {
    let mut days: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut by: BTreeMap<(String, String), (u64, u64)> = BTreeMap::new();
    let need: &[&[&str]] =
        &[&["date"], &["traffic source"], &["store listing visitors"], &["store listing acquisitions"]];
    for (n, x) in rows(csv, need, &["search term", "utm source"]) {
        let (v, a) = (count(&n[2]), count(&n[3]));
        let d = days.entry(n[0][..10].to_string()).or_default();
        d.0 += v;
        d.1 += a;
        let term = if x[0].is_empty() { x[1].clone() } else { x[0].clone() };
        let s = by.entry((n[1].clone(), term)).or_default();
        s.0 += v;
        s.1 += a;
    }
    let sources = by
        .into_iter()
        .map(|((source, term), (visitors, acquisitions))| Source { source, term, visitors, acquisitions })
        .collect();
    (days, sources)
}

/// 설치 보고서(나라별) → 날짜별 (설치, 삭제, 활성 기기)
pub fn parse_installs(csv: &str) -> BTreeMap<String, (u64, u64, u64)> {
    let mut days: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
    let need: &[&[&str]] = &[
        &["date"],
        &["daily device installs"],
        &["daily device uninstalls"],
        &["active device installs", "installs on active devices", "current device installs"],
    ];
    // 기기 기준 삭제 수는 늘 0 으로 오는 계정이 있어 사용자 기준과 견줘 큰 쪽을 쓴다
    for (n, x) in rows(csv, need, &["daily user uninstalls"]) {
        let d = days.entry(n[0][..10].to_string()).or_default();
        d.0 += count(&n[1]);
        d.1 += count(&n[2]).max(count(&x[0]));
        d.2 += count(&n[3]);
    }
    days
}

/// 받은 달 하나를 넣는다. 받지 못한 보고서(None)의 칸은 지난 값을 둔다
pub fn put_month(b: &mut Book, pkg: &str, month: &str, performance: Option<&str>, installs: Option<&str>) {
    let days = b.days.entry(pkg.to_string()).or_default();
    if let Some(csv) = performance {
        let (fresh, sources) = parse_performance(csv);
        for (_, d) in days.iter_mut().filter(|(k, _)| k.starts_with(month)) {
            (d.visitors, d.acquisitions) = (0, 0);
        }
        for (k, (v, a)) in fresh {
            let d = days.entry(k).or_default();
            (d.visitors, d.acquisitions) = (v, a);
        }
        b.sources.entry(pkg.to_string()).or_default().insert(month.to_string(), sources);
    }
    if let Some(csv) = installs {
        for (_, d) in days.iter_mut().filter(|(k, _)| k.starts_with(month)) {
            (d.installs, d.uninstalls, d.active) = (0, 0, 0);
        }
        for (k, (i, u, act)) in parse_installs(csv) {
            let d = days.entry(k).or_default();
            (d.installs, d.uninstalls, d.active) = (i, u, act);
        }
    }
}

/// 앱마다 이번 달·지난달(그 전달은 기록이 없을 때만)을 받아 저장한다. 오류 문장을 돌려준다
pub async fn collect(
    http: &reqwest::Client,
    token: &str,
    bucket: &str,
    root: &Path,
    packages: Vec<String>,
) -> Vec<String> {
    let mut book = load(root);
    let months = sales::recent_months(dates::today(), 3);
    let mut jobs = Vec::new();
    for pkg in packages {
        for (i, (y, m)) in months.iter().copied().enumerate() {
            let month = format!("{y:04}-{m:02}");
            let known = book.days.get(&pkg).is_some_and(|d| d.keys().any(|k| k.starts_with(&month)));
            if i < 2 || !known {
                jobs.push((pkg.clone(), y, m, month));
            }
        }
    }
    let fetched: Vec<_> = futures::stream::iter(jobs.into_iter().map(|(pkg, y, m, month)| async move {
        let perf = google::gcs_object(http, token, bucket, &performance_object(&pkg, y, m)).await;
        let inst = google::gcs_object(http, token, bucket, &installs_object(&pkg, y, m)).await;
        (pkg, month, perf, inst)
    }))
    .buffer_unordered(4)
    .collect()
    .await;
    let mut errors: Vec<String> = Vec::new();
    let mut got = false;
    for (pkg, month, perf, inst) in fetched {
        let mut text = |r: Result<Option<Vec<u8>>, String>| match r {
            Ok(b) => b.map(|b| sales::decode(&b)),
            Err(e) => {
                let e = format!("스토어 유입 보고서: {e}");
                if !errors.contains(&e) {
                    errors.push(e);
                }
                None
            }
        };
        let (perf, inst) = (text(perf), text(inst));
        if perf.is_some() || inst.is_some() {
            got = true;
            put_month(&mut book, &pkg, &month, perf.as_deref(), inst.as_deref());
        }
    }
    if got {
        book.updated_at = Some(xita_domain::store::now_iso());
        if let Err(e) = save(root, &book) {
            errors.push(format!("스토어 유입 기록 저장: {e}"));
        }
    }
    errors
}

/// 기간 합 (`from`..`to`, 날 번호, 끝 제외)
pub fn sum(b: &Book, pkg: &str, from: i64, to: i64) -> Day {
    let mut out = Day::default();
    let Some(days) = b.days.get(pkg) else { return out };
    for d in (from..to).filter_map(|k| days.get(&dates::ymd(k))) {
        out.visitors += d.visitors;
        out.acquisitions += d.acquisitions;
        out.installs += d.installs;
        out.uninstalls += d.uninstalls;
        out.active = d.active;
    }
    out
}

/// 이 앱에 기록된 마지막 날
pub fn last_day(b: &Book, pkg: &str) -> Option<i64> {
    b.days.get(pkg)?.keys().next_back().and_then(|d| dates::parse_day(d))
}

/// 제품 행의 `acquisition`. 기록이 없으면 None (모름)
pub fn summary(b: &Book, pkg: &str) -> Option<Value> {
    let last = last_day(b, pkg)?;
    let now = sum(b, pkg, last + 1 - WINDOW, last + 1);
    let prev = sum(b, pkg, last + 1 - 2 * WINDOW, last + 1 - WINDOW);
    let rate =
        |d: &Day| (d.visitors > 0).then(|| (d.acquisitions as f64 / d.visitors as f64 * 1000.0).round() / 1000.0);
    // 최근 두 달의 유입 경로를 합쳐 많은 순
    let mut by: BTreeMap<(&str, &str), (u64, u64)> = BTreeMap::new();
    for s in b.sources.get(pkg).into_iter().flat_map(|m| m.values().rev().take(2)).flatten() {
        let e = by.entry((&s.source, &s.term)).or_default();
        e.0 += s.visitors;
        e.1 += s.acquisitions;
    }
    // 방문이 적으면 Google 이 경로·검색어를 'Other' 로 가린다: 가린 줄은 빼고 몇 명이 가려졌는지만 알린다
    let hidden: u64 = by.iter().filter(|((s, _), _)| *s == "Other").map(|(_, (v, _))| v).sum();
    let mut top: Vec<_> = by.into_iter().filter(|((s, _), (v, _))| *s != "Other" && *v > 0).collect();
    top.sort_by_key(|(_, (v, _))| std::cmp::Reverse(*v));
    let top: Vec<Value> = top
        .into_iter()
        .take(TOP_SOURCES)
        .map(|((s, t), (v, a))| json!({"source": s, "term": t, "visitors": v, "acquisitions": a}))
        .collect();
    Some(json!({
        "until": dates::ymd(last), "visitors28": now.visitors, "visitors_prev28": prev.visitors,
        "acquisitions28": now.acquisitions, "acquisitions_prev28": prev.acquisitions,
        "conversion": rate(&now), "conversion_prev": rate(&prev),
        "installs28": now.installs, "uninstalls28": now.uninstalls, "active_devices": now.active,
        "top_sources": top, "visitors_source_hidden": hidden,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERF: &str = "Date,Package name,Traffic source,Search term,UTM source,UTM campaign,Store listing acquisitions,Store listing visitors,Store listing conversion rate\n\
2026-10-01,com.x,Google Play search,버스 알림,,,3,10,0.3\n\
2026-10-01,com.x,Google Play explore,,,,1,\"1,000\",0.001\n\
2026-10-02,com.x,Third-party referrals,,blog,launch,2,4,0.5\n";
    const INST: &str = "Date,Package name,Country,Daily Device Installs,Daily Device Uninstalls,Active Device Installs\n\
2026-10-01,com.x,KR,3,1,50\n2026-10-01,com.x,US,1,0,7\n";

    #[test]
    fn reports_parse_by_header_and_sum() {
        let (days, sources) = parse_performance(PERF);
        assert_eq!(days["2026-10-01"], (1010, 4));
        assert!(sources.iter().any(|s| s.term == "버스 알림" && s.visitors == 10 && s.acquisitions == 3));
        assert!(sources.iter().any(|s| s.term == "blog"), "외부 유입은 utm source");
        assert_eq!(parse_installs(INST)["2026-10-01"], (4, 1, 57), "나라를 합친다");
        assert!(parse_performance("Date,Other\n2026-10-01,1\n").0.is_empty(), "모르는 모양은 비운다");
    }

    #[test]
    fn a_month_is_replaced_and_missing_reports_keep_old_values() {
        let mut b = Book::default();
        put_month(&mut b, "com.x", "2026-10", Some(PERF), Some(INST));
        let s = summary(&b, "com.x").unwrap();
        assert_eq!((s["until"].as_str(), s["visitors28"].as_u64()), (Some("2026-10-02"), Some(1014)));
        assert_eq!((s["installs28"].as_u64(), s["acquisitions28"].as_u64()), (Some(4), Some(6)));
        assert_eq!(s["top_sources"][0]["source"], "Google Play explore");
        // 같은 달을 다시 받으면 바뀌고(더해지지 않고), 못 받은 보고서의 값은 남는다
        let fresh = "Date,Traffic source,Store listing acquisitions,Store listing visitors\n2026-10-02,Google Play search,1,2\n";
        put_month(&mut b, "com.x", "2026-10", Some(fresh), None);
        let s = summary(&b, "com.x").unwrap();
        assert_eq!((s["visitors28"].as_u64(), s["installs28"].as_u64()), (Some(2), Some(4)));
        assert!(summary(&b, "com.none").is_none(), "기록이 없으면 모름");
    }
}
