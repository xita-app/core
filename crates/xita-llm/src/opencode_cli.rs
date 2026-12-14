//! OpenCode 공식 CLI(`opencode run`)로 모델을 부르는 adapter. OpenCode Zen 무료 모델용이다.
//!
//! - 무료 등급은 공식 클라이언트에서만 쓸 수 있으므로 요청을 흉내 내지 않고 공식 CLI 를 그대로 실행한다.
//! - 격리: `XDG_CONFIG_HOME` 을 xita 전용 빈 폴더로 바꿔 사용자 opencode 설정(AGENTS.md·플러그인·MCP)을
//!   읽지 않게 하고, `OPENCODE_CONFIG_CONTENT` 로 `xita` agent 하나만 정의한다 (prompt = xita system).
//!   무료 등급은 요청에 opencode 기본 도구(bash·read·glob·grep) 선언이 있어야 받아 준다. 그래서 이 넷만
//!   `ask` 로 남기고 나머지는 `deny` 한다. `opencode run` 은 물어볼 사람이 없어 `ask` 를 자동 거절하므로
//!   (2.0.32 에서 셸 명령이 실행되지 않음을 확인) 선언만 되고 실행되지 않는다. 세션은 `OPENCODE_DB` 로
//!   xita 캐시 안에 따로 둔다. 로그인 정보(`~/.local/share/opencode/auth.json`)는 그대로 쓴다.
//! - 도구 호출: claude-cli 와 같은 `<tool_call>` 텍스트 규약. 다만 기본 도구가 선언돼 있으면 모델이 xita 도구도
//!   네이티브 함수 호출로 부른다 (opencode 는 "No tool named .." 로 거절하고 다음 step 을 돈다). 그래서
//!   `tool_use` 이벤트가 xita 도구 이름이면 그 step 이 끝나는 즉시 opencode 를 멈추고 xita 도구 호출로 돌려준다.
//!   그 opencode 세션은 그대로 이어 쓴다: 다음 요청은 `<tool_result>` 만 보내 캐시가 이어진다. 세션에는
//!   opencode 의 "No tool named .." 거절 기록이 남으므로, agent prompt 에 "거절돼도 xita 가 실행하고 결과를
//!   `<tool_result>` 로 보낸다"는 고정 문장을 넣어 모델이 헷갈리지 않게 한다.
//! - 캐싱: claude-cli 와 같은 대화 지점 해시 ↔ opencode 세션 짝. 이어지면 `--session <id>` 로 새 메시지만 보낸다.
//! - effort 는 opencode 모델 변형(`provider/model#effort`)으로 보낸다. 없는 변형은 effort 거부로 돌려줘
//!   하네스가 한 단계씩 낮춘다.
//!
//! ## Model Experience
//! - What the model sees: xita system 메시지 + 도구 규약 + 거절되는 opencode 기본 도구 4개의 스키마 (opencode
//!   기본 prompt 는 없음, 2.0.32 에서 입력 토큰으로 확인), 그리고 `<transcript>` 대화록 또는 이어지는 새 메시지.
//! - Token effect: 도구 규약 + 도구 스키마 + 기본 도구 4개(약 1.2K 토큰). 추론은 다시 보내지 않는다.
//! - KV Cache effect: 세션을 이으면 opencode 가 이전 대화를 그대로 다시 보내므로 upstream prefix cache 가 맞는다.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::claude_cli::{
    Filter, SessionMap, extend_hash, extract_tool_calls, images_of, prefix_hashes, render, render_delta,
};
use crate::{
    BoxFuture, Completion, Effort, FailureCode, Image, LlmFailure, Message, Provider, Reasoning, Request, Role,
    StreamEvent, StreamSink, ToolCall, Usage,
};

/// opencode 에 정의하는 agent 이름
const AGENT: &str = "xita";

#[derive(Debug, Clone)]
pub struct OpencodeCliCompat {
    /// 실행 파일 (기본 `opencode`)
    pub command: String,
    /// opencode 쪽 provider id. 모델은 `<provider>/<model>` 로 넘긴다 (기본 `opencode` = Zen).
    pub provider: String,
    /// xita 전용 상태 폴더 (빈 설정 폴더·작업 폴더·세션 DB·세션 짝)
    pub state_dir: PathBuf,
    /// 덧붙일 인자
    pub extra_args: Vec<String>,
    /// opencode 에 넘길 환경변수 (provider 키 등). 이 자식 프로세스에만 들어간다.
    pub env: Vec<(String, String)>,
}

