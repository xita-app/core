//! 판매 수익 — Google Play 판매 보고서(Cloud Storage 의 월별 `sales/salesreport_YYYYMM.zip`)와 손으로 적은 판매.
//!
//! - Play 기록 `<workspace>/revenue/sales-daily.json`:
//!   `{updated_at, days: {"YYYY-MM-DD": {"<패키지명>": {"<통화>": {"a": 금액, "n": 주문 수}}}}}`.
//!   보고서는 달마다 하나라, 받은 달의 날짜는 통째로 바꾼다 (환불이 나중에 들어오기 때문).
//! - 직접 적은 판매 `<workspace>/revenue/manual-sales.json`: `{entries: [{id, date, product, amount, currency, source, note}]}`.
//!   홈페이지·다른 스토어처럼 Play 밖에서 판 것.
//! - 금액은 통화별로만 더한다 (환율로 바꾸지 않는다).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::dates;

pub fn play_path(ws_root: &Path) -> PathBuf {
    ws_root.join("revenue").join("sales-daily.json")
}

pub fn manual_path(ws_root: &Path) -> PathBuf {
    ws_root.join("revenue").join("manual-sales.json")
}

/// 날짜 → 패키지 → 통화 → (금액, 주문 수)
pub type Days = BTreeMap<String, BTreeMap<String, BTreeMap<String, (f64, i64)>>>;

/// `gs://pubsite_prod_rev_123/sales/` · `pubsite_prod_rev_123` → `pubsite_prod_rev_123`
pub fn bucket_name(raw: &str) -> Option<String> {
    let s = raw.trim().trim_start_matches("gs://");
    let name = s.split('/').next().unwrap_or("").trim();
    let ok = !name.is_empty()
        && name.len() <= 222
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '.'));
    ok.then(|| name.to_string())
}

/// 그 달 보고서 객체 이름
pub fn month_object(year: i64, month: u32) -> String {
    format!("sales/salesreport_{year:04}{month:02}.zip")
}

/// 오늘 기준 최근 `n` 달 (이번 달 먼저)
pub fn recent_months(today: i64, n: usize) -> Vec<(i64, u32)> {
    let (mut y, mut m, _) = dates::civil(today);
    let mut out = Vec::new();
    for _ in 0..n {
        out.push((y, m));
        if m == 1 {
            y -= 1;
            m = 12;
        } else {
            m -= 1;
        }
    }
    out
}

/// zip 안의 CSV 하나를 꺼낸다 (macOS 기본 `unzip`). UTF-8·UTF-16(BOM) 둘 다
pub fn unzip_csv(bytes: &[u8]) -> Result<String, String> {
    let dir = std::env::temp_dir().join(format!("xita-sales-{}-{}", std::process::id(), dates::now_secs()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let zip = dir.join("report.zip");
    let res = (|| {
        std::fs::write(&zip, bytes).map_err(|e| e.to_string())?;
        let out =
            std::process::Command::new("/usr/bin/unzip").arg("-p").arg(&zip).output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err("판매 보고서 압축을 풀지 못했습니다".to_string());
        }
        Ok(decode(&out.stdout))
    })();
    let _ = std::fs::remove_dir_all(&dir);
    res
}

pub(super) fn decode(b: &[u8]) -> String {
    if b.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = b[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&units);
    }
    let b = b.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(b);
    String::from_utf8_lossy(b).into_owned()
}

