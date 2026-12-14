//! 웹 도구: `web_fetch`(주소 하나를 읽어 글로), `web_search`(검색 결과 목록).
//!
//! 검색은 키 없이 DuckDuckGo HTML 결과를 쓴다. `[web] search_command` 를 적으면 그 명령(질의를 마지막 인자로 받아
//! 결과를 stdout 으로 내는 것)을 대신 쓴다 — 유료 검색 API·사내 검색·다른 에이전트를 붙이는 자리.
//!
//! ## Model Experience
//! - What the model sees: 두 도구 스키마 (약 250 토큰). fetch 결과는 HTML 을 걷어 낸 본문, search 결과는 제목·주소·요약.
//! - Token effect: fetch 는 기본 40,000자까지 (넘치면 spill 이 페이지로 뺀다). search 는 결과 최대 10개.
//! - KV Cache effect: 스키마 고정. 웹 내용은 도구 결과로만 들어온다.

use std::time::Duration;

use serde_json::{Value, json};
use xita_llm::{BoxFuture, ToolSpec};
use xita_tools::{Concurrency, Tool, ToolOutput};

const FETCH_CHARS: usize = 40_000;
const FETCH_MAX: usize = 200_000;
const BODY_BYTES: usize = 5 * 1024 * 1024;
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) xita/0.1";

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .user_agent(UA)
        .build()
        .map_err(|e| e.to_string())
}

/// HTML → 읽을 글. script·style·head 를 버리고, 블록 태그는 줄바꿈, 링크는 `글 (주소)`, 흔한 엔티티를 푼다.
pub fn html_to_text(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::new();
    let mut i = 0;
    let bytes = html.as_bytes();
    let mut href: Option<String> = None;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            let next = html[i..].find('<').map_or(html.len(), |n| i + n);
            out.push_str(&html[i..next]);
            i = next;
            continue;
        }
        let Some(end) = html[i..].find('>').map(|n| i + n) else { break };
        let tag = &lower[i + 1..end];
        let name: String =
            tag.trim_start_matches('/').chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '!').collect();
        let closing = tag.starts_with('/');
        // 내용째 버리는 태그
        if !closing && matches!(name.as_str(), "script" | "style" | "head" | "noscript" | "svg" | "template") {
            let close = format!("</{name}");
            i = lower[end..].find(&close).map_or(html.len(), |n| end + n);
            i = lower[i..].find('>').map_or(html.len(), |n| i + n + 1);
            continue;
        }
        if name == "!--" || tag.starts_with("!--") {
            i = html[i..].find("-->").map_or(html.len(), |n| i + n + 3);
            continue;
        }
        match name.as_str() {
            "br" | "p" | "div" | "section" | "article" | "header" | "footer" | "tr" | "table" | "ul" | "ol" | "pre"
            | "blockquote" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => out.push('\n'),
            "li" if !closing => out.push_str("\n- "),
            "td" | "th" if !closing => out.push_str(" | "),
            "a" if !closing => {
                href = attr(&html[i..=end], "href").filter(|h| h.starts_with("http"));
            }
            "a" => {
                if let Some(h) = href.take() {
                    out.push_str(&format!(" ({h})"));
                }
            }
            _ => {}
        }
        if !closing && matches!(name.as_str(), "h1" | "h2" | "h3") {
            out.push_str(&"#".repeat(name[1..].parse().unwrap_or(1)));
            out.push(' ');
        }
        i = end + 1;
    }
    let text = decode_entities(&out);
    // 빈 줄·공백 정리
    let mut lines: Vec<String> = Vec::new();
    for l in text.lines() {
        let l = l.split_whitespace().collect::<Vec<_>>().join(" ");
        if l.is_empty() && lines.last().is_none_or(|p| p.is_empty()) {
            continue;
        }
        lines.push(l);
    }
    lines.join("\n").trim().to_string()
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let at = lower.find(&format!("{name}="))? + name.len() + 1;
    let rest = &tag[at..];
    let value = match rest.chars().next()? {
        q @ ('"' | '\'') => rest[1..].split(q).next()?,
        _ => rest.split(|c: char| c.is_whitespace() || c == '>').next()?,
    };
    Some(decode_entities(value))
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        // 바이트로 찾는다: 앞 12바이트 안에 한글 같은 여러 바이트 글자가 걸치면 문자열 자르기가 패닉했다
        let Some(semi) = rest.bytes().take(12).position(|b| b == b';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..semi];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            e if e.starts_with("#x") || e.starts_with("#X") => {
                u32::from_str_radix(&e[2..], 16).ok().and_then(char::from_u32)
            }
            e if e.starts_with('#') => e[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn percent_decode(s: &str) -> String {
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push(h * 16 + l);
            i += 3;
            continue;
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            b' ' => "+".into(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub struct WebFetch;

impl WebFetch {
    async fn run(args: &Value) -> Result<String, String> {
        let url = args["url"].as_str().unwrap_or_default().trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("url must start with http:// or https://".into());
        }
        let max = args["max_chars"].as_u64().map_or(FETCH_CHARS, |n| n as usize).clamp(1000, FETCH_MAX);
        let res = client()?.get(url).send().await.map_err(|e| format!("fetch failed: {e}"))?;
        let status = res.status();
        let final_url = res.url().to_string();
        let ctype = res
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let bytes = res.bytes().await.map_err(|e| format!("reading body: {e}"))?;
        let bytes = &bytes[..bytes.len().min(BODY_BYTES)];
        let textual = ctype.is_empty()
            || ctype.contains("text/")
            || ctype.contains("json")
            || ctype.contains("xml")
            || ctype.contains("javascript");
        if !textual {
            return Err(format!("{final_url} is {ctype} ({} bytes), not text", bytes.len()));
        }
        let raw = String::from_utf8_lossy(bytes);
        let text = if ctype.contains("html") || raw.trim_start().to_ascii_lowercase().starts_with("<!doctype html") {
            html_to_text(&raw)
        } else {
            raw.into_owned()
        };
        let total = text.chars().count();
        let mut out = format!("{final_url} · HTTP {} · {total} chars\n\n", status.as_u16());
        out.extend(text.chars().take(max));
        if total > max {
            out.push_str(&format!("\n… cut at {max} of {total} chars (raise max_chars, up to {FETCH_MAX})"));
        }
        if !status.is_success() {
            return Err(out);
        }
        Ok(out)
    }
}

impl Tool for WebFetch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_fetch".into(),
            description: "Fetch a web page or text/JSON URL and return its readable text (HTML is converted to plain text with links). Use it to read docs, changelogs or issues found with web_search.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string"},
                    "max_chars": {"type": "integer", "minimum": 1000, "maximum": FETCH_MAX, "description": "default 40000"}
                },
                "required": ["url"],
                "additionalProperties": false
            }),
        }
    }
    fn concurrency(&self, _args: &Value) -> Concurrency {
        Concurrency::Safe
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            match Self::run(&args).await {
                Ok(s) => ToolOutput::ok(s),
                Err(e) => ToolOutput::error(e),
            }
        })
    }
}