impl Default for OpencodeCliCompat {
    fn default() -> Self {
        Self {
            command: "opencode".into(),
            provider: "opencode".into(),
            state_dir: std::env::temp_dir().join("xita-opencode-cli"),
            extra_args: vec![],
            env: vec![],
        }
    }
}

#[derive(Clone)]
pub struct OpencodeCli {
    pub id: String,
    pub timeout: Duration,
    pub compat: OpencodeCliCompat,
    sessions: Arc<SessionMap>,
}

impl OpencodeCli {
    pub const API: &'static str = "opencode-cli";

    pub fn new(id: impl Into<String>, timeout: Duration) -> Self {
        Self { id: id.into(), timeout, compat: OpencodeCliCompat::default(), sessions: Default::default() }
    }

    pub fn with_compat(mut self, compat: OpencodeCliCompat) -> Self {
        self.sessions = Arc::new(SessionMap::load(Some(compat.state_dir.join("sessions.json"))));
        self.compat = compat;
        self
    }

    fn db(&self) -> PathBuf {
        self.compat.state_dir.join("opencode.db")
    }

    pub fn args(&self, req: &Request, resume: Option<&str>) -> Vec<String> {
        let mut model = format!("{}/{}", self.compat.provider, req.model);
        // none 은 변형 생략 (모델 기본값)
        if let Some(e) = req.effort.filter(|e| *e != Effort::Off) {
            model.push('#');
            model.push_str(e.as_str());
        }
        let mut a: Vec<String> =
            ["run", "--standalone", "--format", "json", "--thinking", "--agent", AGENT, "--model", &model]
                .iter()
                .map(|s| s.to_string())
                .collect();
        match resume {
            Some(id) => a.extend(["--session".into(), id.to_string()]),
            // 제목 생성 요청(별도 모델 호출)을 막는다
            None => a.extend(["--title".into(), "xita".into()]),
        }
        a.extend(self.compat.extra_args.iter().cloned());
        a
    }

    /*
     * 변경 전 정책: xita 도구를 네이티브로 부른 opencode 세션은 버리고, 다음 요청은 새 세션에 대화록 전체를 보냈다.
     * 변경 후 정책: 그 세션을 이어 쓰고 `<tool_result>` 만 보낸다. 거절 기록을 설명하는 고정 문장을 prompt 에 둔다.
     * 변경 이유: 도구를 한 번 부를 때마다 캐시가 끊겨 대화 전체를 다시 냈다 (실측: 이어 쓰면 8.8K 중 5.6K 캐시).
     * 영향 범위: opencode-cli provider 의 도구 호출 다음 요청. prompt 가 한 문장 늘지만 고정이라 캐시에 영향 없다.
     */
    /// `OPENCODE_CONFIG_CONTENT`: xita agent 하나만. 기본 도구 4개는 선언만(`ask` = 자동 거절), 나머지는 막는다.
    pub fn config(system: &str) -> String {
        let prompt = format!(
            "{system}\n\nThe built-in bash, read, glob and grep tools are placeholders and are always rejected; \
never use them. If a call to one of the tools listed above is reported as unavailable, that is expected: \
it still runs, and its output arrives in the next message as <tool_result id=\"...\">. Use that output."
        );
        let permission = json!({"*": "deny", "bash": "ask", "read": "ask", "glob": "ask", "grep": "ask"});
        json!({
            "autoupdate": false,
            "agent": {AGENT: {"mode": "primary", "prompt": prompt, "permission": permission}},
        })
        .to_string()
    }

    /// 격리된 opencode 실행 (빈 설정 폴더·xita agent·전용 세션 DB)
    fn command(&self, system: &str) -> Command {
        let dir = &self.compat.state_dir;
        let mut c = crate::cli_command(&self.compat.command);
        c.current_dir(dir.join("work"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("OPENCODE_CONFIG_CONTENT", Self::config(system))
            .env("OPENCODE_DB", self.db())
            .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1")
            .env("OPENCODE_DISABLE_CLAUDE_CODE", "1")
            .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
            .envs(self.compat.env.iter().map(|(k, v)| (k, v)));
        c
    }

    /// `step_finish` 가 오기 전에 opencode 가 끝나 버린 메시지의 토큰을 세션 export 에서 읽는다
    async fn exported_usage(&self, system: &str, session: &str, messages: &[String]) -> Usage {
        let mut u = Usage::default();
        let out = self
            .command(system)
            .args(["session", "export", "--standalone", session])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output();
        let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(20), out).await else { return u };
        let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) else { return u };
        for m in v["messages"].as_array().into_iter().flatten() {
            let info = if m["info"].is_object() { &m["info"] } else { m };
            if info["id"].as_str().is_some_and(|id| messages.iter().any(|x| x == id)) && info["tokens"].is_object() {
                add_tokens(&mut u, &info["tokens"]);
            }
        }
        u
    }

