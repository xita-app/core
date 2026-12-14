//! Markdown + YAML Frontmatter 문서 처리 (v0.5 §5, §11; Storage First).
//!
//! canonical workspace 의 각 파일은:
//! ```text
//! ---
//! id: novel
//! type: product
//! revision: 1
//! status: production
//! ---
//! # Novel
//! body...
//! ```
//!
//! 이 모듈은 frontmatter 를 순서 보존 scalar/list 로 파싱·직렬화한다. 외부
//! YAML 의존을 최소화하고, Rust Core 가 생성한 값을 원형 그대로 돌려받는 것을
//! 보장한다(v0.5 §21 round-trip). 알려지지 않은 필드는 보존한다(v0.5 §22).

use crate::error::{CoreError, Result};

/// Frontmatter 값. 이 스켈레톤에서는 scalar / string list / null 을 지원한다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FmValue {
    Scalar(String),
    List(Vec<String>),
    Null,
    Boolean(bool),
    Integer(i64),
}

impl FmValue {
    pub fn as_str(&self) -> Option<&str> {
        if let Self::Scalar(s) = self {
            Some(s)
        } else {
            None
        }
    }
    pub fn as_int(&self) -> Option<i64> {
        if let Self::Integer(n) = self {
            Some(*n)
        } else {
            self.as_str().and_then(|s| s.parse().ok())
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        if let Self::Boolean(b) = self {
            Some(*b)
        } else {
            self.as_str().map(|s| s == "true")
        }
    }
    pub fn as_list(&self) -> Option<&Vec<String>> {
        if let Self::List(l) = self {
            Some(l)
        } else {
            None
        }
    }
}

/// 파싱된 canonical 문서.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Doc {
    /// 순서 보존 frontmatter 필드.
    pub fields: Vec<(String, FmValue)>,
    /// frontmatter 아래 본문.
    pub body: String,
}

const SEP: &str = "---";

fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// scalar string 을 (있으면) int/bool 로 해석.
fn coerce(raw: &str) -> FmValue {
    let t = raw.trim();
    if t.is_empty() {
        return FmValue::Null;
    }
    /* 따옴표로 감싼 값은 벗긴다 (변경, 2026-11-19, yaml-2)
     * 변경 전 정책: 따옴표를 값의 일부로 두었다. 콜론이 든 제목은 YAML 이 `name: '…: …'` 로 쓰는데
     *   화면에 따옴표째 보였고(실제 workspace 325건, name 117건), JSON 을 넣은 필드는 파싱이 실패해
     *   읽는 쪽마다 따옴표를 벗겨야 했다.
     * 변경 후 정책: 홑따옴표('' 는 따옴표 하나)와 겹따옴표(\\ 이스케이프)를 YAML 규칙대로 벗겨 문자열로 둔다.
     *   따옴표로 감싼 값은 숫자·bool 처럼 보여도 문자열이다. 쓰기가 필요할 때 다시 감싸므로 왕복이 성립한다.
     * 변경 이유: 저장된 값과 화면에 보이는 값이 같아야 한다 (근본 결함 yaml-2).
     * 영향 범위: frontmatter 스칼라 읽기. 따옴표 없는 값은 전과 같다. 이미 저장된 파일은 건드리지 않는다. */
    if let Some(s) = unquote_scalar(t) {
        return FmValue::Scalar(s);
    }
    if let Some(b) = parse_bool(t) {
        return FmValue::Boolean(b);
    }
    if let Ok(n) = t.parse::<i64>() {
        return FmValue::Integer(n);
    }
    FmValue::Scalar(t.to_string())
}

/// 따옴표로 감싼 스칼라를 벗긴다. 감싸지 않았으면 None.
fn unquote_scalar(t: &str) -> Option<String> {
    let mut ch = t.chars();
    let first = ch.next()?;
    if t.len() < 2 || !t.ends_with(first) || (first != '\'' && first != '"') {
        return None;
    }
    let inner = &t[first.len_utf8()..t.len() - first.len_utf8()];
    if first == '\'' {
        // 홑따옴표 안에서 '' 는 따옴표 하나. 그 밖의 이스케이프는 없다.
        return Some(inner.replace("''", "'"));
    }
    let mut out = String::new();
    let mut it = inner.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('0') => out.push('\0'),
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    Some(out)
}

