//! 스토어 등록정보 문구 (Google Play listing: 앱 이름·짧은 설명·자세한 설명·노리는 검색어).
//!
//! 원본은 제품 레코드다: artifact `<제품 id>-store-listing` (`kind: store-listing`). 쓰기는 journal 에 남아 `xita_undo` 로 되돌린다.
//! 스토어에 올리는 일은 데몬(`portfolio/listing.rs`)이 한다.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::doc::Doc;
use crate::records;
use crate::store::{DomainError, Result, Workspace};
use crate::work::Written;

/// Play Console 글자 수 제한
pub const TITLE_MAX: usize = 30;
pub const SHORT_MAX: usize = 80;
pub const FULL_MAX: usize = 4000;
/// artifact 의 `kind`
pub const KIND: &str = "store-listing";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Text {
    pub title: String,
    pub short: String,
    pub full: String,
    /// 노리는 검색어. Play API 에는 없는 칸이라 올리지 않고 기록으로만 둔다
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
}

/// 언어 코드(`ko-KR`) → 문구
pub type Listing = BTreeMap<String, Text>;

pub fn doc_id(product: &str) -> String {
    format!("{product}-store-listing")
}

fn parse_body(body: &str) -> Option<Listing> {
    let start = body.find("```json")? + "```json".len();
    let end = body.rfind("```")?;
    serde_json::from_str(body.get(start..end)?.trim()).ok()
}

fn render_body(l: &Listing) -> Result<String> {
    let json = serde_json::to_string_pretty(l).map_err(|e| DomainError::Invalid(e.to_string()))?;
    Ok(format!("# 스토어 등록정보\n\n```json\n{json}\n```\n"))
}

/*
 * 변경 전 정책: 제품 레코드가 없으면 바이너리에 내장된 개인 앱 기본값(`store-listings/<제품 id>.json`)으로 폴백했다.
 * 변경 후 정책: 제품 레코드(`artifact/<제품 id>-store-listing`)만 읽고, 없으면 `Ok(None)` 을 돌려준다. 레코드가 깨졌으면 그대로 오류를 낸다.
 * 변경 이유: 공개 저장소에 개인 앱 등록문구 시드를 내장하지 않고, 모든 제품 등록문구를 워크스페이스 제품 레코드로 단일화하기 위함.
 * 영향 범위: 등록정보 조회(`listing::load`·데몬 API·에이전트 도구·포트폴리오 누락 자산 판정). 기존 앱 등록문구는 워크스페이스 레코드로 이관 완료.
 */
/// 지금 쓰는 문구와 출처 (`record`). 없으면 None
pub fn load(ws: &Workspace, product: &str) -> Result<Option<(Listing, &'static str)>> {
    if let Some(d) = ws.read("artifact", &doc_id(product))? {
        let l = parse_body(&d.body).ok_or_else(|| {
            DomainError::Invalid(format!("{}: 등록정보 본문을 읽지 못했습니다 (```json 블록)", doc_id(product)))
        })?;
        return Ok(Some((l, "record")));
    }
    Ok(None)
}

