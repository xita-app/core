//! 제안 성적표 — 나간 제안마다 앞뒤 같은 기간의 유입·판매·광고 수익을 견준다.
//!
//! /* 제안 성적표 (새, 2026-12-22)
//!  * 변경 전 정책: 제안을 실행한 뒤 매출이 달라졌는지 재지 않았다. 다음 제안도 지난 결과를 몰랐다.
//!  * 변경 후 정책: 제안에서 나온 할 일이 나가면(SHIPPED 또는 스토어 반영 `live_at`) 나간 날을 `monitor/outcomes.json` 에 적고,
//!  *   일별 기록에서 나간 날 앞뒤 같은 길이(7~28일)를 견줘 좋아짐·나빠짐·차이 없음·판단 불가로 말한다.
//!  *   수가 적으면 판단하지 않는다. 다른 요인을 떼어 내지 못하므로 원인이 아니라 앞뒤 차이로만 쓴다.
//!  * 변경 이유: 효과 있던 방식을 늘리고 없던 방식을 빼게 한다 (사용자 요청 2026-12-22).
//!  * 영향 범위: `GET /v1/desk` 의 새 칸 `outcomes`, 성장 담당의 입력. */

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use xita_domain::{Doc, Workspace};

use super::{acquisition, dates, revenue, sales};

/// 견주는 기간: 최소 7일이 지나야 말하고, 길어도 28일
const MIN_DAYS: i64 = 7;
const MAX_DAYS: i64 = 28;
/// 보여 줄 최대 수
const SHOW: usize = 30;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Item {
    pub product: String,
    pub title: String,
    pub kind: String,
    pub metric: String,
    /// 나간 날 (YYYY-MM-DD)
    pub shipped: String,
    pub package: Option<String>,
    pub admob_app_id: Option<String>,
}

pub fn path(ws_root: &Path) -> PathBuf {
    super::advice::dir(ws_root).join("outcomes.json")
}

