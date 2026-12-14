//! Markdown + YAML frontmatter. TS `doc.ts` 의 parseDoc/serializeDoc 과 같은 규칙.

use serde_yaml_ng::{Mapping, Value};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Doc {
    /// frontmatter (키 순서 유지)
    pub meta: Mapping,
    pub body: String,
}

impl Doc {
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.meta.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
    }

    pub fn get_u64(&self, key: &str) -> Option<u64> {
        match self.meta.get(key)? {
            Value::Number(n) => n.as_u64(),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    pub fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.meta.insert(Value::String(key.into()), value.into());
    }

    pub fn id(&self) -> &str {
        self.get_str("id").unwrap_or_default()
    }
}

const SEP: &str = "---";

pub fn parse(raw: &str) -> Doc {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    if !text.starts_with(SEP) {
        return Doc { meta: Mapping::new(), body: text.to_string() };
    }
    let Some(nl) = text.find('\n') else { return Doc { meta: Mapping::new(), body: text.to_string() } };
    let after = &text[nl + 1..];
    let Some(end) = after.find(&format!("\n{SEP}")) else {
        return Doc { meta: Mapping::new(), body: text.to_string() };
    };
    let yaml = after[..end].trim();
    let body = after[end + 1 + SEP.len()..].trim_start_matches('\n').to_string();
    let meta = serde_yaml_ng::from_str::<Value>(yaml)
        .ok()
        .and_then(|v| match v {
            Value::Mapping(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default();
    Doc { meta, body }
}

pub fn serialize(doc: &Doc) -> String {
    let yaml =
        if doc.meta.is_empty() { String::new() } else { serde_yaml_ng::to_string(&doc.meta).unwrap_or_default() };
    format!("{SEP}\n{}\n{SEP}\n\n{}\n", yaml.trim_end(), doc.body.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_keeps_order_unicode_and_body() {
        let raw = "---\nid: novel-m-1\ntype: milestones\nproduct: novel\nname: 내부 테스트 1차\nrevision: 1\nstore_tracks: '{\"production\":141}'\nversion: null\n---\n\n# 제목\n\n본문\n";
        let d = parse(raw);
        assert_eq!(d.get_str("name"), Some("내부 테스트 1차"));
        assert_eq!(d.get_u64("revision"), Some(1));
        assert_eq!(d.get_str("store_tracks"), Some("{\"production\":141}"));
        let out = serialize(&d);
        let again = parse(&out);
        assert_eq!(again, d);
        let keys: Vec<&str> = again.meta.keys().filter_map(Value::as_str).collect();
        assert_eq!(keys[..3], ["id", "type", "product"], "키 순서 유지");
        assert!(out.ends_with("---\n\n# 제목\n\n본문\n"));
    }

    #[test]
    fn missing_frontmatter_is_body() {
        let d = parse("just text");
        assert!(d.meta.is_empty());
        assert_eq!(d.body, "just text");
    }
}