/// 블록 스칼라 헤더(`|`·`>` + 들여쓰기 지시자 + chomping)를 읽는다. 접기 여부와 명시된 들여쓰기 칸수.
fn block_header(v: &str) -> Option<(bool, Option<usize>)> {
    let mut ch = v.chars();
    let fold = match ch.next()? {
        '|' => false,
        '>' => true,
        _ => return None,
    };
    let mut indent = None;
    for c in ch {
        match c {
            '1'..='9' if indent.is_none() => indent = Some(c as usize - '0' as usize),
            '-' | '+' => {}
            _ => return None,
        }
    }
    Some((fold, indent))
}

/// frontmatter 블록(개행 포함)을 파싱. `key: value` / `key:` + `  - item`.
fn parse_frontmatter_block(block: &str) -> Result<Vec<(String, FmValue)>> {
    let mut out = Vec::new();
    let mut lines = block.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_string();
            let v = v.trim();
            /* YAML 블록 스칼라 (변경, 2026-11-19, yaml-2 — 들여쓰기 지시자 지원)
             * 변경 전 정책: `|`·`|-`·`|+`·`>`·`>-`·`>+` 만 알고, 들여쓰기는 첫 내용 줄 기준으로 짐작했다.
             *   값이 공백으로 시작하면 serde_yaml 이 `|2-` 처럼 칸수를 명시하는데 그 헤더를 몰라
             *   이어지는 줄을 `key: value` 로 읽으려다 문서 전체를 INVALID_FRONTMATTER 로 거부했다.
             * 변경 후 정책: 헤더의 들여쓰기 지시자(`|2-`·`|-2`·`>1` 등)를 읽어 그 칸수만큼만 뗀다.
             *   지시자가 없으면 지금처럼 첫 내용 줄 기준이다. 빈 줄은 내용으로 두되 기준을 정하지 않는다.
             * 변경 이유: 문서 하나 때문에 앱 화면 갱신이 통째로 실패한다 (근본 결함 yaml-2, C7 검증에서 실측).
             * 영향 범위: 블록 스칼라 읽기. 지시자 없는 기존 문서는 전과 같이 읽힌다. */
            if let Some((fold, explicit)) = block_header(v) {
                // 들여쓰기는 지시자가 있으면 그 칸수, 없으면 첫 내용 줄 기준 (빈 줄은 기준을 정하지 않는다)
                let mut parts: Vec<String> = Vec::new();
                let mut indent: Option<usize> = explicit;
                while let Some(l) = lines.peek() {
                    let lead = l.len() - l.trim_start().len();
                    if l.trim().is_empty() {
                        parts.push(String::new());
                    } else if lead == 0 {
                        break;
                    } else {
                        let n = *indent.get_or_insert(lead);
                        parts.push(l[n.min(lead)..].to_string());
                    }
                    lines.next();
                }
                while parts.last().is_some_and(|p| p.trim().is_empty()) {
                    parts.pop();
                }
                let text = if fold { parts.join(" ") } else { parts.join("\n") };
                out.push((key, if text.is_empty() { FmValue::Null } else { FmValue::Scalar(text) }));
                continue;
            }
            if v.is_empty() {
                // inline 또는 block list
                let mut items = Vec::new();
                while let Some(l) = lines.peek() {
                    let t = l.trim_start();
                    if t.starts_with("- ") {
                        items.push(t.strip_prefix("- ").unwrap_or(t).trim().to_string());
                        lines.next();
                    } else {
                        break;
                    }
                }
                if !items.is_empty() {
                    out.push((key, FmValue::List(items)));
                } else {
                    out.push((key, FmValue::Null));
                }
            } else {
                out.push((key, coerce(v)));
            }
        } else {
            // 지원하지 않는 라인 → 오류 처리하지 않고 무시하지 말고 오류로
            return Err(CoreError::InvalidFrontmatter);
        }
    }
    Ok(out)
}

/// raw markdown 문서를 파싱. frontmatter 가 없으면 빈 fields 로 처리.
pub fn parse(raw: &str) -> Result<Doc> {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    if !text.starts_with(SEP) {
        return Ok(Doc { fields: Vec::new(), body: text.to_string() });
    }
    let rest = &text[SEP.len()..];
    let Some(close) = find_block_end(rest) else {
        return Err(CoreError::InvalidFrontmatter);
    };
    let block = &rest[..close];
    // close 는 종료 `\n---` 의 `\n` 위치. 본문은 `\n---` 이후.
    let body = &rest[close + 1 + SEP.len()..];
    let fields = parse_frontmatter_block(block)?;
    Ok(Doc { fields, body: body.trim().to_string() })
}

