//! 광고 수익 기록 `<workspace>/revenue/admob-daily.json` (옛 TS 와 같은 형식):
//! `{updated_at, days: {"YYYY-MM-DD": {"<admob app id>": {"e": USD, "i": 노출}}}}`.
//! 조회 결과는 날짜 단위로 덮어 병합한다 (최근 며칠은 AdMob 이 확정 전이라 매번 바뀐다).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::dates;

pub fn path(ws_root: &Path) -> PathBuf {
    ws_root.join("revenue").join("admob-daily.json")
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct History {
    pub updated_at: Option<String>,
    /// 날짜 → 앱 id → (수익, 노출)
    pub days: BTreeMap<String, BTreeMap<String, (f64, u64)>>,
}

pub fn parse(v: &Value) -> History {
    let mut h = History { updated_at: v["updated_at"].as_str().map(str::to_string), ..Default::default() };
    for (date, apps) in v["days"].as_object().into_iter().flatten() {
        let row = h.days.entry(date.clone()).or_default();
        for (app, m) in apps.as_object().into_iter().flatten() {
            row.insert(app.clone(), (m["e"].as_f64().unwrap_or(0.0), m["i"].as_u64().unwrap_or(0)));
        }
    }
    h
}

pub fn load(ws_root: &Path) -> History {
    std::fs::read_to_string(path(ws_root))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .map(|v| parse(&v))
        .unwrap_or_default()
}

fn to_json(h: &History) -> Value {
    let days: serde_json::Map<String, Value> = h
        .days
        .iter()
        .map(|(d, apps)| {
            let apps: serde_json::Map<String, Value> =
                apps.iter().map(|(a, (e, i))| (a.clone(), json!({"e": e, "i": i}))).collect();
            (d.clone(), Value::Object(apps))
        })
        .collect();
    json!({"updated_at": h.updated_at, "days": days})
}

/// 새로 받은 날짜들을 덮어 넣고 저장한다
pub fn merge_save(ws_root: &Path, fresh: &Value) -> Result<(), String> {
    let mut h = load(ws_root);
    for (date, apps) in parse(&json!({"days": fresh})).days {
        h.days.insert(date, apps);
    }
    h.updated_at = Some(xita_domain::store::now_iso());
    let text = serde_json::to_string_pretty(&to_json(&h)).map_err(|e| e.to_string())? + "\n";
    xita_domain::store::atomic_write(&path(ws_root), &text).map_err(|e| e.to_string())
}

/// 앱 하나의 기간 합 (`from_back`..`to_back` 일 전, 오늘 = 0)
fn sum(h: &History, app: &str, today: i64, from_back: i64, to_back: i64) -> (f64, u64) {
    let mut e = 0.0;
    let mut i = 0;
    for k in from_back..to_back {
        if let Some((de, di)) = h.days.get(&dates::ymd(today - k)).and_then(|row| row.get(app)) {
            e += de;
            i += di;
        }
    }
    (e, i)
}

fn round(x: f64) -> f64 {
    (x * 1e4).round() / 1e4
}

/// 제품 카드의 `revenue` (`{d7, prev7, d30, impressions7, impressions14, daily}`). 기록이 없으면 None
pub fn product_summary(h: &History, app: &str, today: i64) -> Option<Value> {
    if !h.days.values().any(|row| row.contains_key(app)) {
        return None;
    }
    let (d7, i7) = sum(h, app, today, 0, 7);
    let (prev7, i_prev7) = sum(h, app, today, 7, 14);
    let (d30, _) = sum(h, app, today, 0, 30);
    let daily: Vec<f64> = (0..30)
        .rev()
        .map(|k| round(h.days.get(&dates::ymd(today - k)).and_then(|r| r.get(app)).map_or(0.0, |v| v.0)))
        .collect();
    Some(json!({
        "d7": round(d7), "prev7": round(prev7), "d30": round(d30),
        "impressions7": i7, "impressions14": i7 + i_prev7, "daily": daily,
    }))
}

/// 전체 7일·그 전 7일 합. 기록이 하나도 없으면 None
pub fn totals(h: &History, today: i64) -> Option<(f64, f64)> {
    if h.days.is_empty() {
        return None;
    }
    let apps: Vec<String> = h
        .days
        .values()
        .flat_map(|r| r.keys().cloned())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let (mut a, mut b) = (0.0, 0.0);
    for app in &apps {
        a += sum(h, app, today, 0, 7).0;
        b += sum(h, app, today, 7, 14).0;
    }
    Some((round(a), round(b)))
}

/// `GET /v1/portfolio/revenue` 응답. `apps`: 앱 id → (제품 id, 이름). `only` 를 주면 그 제품 앱만
pub fn report(
    h: &History,
    apps: &BTreeMap<String, (String, String)>,
    days: i64,
    only: Option<&str>,
    today: i64,
) -> Value {
    let dates_: Vec<String> = (0..days).rev().map(|k| dates::ymd(today - k)).collect();
    let keep = |app: &str| only.is_none_or(|p| apps.get(app).is_some_and(|(pid, _)| pid == p));
    let mut per: BTreeMap<String, (f64, u64, Vec<f64>)> = BTreeMap::new();
    let daily: Vec<Value> = dates_
        .iter()
        .enumerate()
        .map(|(idx, date)| {
            let (mut e, mut i) = (0.0, 0);
            for (app, (de, di)) in h.days.get(date).into_iter().flatten().filter(|(a, _)| keep(a)) {
                e += de;
                i += di;
                let row = per.entry(app.clone()).or_insert_with(|| (0.0, 0, vec![0.0; dates_.len()]));
                row.0 += de;
                row.1 += di;
                row.2[idx] += de;
            }
            json!({"date": date, "earnings": round(e), "impressions": i, "recorded": h.days.contains_key(date)})
        })
        .collect();
    let mut rows: Vec<Value> = per
        .into_iter()
        .map(|(app, (e, i, d))| {
            let (product, label) = apps.get(&app).cloned().map_or((Value::Null, app.clone()), |(p, n)| (json!(p), n));
            json!({"app_id": app, "product": product, "label": label, "earnings": round(e), "impressions": i,
                   "daily": d.into_iter().map(round).collect::<Vec<_>>()})
        })
        .collect();
    rows.sort_by(|a, b| {
        b["earnings"].as_f64().partial_cmp(&a["earnings"].as_f64()).unwrap_or(std::cmp::Ordering::Equal)
    });
    let total_e: f64 = rows.iter().filter_map(|r| r["earnings"].as_f64()).sum();
    let total_i: u64 = rows.iter().filter_map(|r| r["impressions"].as_u64()).sum();
    json!({
        "ok": true, "days": days, "until": dates_.last(), "currency": "USD", "updated_at": h.updated_at,
        "total": {"earnings": round(total_e), "impressions": total_i},
        "daily": daily, "apps": rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hist(today: i64) -> History {
        let mut h = History::default();
        let mut put = |back: i64, app: &str, e: f64, i: u64| {
            h.days.entry(dates::ymd(today - back)).or_default().insert(app.into(), (e, i));
        };
        put(0, "A", 1.0, 10);
        put(6, "A", 0.5, 5);
        put(8, "A", 4.0, 40);
        put(1, "B", 0.25, 3);
        h
    }

    #[test]
    fn product_summary_splits_weeks() {
        let t = 20_000;
        let s = product_summary(&hist(t), "A", t).unwrap();
        assert_eq!(s["d7"], 1.5);
        assert_eq!(s["prev7"], 4.0);
        assert_eq!(s["d30"], 5.5);
        assert_eq!(s["impressions7"], 15);
        assert_eq!(s["daily"].as_array().unwrap().len(), 30);
        assert_eq!(s["daily"][29], 1.0, "오늘이 마지막");
        assert!(product_summary(&hist(t), "nope", t).is_none());
        assert_eq!(totals(&hist(t), t), Some((1.75, 4.0)));
    }

    #[test]
    fn report_filters_by_product_and_labels_apps() {
        let t = 20_000;
        let mut apps = BTreeMap::new();
        apps.insert("A".to_string(), ("pa".to_string(), "앱 A".to_string()));
        let r = report(&hist(t), &apps, 7, None, t);
        assert_eq!(r["total"]["earnings"], 1.75);
        assert_eq!(r["apps"][0]["label"], "앱 A");
        assert_eq!(r["apps"][1]["product"], Value::Null);
        let only = report(&hist(t), &apps, 7, Some("pa"), t);
        assert_eq!(only["apps"].as_array().unwrap().len(), 1);
        assert_eq!(only["daily"].as_array().unwrap().len(), 7);
    }

    #[test]
    fn merge_keeps_old_days_and_overwrites_fresh() {
        let dir = std::env::temp_dir().join(format!("xita-rev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        merge_save(&dir, &json!({"2026-10-01": {"A": {"e": 1.0, "i": 1}}, "2026-10-02": {}})).unwrap();
        merge_save(&dir, &json!({"2026-10-02": {"A": {"e": 2.0, "i": 2}}})).unwrap();
        let h = load(&dir);
        assert_eq!(h.days["2026-10-01"]["A"], (1.0, 1));
        assert_eq!(h.days["2026-10-02"]["A"], (2.0, 2));
        assert!(h.updated_at.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