fn valid_lang(lang: &str) -> bool {
    (2..=16).contains(&lang.len())
        && lang.starts_with(|c: char| c.is_ascii_alphabetic())
        && lang.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Play 가 거부할 문구 (빈칸·글자 수 초과·언어 코드)
pub fn problems(l: &Listing) -> Vec<String> {
    let mut out = Vec::new();
    if l.is_empty() {
        out.push("언어가 하나도 없습니다".to_string());
    }
    for (lang, t) in l {
        if !valid_lang(lang) {
            out.push(format!("언어 코드가 올바르지 않습니다: {lang:?}"));
        }
        for (label, text, max) in
            [("앱 이름", &t.title, TITLE_MAX), ("짧은 설명", &t.short, SHORT_MAX), ("자세한 설명", &t.full, FULL_MAX)]
        {
            let n = text.chars().count();
            if text.trim().is_empty() {
                out.push(format!("{lang} {label}이 비었습니다"));
            } else if n > max {
                out.push(format!("{lang} {label}이 {n}자입니다 (최대 {max}자)"));
            }
        }
    }
    out
}

/* 앱 이름의 가격·홍보·순위 문구 (새, 2026-12-22)
 * 변경 전 정책: 빈칸·글자 수만 검사했다. 사람이 올리기 전에 문구를 읽는다고 보았다.
 * 변경 후 정책: 앱 이름에 가격·홍보·순위를 나타내는 말이 있으면 언어별로 알려 준다. 저장과 사람이 직접 하는 업로드는 막지 않고,
 *   보고함에서 승인한 처리가 자동으로 올릴 때만 막는다.
 * 변경 이유: Google Play 메타데이터 정책이 앱 이름의 가격·홍보·순위 문구를 금지한다. 자동 업로드가 정책 위반을 내지 않게 한다.
 * 영향 범위: 보고함 승인 처리의 스토어 문구 업로드. 단어로만 거르므로 정책 전체를 보장하지는 않는다. */
pub fn title_claims(l: &Listing) -> Vec<String> {
    const PARTS: &[&str] =
        &["무료", "할인", "광고", "구독 없", "최저가", "1위", "인기", "無料", "広告", "₩", "$", "#1"];
    const WORDS: &[&str] = &["free", "ads", "ad", "sale", "discount", "best", "top"];
    l.iter()
        .filter_map(|(lang, t)| {
            let title = t.title.to_lowercase();
            let part = PARTS.iter().find(|p| title.contains(**p));
            let hit =
                part.or_else(|| WORDS.iter().find(|w| title.split(|c: char| !c.is_alphanumeric()).any(|x| x == **w)))?;
            Some(format!("{lang} 앱 이름에 Play 가 금지하는 가격·홍보 문구가 있습니다: {hit}"))
        })
        .collect()
}

/// 등록정보 전체를 제품 레코드로 저장한다
pub fn save(ws: &Workspace, product: &str, listing: &Listing, summary: &str) -> Result<Written> {
    if ws.read("product", product)?.is_none() {
        return Err(DomainError::NotFound("product", product.into()));
    }
    let bad = problems(listing);
    if !bad.is_empty() {
        return Err(DomainError::Invalid(bad.join(" · ")));
    }
    let id = doc_id(product);
    let mut d = ws.read("artifact", &id)?.unwrap_or_else(Doc::default);
    d.set("product", product);
    d.set("name", "스토어 등록정보");
    d.set("kind", KIND);
    d.set("status", "ACTIVE");
    d.set("languages", listing.keys().cloned().collect::<Vec<_>>().join(", "));
    d.body = render_body(listing)?;
    records::write(ws, "artifact", &id, d, summary)
}

/// 한 언어에서 바꿀 칸 (None 은 그대로)
#[derive(Debug, Clone, Default)]
pub struct Patch {
    pub title: Option<String>,
    pub short: Option<String>,
    pub full: Option<String>,
    pub keywords: Option<Vec<String>>,
}

/// 한 언어의 일부 칸만 바꿔 저장한다. 새 언어는 앱 이름·짧은 설명·자세한 설명을 모두 줘야 한다
pub fn set_lang(ws: &Workspace, product: &str, lang: &str, patch: Patch) -> Result<Written> {
    let mut l = load(ws, product)?.map(|(l, _)| l).unwrap_or_default();
    let t = l.entry(lang.to_string()).or_default();
    if let Some(v) = patch.title {
        t.title = v;
    }
    if let Some(v) = patch.short {
        t.short = v;
    }
    if let Some(v) = patch.full {
        t.full = v;
    }
    if let Some(v) = patch.keywords {
        t.keywords = v;
    }
    save(ws, product, &l, &format!("스토어 등록정보 수정: {product} {lang}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::tmp_ws;

    #[test]
    fn price_and_promotion_words_in_the_title_are_found() {
        let claims = |title: &str| {
            let t = Text { title: title.into(), short: "광고 없음".into(), ..Text::default() };
            title_claims(&Listing::from([("ko-KR".to_string(), t)])).len()
        };
        for bad in ["회전 잠금, 광고·구독 없음", "무료 번역", "Level Tool - No Ads", "FREE scanner", "메모 ₩1,400"]
        {
            assert_eq!(claims(bad), 1, "{bad}");
        }
        for ok in ["화면 회전 고정: 앱별 회전 잠금", "Freeze Frame", "Desktop Clock", "Shadow Reader"] {
            assert_eq!(claims(ok), 0, "{ok}: 짧은 설명과 낱말 일부는 보지 않는다");
        }
    }

    fn with_product(id: &str) -> Workspace {
        let ws = tmp_ws();
        let mut p = Doc::default();
        p.set("name", id);
        ws.upsert("product", id, p).unwrap();
        ws
    }

    #[test]
    fn saves_a_record_and_undo_goes_back() {
        let ws = with_product("sample-app");
        assert!(load(&ws, "sample-app").unwrap().is_none());
        let init = Patch {
            title: Some("샘플 앱".into()),
            short: Some("첫 짧은 설명".into()),
            full: Some("자세한 설명".into()),
            keywords: None,
        };
        set_lang(&ws, "sample-app", "ko-KR", init).unwrap();
        let en = Patch {
            title: Some("Sample App".into()),
            short: Some("Short desc".into()),
            full: Some("Full desc".into()),
            keywords: None,
        };
        set_lang(&ws, "sample-app", "en-US", en).unwrap();
        let (first, src) = load(&ws, "sample-app").unwrap().unwrap();
        assert_eq!(src, "record");

        let patch = Patch { short: Some("새 짧은 설명".into()), ..Default::default() };
        set_lang(&ws, "sample-app", "ko-KR", patch).unwrap();
        let (now, src) = load(&ws, "sample-app").unwrap().unwrap();
        assert_eq!(src, "record");
        assert_eq!(now["ko-KR"].short, "새 짧은 설명");
        assert_eq!(now["ko-KR"].full, first["ko-KR"].full, "안 준 칸은 그대로");
        assert_eq!(now["en-US"], first["en-US"], "다른 언어는 그대로");
        ws.undo(None).unwrap();
        assert_eq!(load(&ws, "sample-app").unwrap().unwrap(), (first, "record"));
    }

    #[test]
    fn rejects_what_play_would_reject() {
        let ws = with_product("p1");
        assert!(load(&ws, "p1").unwrap().is_none());
        let t = |title: &str| Patch {
            title: Some(title.into()),
            short: Some("짧은 설명".into()),
            full: Some("자세한 설명".into()),
            keywords: None,
        };
        let long = set_lang(&ws, "p1", "ko-KR", t(&"가".repeat(31))).err().unwrap().to_string();
        assert!(long.contains("31자"), "{long}");
        assert!(set_lang(&ws, "p1", "ko KR", t("이름")).is_err(), "언어 코드");
        let partial = Patch { title: Some("이름".into()), ..Default::default() };
        assert!(set_lang(&ws, "p1", "en-US", partial).is_err(), "새 언어는 세 칸 모두");
        assert!(set_lang(&ws, "ghost", "ko-KR", t("이름")).is_err(), "없는 제품");
        set_lang(&ws, "p1", "ko-KR", t(&"가".repeat(30))).unwrap();
    }

    #[test]
    fn a_broken_record_fails_loud() {
        let ws = with_product("sample-app");
        let d = Doc { body: "본문이 깨졌다".into(), ..Default::default() };
        ws.upsert("artifact", &doc_id("sample-app"), d).unwrap();
        assert!(load(&ws, "sample-app").is_err());
    }
}
