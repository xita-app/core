//! 정리 담당의 최종 보고 — 소유자가 정해야 하는 제안을 앱마다 하나로 취합한다 (`monitor/briefs.json`).
//!
//! /* 앱별 최종 보고 (새, 2026-12-23)
//!  * 변경 전 정책: 정리 담당은 이번 바퀴에 새로 나온 제안끼리 같은 것만 걸렀다. AI 조언과 전에 나온 제안은 보지 않았고,
//!  *   보고함에는 조사원마다의 제안이 낱장으로 올라왔다.
//!  * 변경 후 정책: 한 바퀴와 AI 분석이 끝나면 아직 정하지 않은 제안 전부(조언 포함)를 앱별로 모아 정리 담당에게 맡긴다. 앱마다
//!  *   결론 한 줄·설명·효과순 항목·합칠 것·뺄 것(이유)을 적는다. 제안 구성이 그대로인 앱은 다시 묻지 않는다.
//!  *   답이 없거나 깨지면 전의 보고를 두고, 보고함은 앱별로 묶기만 한다. 제안 자체(할 일·조언)는 지우거나 바꾸지 않는다.
//!  * 변경 이유: 조사원들의 결과를 팀장이 취합해 최종 보고 하나로 올리게 (사용자 요청 2026-12-23).
//!  * 영향 범위: `/v1/desk` 의 `apps`. 섹션 `triage` 를 끄거나 자동 조사를 끄면 만들지 않는다. */

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use super::models;
use crate::Shared;

/// 한 번에 묻는 제안 수 (앱은 쪼개지 않는다)
const PER_ASK: usize = 24;

const SYSTEM: &str = "You are the team lead of a one-person app company. Several researchers proposed work for the owner's apps. For each app, turn all its proposals into one final report the owner can approve in one go. order lists what to do, biggest revenue effect first, by proposal number n; put proposals that ask for the same change into merged of the clearest one. When two proposals conflict, choose one and drop the other. Drop only duplicates of finished or running work (in_progress), conflicts, and anything that contradicts owner_decisions; keep weak but valid proposals at the end of order. Every proposal must appear exactly once in order, merged or drop, and at least one must stay in order. Write plain Korean for a busy owner, no jargon, no input key names. headline: the conclusion in one line, within 40 characters. summary: 2-3 sentences on what is going on, with the numbers given in the proposals, and why this order. note: one short sentence on why this item matters now, with its reason or number; never restate the title and never write that something can be done. reason: one short sentence. Use only facts and numbers from the input and never promise results. Reply with JSON only: {\"apps\":[{\"product\":\"<id>\",\"headline\":\"\",\"summary\":\"\",\"order\":[{\"n\":1,\"note\":\"\",\"merged\":[2]}],\"drop\":[{\"n\":3,\"reason\":\"\"}]}]}";

/// 제안 구성의 지문. 같으면 다시 묻지 않는다
fn fingerprint(ids: &[String]) -> String {
    let mut ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    ids.sort_unstable();
    ids.join(",")
}

/// 다시 취합할 것이 없다: 제안 구성이 그대로거나, 남은 것이 모두 전에 뺀 제안이다 (뺀 것이 새 보고로 되살아나지 않게)
fn settled(brief: &Value, ids: &[String]) -> bool {
    let dropped: Vec<&str> =
        brief["dropped"].as_array().into_iter().flatten().filter_map(|x| x["id"].as_str()).collect();
    brief["hash"] == fingerprint(ids) || ids.iter().all(|i| dropped.contains(&i.as_str()))
}

