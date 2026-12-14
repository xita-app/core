//! 기본 도구. 최소 도구 집합으로 시작한다. 지금은 전부 읽기 전용(Safe).

use std::path::PathBuf;

use serde_json::{Value, json};
use xita_llm::{BoxFuture, ToolSpec};
use xita_tools::{Concurrency, Tool, ToolOutput};

pub fn workspace_root() -> PathBuf {
    std::env::var_os("XITA_WORKSPACE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".xita-workspace"))
}

/// `products/*.md` frontmatter 요약. 쓰기 없음.
pub struct Projects {
    pub root: PathBuf,
}

const PROJECT_FIELDS: &[&str] =
    &["id", "name", "status", "production_status", "monetization", "summary", "store_tracks", "updated_at"];

impl Projects {
    fn list(&self, query: Option<&str>) -> Result<Vec<Value>, String> {
        let dir = self.root.join("products");
        let mut out = Vec::new();
        let entries = std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let mut paths: Vec<_> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "md"))
            .collect();
        paths.sort();
        for p in paths {
            let Ok(text) = std::fs::read_to_string(&p) else { continue };
            let fm = frontmatter(&text);
            if fm.get("archived").and_then(Value::as_str) == Some("true") {
                continue;
            }
            let row: serde_json::Map<String, Value> = PROJECT_FIELDS
                .iter()
                .filter_map(|k| {
                    fm.get(*k).filter(|v| v.as_str() != Some("null")).map(|v| ((*k).to_string(), v.clone()))
                })
                .collect();
            if let Some(q) = query {
                let q = q.to_lowercase();
                let hay = serde_json::to_string(&row).unwrap_or_default().to_lowercase();
                if !hay.contains(&q) {
                    continue;
                }
            }
            out.push(Value::Object(row));
        }
        Ok(out)
    }
}

fn frontmatter(text: &str) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    let mut lines = text.lines();
    if lines.next() != Some("---") {
        return m;
    }
    for line in lines {
        if line == "---" {
            break;
        }
        if let Some((k, v)) = line.split_once(": ") {
            let v = v.trim().trim_matches('\'').trim_matches('"');
            m.insert(k.trim().to_string(), Value::String(v.to_string()));
        }
    }
    m
}

impl Tool for Projects {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "xita_projects".into(),
            description: "List the owner's app projects (id, name, status, monetization, store tracks). Optional query filters by any field text.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"query": {"type": "string", "description": "case-insensitive text filter"}},
                "additionalProperties": false
            }),
        }
    }
    fn concurrency(&self, _args: &Value) -> Concurrency {
        Concurrency::Safe
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let query = args.get("query").and_then(Value::as_str).filter(|s| !s.is_empty());
            match self.list(query) {
                Ok(rows) => ToolOutput::ok(json!({"count": rows.len(), "projects": rows}).to_string()),
                Err(e) => ToolOutput::error(e),
            }
        })
    }
}

/// 현재 시각 (UTC epoch + 로컬 오프셋 없이). 모델이 날짜를 지어내지 않게 한다.
pub struct Clock;

impl Tool for Clock {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "clock".into(),
            description: "Current date and time in UTC (ISO 8601).".into(),
            parameters: json!({"type": "object", "properties": {}, "additionalProperties": false}),
        }
    }
    fn concurrency(&self, _args: &Value) -> Concurrency {
        Concurrency::Safe
    }
    fn execute<'a>(&'a self, _args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let secs =
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            ToolOutput::ok(iso_utc(secs))
        })
    }
}