    async fn run(&self, req: &Request, sink: StreamSink<'_>) -> Result<Completion, LlmFailure> {
        let (system, full) = render(req);
        // 세션 DB 가 없어졌으면 짝도 무효다 (opencode 는 없는 세션 id 를 새로 만들어 버린다)
        if !self.db().exists() {
            self.sessions.clear();
        }
        let convo: Vec<&Message> = req.messages.iter().filter(|m| m.role != Role::System).collect();
        let hashes = prefix_hashes(&req.model, &system, &convo);
        if let Some((k, sid)) = self.sessions.find(&hashes, &convo) {
            let delta = render_delta(&convo[k..]);
            let (c, new_sid) = self.exec(req, &system, &delta, &images_of(&convo[k..]), Some(&sid), sink).await?;
            return Ok(self.remember(c, new_sid, &hashes));
        }
        let (c, sid) = self.exec(req, &system, &full, &images_of(&convo), None, sink).await?;
        Ok(self.remember(c, sid, &hashes))
    }

    fn remember(&self, c: Completion, session_id: Option<String>, hashes: &[u64]) -> Completion {
        if let Some(sid) = session_id {
            let reply = Message::assistant(c.text.clone(), c.tool_calls.clone());
            self.sessions.insert(extend_hash(*hashes.last().expect("seed hash"), &reply), sid);
        }
        c
    }

    async fn exec(
        &self,
        req: &Request,
        system: &str,
        prompt: &str,
        images: &[Image],
        resume: Option<&str>,
        sink: StreamSink<'_>,
    ) -> Result<(Completion, Option<String>), LlmFailure> {
        for d in [self.compat.state_dir.join("config"), self.compat.state_dir.join("work")] {
            std::fs::create_dir_all(&d)
                .map_err(|e| LlmFailure::new(FailureCode::Transport, format!("{}: {e}", d.display())))?;
        }
        let mut args = self.args(req, resume);
        // 그림은 파일로 써서 `--file` 로 붙인다
        for (i, img) in images.iter().enumerate() {
            use base64::Engine;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&img.data)
                .map_err(|e| LlmFailure::new(FailureCode::BadRequest, format!("image {}: {e}", i + 1)))?;
            let dir = self.compat.state_dir.join("attach");
            let path = dir.join(format!("{}-{i}.{}", std::process::id(), img.extension()));
            std::fs::create_dir_all(&dir)
                .and_then(|()| std::fs::write(&path, bytes))
                .map_err(|e| LlmFailure::new(FailureCode::Transport, format!("{}: {e}", path.display())))?;
            args.extend(["--file".into(), path.display().to_string()]);
        }
        let mut child = self
            .command(system)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                LlmFailure::new(FailureCode::Transport, format!("cannot run `{}`: {e}", self.compat.command))
            })?;

        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin.write_all(prompt.as_bytes()).await.map_err(|e| LlmFailure::new(FailureCode::Transport, e.to_string()))?;
        drop(stdin);
        let mut stderr = child.stderr.take().expect("piped stderr");
        let err_task = tokio::spawn(async move {
            let mut s = String::new();
            let _ = stderr.read_to_string(&mut s).await;
            s
        });

        let mut filter = Filter::default();
        let mut text = String::new();
        let mut thinking = String::new();
        let mut usage = Usage::default();
        let mut session_id: Option<String> = None;
        let mut error: Option<LlmFailure> = None;
        let names: std::collections::HashSet<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        let mut native: Vec<ToolCall> = Vec::new();
        // 응답 메시지별로 step_finish(토큰)를 받았는지
        let mut unfinished: Vec<String> = Vec::new();
        let mut lines = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
        while let Some(line) = crate::claude_cli::next_line_idle(&mut lines, self.timeout, "opencode").await? {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            if let Some(sid) = v["sessionID"].as_str() {
                session_id = Some(sid.to_string());
            }
            if let Some(mid) = v["part"]["messageID"].as_str()
                && !unfinished.iter().any(|m| m == mid)
                && v["type"] != "step_finish"
            {
                unfinished.push(mid.to_string());
            }
            match v["type"].as_str() {
                Some("text") => {
                    let t = v.pointer("/part/text").and_then(Value::as_str).unwrap_or_default();
                    text.push_str(t);
                    let out = filter.push(t);
                    if !out.is_empty() {
                        sink(StreamEvent::Text(out));
                    }
                }
                Some("reasoning") => {
                    let t = v.pointer("/part/text").and_then(Value::as_str).unwrap_or_default();
                    if !t.is_empty() {
                        thinking.push_str(t);
                        sink(StreamEvent::Reasoning(t.to_string()));
                    }
                }
                Some("tool_use") => {
                    if let Some(call) = native_call(&v["part"], &names) {
                        native.push(call);
                    }
                }
                Some("step_finish") => {
                    add_tokens(&mut usage, &v["part"]["tokens"]);
                    usage.add_cost(v["part"]["cost"].as_f64().filter(|c| *c > 0.0));
                    let mid = v["part"]["messageID"].as_str().unwrap_or_default();
                    unfinished.retain(|m| m != mid);
                    // xita 도구를 네이티브로 불렀다: opencode 가 거절 결과로 다음 step 을 돌기 전에 멈춘다
                    if !native.is_empty() {
                        let _ = child.start_kill();
                        break;
                    }
                }
                Some("error") => error = Some(classify(&v["error"])),
                _ => {}
            }
        }
        let status = child.wait().await.map_err(|e| LlmFailure::new(FailureCode::Transport, e.to_string()))?;
        let stderr = err_task.await.unwrap_or_default();
        if let Some(f) = error {
            return Err(f);
        }
        if native.is_empty()
            && !unfinished.is_empty()
            && let Some(sid) = &session_id
        {
            let u = self.exported_usage(system, sid, &unfinished).await;
            usage.input_tokens += u.input_tokens;
            usage.output_tokens += u.output_tokens;
            usage.cache_read_tokens += u.cache_read_tokens;
            usage.cache_write_tokens += u.cache_write_tokens;
            usage.add_cost(u.cost_usd);
        }
        let rest = filter.flush();
        if !rest.is_empty() {
            sink(StreamEvent::Text(rest));
        }
        let (clean, mut tool_calls) = extract_tool_calls(&text);
        if !native.is_empty() {
            tool_calls.splice(0..0, native);
        }
        if clean.trim().is_empty() && tool_calls.is_empty() {
            let why = if stderr.trim().is_empty() { format!("opencode exited with {status}") } else { stderr };
            return Err(LlmFailure::new(
                FailureCode::EmptyResponse,
                format!(
                    "opencode returned no text and no tool calls: {}",
                    why.trim().chars().take(400).collect::<String>()
                ),
            ));
        }
        let reasoning =
            (!thinking.is_empty()).then(|| Reasoning { text: thinking, source: self.source(), opaque: None });
        let finish_reason = Some(if tool_calls.is_empty() { "stop".into() } else { "tool_calls".into() });
        let c = Completion {
            text: clean.trim().to_string(),
            tool_calls,
            reasoning,
            usage,
            finish_reason,
            effort_sent: None,
            rate_limits: Vec::new(),
        };
        Ok((c, session_id))
    }
}

