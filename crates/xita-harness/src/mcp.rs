//! MCP(Model Context Protocol) 클라이언트: 설정의 `[[mcp]]` 서버에 붙어 그 도구를 `mcp__<서버>__<도구>` 로 넣는다.
//!
//! - stdio: `command = ["npx", "-y", "@some/server"]` 로 띄우고 줄 단위 JSON-RPC 로 말한다.
//! - HTTP(streamable): `url = "https://…/mcp"`. 응답이 JSON 이든 SSE 든 받는다. `headers` 값의 `${NAME}` 은
//!   auth.toml·환경변수의 키로 바꾼다 (설정 파일에 키를 적지 않게).
//! - 서버는 첫 턴(또는 `/mcp`) 때 한 번 띄운다. 실패한 서버는 건너뛰고 `/mcp` 에 이유를 보인다.
//!
//! ## Model Experience
//! - What the model sees: 서버가 알려 준 도구 스키마 그대로 (이름만 `mcp__서버__도구`).
//! - Token effect: 서버 도구 수만큼 헤더가 커진다 (도구가 많은 서버는 `tools` 로 고른다).
//! - KV Cache effect: 도구 목록은 세션 동안 고정. 서버를 다시 띄우면 헤더가 바뀐다.

use std::collections::{BTreeMap, HashMap};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;
use xita_llm::{BoxFuture, ToolSpec};
use xita_tools::{Registry, Tool, ToolOutput};

const PROTOCOL: &str = "2025-06-18";
const START_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServer {
    pub id: String,
    /// stdio 서버: 실행 파일과 인자
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// HTTP(streamable) 서버 주소
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// 이 도구만 넣는다 (비면 전부)
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// 도구 호출 시간 제한 (기본 120초)
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

fn default_enabled() -> bool {
    true
}

/// `${NAME}` 을 키 값으로 (auth.toml → 환경변수 → 키체인). 없으면 빈 값.
fn expand_secrets(v: &str) -> String {
    let mut out = String::new();
    let mut rest = v;
    while let Some(at) = rest.find("${") {
        out.push_str(&rest[..at]);
        let Some(end) = rest[at..].find('}') else {
            out.push_str(&rest[at..]);
            return out;
        };
        let name = &rest[at + 2..at + end];
        out.push_str(&crate::secrets::api_key(name).unwrap_or_default());
        rest = &rest[at + end + 1..];
    }
    out.push_str(rest);
    out
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>;
/// 띄운 서버: (id, 연결, 받은 도구 스키마)
type Live = Vec<(String, Arc<Client>, Vec<Value>)>;

enum Conn {
    Stdio { stdin: tokio::sync::Mutex<tokio::process::ChildStdin>, pending: Pending, _child: tokio::process::Child },
    Http { url: String, headers: Vec<(String, String)>, session: Mutex<Option<String>>, client: reqwest::Client },
}

struct Client {
    conn: Conn,
    next: AtomicU64,
    timeout: Duration,
}

impl Client {
    async fn start(s: &McpServer) -> Result<Self, String> {
        let timeout = Duration::from_secs(s.timeout_secs.unwrap_or(120));
        let conn = if let Some(url) = &s.url {
            Conn::Http {
                url: url.clone(),
                headers: s.headers.iter().map(|(k, v)| (k.clone(), expand_secrets(v))).collect(),
                session: Mutex::new(None),
                client: reqwest::Client::builder()
                    .connect_timeout(Duration::from_secs(10))
                    .build()
                    .map_err(|e| e.to_string())?,
            }
        } else {
            let (prog, args) = s.command.split_first().ok_or("set command (stdio) or url (http)")?;
            let mut cmd = tokio::process::Command::new(prog);
            cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
            for (k, v) in &s.env {
                cmd.env(k, expand_secrets(v));
            }
            let mut child = cmd.spawn().map_err(|e| format!("cannot run {prog}: {e}"))?;
            let stdin = child.stdin.take().expect("piped stdin");
            let stdout = child.stdout.take().expect("piped stdout");
            let pending: Pending = Arc::default();
            let route = pending.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                    if let Some(id) = v["id"].as_u64()
                        && (v.get("result").is_some() || v.get("error").is_some())
                        && let Some(tx) = route.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&id)
                    {
                        let _ = tx.send(v);
                    }
                }
                // 서버가 끝나면 기다리던 요청을 모두 깨운다
                route.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
            });
            Conn::Stdio { stdin: tokio::sync::Mutex::new(stdin), pending, _child: child }
        };
        let c = Self { conn, next: AtomicU64::new(1), timeout };
        tokio::time::timeout(
            START_TIMEOUT,
            c.request(
                "initialize",
                json!({"protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": {"name": "xita", "version": env!("CARGO_PKG_VERSION")}}),
            ),
        )
        .await
        .map_err(|_| "no answer to initialize within 20s".to_string())??;
        c.notify("notifications/initialized").await?;
        Ok(c)
    }

    async fn notify(&self, method: &str) -> Result<(), String> {
        let msg = json!({"jsonrpc": "2.0", "method": method});
        match &self.conn {
            Conn::Stdio { stdin, .. } => {
                let mut w = stdin.lock().await;
                w.write_all(format!("{msg}\n").as_bytes()).await.map_err(|e| e.to_string())
            }
            Conn::Http { .. } => self.post(&msg, None).await.map(|_| ()),
        }
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let reply = match &self.conn {
            Conn::Stdio { stdin, pending, .. } => {
                let (tx, rx) = oneshot::channel();
                pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(id, tx);
                {
                    let mut w = stdin.lock().await;
                    w.write_all(format!("{msg}\n").as_bytes()).await.map_err(|e| format!("server closed: {e}"))?;
                    w.flush().await.map_err(|e| e.to_string())?;
                }
                tokio::time::timeout(self.timeout, rx)
                    .await
                    .map_err(|_| format!("{method} timed out after {}s", self.timeout.as_secs()))?
                    .map_err(|_| "the MCP server exited".to_string())?
            }
            Conn::Http { .. } => tokio::time::timeout(self.timeout, self.post(&msg, Some(id)))
                .await
                .map_err(|_| format!("{method} timed out after {}s", self.timeout.as_secs()))??,
        };
        if let Some(e) = reply.get("error") {
            return Err(e["message"].as_str().map_or_else(|| e.to_string(), str::to_string));
        }
        Ok(reply["result"].clone())
    }

    /// streamable HTTP: POST 한 번. 응답은 JSON 이나 SSE (`id` 가 맞는 메시지를 찾는다)
    async fn post(&self, msg: &Value, id: Option<u64>) -> Result<Value, String> {
        let Conn::Http { url, headers, session, client } = &self.conn else { unreachable!("http only") };
        let mut req = client
            .post(url)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", PROTOCOL)
            .json(msg);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        if let Some(sid) = session.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone() {
            req = req.header("Mcp-Session-Id", sid);
        }
        let res = req.send().await.map_err(|e| e.to_string())?;
        if let Some(sid) = res.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
            *session.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sid.to_string());
        }
        let status = res.status();
        if !status.is_success() {
            return Err(format!("HTTP {}: {}", status.as_u16(), res.text().await.unwrap_or_default()));
        }
        let Some(id) = id else { return Ok(Value::Null) };
        let sse = res
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|c| c.contains("event-stream"));
        let body = res.text().await.map_err(|e| e.to_string())?;
        if !sse {
            return serde_json::from_str(&body).map_err(|e| format!("bad JSON from server: {e}"));
        }
        for line in body.lines() {
            if let Some(data) = line.strip_prefix("data:")
                && let Ok(v) = serde_json::from_str::<Value>(data.trim())
                && v["id"].as_u64() == Some(id)
            {
                return Ok(v);
            }
        }
        Err("no response in the server's event stream".into())
    }
}