pub fn load(ws_root: &Path) -> BTreeMap<String, Item> {
    std::fs::read_to_string(path(ws_root)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// 매출을 노린 제안에서 나온 할 일인가. 결함·이슈 정리는 매출로 잴 일이 아니라 뺀다
fn from_proposal(d: &Doc) -> bool {
    let kind = d.get_str("proposal_kind").unwrap_or_default();
    !matches!(kind, "error" | "release" | "work")
        && d.get_str("source").is_some_and(|s| {
            matches!(
                s,
                "autopilot:growth" | "autopilot:competitor" | "autopilot:advice" | "autopilot:review" | "advice"
            )
        })
}

/// 나간 날: 스토어 반영 날이 먼저, 없으면 SHIPPED 가 된 날
fn shipped_day(d: &Doc) -> Option<String> {
    let day = |k: &str| d.get_str(k).filter(|v| dates::parse_day(v).is_some()).map(|v| v[..10].to_string());
    day("live_at").or_else(|| {
        d.get_str("status").is_some_and(|s| s.eq_ignore_ascii_case("SHIPPED")).then(|| day("updated_at")).flatten()
    })
}

/// 새로 나간 제안을 적는다 (한 번 적은 나간 날은 스토어 반영 날이 생길 때만 바꾼다). 새로 적은 수
pub fn sync(ws: &Workspace, products: &[Value]) -> Result<usize, String> {
    let mut items = load(ws.root());
    let before = items.clone();
    for d in ws.list("change").unwrap_or_default().iter().filter(|d| from_proposal(d)) {
        let (Some(day), Some(pid)) = (shipped_day(d), d.get_str("product")) else { continue };
        if items.contains_key(d.id()) && d.get_str("live_at").is_none() {
            continue;
        }
        let p = products.iter().find(|p| p["id"] == pid);
        let of = |k: &str| p.and_then(|p| p[k].as_str()).map(str::to_string);
        items.insert(
            d.id().to_string(),
            Item {
                product: pid.to_string(),
                title: d.get_str("name").unwrap_or(d.id()).to_string(),
                kind: d.get_str("proposal_kind").unwrap_or("feature").to_string(),
                metric: d.get_str("metric").unwrap_or_default().to_string(),
                shipped: day,
                package: of("package"),
                admob_app_id: of("admob_app_id"),
            },
        );
    }
    if items == before {
        return Ok(0);
    }
    let text = serde_json::to_string_pretty(&items).map_err(|e| e.to_string())? + "\n";
    xita_domain::store::atomic_write(&path(ws.root()), &text).map_err(|e| e.to_string())?;
    Ok(items.len() - before.len())
}

/// 일별 기록 한 벌
pub struct Books {
    ads: revenue::History,
    sales: sales::Days,
    acquisition: acquisition::Book,
}

impl Books {
    pub fn load(root: &Path) -> Self {
        Self { ads: revenue::load(root), sales: sales::load_play(root).1, acquisition: acquisition::load(root) }
    }

    /// 기간 합 (`from`..`to`, 끝 제외)
    fn window(&self, i: &Item, from: i64, to: i64) -> Value {
        let mut ads = 0.0;
        let mut orders = 0;
        for day in (from..to).map(dates::ymd) {
            if let Some(a) = &i.admob_app_id {
                ads += self.ads.days.get(&day).and_then(|r| r.get(a)).map_or(0.0, |v| v.0);
            }
            if let Some(p) = &i.package {
                orders += self.sales.get(&day).and_then(|r| r.get(p)).map_or(0, |c| c.values().map(|v| v.1).sum());
            }
        }
        let a = i.package.as_deref().map(|p| acquisition::sum(&self.acquisition, p, from, to)).unwrap_or_default();
        json!({"ad_usd": (ads * 1e4_f64).round() / 1e4, "orders": orders, "visitors": a.visitors, "acquisitions": a.acquisitions})
    }
}

/// 종류마다 먼저 볼 지표와, 판단에 필요한 최소 합계
fn primary(kind: &str) -> (&'static str, f64) {
    match kind {
        "marketing" => ("visitors", 40.0),
        "pricing" => ("orders", 8.0),
        "revenue" => ("ad_usd", 0.5),
        _ => ("acquisitions", 20.0),
    }
}

/// 앞뒤 값 → better | worse | same | unclear(수가 적음)
fn verdict(before: f64, after: f64, enough: f64) -> &'static str {
    if before + after < enough {
        "unclear"
    } else if after >= before * 1.25 {
        "better"
    } else if after <= before * 0.75 {
        "worse"
    } else {
        "same"
    }
}

/// 성적표 (최근에 나간 것부터)
pub fn report(items: &BTreeMap<String, Item>, books: &Books, today: i64) -> Vec<Value> {
    let mut rows: Vec<(i64, Value)> = items
        .iter()
        // 스토어·광고 기록과 이을 길이 없는 제품은 잴 수 없다
        .filter(|(_, i)| i.package.is_some() || i.admob_app_id.is_some())
        .filter_map(|(id, i)| {
            let ship = dates::parse_day(&i.shipped)?;
            let (key, enough) = primary(&i.kind);
            // 유입 보고서는 며칠 늦다: 그 지표는 기록된 날까지만 센다
            let until = if matches!(key, "visitors" | "acquisitions") {
                i.package.as_deref().and_then(|p| acquisition::last_day(&books.acquisition, p)).unwrap_or(ship)
            } else {
                today - 1
            };
            // 나간 날은 앞뒤 어느 쪽에도 넣지 않는다
            let n = (until - ship).clamp(0, MAX_DAYS);
            let mut row = json!({"change": id, "product": i.product, "title": i.title, "kind": i.kind, "metric": i.metric,
                "shipped": i.shipped, "days": n, "measure": key});
            if n < MIN_DAYS {
                row["verdict"] = json!("measuring");
            } else {
                let (b, a) = (books.window(i, ship - n, ship), books.window(i, ship + 1, ship + 1 + n));
                let num = |v: &Value| v[key].as_f64().unwrap_or(0.0);
                row["verdict"] = json!(verdict(num(&b), num(&a), enough));
                row["before"] = b;
                row["after"] = a;
            }
            Some((ship, row))
        })
        .collect();
    rows.sort_by_key(|(d, _)| std::cmp::Reverse(*d));
    rows.into_iter().take(SHOW).map(|(_, r)| r).collect()
}

/// 파일에서 바로 읽은 성적표
pub fn view(root: &Path, today: i64) -> Vec<Value> {
    let items = load(root);
    if items.is_empty() { Vec::new() } else { report(&items, &Books::load(root), today) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(kind: &str) -> Item {
        Item {
            product: "app".into(),
            title: "제안".into(),
            kind: kind.into(),
            shipped: "2026-10-15".into(),
            package: Some("com.x".into()),
            admob_app_id: Some("ad".into()),
            ..Item::default()
        }
    }

    fn books() -> Books {
        let mut b = Books { ads: Default::default(), sales: Default::default(), acquisition: Default::default() };
        let ship = dates::parse_day("2026-10-15").unwrap();
        let days = b.acquisition.days.entry("com.x".into()).or_default();
        for k in -10..=10 {
            let after = k > 0;
            // 나간 날(k=0)의 큰 값은 어느 쪽에도 들어가지 않아야 한다
            let acquisitions = if k == 0 {
                999
            } else if after {
                6
            } else {
                3
            };
            days.insert(dates::ymd(ship + k), acquisition::Day { visitors: 10, acquisitions, ..Default::default() });
        }
        b
    }

    #[test]
    fn compares_equal_windows_around_the_ship_day() {
        let items = BTreeMap::from([("c1".to_string(), item("store"))]);
        let today = dates::parse_day("2026-11-20").unwrap();
        let r = &report(&items, &books(), today)[0];
        assert_eq!(r["days"], 10, "유입 기록이 있는 날까지만");
        assert_eq!((r["before"]["acquisitions"].as_u64(), r["after"]["acquisitions"].as_u64()), (Some(30), Some(60)));
        assert_eq!(r["verdict"], "better");
        // 판매 기록이 거의 없으면 판단하지 않는다
        let items = BTreeMap::from([("c1".to_string(), item("pricing"))]);
        assert_eq!(report(&items, &books(), today)[0]["verdict"], "unclear");
        // 며칠 안 됐으면 재는 중
        let soon = dates::parse_day("2026-10-18").unwrap();
        assert_eq!(report(&items, &books(), soon)[0]["verdict"], "measuring");
        assert_eq!((verdict(40.0, 41.0, 20.0), verdict(40.0, 10.0, 20.0)), ("same", "worse"));
    }

    #[test]
    fn only_shipped_proposals_are_recorded_once() {
        let root = std::env::temp_dir().join(format!("xita-outcomes-{}", xita_domain::store::uniq_suffix()));
        let ws = Workspace::open(&root);
        let put = |id: &str, source: &str, status: &str| {
            let mut d = Doc::default();
            for (k, v) in
                [("product", "app"), ("name", id), ("source", source), ("status", status), ("proposal_kind", "store")]
            {
                d.set(k, v);
            }
            ws.upsert("change", id, d).unwrap();
        };
        put("a", "autopilot:growth", "SHIPPED");
        put("b", "autopilot:growth", "IDEA");
        put("c", "owner", "SHIPPED");
        put("d", "autopilot:quality", "SHIPPED");
        let ps = [json!({"id": "app", "package": "com.x"})];
        assert_eq!(sync(&ws, &ps).unwrap(), 1);
        assert_eq!(sync(&ws, &ps).unwrap(), 0, "다시 적지 않는다");
        let got = load(&root);
        assert_eq!((got.len(), got["a"].package.as_deref(), got["a"].kind.as_str()), (1, Some("com.x"), "store"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