/// 네이티브 `tool_use` 중 xita 도구 이름인 것
fn native_call(part: &Value, names: &std::collections::HashSet<&str>) -> Option<ToolCall> {
    let name = part["tool"].as_str().filter(|n| names.contains(n))?;
    let id = part["callID"].as_str().or_else(|| part["id"].as_str()).unwrap_or("oc_call").to_string();
    let input = &part["state"]["input"];
    let arguments = if input.is_null() { "{}".to_string() } else { input.to_string() };
    Some(ToolCall { id, name: name.to_string(), arguments })
}

/// opencode `step_finish.part.tokens`: input 은 캐시 적중을 뺀 값, reasoning 은 output 과 따로 온다
fn add_tokens(u: &mut Usage, t: &Value) {
    let read = t["cache"]["read"].as_u64().unwrap_or(0);
    let write = t["cache"]["write"].as_u64().unwrap_or(0);
    u.input_tokens += t["input"].as_u64().unwrap_or(0) + read + write;
    u.output_tokens += t["output"].as_u64().unwrap_or(0) + t["reasoning"].as_u64().unwrap_or(0);
    u.cache_read_tokens += read;
    u.cache_write_tokens += write;
}

/// opencode `error` 이벤트 → 실패 분류
pub fn classify(e: &Value) -> LlmFailure {
    let kind = e["type"].as_str().unwrap_or_default();
    let message = e["message"].as_str().map(str::to_string).unwrap_or_else(|| e.to_string());
    let lower = message.to_ascii_lowercase();
    let status = e["status"].as_u64();
    // 없는 변형 = 그 effort 를 받지 않는다. 하네스가 "effort" 를 보고 한 단계 낮춘다.
    if lower.contains("variant unavailable") {
        return LlmFailure::new(FailureCode::BadRequest, format!("effort rejected: {message}"));
    }
    let code = if kind == "provider.quota" || status == Some(429) || lower.contains("limit reached") {
        FailureCode::RateLimit
    } else if matches!(status, Some(401 | 403)) || kind.contains("auth") {
        FailureCode::Auth
    } else if lower.contains("context") && (lower.contains("too long") || lower.contains("exceed")) {
        FailureCode::ContextOverflow
    } else if status.is_some_and(|s| s >= 500) {
        FailureCode::Server
    } else {
        FailureCode::BadRequest
    };
    LlmFailure::new(code, message.chars().take(500).collect::<String>())
}