/// 앱 하나의 답을 읽는다. 모르는 번호·두 번 나온 번호는 버리고, 남는 항목이 없으면 뺌을 무시한다. 결론이 없으면 None
fn parse(app: &Value, ids: &[String]) -> Option<Value> {
    let text = |v: &Value| v.as_str().unwrap_or_default().trim().to_string();
    let headline = text(&app["headline"]);
    if headline.is_empty() {
        return None;
    }
    let mut used = BTreeSet::new();
    let mut take = |v: &Value| {
        let n = v.as_u64().and_then(|n| usize::try_from(n).ok()).filter(|n| (1..=ids.len()).contains(n))?;
        used.insert(n).then(|| ids[n - 1].clone())
    };
    let mut items = Vec::new();
    for x in app["order"].as_array().into_iter().flatten() {
        let Some(id) = take(&x["n"]) else { continue };
        let also: Vec<String> = x["merged"].as_array().into_iter().flatten().filter_map(&mut take).collect();
        items.push(json!({"id": id, "note": text(&x["note"]), "also": also}));
    }
    if items.is_empty() {
        return None;
    }
    let dropped: Vec<Value> = app["drop"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|x| !text(&x["reason"]).is_empty())
        .filter_map(|x| take(&x["n"]).map(|id| json!({"id": id, "reason": text(&x["reason"])})))
        .collect();
    Some(json!({"headline": headline, "summary": text(&app["summary"]), "items": items, "dropped": dropped}))
}

fn read_json(reply: &str) -> Option<Value> {
    let (a, b) = (reply.find('{')?, reply.rfind('}')?);
    serde_json::from_str(reply.get(a..=b)?).ok()
}

/// 제안이 바뀐 앱의 최종 보고를 다시 만든다. 만든 수
pub async fn refresh(st: &Shared) -> Result<usize, String> {
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    if !models::section_on(&xita_harness::settings::load(&st.home).portfolio, "triage") {
        return Ok(0);
    }
    let _g = ONE.lock().await;
    let root = st.ws.root().to_path_buf();
    let mut by_app: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for c in xita_domain::desk::open_proposals(&root) {
        if let Some(p) = c["product"].as_str().filter(|p| !p.is_empty()) {
            by_app.entry(p.to_string()).or_default().push(c);
        }
    }
    let ids = |cards: &[Value]| -> Vec<String> {
        cards.iter().filter_map(|c| c["id"].as_str().map(str::to_string)).collect()
    };
    let mut briefs = xita_domain::desk::load_briefs(&root);
    if let Some(m) = briefs.as_object_mut() {
        m.retain(|p, _| by_app.contains_key(p));
    }
    by_app.retain(|p, cards| !settled(&briefs[p.as_str()], &ids(cards)));
    let decisions = st.ws.list("decision").unwrap_or_default();
    let mut rest: Vec<(String, Vec<Value>)> = by_app.into_iter().collect();
    let (mut made, mut errors) = (0, Vec::new());
    while !rest.is_empty() {
        let mut count = 0;
        let n = rest
            .iter()
            .take_while(|(_, c)| {
                count += c.len();
                count <= PER_ASK
            })
            .count()
            .max(1);
        let batch: Vec<(String, Vec<Value>)> = rest.drain(..n).collect();
        let apps: Vec<Value> = batch
            .iter()
            .map(|(p, cards)| {
                let doc = st.ws.read("product", p).ok().flatten();
                let decided: Vec<Value> = decisions
                    .iter()
                    .filter(|d| d.get_str("product") == Some(p) && d.get_str("status") != Some("SUPERSEDED"))
                    .take(20)
                    .map(|d| json!({"title": d.get_str("name"), "decision": d.get_str("decision").map(|t| short(t, 300))}))
                    .collect();
                let props: Vec<Value> = cards
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let s = |k: &str, n: usize| short(c[k].as_str().unwrap_or_default(), n);
                        json!({"n": i + 1, "kind": c["kind"], "impact": c["impact"], "title": c["title"], "why": s("why", 500),
                            "action": s("action", 500), "expected": s("expected", 200)})
                    })
                    .collect();
                // 대화 중인 제안은 이번 제안에도 들어 있다: 자기 자신과 겹친다고 빼지 않게
                let mut busy = crate::desk::in_progress(&root, Some(p));
                busy.retain(|t| !cards.iter().any(|c| c["title"] == t.as_str()));
                json!({"product": p, "name": doc.as_ref().and_then(|d| d.get_str("name")), "owner_decisions": decided,
                    "in_progress": busy, "proposals": props})
            })
            .collect();
        let facts = json!({"apps": apps}).to_string();
        // 빈 답·깨진 답이 가끔 온다: 한 번만 더 묻는다
        let mut answer = Err("답을 읽지 못했습니다".to_string());
        for _ in 0..2 {
            answer = match models::ask_section(&st.home, "triage", SYSTEM, facts.clone()).await {
                Ok(reply) => {
                    let (src, body) = reply.split_once('\n').unwrap_or(("", &reply));
                    read_json(body).map(|v| (src.to_string(), v)).ok_or_else(|| "답을 읽지 못했습니다".to_string())
                }
                Err(e) => Err(e),
            };
            if answer.is_ok() {
                break;
            }
        }
        let (src, v) = match answer {
            Ok(x) => x,
            Err(e) => {
                errors.push(e);
                continue;
            }
        };
        for (p, cards) in &batch {
            let ids = ids(cards);
            let app = v["apps"].as_array().into_iter().flatten().find(|a| a["product"] == p.as_str());
            let Some(mut b) = app.and_then(|a| parse(a, &ids)) else {
                errors.push(format!("{p}: 최종 보고를 읽지 못했습니다"));
                continue;
            };
            b["hash"] = json!(fingerprint(&ids));
            b["at"] = json!(xita_domain::store::now_iso());
            b["by"] = json!(src);
            briefs[p.as_str()] = b;
            made += 1;
        }
    }
    xita_domain::desk::save_briefs(&root, &briefs)?;
    if errors.is_empty() { Ok(made) } else { Err(format!("{made}개 만듦 · {}", errors.join(" · "))) }
}