/// 의존성 없이 epoch 초 → `YYYY-MM-DDTHH:MM:SSZ` (civil-from-days).
pub fn iso_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_conversion() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(1_792_540_800), "2026-10-21T00:00:00Z");
        assert_eq!(iso_utc(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[tokio::test]
    async fn projects_reads_frontmatter_and_filters() {
        let root = std::env::temp_dir().join(format!("xita-ws-{}", std::process::id()));
        std::fs::create_dir_all(root.join("products")).unwrap();
        std::fs::write(
            root.join("products/a.md"),
            "---\nid: a\nname: Bus When\nstatus: production\nversion: null\n---\nbody",
        )
        .unwrap();
        std::fs::write(root.join("products/b.md"), "---\nid: b\nname: Old\narchived: true\n---\n").unwrap();
        let t = Projects { root };
        let all: Value = serde_json::from_str(&t.execute(json!({})).await.content).unwrap();
        assert_eq!(all["count"], 1, "archived 는 제외");
        assert_eq!(all["projects"][0]["name"], "Bus When");
        assert!(all["projects"][0].get("version").is_none(), "null 값은 빼서 토큰을 아낀다");
        let none: Value = serde_json::from_str(&t.execute(json!({"query": "zzz"})).await.content).unwrap();
        assert_eq!(none["count"], 0);
    }
}

/// 페이지로 빠진 긴 도구 결과를 다시 읽는다 (줄 범위 또는 글자 검색). 세션 폴더 안의 페이지만.
pub struct ContextRecall {
    pub pages: PathBuf,
}

const RECALL_DEFAULT: usize = 12_288;
const RECALL_CAP: usize = 32_768;

impl Tool for ContextRecall {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "context_recall".into(),
            description: "Read part of a long tool result that was paged out (see 'page id' in the result). Give a line range or a text query.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "page": {"type": "string"},
                    "start_line": {"type": "integer", "minimum": 1},
                    "end_line": {"type": "integer", "minimum": 1},
                    "query": {"type": "string", "description": "case-insensitive text to find; returns matching lines with line numbers"},
                    "max_bytes": {"type": "integer", "description": "default 12288, max 32768"}
                },
                "required": ["page"],
                "additionalProperties": false
            }),
        }
    }
    fn concurrency(&self, _args: &Value) -> Concurrency {
        Concurrency::Safe
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let page = args["page"].as_str().unwrap_or_default();
            if page.is_empty() || !page.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                return ToolOutput::error("invalid page id");
            }
            let Ok(text) = std::fs::read_to_string(self.pages.join(format!("{page}.txt"))) else {
                return ToolOutput::error(format!("page not found: {page}"));
            };
            let cap = args["max_bytes"].as_u64().map_or(RECALL_DEFAULT, |n| (n as usize).min(RECALL_CAP));
            let lines: Vec<&str> = text.lines().collect();
            let mut out = String::new();
            let push = |n: usize, l: &str, out: &mut String| -> bool {
                let row = format!("{n:>6}  {l}\n");
                if out.len() + row.len() > cap {
                    return false;
                }
                out.push_str(&row);
                true
            };
            if let Some(q) = args["query"].as_str().filter(|q| !q.is_empty()) {
                let q = q.to_lowercase();
                let mut hits = 0;
                for (i, l) in lines.iter().enumerate().filter(|(_, l)| l.to_lowercase().contains(&q)) {
                    hits += 1;
                    if !push(i + 1, l, &mut out) {
                        out.push_str("… (more matches; narrow the query or raise max_bytes)\n");
                        break;
                    }
                }
                if hits == 0 {
                    return ToolOutput::ok(format!("no line in {page} contains {q:?} ({} lines)", lines.len()));
                }
            } else {
                let start = args["start_line"].as_u64().unwrap_or(1).max(1) as usize;
                let end = args["end_line"].as_u64().map_or(lines.len(), |e| e as usize).min(lines.len());
                for (i, l) in lines.iter().enumerate().take(end).skip(start - 1) {
                    if !push(i + 1, l, &mut out) {
                        out.push_str(&format!("… (stopped at byte limit; continue from line {})\n", i + 1));
                        break;
                    }
                }
            }
            ToolOutput::ok(format!("page {page} ({} lines)\n{out}", lines.len()))
        })
    }
}

#[cfg(test)]
mod recall_tests {
    use super::*;

    #[tokio::test]
    async fn recall_by_range_and_query_inside_pages_only() {
        let dir = std::env::temp_dir().join(format!("xita-pages-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let body: String =
            (1..=100).map(|i| format!("line {i}{}\n", if i == 42 { " ERROR boom" } else { "" })).collect();
        std::fs::write(dir.join("c1-0.txt"), body).unwrap();
        let t = ContextRecall { pages: dir };
        let r = t.execute(json!({"page": "c1-0", "start_line": 10, "end_line": 11})).await;
        assert!(
            r.content.contains("    10  line 10\n    11  line 11\n") && !r.content.contains("line 12"),
            "{}",
            r.content
        );
        let q = t.execute(json!({"page": "c1-0", "query": "error"})).await;
        assert!(q.content.contains("    42  line 42 ERROR boom"));
        assert!(t.execute(json!({"page": "../secret"})).await.is_error);
    }
}