impl Provider for OpencodeCli {
    fn id(&self) -> &str {
        &self.id
    }
    fn api(&self) -> &'static str {
        Self::API
    }
    fn complete<'a>(&'a self, req: &'a Request, sink: StreamSink<'a>) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
        Box::pin(async move {
            let total = self.timeout.saturating_mul(crate::claude_cli::CLI_TOTAL_FACTOR);
            match tokio::time::timeout(total, self.run(req, sink)).await {
                Ok(r) => r,
                Err(_) => Err(LlmFailure::new(FailureCode::Timeout, format!("opencode did not finish in {total:?}"))),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_use_agent_variant_and_session() {
        let p = OpencodeCli::new("opencode-free", Duration::from_secs(1));
        let mut req = Request::new("glm-5.3-flash-free", vec![]);
        req.effort = Some(Effort::High);
        let a = p.args(&req, None);
        assert!(a.windows(2).any(|w| w[0] == "--model" && w[1] == "opencode/glm-5.3-flash-free#high"));
        assert!(a.windows(2).any(|w| w[0] == "--agent" && w[1] == "xita"));
        assert!(a.iter().any(|x| x == "--standalone"), "사용자 백그라운드 서비스 설정을 섞지 않는다");
        assert!(a.windows(2).any(|w| w[0] == "--title"), "새 세션은 제목 생성을 건너뛴다");
        req.effort = Some(Effort::Off);
        let b = p.args(&req, Some("ses_1"));
        assert!(b.windows(2).any(|w| w[0] == "--model" && w[1] == "opencode/glm-5.3-flash-free"));
        assert!(b.windows(2).any(|w| w[0] == "--session" && w[1] == "ses_1"));
    }

    #[test]
    fn config_declares_gate_tools_but_never_runs_them() {
        let v: Value = serde_json::from_str(&OpencodeCli::config("SYS")).unwrap();
        let agent = &v["agent"]["xita"];
        assert!(agent["prompt"].as_str().unwrap().starts_with("SYS\n\n"));
        assert_eq!(agent["permission"]["*"], "deny");
        for t in ["bash", "read", "glob", "grep"] {
            assert_eq!(agent["permission"][t], "ask", "무료 등급 확인용으로 선언만 하고 실행은 자동 거절");
        }
    }

    #[test]
    fn native_calls_to_xita_tools_become_tool_calls() {
        let names: std::collections::HashSet<&str> = ["clock", "xita_work"].into();
        let part = json!({"type": "tool", "id": "call_1", "tool": "xita_work", "state": {"status": "error", "input": {"project": "bus"}}});
        let c = native_call(&part, &names).unwrap();
        assert_eq!(
            (c.id.as_str(), c.name.as_str(), c.arguments.as_str()),
            ("call_1", "xita_work", r#"{"project":"bus"}"#)
        );
        let builtin = json!({"type": "tool", "id": "call_2", "tool": "shell", "state": {"input": {"command": "date"}}});
        assert!(native_call(&builtin, &names).is_none(), "opencode 기본 도구는 무시");
    }

    #[test]
    fn classifies_quota_variant_and_tokens() {
        let quota = json!({"type": "provider.quota", "message": "Free usage limit reached.", "status": 429});
        assert_eq!(classify(&quota).code, FailureCode::RateLimit);
        let variant = json!({"type": "provider.no-route", "message": "Variant unavailable for opencode/x: ultra"});
        let f = classify(&variant);
        assert_eq!(f.code, FailureCode::BadRequest);
        assert!(f.message.contains("effort"), "하네스 effort 협상이 알아본다");
        let mut u = Usage::default();
        add_tokens(&mut u, &json!({"input": 374, "output": 7, "reasoning": 43, "cache": {"read": 100, "write": 0}}));
        assert_eq!((u.input_tokens, u.output_tokens, u.cache_read_tokens), (474, 50, 100));
    }
}