/// 서버 하나의 상태 (`/mcp` 표시)
pub struct Status {
    pub id: String,
    pub tools: usize,
    pub error: Option<String>,
}

/// 이 Runner 의 MCP 서버들. 처음 [`McpHub::start`] 때 띄우고 Runner 가 끝날 때 함께 끝난다.
#[derive(Default)]
pub struct McpHub {
    started: std::sync::atomic::AtomicBool,
    servers: tokio::sync::Mutex<Live>,
    status: Mutex<Vec<Status>>,
}

/// `mcp__서버__도구` (API 도구 이름 규칙: 영문·숫자·_·- 64자)
fn tool_name(server: &str, tool: &str) -> String {
    let clean =
        |s: &str| s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect::<String>();
    let mut n = format!("mcp__{}__{}", clean(server), clean(tool));
    n.truncate(64);
    n
}

impl McpHub {
    pub fn is_started(&self) -> bool {
        self.started.load(Ordering::SeqCst)
    }

    /*
     * 변경 전 정책: 외부 도구 서버(MCP)를 붙일 방법이 없었다.
     * 변경 후 정책: 설정 `[[mcp]]` 의 서버를 첫 턴 전에 한 번 띄워(서버마다 20초 안에 응답해야 한다) 도구 목록을 받는다.
     *   실패한 서버는 건너뛰고 이유를 남긴다. 권한 모드에서는 바꾸는 도구로 본다 (ask 면 묻는다).
     * 변경 이유: Linear·DB·브라우저 등 MCP 서버 도구를 연동해 쓰게 (사용자 요청).
     * 영향 범위: `[[mcp]]` 를 적은 사용자의 세션만. 적지 않으면 아무 일도 하지 않는다.
     */
    pub async fn start(&self, servers: &[McpServer]) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut live = self.servers.lock().await;
        let mut status = Vec::new();
        for s in servers.iter().filter(|s| s.enabled) {
            let started = async {
                let c = Client::start(s).await?;
                let mut tools = Vec::new();
                let mut cursor: Option<String> = None;
                loop {
                    let params = cursor.as_ref().map_or_else(|| json!({}), |c| json!({"cursor": c}));
                    let r = c.request("tools/list", params).await?;
                    tools.extend(r["tools"].as_array().cloned().unwrap_or_default());
                    match r["nextCursor"].as_str() {
                        Some(n) if !n.is_empty() => cursor = Some(n.to_string()),
                        _ => break,
                    }
                }
                if !s.tools.is_empty() {
                    tools.retain(|t| s.tools.iter().any(|w| t["name"].as_str() == Some(w)));
                }
                Ok::<_, String>((c, tools))
            };
            match started.await {
                Ok((c, tools)) => {
                    status.push(Status { id: s.id.clone(), tools: tools.len(), error: None });
                    live.push((s.id.clone(), Arc::new(c), tools));
                }
                Err(e) => status.push(Status { id: s.id.clone(), tools: 0, error: Some(e) }),
            }
        }
        *self.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = status;
    }

    pub fn status(&self) -> Vec<(String, usize, Option<String>)> {
        self.status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|s| (s.id.clone(), s.tools, s.error.clone()))
            .collect()
    }

    /// 받은 도구를 등록한다 (아직 안 띄웠으면 아무것도 하지 않는다)
    pub fn register(&self, r: &mut Registry) {
        let Ok(live) = self.servers.try_lock() else { return };
        for (server, client, tools) in live.iter() {
            for t in tools {
                let Some(name) = t["name"].as_str() else { continue };
                let spec = ToolSpec {
                    name: tool_name(server, name),
                    description: format!(
                        "[MCP {server}] {}",
                        t["description"].as_str().unwrap_or_default().chars().take(1500).collect::<String>()
                    ),
                    parameters: t.get("inputSchema").cloned().unwrap_or_else(|| json!({"type": "object"})),
                };
                let _ = r.register(Arc::new(McpTool { spec, tool: name.to_string(), client: client.clone() }));
            }
        }
    }
}