pub struct WebSearch {
    /// 비어 있으면 DuckDuckGo
    pub command: Vec<String>,
}

#[derive(Debug, PartialEq)]
struct Hit {
    title: String,
    url: String,
    snippet: String,
}

/// DuckDuckGo HTML 결과에서 제목·주소·요약을 뽑는다
fn parse_ddg(html: &str) -> Vec<Hit> {
    let mut hits = Vec::new();
    for block in html.split("class=\"result__a\"").skip(1) {
        let href = attr(&format!("<a {block}"), "href").unwrap_or_default();
        let url = match href.split_once("uddg=") {
            Some((_, rest)) => percent_decode(rest.split('&').next().unwrap_or_default()),
            None if href.starts_with("http") => href,
            None => continue,
        };
        let title = block.split_once('>').map(|(_, r)| r.split("</a>").next().unwrap_or_default()).unwrap_or_default();
        let snippet = block
            .split_once("class=\"result__snippet\"")
            .and_then(|(_, r)| r.split_once('>'))
            .map(|(_, r)| r.split("</a>").next().unwrap_or_default())
            .unwrap_or_default();
        // 광고 결과는 건너뛴다
        if url.contains("duckduckgo.com/y.js") {
            continue;
        }
        hits.push(Hit { title: html_to_text(title), url, snippet: html_to_text(snippet) });
    }
    hits
}