/// 따옴표를 지키는 CSV 한 줄 나누기
pub(super) fn split_csv(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

fn number(s: &str) -> Option<f64> {
    s.trim().replace(',', "").parse().ok()
}

/// 판매 보고서 CSV → 날짜·패키지·통화별 합계. 환불은 빼고(음수), 취소된 주문은 넣지 않는다
pub fn parse_report(csv: &str) -> Days {
    let mut days = Days::new();
    let mut lines = csv.lines().filter(|l| !l.trim().is_empty());
    let Some(head) = lines.next() else { return days };
    let head: Vec<String> = split_csv(head).into_iter().map(|h| h.trim().to_lowercase()).collect();
    let col = |names: &[&str]| head.iter().position(|h| names.contains(&h.as_str()));
    let (Some(date), Some(pkg), Some(cur), Some(amount)) = (
        col(&["order charged date", "transaction date"]),
        col(&["product id", "package id"]),
        col(&["currency of sale", "buyer currency"]),
        col(&["charged amount", "item price"]),
    ) else {
        return days;
    };
    let status = col(&["financial status"]);
    for line in lines {
        let f = split_csv(line);
        let get = |i: usize| f.get(i).map(|s| s.trim()).unwrap_or("");
        let st = status.map(|i| get(i).to_lowercase()).unwrap_or_default();
        if st.contains("cancel") || st.contains("decline") {
            continue;
        }
        let Some(mut a) = number(get(amount)) else { continue };
        let refund = st.contains("refund");
        if refund && a > 0.0 {
            a = -a;
        }
        let d = get(date);
        let d = if d.len() >= 10 { &d[..10] } else { d };
        if dates::parse_day(d).is_none() || get(pkg).is_empty() || get(cur).is_empty() {
            continue;
        }
        let slot = days
            .entry(d.to_string())
            .or_default()
            .entry(get(pkg).to_string())
            .or_default()
            .entry(get(cur).to_string())
            .or_insert((0.0, 0));
        slot.0 += a;
        slot.1 += if refund { 0 } else { 1 };
    }
    days
}

pub fn load_play(ws_root: &Path) -> (Option<String>, Days) {
    let v: Value = std::fs::read_to_string(play_path(ws_root))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let mut days = Days::new();
    for (d, pkgs) in v["days"].as_object().into_iter().flatten() {
        for (p, curs) in pkgs.as_object().into_iter().flatten() {
            for (c, m) in curs.as_object().into_iter().flatten() {
                days.entry(d.clone())
                    .or_default()
                    .entry(p.clone())
                    .or_default()
                    .insert(c.clone(), (m["a"].as_f64().unwrap_or(0.0), m["n"].as_i64().unwrap_or(0)));
            }
        }
    }
    (v["updated_at"].as_str().map(str::to_string), days)
}

/// 받은 달(`YYYY-MM`)의 날짜를 새 값으로 바꿔 저장한다
pub fn save_months(ws_root: &Path, months: &[String], fresh: &Days) -> Result<(), String> {
    let (_, mut days) = load_play(ws_root);
    days.retain(|d, _| !months.iter().any(|m| d.starts_with(m.as_str())));
    for (d, v) in fresh {
        days.insert(d.clone(), v.clone());
    }
    let days_json: serde_json::Map<String, Value> = days
        .iter()
        .map(|(d, pkgs)| {
            let pkgs: serde_json::Map<String, Value> = pkgs
                .iter()
                .map(|(p, curs)| {
                    let curs: serde_json::Map<String, Value> =
                        curs.iter().map(|(c, (a, n))| (c.clone(), json!({"a": round2(*a), "n": n}))).collect();
                    (p.clone(), Value::Object(curs))
                })
                .collect();
            (d.clone(), Value::Object(pkgs))
        })
        .collect();
    let v = json!({"updated_at": xita_domain::store::now_iso(), "days": days_json});
    let path = play_path(ws_root);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())? + "\n";
    xita_domain::store::atomic_write(&path, &text).map_err(|e| e.to_string())
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

// ---- 직접 적은 판매 -----------------------------------------------------------------

pub fn load_manual(ws_root: &Path) -> Vec<Value> {
    std::fs::read_to_string(manual_path(ws_root))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["entries"].as_array().cloned())
        .unwrap_or_default()
}

fn save_manual(ws_root: &Path, entries: &[Value]) -> Result<(), String> {
    let path = manual_path(ws_root);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(&json!({"entries": entries})).map_err(|e| e.to_string())? + "\n";
    xita_domain::store::atomic_write(&path, &text).map_err(|e| e.to_string())
}