/// 끝에서 부르기: 실패해도 보고함은 앱별로 묶어 보이므로 기록만 한다
pub async fn refresh_quietly(st: &Shared) {
    if let Err(e) = refresh(st).await {
        eprintln!("xitad briefs: {e}");
    }
}

fn short(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_string() } else { s.chars().take(n).chain(['…']).collect() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lead_answer_is_read_safely() {
        let ids: Vec<String> = ["a", "b", "c", "d"].map(String::from).to_vec();
        let v = json!({"headline": " 삭제부터 막기 ", "summary": "설명",
            "order": [{"n": 2, "note": "먼저", "merged": [3, 2, 9]}, {"n": 3}, {"n": 0}],
            "drop": [{"n": 3, "reason": "이미 합침"}, {"n": 4, "reason": "유료 유지 결정과 부딪침"}, {"n": 1, "reason": ""}]});
        let b = parse(&v, &ids).unwrap();
        assert_eq!(b["headline"], "삭제부터 막기");
        assert_eq!(b["items"], json!([{"id": "b", "note": "먼저", "also": ["c"]}]), "겹친 번호와 없는 번호는 버린다");
        assert_eq!(b["dropped"], json!([{"id": "d", "reason": "유료 유지 결정과 부딪침"}]), "이유 없이는 빼지 않는다");
        assert!(
            parse(&json!({"headline": "다 뺌", "drop": [{"n": 1, "reason": "x"}]}), &ids).is_none(),
            "모두 빼지 않는다"
        );
        assert!(parse(&json!({"order": [{"n": 1}]}), &ids).is_none(), "결론이 없으면 쓰지 않는다");
        assert_eq!(fingerprint(&["b".into(), "a".into()]), fingerprint(&["a".into(), "b".into()]));
        let mut brief = b.clone();
        brief["hash"] = json!(fingerprint(&ids));
        assert!(settled(&brief, &ids), "구성이 그대로면 다시 묻지 않는다");
        assert!(settled(&brief, &["d".into()]), "뺀 것만 남으면 되살리지 않는다");
        assert!(
            !settled(&brief, &["d".into(), "e".into()]) && !settled(&Value::Null, &ids),
            "새 제안이 오면 다시 취합한다"
        );
        assert_eq!(read_json("```json\n{\"apps\": []}\n```").unwrap()["apps"], json!([]));
    }
}