impl WebSearch {
    async fn run(&self, args: &Value) -> Result<String, String> {
        let q = args["query"].as_str().unwrap_or_default().trim();
        if q.is_empty() {
            return Err("missing argument: query".into());
        }
        let n = args["max_results"].as_u64().unwrap_or(8).clamp(1, 10) as usize;
        if let Some((prog, rest)) = self.command.split_first() {
            let out = tokio::process::Command::new(prog).args(rest).arg(q).stdin(std::process::Stdio::null()).output();
            let out = tokio::time::timeout(Duration::from_secs(120), out)
                .await
                .map_err(|_| format!("{prog} took longer than 120s"))?
                .map_err(|e| format!("cannot run {prog}: {e}"))?;
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !out.status.success() || text.is_empty() {
                return Err(format!("{prog} failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
            }
            return Ok(text);
        }
        let url = format!("https://html.duckduckgo.com/html/?q={}", percent_encode(q));
        let html = client()?
            .get(url)
            .send()
            .await
            .map_err(|e| format!("search failed: {e}"))?
            .text()
            .await
            .map_err(|e| e.to_string())?;
        let hits = parse_ddg(&html);
        if hits.is_empty() {
            return Err(if html.contains("anomaly") {
                "DuckDuckGo asked for a captcha; try again later or set [web] search_command".into()
            } else {
                format!("no results for {q}")
            });
        }
        let mut out = format!("results for: {q}");
        for (i, h) in hits.iter().take(n).enumerate() {
            out.push_str(&format!("\n\n{}. {}\n   {}\n   {}", i + 1, h.title, h.url, h.snippet));
        }
        Ok(out)
    }
}

impl Tool for WebSearch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_search".into(),
            description: "Search the web; returns titles, URLs and snippets. Use it for current facts, docs and error messages, then read the best pages with web_fetch.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "max_results": {"type": "integer", "minimum": 1, "maximum": 10, "description": "default 8"}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        }
    }
    fn concurrency(&self, _args: &Value) -> Concurrency {
        Concurrency::Safe
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            match self.run(&args).await {
                Ok(s) => ToolOutput::ok(s),
                Err(e) => ToolOutput::error(e),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_becomes_readable_text() {
        let html = r#"<!doctype html><html><head><title>t</title><style>.a{}</style></head>
            <body><h2>Install</h2><p>Run <code>cargo add x</code> &amp; go.</p>
            <script>alert(1)</script><ul><li>one</li><li>two &#x2192; three</li></ul>
            <a href="https://example.com/docs">docs</a><!-- hidden --></body></html>"#;
        let t = html_to_text(html);
        assert!(t.contains("## Install"), "{t}");
        assert!(t.contains("Run cargo add x & go."), "{t}");
        assert!(t.contains("- one") && t.contains("- two → three"), "{t}");
        assert!(t.contains("docs (https://example.com/docs)"), "{t}");
        assert!(!t.contains("alert") && !t.contains(".a{}") && !t.contains("hidden"), "{t}");
    }

    #[test]
    fn parses_duckduckgo_results() {
        let html = r#"<div><a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fratatui.rs%2Fexamples%2F&amp;rut=1">Inline <b>Viewport</b> - Ratatui</a>
            <a class="result__snippet" href="x">Rendering below the prompt with an <b>inline</b> viewport.</a></div>"#;
        let hits = parse_ddg(html);
        assert_eq!(
            hits,
            vec![Hit {
                title: "Inline Viewport - Ratatui".into(),
                url: "https://ratatui.rs/examples/".into(),
                snippet: "Rendering below the prompt with an inline viewport.".into()
            }]
        );
        assert_eq!(percent_encode("a b&c"), "a+b%26c");
    }

    #[test]
    fn ampersand_before_multibyte_text_does_not_panic() {
        assert_eq!(decode_entities("A&B 한글한글한글"), "A&B 한글한글한글");
        assert_eq!(decode_entities("&가나다라;"), "&가나다라;");
        assert_eq!(decode_entities("&amp;한&#xD55C;"), "&한한");
    }

    #[tokio::test]
    async fn search_command_is_used_when_set() {
        let s = WebSearch { command: vec!["echo".into(), "found:".into()] };
        assert_eq!(s.run(&json!({"query": "xita"})).await.unwrap(), "found: xita");
        assert!(WebFetch::run(&json!({"url": "file:///etc/passwd"})).await.is_err());
    }
}