/// 판매 한 건을 적는다. `{date, product, amount, currency, source?, note?}`
pub fn add_manual(ws_root: &Path, body: &Value) -> Result<Value, String> {
    let date = body["date"].as_str().unwrap_or("").trim();
    dates::parse_day(date).ok_or("date 는 YYYY-MM-DD 여야 합니다")?;
    let product = body["product"].as_str().unwrap_or("").trim();
    if product.is_empty() {
        return Err("product 가 필요합니다".into());
    }
    let amount = body["amount"]
        .as_f64()
        .or_else(|| body["amount"].as_str().and_then(number))
        .ok_or("amount 가 숫자여야 합니다")?;
    let currency = body["currency"].as_str().unwrap_or("").trim().to_uppercase();
    if currency.len() != 3 || !currency.chars().all(|c| c.is_ascii_uppercase()) {
        return Err("currency 는 KRW·USD 같은 세 글자여야 합니다".into());
    }
    let mut entries = load_manual(ws_root);
    let id = format!("s-{}-{}", dates::now_secs(), entries.len() + 1);
    let e = json!({
        "id": id, "date": date, "product": product, "amount": amount, "currency": currency,
        "source": body["source"].as_str().unwrap_or("").trim(),
        "note": body["note"].as_str().unwrap_or("").trim(),
        "created_at": xita_domain::store::now_iso(),
    });
    entries.push(e.clone());
    save_manual(ws_root, &entries)?;
    Ok(e)
}

pub fn remove_manual(ws_root: &Path, id: &str) -> Result<(), String> {
    let mut entries = load_manual(ws_root);
    let before = entries.len();
    entries.retain(|e| e["id"].as_str() != Some(id));
    if entries.len() == before {
        return Err(format!("no sale {id}"));
    }
    save_manual(ws_root, &entries)
}

// ---- 화면용 보고서 ----------------------------------------------------------------