struct McpTool {
    spec: ToolSpec,
    tool: String,
    client: Arc<Client>,
}

impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let args = if args.is_object() { args } else { json!({}) };
            match self.client.request("tools/call", json!({"name": self.tool, "arguments": args})).await {
                Ok(r) => {
                    let mut parts: Vec<String> = Vec::new();
                    for c in r["content"].as_array().cloned().unwrap_or_default() {
                        match c["type"].as_str() {
                            Some("text") => parts.push(c["text"].as_str().unwrap_or_default().to_string()),
                            Some("resource") => parts.push(
                                c["resource"]["text"]
                                    .as_str()
                                    .map_or_else(|| c["resource"].to_string(), str::to_string),
                            ),
                            Some(other) => parts.push(format!("[{other} content omitted]")),
                            None => {}
                        }
                    }
                    if parts.is_empty()
                        && let Some(s) = r.get("structuredContent")
                    {
                        parts.push(s.to_string());
                    }
                    let text = parts.join("\n");
                    if r["isError"].as_bool() == Some(true) { ToolOutput::error(text) } else { ToolOutput::ok(text) }
                }
                Err(e) => ToolOutput::error(format!("MCP call failed: {e}")),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 줄 단위 JSON-RPC 로 말하는 아주 작은 MCP 서버 (python3)
    const SERVER: &str = r#"
import sys, json
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        continue
    if m["method"] == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "t", "version": "1"}}
    elif m["method"] == "tools/list":
        r = {"tools": [{"name": "echo", "description": "echo back", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}]}
    elif m["method"] == "tools/call":
        r = {"content": [{"type": "text", "text": "echo: " + m["params"]["arguments"].get("text", "")}]}
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "error": {"code": -32601, "message": "no"}}), flush=True)
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#;

    #[tokio::test]
    async fn stdio_server_tools_are_registered_and_callable() {
        let script = std::env::temp_dir().join(format!("xita-mcp-{}.py", std::process::id()));
        std::fs::write(&script, SERVER).unwrap();
        let hub = McpHub::default();
        let servers = vec![
            McpServer {
                id: "demo".into(),
                command: vec!["python3".into(), script.display().to_string()],
                env: BTreeMap::new(),
                url: None,
                headers: BTreeMap::new(),
                tools: vec![],
                enabled: true,
                timeout_secs: Some(10),
            },
            McpServer {
                id: "broken".into(),
                command: vec!["/nonexistent/xita-mcp".into()],
                env: BTreeMap::new(),
                url: None,
                headers: BTreeMap::new(),
                tools: vec![],
                enabled: true,
                timeout_secs: None,
            },
        ];
        hub.start(&servers).await;
        let status = hub.status();
        assert_eq!((status[0].0.as_str(), status[0].1, status[0].2.is_none()), ("demo", 1, true));
        assert!(status[1].2.as_deref().is_some_and(|e| e.contains("cannot run")), "{status:?}", status = status[1].2);
        let mut r = Registry::default();
        hub.register(&mut r);
        let t = r.get("mcp__demo__echo").expect("registered");
        let out = t.execute(json!({"text": "hi"})).await;
        assert_eq!(out.content, "echo: hi");
        assert_eq!(tool_name("my server", "do.it"), "mcp__my_server__do_it");
    }
}