/// 첫 개행 이후 `\n---` 종료 위치를 찾는다. 없으면 None.
fn find_block_end(rest: &str) -> Option<usize> {
    let body = rest.find('\n')?;
    let after = &rest[body..];
    let marker = format!("\n{}", SEP);
    let pos = after.find(&marker)?;
    // pos 는 `\n`(마커 시작) 위치 → 이상 없음
    Some(body + pos)
}

fn scalar_repr(v: &FmValue) -> Option<String> {
    match v {
        FmValue::Scalar(s) => Some(s.clone()),
        FmValue::Integer(n) => Some(n.to_string()),
        FmValue::Boolean(b) => Some(b.to_string()),
        FmValue::Null => Some("null".into()),
        FmValue::List(_) => None,
    }
}

/// 따옴표 없이 쓰면 값이 달라지거나 문서가 깨지는 스칼라인가 (yaml-2)
fn needs_quotes(t: &str) -> bool {
    if t.is_empty() || t.trim() != t {
        return true;
    }
    // 숫자·bool 처럼 보이는 문자열은 감싸야 문자열로 돌아온다
    if parse_bool(t).is_some() || t.parse::<i64>().is_ok() {
        return true;
    }
    // 콜론·주석은 key: value 읽기를 흐트러뜨린다
    if t.contains(':') || t.contains('#') || t.contains('\n') {
        return true;
    }
    // YAML 이 다른 뜻으로 읽는 시작 문자
    matches!(
        t.chars().next(),
        Some('-' | '?' | ',' | '[' | ']' | '{' | '}' | '&' | '*' | '!' | '|' | '>' | '\'' | '"' | '%' | '@' | '`')
    )
}

/// 스칼라를 홑따옴표로 감싼다 (안의 홑따옴표는 '' 로). 읽기 unquote_scalar 와 짝.
fn quote_scalar(t: &str) -> String {
    format!("'{}'", t.replace('\'', "''"))
}

