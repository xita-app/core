//! `/v1/portfolio/docs` — 포트폴리오 문서 읽기 (옛 TS `portfolio_controller.docs` 이식).
//!
//! 어느 제품에도 속하지 않는 운영 문서(새 앱 절차·광고 ID 등)까지 볼 수 있게 workspace 문서를 돌려준다.
//! 읽기만 한다. 쓰기는 `/v1/ws/op`.

use axum::extract::{Path as UrlPath, State};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use xita_domain::{Doc, Workspace};

use super::fail;
use crate::Shared;

pub fn routes() -> Router<Shared> {
    Router::new().route("/v1/portfolio/docs", get(list_req)).route("/v1/portfolio/docs/{id}", get(get_req))
}

fn row(d: &Doc) -> Value {
    json!({
        "id": d.id(),
        "name": d.get_str("name").unwrap_or(d.id()),
        "kind": d.get_str("kind").unwrap_or("doc"),
        "product": d.get_str("product"),
        "source": d.get_str("source"),
        "updated_at": d.get_str("updated_at"),
    })
}

/*
 * 변경 전 정책: xita 데스크탑은 제품에 붙은 문서 이름만 보여 주고, xita 웹에는 문서 화면이 없었다. 제품이 없는 운영 문서 16건은 어디서도 볼 수 없었다.
 * 변경 후 정책: 포트폴리오 문서(`portfolio`·`imported_from` 이 있는 것)를 목록으로 돌려주고, 문서 하나는 본문까지 돌려준다.
 *   등록정보(`store-listing`)는 전용 화면이 있어 목록에서 뺀다.
 * 변경 이유: planner 문서는 2026-10-16 에 workspace 로 옮겨졌지만 볼 화면이 옛 웹 콘솔에만 있었다 (포트폴리오 도구 이식, 2026-11-06).
 * 영향 범위: 읽기 전용 API 두 개. xita 웹 '문서', xita 데스크탑 '문서'.
 */
/* 가이드를 문서 목록에 (변경, 2026-12-21)
 * 변경 전 정책: 포트폴리오 그룹이나 옛 저장소 출처가 있는 문서만 목록에 보였다.
 * 변경 후 정책: 가이드(`library::GUIDE_KIND`)도 그룹이 없어도 목록에 보인다 — 기획을 시작할 때 고르는 문서라 제품·그룹에 속하지 않는다.
 *   에셋은 문서 목록에 넣지 않는다 (`/v1/portfolio/assets` 가 따로 보여 준다).
 * 변경 이유: 올린 가이드를 문서 화면에서 읽고 지울 수 있게 (소유자 2026-12-21).
 * 영향 범위: `/v1/portfolio/docs` 목록 필터 하나. */
fn listed(d: &Doc) -> bool {
    let kind = d.get_str("kind");
    if kind == Some(xita_domain::listing::KIND) || kind == Some(super::library::ASSET_KIND) {
        return false;
    }
    d.get_str("portfolio").is_some() || d.get_str("imported_from").is_some() || kind == Some(super::library::GUIDE_KIND)
}

fn list(ws: &Workspace) -> Result<Vec<Value>, String> {
    let mut docs: Vec<Doc> = ws.list("artifact").map_err(|e| e.to_string())?.into_iter().filter(listed).collect();
    docs.sort_by(|a, b| (a.get_str("kind"), a.get_str("name")).cmp(&(b.get_str("kind"), b.get_str("name"))));
    Ok(docs.iter().map(row).collect())
}

async fn list_req(State(st): State<Shared>) -> Json<Value> {
    match list(&st.ws) {
        Ok(docs) => Json(json!({"ok": true, "docs": docs})),
        Err(e) => fail("DOCS", e),
    }
}

async fn get_req(State(st): State<Shared>, UrlPath(id): UrlPath<String>) -> Json<Value> {
    match st.ws.read("artifact", &id) {
        Ok(Some(d)) => {
            let mut v = row(&d);
            v["body"] = json!(d.body);
            Json(json!({"ok": true, "doc": v}))
        }
        Ok(None) => fail("DOCS", format!("no document {id}")),
        Err(e) => fail("DOCS", e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_portfolio_documents_without_store_listings() {
        let root = std::env::temp_dir().join(format!("xita-docs-{}", xita_domain::store::uniq_suffix()));
        let ws = Workspace::open(&root);
        let add = |id: &str, fields: &[(&str, &str)]| {
            let mut d = Doc::default();
            d.set("name", id);
            for (k, v) in fields {
                d.set(k, *v);
            }
            ws.upsert("artifact", id, d).unwrap();
        };
        add("runbook", &[("portfolio", "my-apps"), ("kind", "runbook")]);
        add("spec", &[("imported_from", "planner"), ("kind", "spec"), ("product", "sample-app")]);
        add("plan", &[("kind", "plan"), ("product", "x")]);
        add("copy", &[("portfolio", "my-apps"), ("kind", xita_domain::listing::KIND)]);
        add("guide", &[("kind", "guide")]);
        add("asset", &[("kind", "asset")]);
        let rows = list(&ws).unwrap();
        let ids: Vec<&str> = rows.iter().filter_map(|r| r["id"].as_str()).collect();
        assert_eq!(ids, ["guide", "runbook", "spec"], "가이드는 그룹이 없어도 보이고 에셋·등록정보는 빠진다");
        assert_eq!(rows[0]["product"], Value::Null, "제품이 없는 공용 문서");
        assert_eq!(rows[2]["product"], "sample-app");
        let _ = std::fs::remove_dir_all(&root);
    }
}