/// 최근 `days` 일 판매 보고서. `packages` = 패키지명 → (제품 id, 이름), `names` = 제품 id → 이름
pub fn report(
    ws_root: &Path,
    packages: &BTreeMap<String, (String, String)>,
    names: &BTreeMap<String, String>,
    days: i64,
    product: Option<&str>,
    today: i64,
    connected: bool,
) -> Value {
    let (updated_at, play) = load_play(ws_root);
    let manual = load_manual(ws_root);
    let start = today - days + 1;
    let prev_start = start - days;
    let dates_list: Vec<String> = (start..=today).map(dates::ymd).collect();
    let idx = |d: &str| dates::parse_day(d).filter(|x| *x >= start && *x <= today).map(|x| (x - start) as usize);
    let in_prev = |d: &str| dates::parse_day(d).is_some_and(|x| x >= prev_start && x < start);

    // (제품 id, 통화) → (합계, 주문 수, 일별)
    let mut per: BTreeMap<(String, String), (f64, i64, Vec<f64>)> = BTreeMap::new();
    let mut cur_total: BTreeMap<String, (f64, i64, f64, Vec<f64>)> = BTreeMap::new();
    let mut add = |pid: String, cur: String, date: &str, a: f64, n: i64| {
        if product.is_some_and(|p| p != pid) {
            return;
        }
        let t = cur_total.entry(cur.clone()).or_insert((0.0, 0, 0.0, vec![0.0; dates_list.len()]));
        if let Some(i) = idx(date) {
            t.0 += a;
            t.1 += n;
            t.3[i] += a;
            let row = per.entry((pid, cur)).or_insert((0.0, 0, vec![0.0; dates_list.len()]));
            row.0 += a;
            row.1 += n;
            row.2[i] += a;
        } else if in_prev(date) {
            t.2 += a;
        }
    };
    for (d, pkgs) in &play {
        for (pkg, curs) in pkgs {
            let pid = packages.get(pkg).map(|(id, _)| id.clone()).unwrap_or_else(|| pkg.clone());
            for (c, (a, n)) in curs {
                add(pid.clone(), c.clone(), d, *a, *n);
            }
        }
    }
    for e in &manual {
        let (Some(d), Some(p), Some(a), Some(c)) =
            (e["date"].as_str(), e["product"].as_str(), e["amount"].as_f64(), e["currency"].as_str())
        else {
            continue;
        };
        add(p.to_string(), c.to_string(), d, a, 1);
    }
    let label = |pid: &str| {
        names.get(pid).cloned().or_else(|| packages.values().find(|(id, _)| id == pid).map(|(_, n)| n.clone()))
    };
    let currencies: Vec<Value> = cur_total
        .iter()
        .map(|(c, (t, n, prev, daily))| {
            json!({"currency": c, "total": round2(*t), "orders": n, "prev_total": round2(*prev),
                   "daily": daily.iter().map(|x| round2(*x)).collect::<Vec<_>>()})
        })
        .collect();
    let mut products: Vec<Value> = per
        .iter()
        .map(|((pid, c), (t, n, daily))| {
            json!({"product": pid, "label": label(pid).unwrap_or_else(|| pid.clone()), "known": names.contains_key(pid),
                   "currency": c, "total": round2(*t), "orders": n,
                   "daily": daily.iter().map(|x| round2(*x)).collect::<Vec<_>>()})
        })
        .collect();
    products.sort_by(|a, b| b["total"].as_f64().partial_cmp(&a["total"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    let mut entries: Vec<Value> = manual
        .into_iter()
        .filter(|e| product.is_none_or(|p| e["product"].as_str() == Some(p)))
        .map(|mut e| {
            if let Some(n) = e["product"].as_str().and_then(label) {
                e["label"] = json!(n);
            }
            e
        })
        .collect();
    entries.sort_by(|a, b| b["date"].as_str().cmp(&a["date"].as_str()));
    json!({
        "ok": true, "days": days, "until": dates::ymd(today), "dates": dates_list, "updated_at": updated_at,
        "connected": connected, "currencies": currencies, "products": products, "entries": entries,
    })
}

/// 일별 합계 → (최근 7일, 그 전 7일)
fn weeks(daily: &[f64]) -> (f64, f64) {
    let n = daily.len();
    let d7: f64 = daily[n.saturating_sub(7)..].iter().sum();
    let prev7: f64 = daily[n.saturating_sub(14)..n.saturating_sub(7)].iter().sum();
    (round2(d7), round2(prev7))
}

/*
 * 변경 전 정책: 판매(Play 판매 보고서·직접 적은 판매) 추이는 수익 › 판매 탭에만 있었고, 제품 카드·제품 상세·현황 KPI 는 광고 수익만 보였다.
 * 변경 후 정책: 30일 판매 리포트에서 제품마다 가장 큰 통화의 `{currency, d7, prev7, d30, orders30, daily[30]}` 을 만들어 제품 행 `sales` 에,
 *   통화별 7일 합을 현황 `totals.sales_7d` 에 싣는다. 환율 변환은 하지 않는다.
 * 변경 이유: 스토어 유료 판매 앱도 수익 추이를 볼 수 있게 (소유자 요청 2026-11-02).
 * 영향 범위: `GET /v1/portfolio` 응답(새 필드만 추가)과 그것을 쓰는 xita 웹·xita 데스크탑 제품 카드·상세·현황. 기존 `revenue`(광고)는 그대로.
 */
/// `report(.., 30, ..)` 결과 → 제품 id → 판매 요약
pub fn product_summaries(report: &Value) -> BTreeMap<String, Value> {
    let mut best: BTreeMap<String, &Value> = BTreeMap::new();
    for p in report["products"].as_array().into_iter().flatten().filter(|p| p["known"] == true) {
        let Some(id) = p["product"].as_str() else { continue };
        let total = p["total"].as_f64().unwrap_or(0.0);
        if best.get(id).is_none_or(|b| b["total"].as_f64().unwrap_or(0.0) < total) {
            best.insert(id.to_string(), p);
        }
    }
    best.into_iter()
        .map(|(id, p)| {
            let daily: Vec<f64> = p["daily"].as_array().into_iter().flatten().filter_map(Value::as_f64).collect();
            let (d7, prev7) = weeks(&daily);
            (id, json!({"currency": p["currency"], "d7": d7, "prev7": prev7, "d30": p["total"], "orders30": p["orders"], "daily": daily}))
        })
        .collect()
}

/* 제품별 주문 수 (새, 2026-12-22)
 * 변경 전 정책: 제품 행의 판매 요약은 숫자가 가장 큰 통화 하나뿐이라, 여러 나라에서 팔리는 앱은 실제보다 적게 보였다.
 * 변경 후 정책: 통화와 상관없이 셀 수 있는 주문 수(7일·그 전 7일·30일)와 30일 통화별 금액을 제품 행 `orders` 에 싣는다.
 * 변경 이유: 어느 앱이 팔리는지 분석이 알게 한다 (사용자 요청 2026-12-22).
 * 영향 범위: 현황 제품 행의 새 칸과 신호·분석 입력. 기존 `sales` 는 그대로다. */
/// 제품 id → `{d7, prev7, d30, amounts30: {통화: 금액}}`. `packages` = 패키지명 → (제품 id, 이름)
pub fn orders(ws_root: &Path, packages: &BTreeMap<String, (String, String)>, today: i64) -> BTreeMap<String, Value> {
    let mut per: BTreeMap<String, ([i64; 3], BTreeMap<String, f64>)> = BTreeMap::new();
    let mut add = |pid: &str, date: &str, cur: &str, a: f64, n: i64| {
        let Some(back) = dates::parse_day(date).map(|d| today - d).filter(|b| (0..30).contains(b)) else { return };
        let row = per.entry(pid.to_string()).or_default();
        match back {
            0..7 => row.0[0] += n,
            7..14 => row.0[1] += n,
            _ => {}
        }
        row.0[2] += n;
        *row.1.entry(cur.to_string()).or_default() += a;
    };
    for (d, pkgs) in &load_play(ws_root).1 {
        for (pkg, curs) in pkgs {
            let Some((pid, _)) = packages.get(pkg) else { continue };
            for (c, (a, n)) in curs {
                add(pid, d, c, *a, *n);
            }
        }
    }
    for e in &load_manual(ws_root) {
        if let (Some(d), Some(p), Some(a), Some(c)) =
            (e["date"].as_str(), e["product"].as_str(), e["amount"].as_f64(), e["currency"].as_str())
        {
            add(p, d, c, a, 1);
        }
    }
    per.into_iter()
        .map(|(pid, ([d7, prev7, d30], amounts))| {
            let amounts: BTreeMap<String, f64> = amounts.into_iter().map(|(c, a)| (c, round2(a))).collect();
            (pid, json!({"d7": d7, "prev7": prev7, "d30": d30, "amounts30": amounts}))
        })
        .collect()
}

/// 통화별 7일·그 전 7일 합 (현황 KPI)
pub fn totals_7d(report: &Value) -> Vec<Value> {
    report["currencies"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            let daily: Vec<f64> = c["daily"].as_array().into_iter().flatten().filter_map(Value::as_f64).collect();
            let (d7, prev7) = weeks(&daily);
            json!({"currency": c["currency"], "d7": d7, "prev7": prev7})
        })
        .filter(|c| c["d7"].as_f64().unwrap_or(0.0) != 0.0 || c["prev7"].as_f64().unwrap_or(0.0) != 0.0)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn product_summaries_pick_the_main_currency_and_split_weeks() {
        let mut daily = vec![0.0; 30];
        daily[29] = 3.0;
        daily[20] = 2.0;
        daily[10] = 5.0;
        let r = json!({
            "products": [
                {"product": "a", "known": true, "currency": "KRW", "total": 10.0, "orders": 3, "daily": daily},
                {"product": "a", "known": true, "currency": "USD", "total": 1.0, "orders": 1, "daily": vec![0.0; 30]},
                {"product": "com.unknown", "known": false, "currency": "USD", "total": 99.0, "orders": 1, "daily": vec![0.0; 30]},
            ],
            "currencies": [
                {"currency": "KRW", "daily": daily},
                {"currency": "EUR", "daily": vec![0.0; 30]},
            ],
        });
        let s = product_summaries(&r);
        assert_eq!(s.len(), 1, "unknown packages are not products");
        assert_eq!(s["a"]["currency"], "KRW");
        assert_eq!(s["a"]["d7"], 3.0);
        assert_eq!(s["a"]["prev7"], 2.0);
        assert_eq!(s["a"]["d30"], 10.0);
        assert_eq!(s["a"]["daily"].as_array().unwrap().len(), 30);
        assert_eq!(
            totals_7d(&r),
            vec![json!({"currency": "KRW", "d7": 3.0, "prev7": 2.0})],
            "empty currencies dropped"
        );
    }

    #[test]
    fn bucket_names_from_console_uri() {
        assert_eq!(bucket_name("gs://pubsite_prod_rev_0123/sales/").as_deref(), Some("pubsite_prod_rev_0123"));
        assert_eq!(bucket_name(" pubsite_prod_rev_0123 ").as_deref(), Some("pubsite_prod_rev_0123"));
        assert_eq!(bucket_name("gs://Bad Bucket"), None);
        assert_eq!(bucket_name(""), None);
    }

    #[test]
    fn months_roll_over_the_year() {
        let jan = dates::days_from_civil(2026, 1, 15);
        assert_eq!(recent_months(jan, 3), vec![(2026, 1), (2025, 12), (2025, 11)]);
        assert_eq!(month_object(2026, 1), "sales/salesreport_202601.zip");
    }

    #[test]
    fn parses_play_sales_report() {
        let csv = "\u{feff}Order Number,Order Charged Date,Order Charged Timestamp,Financial Status,Device Model,Product Title,Product ID,Product Type,SKU ID,Currency of Sale,Item Price,Taxes Collected,Charged Amount\n\
GPA.1,2026-10-02,1,Charged,x,\"Sample, Pro\",app.sample,paidapp,,KRW,\"13,000.00\",0,\"13,000.00\"\n\
GPA.2,2026-10-02,1,Charged,x,Sample,app.sample,paidapp,,USD,9.99,0,9.99\n\
GPA.3,2026-10-03,1,Refund,x,Sample,app.sample,paidapp,,KRW,13000,0,13000\n\
GPA.4,2026-10-03,1,Cancelled,x,Sample,app.sample,paidapp,,KRW,13000,0,13000\n";
        let d = parse_report(&decode(csv.as_bytes()));
        assert_eq!(d["2026-10-02"]["app.sample"]["KRW"], (13000.0, 1));
        assert_eq!(d["2026-10-02"]["app.sample"]["USD"], (9.99, 1));
        assert_eq!(d["2026-10-03"]["app.sample"]["KRW"], (-13000.0, 0), "환불은 빼고 취소는 넣지 않는다");
    }

    #[test]
    fn report_merges_play_and_manual_by_currency() {
        let dir = std::env::temp_dir().join(format!("xita-sales-test-{}", dates::now_secs()));
        std::fs::create_dir_all(&dir).unwrap();
        let today = dates::days_from_civil(2026, 10, 28);
        let mut fresh = Days::new();
        fresh
            .entry("2026-10-20".into())
            .or_default()
            .entry("app.sample".into())
            .or_default()
            .insert("KRW".into(), (26000.0, 2));
        save_months(&dir, &["2026-10".into()], &fresh).unwrap();
        add_manual(&dir, &json!({"date": "2026-10-25", "product": "sample", "amount": 13000, "currency": "krw", "source": "홈페이지"})).unwrap();
        assert!(
            add_manual(&dir, &json!({"date": "10/25", "product": "sample", "amount": 1, "currency": "KRW"})).is_err()
        );
        let pk = BTreeMap::from([("app.sample".to_string(), ("sample".to_string(), "Sample".to_string()))]);
        let names = BTreeMap::from([("sample".to_string(), "Sample".to_string())]);
        let r = report(&dir, &pk, &names, 30, None, today, true);
        assert_eq!(r["currencies"][0]["currency"], "KRW");
        assert_eq!(r["currencies"][0]["total"], 39000.0);
        assert_eq!(r["currencies"][0]["orders"], 3);
        assert_eq!(r["products"][0]["label"], "Sample");
        assert_eq!(r["entries"][0]["source"], "홈페이지");
        let id = r["entries"][0]["id"].as_str().unwrap().to_string();
        remove_manual(&dir, &id).unwrap();
        assert!(load_manual(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