/// Doc 을 canonical markdown 문자열로 직렬화.
pub fn serialize(doc: &Doc) -> String {
    let mut out = String::new();
    if !doc.fields.is_empty() {
        out.push_str(SEP);
        out.push('\n');
        for (k, v) in &doc.fields {
            if let Some(text) = v.as_str().filter(|t| t.contains('\n')) {
                /* 여러 줄 값은 블록 스칼라로 (변경, 2026-11-19, yaml-2 — 선행 공백 보존)
                 * 변경 전 정책: 무조건 `|-` 로 쓰고 줄마다 두 칸을 붙였다. 값의 줄이 공백으로 시작하면
                 *   읽기가 첫 줄을 들여쓰기 기준으로 삼아 그 공백을 깎아 냈다 → 왕복에서 값이 달라졌다.
                 * 변경 후 정책: 어느 줄이든 공백으로 시작하면 `|2-` 로 칸수를 명시해 값의 공백을 지킨다.
                 * 변경 이유: 이 모듈의 계약인 왕복 보존을 지키고, serde_yaml 이 쓰는 형식과 짝을 맞춘다.
                 * 영향 범위: 여러 줄 값을 가진 문서의 저장 형식. 공백 없는 값은 전과 같은 `|-` 다. */
                let lead = text.lines().any(|l| l.starts_with(' '));
                out.push_str(k);
                out.push_str(if lead { ": |2-\n" } else { ": |-\n" });
                for l in text.lines() {
                    if !l.is_empty() {
                        out.push_str("  ");
                        out.push_str(l);
                    }
                    out.push('\n');
                }
            } else if let Some(s) = scalar_repr(v) {
                out.push_str(k);
                out.push_str(": ");
                // 읽기가 따옴표를 벗기므로, 필요한 값은 다시 감싸야 왕복이 성립한다 (yaml-2)
                if v.as_str().is_some_and(needs_quotes) {
                    out.push_str(&quote_scalar(&s));
                } else {
                    out.push_str(&s);
                }
                out.push('\n');
            } else if let Some(items) = v.as_list() {
                out.push_str(k);
                out.push_str(":\n");
                for it in items {
                    out.push_str("  - ");
                    out.push_str(it);
                    out.push('\n');
                }
            } else {
                out.push_str(k);
                out.push_str(": null\n");
            }
        }
        out.push_str(SEP);
        out.push('\n');
    }
    out.push('\n');
    out.push_str(doc.body.trim());
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_preserves_fields_and_body() {
        let raw = format!(
            "{SEP}\nid: novel\ntype: product\nrevision: 1\nstatus: production\n{SEP}\n\n# Novel\n\n취향 기반 플랫폼"
        );
        let doc = parse(&raw).expect("parse");
        assert_eq!(doc.fields.len(), 4);
        assert_eq!(doc.fields[0].0, "id");
        assert_eq!(doc.fields[0].1.as_str(), Some("novel"));
        assert_eq!(doc.fields[2].1.as_int(), Some(1));
        assert!(doc.body.contains("# Novel"));
        let out = serialize(&doc);
        let doc2 = parse(&out).expect("reparse");
        assert_eq!(doc, doc2, "round-trip must be stable");
    }

    #[test]
    fn invalid_line_is_rejected() {
        let raw = format!("{SEP}\nnotkv\n{SEP}\nbody");
        assert!(parse(&raw).is_err());
    }

    #[test]
    fn golden_fixture_products_novel() {
        // cargo test 는 crate root 를 cwd 로 실행 → fixtures/ 상대 경로
        let raw = std::fs::read_to_string("fixtures/products/novel.md").expect("fixture exists");
        let doc = parse(&raw).expect("parse");
        assert_eq!(get(&doc, "id"), Some("novel"));
        assert_eq!(get(&doc, "type"), Some("product"));
        assert_eq!(doc.fields.iter().find(|(k, _)| k == "revision").and_then(|(_, v)| v.as_int()), Some(1));
        assert!(doc.body.contains("Novel"));
        // golden round-trip 안정
        let doc2 = parse(&serialize(&doc)).expect("reparse");
        assert_eq!(doc, doc2);
    }

    #[test]
    fn golden_fixture_list_and_invalid() {
        let raw = std::fs::read_to_string("fixtures/decisions/payment_provider.md").expect("fixture");
        let doc = parse(&raw).expect("parse");
        assert_eq!(get(&doc, "id"), Some("payment_provider"));
        let opt = doc.fields.iter().find(|(k, _)| k == "options");
        assert!(matches!(opt.map(|(_, v)| v.as_list()), Some(Some(l)) if l.len() == 2));

        let bad = std::fs::read_to_string("fixtures/invalid/unclosed.md").expect("fixture");
        assert_eq!(parse(&bad).unwrap_err(), CoreError::InvalidFrontmatter);
    }

    #[test]
    fn block_scalars_from_serde_yaml() {
        let raw = "---\nproduct: sample-app\nproposal: |-\n  Build and ship.\n\n  출시 노트: 새 화면\nnote: >-\n  one\n  two\nstatus: pending\n---\nbody";
        let d = parse(raw).unwrap();
        let get = |k: &str| d.fields.iter().find(|(x, _)| x == k).map(|(_, v)| v.clone());
        assert_eq!(get("proposal"), Some(FmValue::Scalar("Build and ship.\n\n출시 노트: 새 화면".into())));
        assert_eq!(get("note"), Some(FmValue::Scalar("one two".into())));
        assert_eq!(get("status"), Some(FmValue::Scalar("pending".into())));
        assert_eq!(d.body, "body");
        assert_eq!(parse(&serialize(&d)).unwrap(), d, "여러 줄 값도 그대로 돌아온다");
    }

    fn get<'a>(doc: &'a Doc, key: &'a str) -> Option<&'a str> {
        doc.fields.iter().find(|(k, _)| k == key).and_then(|(_, v)| v.as_str())
    }

    #[test]
    fn missing_frontmatter_returns_body_only() {
        let doc = parse("# just body").expect("parse");
        assert!(doc.fields.is_empty());
        assert_eq!(doc.body, "# just body");
    }

    /// 결함 재현 (yaml-2, 2026-11-19): 값이 공백으로 시작하면 serde_yaml 이 `|2-` 로 쓰는데 그동안 문서 전체를 거부했다
    #[test]
    fn block_scalar_with_an_indent_indicator() {
        let raw = "---\nid: r1\ndiff_stat: |2-\n   a.txt | 1 +\n   1 file changed\nstatus: ready\n---\nbody";
        let d = parse(raw).expect("들여쓰기 지시자가 붙은 블록 스칼라를 읽어야 한다");
        assert_eq!(get(&d, "diff_stat"), Some(" a.txt | 1 +\n 1 file changed"), "지시된 칸수만큼만 뗀다");
        assert_eq!(get(&d, "status"), Some("ready"));
        assert_eq!(d.body, "body");
        assert_eq!(parse(&serialize(&d)).unwrap(), d, "선행 공백이 있는 값도 그대로 돌아와야 한다");
        // 지시자 순서·부호 조합과 접기(>)도 읽는다 (접기는 줄바꿈을 공백 하나로 접는다)
        let variants = [
            ("|2-\n   x\n", " x"),
            ("|-2\n   x\n", " x"),
            ("|1\n  x\n", " x"),
            (">2-\n  one\n  two\n", "one two"),
            ("|2+\n   x\n", " x"),
        ];
        for (head, want) in variants {
            let raw = format!("---\nk: {head}---\nbody");
            let d = parse(&raw).unwrap_or_else(|e| panic!("{head} → {e:?}"));
            assert_eq!(get(&d, "k"), Some(want), "{head}");
        }
    }

    /// 결함 재현 (yaml-2): 콜론이 든 값은 따옴표로 감싸 저장되는데, 따옴표째 값으로 읽어 화면에 따옴표가 보였다
    #[test]
    fn quoted_scalars_lose_their_quotes() {
        let raw =
            "---\nname: '엔터 뒤 10초 지연의 원인: xita'\ntracks: '{\"production\":141}'\nplain: 그냥 값\n---\nbody";
        let d = parse(raw).expect("parse");
        assert_eq!(get(&d, "name"), Some("엔터 뒤 10초 지연의 원인: xita"), "홑따옴표를 벗긴다");
        assert_eq!(get(&d, "tracks"), Some("{\"production\":141}"));
        assert_eq!(get(&d, "plain"), Some("그냥 값"), "따옴표 없는 값은 그대로");
        let out = serialize(&d);
        assert_eq!(parse(&out).unwrap(), d, "벗긴 뒤에도 왕복이 성립해야 한다(쓰기가 다시 감싼다)");
        // 홑따옴표 안의 '' 는 따옴표 하나, 겹따옴표는 이스케이프를 쓴다
        let raw = "---\na: 'it''s here'\nb: \"line\\nbreak\"\nc: '끝에 콜론:'\n---\nbody";
        let d = parse(raw).unwrap();
        assert_eq!(get(&d, "a"), Some("it's here"));
        assert_eq!(get(&d, "b"), Some("line\nbreak"));
        assert_eq!(get(&d, "c"), Some("끝에 콜론:"));
    }

    /// 실제 workspace 에서 흔히 보이는 모양 (yaml-2 회귀): 콜론이 든 제목·JSON 필드·여러 줄 메모가 한 문서에 있다
    #[test]
    fn real_world_shapes_survive_a_round_trip() {
        let raw = concat!(
            "---\n",
            "id: sample-app-i-10\n",
            "type: insight\n",
            "name: '엔터 뒤 10초 지연의 원인: xita가 초당 4,500번 다시 그림'\n",
            "status: OPEN\n",
            "store_tracks: '{\"production\":119,\"internal\":120}'\n",
            "last_note: |-\n",
            "  첫 줄: 확인\n",
            "\n",
            "  둘째 줄 — 콜론: 있음\n",
            "revision: 7\n",
            "empty: ''\n",
            "numlike: '007'\n",
            "flag: 'true'\n",
            "---\n",
            "\n# 본문\n\n그대로\n"
        );
        let d = parse(raw).expect("실제 모양 문서");
        assert_eq!(get(&d, "name"), Some("엔터 뒤 10초 지연의 원인: xita가 초당 4,500번 다시 그림"));
        assert_eq!(get(&d, "store_tracks"), Some("{\"production\":119,\"internal\":120}"));
        assert_eq!(get(&d, "last_note"), Some("첫 줄: 확인\n\n둘째 줄 — 콜론: 있음"));
        assert_eq!(get(&d, "empty"), Some(""), "빈 문자열은 null 이 아니라 빈 문자열로");
        assert_eq!(get(&d, "numlike"), Some("007"), "따옴표로 감싼 숫자 모양은 문자열");
        assert_eq!(get(&d, "flag"), Some("true"));
        let out = serialize(&d);
        assert_eq!(parse(&out).unwrap(), d, "왕복 보존 (이 모듈의 계약)");
    }
}
