//! Claude 구독(Claude Code 로그인)을 쓰는 adapter. `claude -p` 를 실행해 stream-json 출력을 읽는다.
//!
//! - Claude Code 의 내장 도구는 끈다 (`--tools ""`). xita 도구는 system prompt 에 적고, 모델이
//!   `<tool_call>{"name": .., "arguments": {..}}</tool_call>` 블록으로 부르면 커널 루프가 실행한다.
//! - 캐싱: xita 대화의 각 지점을 Claude Code 세션 id 와 짝지어 둔다 ([`SessionMap`]). 다음 요청의 앞부분이
//!   이전 요청 + 그 응답과 같으면 `--resume <id>` 로 이어서 **새 메시지만** 보낸다. Claude Code 가 대화를
//!   자기 형식으로 들고 있으니 이전 턴 전체가 prompt cache 에 걸린다. 앞부분이 다르면(압축·모델 변경·
//!   되돌림) 새 세션에 전체 대화록을 보낸다. 진실은 여전히 xita 로그이고, 짝 정보는 캐시일 뿐이다.
//! - 컨텍스트 관리 주체(결정 2026-11-20): 살아 있는 resume 체인에서는 Claude CLI 가 자기 컨텍스트를 관리한다
//!   (자체 auto-compact 포함). xita 는 로그의 진실이고, 체인이 끊기면 압축된 대화록으로 새 CLI 세션을 연다.
//!   xita 의 턴 중간 압축·실효 창 학습은 CLI 가 거절하기 전에 개입해 체인 끊김을 작게 만든다.
//!   체인이 살아 있는 한 이중 재전송은 없다 (짝은 파일로 영속 — 데몬 재시작 후에도 delta 만).
//! - 구독 로그인을 쓰도록 자식 프로세스 환경에서 `ANTHROPIC_API_KEY`·`ANTHROPIC_AUTH_TOKEN` 을 뺀다.
//!   `--bare` 는 OAuth 를 읽지 않으므로 쓰지 않는다.
//!
//! ## Model Experience
//! - What the model sees: Claude Code 기본 system prompt 대신 xita system 메시지 + 도구 규약, 그리고
//!   `<transcript>` 로 감싼 대화록 (첫 질문만 있으면 질문 그대로). `--setting-sources local` + `--system-prompt` 라
//!   사용자 CLAUDE.md·hook·MCP 는 붙지 않는다 (Claude Code 2.1.304 에서 입력 토큰으로 확인).
//! - Token effect: 도구 규약 + 도구 스키마만큼. 추론은 다시 보내지 않는다.
//! - KV Cache effect: Claude Code 가 system prompt 를 1시간 캐시한다 (최소 캐시 길이보다 짧으면 0). 대화록은 한
//!   블록이라 대화 부분은 블록 경계에 걸릴 때만 캐시가 맞는다.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::anthropic::Accumulator;
use crate::{
    BoxFuture, Completion, Effort, FailureCode, Image, LlmFailure, Message, Provider, Reasoning, Request, Role,
    StreamEvent, StreamSink, ToolCall, Usage,
};

const TAG_OPEN: &str = "<tool_call>";
const TAG_CLOSE: &str = "</tool_call>";

#[derive(Debug, Clone)]
pub struct ClaudeCliCompat {
    /// 실행 파일 (기본 `claude`)
    pub command: String,
    /// 작업 폴더. 프로젝트 CLAUDE.md·설정이 섞이지 않게 빈 폴더를 쓴다.
    pub cwd: Option<PathBuf>,
    /// 덧붙일 인자
    pub extra_args: Vec<String>,
    /// 대화 지점 ↔ Claude Code 세션 짝을 저장할 파일 (없으면 메모리에만)
    pub sessions_path: Option<PathBuf>,
}

impl Default for ClaudeCliCompat {
    fn default() -> Self {
        Self { command: "claude".into(), cwd: None, extra_args: vec![], sessions_path: None }
    }
}

#[derive(Clone)]
pub struct ClaudeCli {
    pub id: String,
    pub timeout: Duration,
    pub compat: ClaudeCliCompat,
    sessions: std::sync::Arc<SessionMap>,
}

impl ClaudeCli {
    pub const API: &'static str = "claude-cli";

    pub fn new(id: impl Into<String>, timeout: Duration) -> Self {
        Self { id: id.into(), timeout, compat: ClaudeCliCompat::default(), sessions: Default::default() }
    }

    pub fn with_compat(mut self, compat: ClaudeCliCompat) -> Self {
        self.sessions = std::sync::Arc::new(SessionMap::load(compat.sessions_path.clone()));
        self.compat = compat;
        self
    }

    pub fn args(&self, req: &Request, system: &str, resume: Option<&str>) -> Vec<String> {
        let mut a: Vec<String> = [
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--tools",
            "",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--setting-sources",
            "local",
            "--model",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        a.push(req.model.clone());
        a.push("--system-prompt".into());
        a.push(system.to_string());
        // Claude Code 는 추론을 끌 수 없다: none 은 플래그 생략 (모델 기본값)
        if let Some(e) = req.effort.filter(|e| *e != Effort::Off) {
            a.push("--effort".into());
            a.push(e.as_str().into());
        }
        if let Some(id) = resume {
            a.push("--resume".into());
            a.push(id.to_string());
        }
        a.extend(self.compat.extra_args.iter().cloned());
        a
    }

    async fn run(&self, req: &Request, sink: StreamSink<'_>) -> Result<Completion, LlmFailure> {
        let (system, full) = render(req);
        let convo: Vec<&Message> = req.messages.iter().filter(|m| m.role != Role::System).collect();
        let hashes = prefix_hashes(&req.model, &system, &convo);
        if let Some((k, sid)) = self.sessions.find(&hashes, &convo) {
            let delta = render_delta(&convo[k..]);
            match self.exec(req, &system, &delta, &images_of(&convo[k..]), Some(&sid), sink).await {
                Ok((c, new_sid)) => return Ok(self.remember(c, new_sid, &hashes)),
                // 세션 파일이 없어졌으면 짝을 지우고 전체 대화록으로 다시
                Err(f) if is_missing_session(&f) => self.sessions.forget(hashes[k]),
                Err(f) => return Err(f),
            }
        }
        let (c, sid) = self.exec(req, &system, &full, &images_of(&convo), None, sink).await?;
        Ok(self.remember(c, sid, &hashes))
    }

    /// 응답까지 포함한 대화 지점을 세션 id 와 짝짓는다 (커널이 기록할 assistant 메시지와 같은 값으로 해시).
    fn remember(&self, c: Completion, session_id: Option<String>, hashes: &[u64]) -> Completion {
        if let Some(sid) = session_id {
            let reply = Message::assistant(c.text.clone(), c.tool_calls.clone());
            let next = extend_hash(*hashes.last().expect("seed hash"), &reply);
            self.sessions.insert(next, sid);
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
        let cwd = self.compat.cwd.clone().unwrap_or_else(|| std::env::temp_dir().join("xita-claude-cli"));
        let mut args = self.args(req, system, resume);
        // 그림이 있으면 stdin 을 stream-json 사용자 메시지 하나로 보낸다 (글 + image 블록)
        let input = if images.is_empty() {
            prompt.to_string()
        } else {
            args.extend(["--input-format".into(), "stream-json".into()]);
            let mut content = vec![json!({"type": "text", "text": prompt})];
            content.extend(images.iter().map(
                |i| json!({"type": "image", "source": {"type": "base64", "media_type": i.media_type, "data": i.data}}),
            ));
            format!("{}\n", json!({"type": "user", "message": {"role": "user", "content": content}}))
        };
        std::fs::create_dir_all(&cwd)
            .map_err(|e| LlmFailure::new(FailureCode::Transport, format!("{}: {e}", cwd.display())))?;
        let mut child = crate::cli_command(&self.compat.command)
            .args(args)
            .current_dir(&cwd)
            // 구독 로그인을 쓰게 한다 (키가 있으면 Claude Code 가 API 키로 과금한다)
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("ANTHROPIC_AUTH_TOKEN")
            // xita 는 Claude Code 세션이 아니다 (중첩 실행 방지 표시 제거)
            .env_remove("CLAUDECODE")
            .env_remove("CLAUDE_CODE_ENTRYPOINT")
            /* 대화 글의 파일 언급을 첨부로 풀지 않는다 (2026-12-26)
             * 변경 전 정책: 대화록에 골뱅이로 시작하는 파일 경로가 있으면 Claude Code 가 그 파일을 스스로 읽어 요청에 붙였다. 도구 결과로
             *   읽은 코드나 명령 예시에 적힌 경로도 마찬가지라, 비밀값 가림을 거치지 않은 파일 원문이 모델로 갔다.
             * 변경 후 정책: 파일 언급을 풀지 않게 끈다. 파일은 xita 의 도구로만 읽는다(가림을 거친다). 그림은 따로 보내므로 그대로다.
             * 변경 이유: 글에 적힌 경로일 뿐인데 비밀 파일 내용이 밖으로 나갈 수 있었다.
             * 영향 범위: claude-cli provider 의 모든 요청. */
            .env("CLAUDE_CODE_DISABLE_FILE_MENTIONS", "1")
            /* provider 자식의 원격 telemetry 차단 (2026-01-02)
             * 변경 전 정책: xita 의 claude-cli provider 는 자식 환경에 telemetry 설정을 두지 않아 Claude Code 기본값
             *   (usage metrics on, error reports on, 기능 플래그 조회)이 그대로 적용됐다.
             * 변경 후 정책: metrics·error reports·설문·비필수 트래픽을 모두 끈 환경에서 띄운다. `--setting-sources local`
             *   로 사용자 settings.json 을 읽지 않으므로 환경변수가 유일한 차단 지점이다.
             * 변경 이유: xita 대화의 진실은 로컬 세션 로그이고, 모델 제공사로 나가는 운영 telemetry 는 제품 동작에 필요 없다.
             * 영향 범위: claude-cli provider 의 모든 요청. Claude Code 기능 플래그·Remote Control 은 쓰지 않는다. */
            .env("DISABLE_TELEMETRY", "1")
            .env("DISABLE_ERROR_REPORTING", "1")
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .env("CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                LlmFailure::new(FailureCode::Transport, format!("cannot run `{}`: {e}", self.compat.command))
            })?;

        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin.write_all(input.as_bytes()).await.map_err(|e| LlmFailure::new(FailureCode::Transport, e.to_string()))?;
        drop(stdin);
        let mut stderr = child.stderr.take().expect("piped stderr");
        let err_task = tokio::spawn(async move {
            let mut s = String::new();
            let _ = stderr.read_to_string(&mut s).await;
            s
        });

        let filter = Mutex::new(Filter::default());
        let filtered = |e: StreamEvent| match e {
            StreamEvent::Text(t) => {
                let out = filter.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(&t);
                if !out.is_empty() {
                    sink(StreamEvent::Text(out));
                }
            }
            other => sink(other),
        };
        let mut acc = Accumulator::default();
        let mut final_text: Option<String> = None;
        let mut message_text = String::new();
        let mut result: Option<Value> = None;
        let mut lines = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
        while let Some(line) = next_line_idle(&mut lines, self.timeout, "claude").await? {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            match v["type"].as_str() {
                Some("stream_event") => {
                    acc.apply(&v["event"], &filtered)?;
                }
                Some("assistant") => {
                    if let Some(blocks) = v.pointer("/message/content").and_then(Value::as_array) {
                        for b in blocks.iter().filter(|b| b["type"] == "text") {
                            message_text.push_str(b["text"].as_str().unwrap_or_default());
                        }
                    }
                }
                Some("result") => {
                    final_text = v["result"].as_str().map(str::to_string);
                    result = Some(v);
                }
                _ => {}
            }
        }
        let status = child.wait().await.map_err(|e| LlmFailure::new(FailureCode::Transport, e.to_string()))?;
        let stderr = err_task.await.unwrap_or_default();

        let Some(result) = result else {
            let msg = if stderr.trim().is_empty() {
                format!("claude exited with {status}")
            } else {
                stderr.trim().to_string()
            };
            return Err(classify_cli_error(&msg));
        };
        if result["is_error"].as_bool() == Some(true) {
            let msg = result["result"].as_str().map(str::to_string).unwrap_or_else(|| result.to_string());
            return Err(classify_cli_error(&msg));
        }

        // 남은 안전 텍스트를 마저 흘려보낸다
        let rest = filter.lock().unwrap_or_else(std::sync::PoisonError::into_inner).flush();
        if !rest.is_empty() {
            sink(StreamEvent::Text(rest));
        }

        let streamed = acc.text();
        let text = if !streamed.is_empty() {
            streamed
        } else if !message_text.is_empty() {
            message_text
        } else {
            final_text.unwrap_or_default()
        };
        let (clean, tool_calls) = extract_tool_calls(&text);
        if clean.trim().is_empty() && tool_calls.is_empty() {
            return Err(LlmFailure::new(FailureCode::EmptyResponse, "claude returned no text and no tool calls"));
        }
        let usage = result_usage(&result).unwrap_or_else(|| acc.usage().clone());
        let thinking = acc.thinking();
        let reasoning =
            (!thinking.is_empty()).then(|| Reasoning { text: thinking, source: self.source(), opaque: None });
        let finish_reason = Some(if tool_calls.is_empty() { "stop".into() } else { "tool_calls".into() });
        let session_id = result["session_id"].as_str().map(str::to_string);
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

pub(crate) fn is_missing_session(f: &LlmFailure) -> bool {
    let m = f.message.to_ascii_lowercase();
    m.contains("no conversation found") || (m.contains("session") && m.contains("not found"))
}

/// 이어 보낼 새 메시지 (사용자 입력·도구 결과)
pub(crate) fn render_delta(msgs: &[&Message]) -> String {
    let mut parts = Vec::new();
    for m in msgs {
        match m.role {
            Role::Tool => parts.push(format!(
                "<tool_result id=\"{}\">\n{}\n</tool_result>",
                m.tool_call_id.clone().unwrap_or_default(),
                m.content
            )),
            _ => parts.push(format!("{}{}", m.content, image_note(m))),
        }
    }
    parts.join("\n\n")
}

/// 대화록 글에 그림 자리를 적는다 (그림은 따로 붙는다)
pub(crate) fn image_note(m: &Message) -> String {
    match m.images.len() {
        0 => String::new(),
        1 => "\n[1 image attached]".into(),
        n => format!("\n[{n} images attached]"),
    }
}

/// 보낼 메시지들의 그림 (순서대로)
pub(crate) fn images_of(msgs: &[&Message]) -> Vec<Image> {
    msgs.iter().flat_map(|m| m.images.iter().cloned()).collect()
}

pub(crate) const FNV_SEED: u64 = 0xcbf2_9ce4_8422_2325;

pub(crate) fn fnv(mut h: u64, bytes: &[u8]) -> u64 {
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

pub(crate) fn extend_hash(h: u64, m: &Message) -> u64 {
    // 추론은 빼고, 커널이 기록하는 값(역할·내용·도구 호출·도구 결과 id)만
    let calls: Vec<Value> = m.tool_calls.iter().map(|c| json!([c.id, c.name, c.arguments])).collect();
    let canon = json!([m.role, m.content, calls, m.tool_call_id]).to_string();
    fnv(fnv(h, canon.as_bytes()), b"\x1e")
}

/// hashes[k] = (모델, system, 앞 k 개 메시지) 의 해시. hashes[0] 은 메시지 없는 상태.
pub(crate) fn prefix_hashes(model: &str, system: &str, convo: &[&Message]) -> Vec<u64> {
    let mut h = fnv(fnv(FNV_SEED, model.as_bytes()), system.as_bytes());
    let mut out = vec![h];
    for m in convo {
        h = extend_hash(h, m);
        out.push(h);
    }
    out
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Pair {
    session: String,
    ts: u64,
}

/// 대화 지점 해시 ↔ Claude Code 세션 id. 오래된 것부터 지워 300개까지만 둔다.
#[derive(Default)]
pub struct SessionMap {
    path: Option<PathBuf>,
    map: Mutex<std::collections::BTreeMap<String, Pair>>,
}

impl SessionMap {
    const CAP: usize = 300;

    pub(crate) fn load(path: Option<PathBuf>) -> Self {
        let map = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self { path, map: Mutex::new(map) }
    }

    /// 가장 긴 일치 지점. 그 뒤가 전부 새 입력(사용자·도구 결과)이어야 이어 붙일 수 있다.
    pub(crate) fn find(&self, hashes: &[u64], convo: &[&Message]) -> Option<(usize, String)> {
        let mut map = self.map.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // 다른 프로세스(다른 세션·턴 워커)가 넣은 짝도 보이게 디스크 최신본을 읽는다
        if let Some(disk) = self.read_disk() {
            *map = disk;
        }
        (1..convo.len()).rev().find_map(|k| {
            let pair = map.get(&format!("{:016x}", hashes[k]))?;
            convo[k..].iter().all(|m| m.role != Role::Assistant).then(|| (k, pair.session.clone()))
        })
    }

    pub(crate) fn insert(&self, hash: u64, session: String) {
        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        self.update(|map| {
            map.insert(format!("{hash:016x}"), Pair { session, ts });
            while map.len() > Self::CAP {
                let oldest = map.iter().min_by_key(|(_, p)| p.ts).map(|(k, _)| k.clone()).expect("non-empty");
                map.remove(&oldest);
            }
        });
    }

    pub(crate) fn forget(&self, hash: u64) {
        self.update(|map| {
            map.remove(&format!("{hash:016x}"));
        });
    }

    /// 짝을 모두 지운다 (상대 세션 저장소가 사라졌을 때)
    pub(crate) fn clear(&self) {
        self.update(std::collections::BTreeMap::clear);
    }

    fn read_disk(&self) -> Option<std::collections::BTreeMap<String, Pair>> {
        let text = std::fs::read_to_string(self.path.as_ref()?).ok()?;
        serde_json::from_str(&text).ok()
    }

    /* 짝 파일은 여러 프로세스가 함께 쓴다 — 디스크 최신본 위에 고친다 (정책 변경, 2026-12-09)
     * 변경 전 정책: 프로세스마다 시작할 때 파일을 메모리로 읽고, 짝을 넣을 때마다 자기 메모리 전체로 파일을 덮어썼다.
     *   같은 provider 를 쓰는 다른 세션·턴 워커·서브에이전트가 넣은 짝이 서로 지워져, 새 사용자 턴(다른 프로세스)이
     *   직전 턴 끝 짝을 못 찾고 새 CLI 세션에 대화 전체를 다시 보냈다 — 캐시가 system 까지만 맞고 턴마다
     *   20만 토큰 넘게 새로 썼다 (세션 1a255f12929 실측: 턴 끝 짝이 파일에 하나도 없음).
     * 변경 후 정책: 넣기·지우기·비우기는 잠금 파일(`<짝 파일>.lock`) 을 잡은 채 디스크 최신본을 읽어 그 위에 반영하고,
     *   임시 파일 → rename 으로 원자적으로 저장한다. 찾기도 디스크 최신본을 본다. 파일이 없거나 깨졌으면 메모리 값을 쓴다.
     * 변경 이유: 새 턴마다 resume 체인이 끊겨 캐시 적중률이 떨어졌다 (사용자 2026-12-09).
     * 영향 범위: SessionMap 을 쓰는 claude-cli·agy-cli·opencode-cli provider 의 짝 저장·조회. 파일 형식은 그대로. */
    fn update(&self, f: impl FnOnce(&mut std::collections::BTreeMap<String, Pair>)) {
        let mut map = self.map.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(p) = &self.path else {
            f(&mut map);
            return;
        };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let lock_path = p.with_extension("lock");
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock_path).ok();
        if let Some(l) = &lock {
            let _ = l.lock();
        }
        if let Some(disk) = self.read_disk() {
            *map = disk;
        }
        f(&mut map);
        if let Ok(text) = serde_json::to_string(&*map) {
            let tmp = p.with_extension(format!("tmp{}", std::process::id()));
            if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, p).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
        if let Some(l) = &lock {
            let _ = l.unlock();
        }
    }
}

/* CLI provider 시간 제한
 * 변경 전 정책: `claude -p`·`opencode run` 요청 하나에 전체 시간 제한(`timeout_secs`, 기본 600초)을 걸었다.
 *   큰 컨텍스트·높은 effort 에서는 출력이 계속 나오는 중에도 600초가 넘으면 "claude did not finish in 600s" 로 끊겼다.
 * 변경 후 정책: `timeout_secs` 는 출력 없이 멈춘 시간(idle)이다. 줄이 하나라도 오면 다시 잰다.
 *   전체 상한은 그 6배 (기본 1시간) — 출력은 오는데 끝나지 않는 경우만 막는다.
 * 변경 이유: 정상적으로 생각·답하는 긴 요청이 자꾸 끊겼다 (소유자 2026-11-04).
 * 영향 범위: claude-cli·opencode-cli provider. HTTP provider 의 시간 제한은 그대로.
 */
pub(crate) const CLI_TOTAL_FACTOR: u32 = 6;

/// 다음 줄 (idle 동안 아무것도 안 오면 Timeout)
pub(crate) async fn next_line_idle<R: tokio::io::AsyncBufRead + Unpin>(
    lines: &mut tokio::io::Lines<R>,
    idle: Duration,
    who: &str,
) -> Result<Option<String>, LlmFailure> {
    match tokio::time::timeout(idle, lines.next_line()).await {
        Ok(r) => r.map_err(|e| LlmFailure::new(FailureCode::Transport, e.to_string())),
        Err(_) => Err(LlmFailure::new(FailureCode::Timeout, format!("{who} produced no output for {idle:?}"))),
    }
}

impl Provider for ClaudeCli {
    fn id(&self) -> &str {
        &self.id
    }
    fn api(&self) -> &'static str {
        Self::API
    }
    fn complete<'a>(&'a self, req: &'a Request, sink: StreamSink<'a>) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
        Box::pin(async move {
            let total = self.timeout.saturating_mul(CLI_TOTAL_FACTOR);
            match tokio::time::timeout(total, self.run(req, sink)).await {
                Ok(r) => r,
                Err(_) => Err(LlmFailure::new(FailureCode::Timeout, format!("claude did not finish in {total:?}"))),
            }
        })
    }
}

/// system prompt 와 stdin 으로 보낼 대화록.
pub fn render(req: &Request) -> (String, String) {
    let mut system: Vec<String> =
        req.messages.iter().filter(|m| m.role == Role::System).map(|m| m.content.clone()).collect();
    if !req.tools.is_empty() {
        system.push(protocol(req));
    }
    let convo: Vec<&Message> = req.messages.iter().filter(|m| m.role != Role::System).collect();
    if let [only] = convo.as_slice()
        && only.role == Role::User
    {
        return (system.join("\n\n"), format!("{}{}", only.content, image_note(only)));
    }
    let mut t = String::from("<transcript>\n");
    for m in &convo {
        match m.role {
            Role::User => t.push_str(&format!("<user>\n{}{}\n</user>\n", m.content, image_note(m))),
            Role::Assistant => {
                t.push_str("<assistant>\n");
                if !m.content.is_empty() {
                    t.push_str(&m.content);
                    t.push('\n');
                }
                for c in &m.tool_calls {
                    let args: Value = serde_json::from_str(&c.arguments).unwrap_or(Value::String(c.arguments.clone()));
                    t.push_str(&format!("{TAG_OPEN}{}{TAG_CLOSE}\n", json!({"name": c.name, "arguments": args})));
                }
                t.push_str("</assistant>\n");
            }
            Role::Tool => {
                let id = m.tool_call_id.clone().unwrap_or_default();
                t.push_str(&format!("<tool_result id=\"{id}\">\n{}\n</tool_result>\n", m.content));
            }
            Role::System => {}
        }
    }
    t.push_str(
        "</transcript>\n\nContinue as the assistant: answer the latest user message, or call tools if you need them.",
    );
    (system.join("\n\n"), t)
}

fn protocol(req: &Request) -> String {
    let tools: Vec<String> = req
        .tools
        .iter()
        .map(|t| json!({"name": t.name, "description": t.description, "parameters": t.parameters}).to_string())
        .collect();
    format!(
        "## Tools\nYou can call the tools below. To call tools, put one block per call at the very end of your reply, \
exactly in this form, and write nothing after the blocks:\n{TAG_OPEN}{{\"name\": \"TOOL_NAME\", \"arguments\": {{...}}}}{TAG_CLOSE}\n\
You may call several tools at once. Their results come back in the next message inside <tool_result> tags. \
Never write <tool_result> yourself and never guess a result. If no tool is needed, just answer.\n\nAvailable tools:\n{}",
        tools.join("\n")
    )
}

/// 대화록 문자열에서 도구 호출 블록을 뽑고 나머지 텍스트를 돌려준다.
pub fn extract_tool_calls(text: &str) -> (String, Vec<ToolCall>) {
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let mut clean = String::new();
    let mut calls = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(TAG_OPEN) {
        clean.push_str(&rest[..start]);
        let after = &rest[start + TAG_OPEN.len()..];
        let (body, next) = match after.find(TAG_CLOSE) {
            Some(end) => (&after[..end], &after[end + TAG_CLOSE.len()..]),
            None => (after, ""),
        };
        let id = format!("cc_{stamp:x}_{}", calls.len());
        let call = match serde_json::from_str::<Value>(body.trim()) {
            Ok(v) if v["name"].is_string() => ToolCall {
                id,
                name: v["name"].as_str().unwrap_or_default().to_string(),
                arguments: match &v["arguments"] {
                    Value::Null => "{}".into(),
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                },
            },
            // 형식이 깨진 호출도 버리지 않고 오류 결과로 돌려 모델이 고치게 한다
            _ => ToolCall { id, name: "invalid_tool_call".into(), arguments: body.trim().to_string() },
        };
        calls.push(call);
        rest = next;
    }
    clean.push_str(rest);
    if let Some((before, native)) = native_calls(&clean, stamp, calls.len()) {
        calls.extend(native);
        clean = before;
    }
    (clean, calls)
}

/// 도구 호출 표시를 찾는 표식 (약속한 `<tool_call>` + 모델이 버릇처럼 쓰는 네이티브 `<invoke>` 형식)
const MARKERS: &[&str] = &[TAG_OPEN, "<function_calls", "<invoke", ":function_calls", ":invoke"];

/*
 * 변경 전 정책: 약속한 `<tool_call>{json}</tool_call>` 만 도구 호출로 읽었다.
 * 변경 후 정책: 모델이 Anthropic 네이티브 형식(`<function_calls><invoke name="X"><parameter name="k">v</parameter></invoke>`,
 *   태그 앞 이름공간 접두어 포함)으로 부르면 그것도 도구 호출로 읽는다. 값은 JSON 이면 JSON, 아니면 글. 그 뒤 글은 버린다.
 * 변경 이유: claude-sub(Haiku 실측)가 가끔 네이티브 형식으로 불러 호출이 글로 끝나고 아무 일도 일어나지 않았다.
 * 영향 범위: claude-cli·opencode-cli adapter 의 응답 해석과 화면 스트림 (네이티브 표시부터는 화면에 흘리지 않는다).
 */
fn native_calls(text: &str, stamp: u128, start: usize) -> Option<(String, Vec<ToolCall>)> {
    let first = find_tag(text, "invoke")?;
    // `<function_calls>` 로 감쌌으면 그 앞까지가 글이다
    let cut = find_tag(&text[..first], "function_calls").unwrap_or(first);
    let mut calls = Vec::new();
    let mut rest = &text[first..];
    while let Some(at) = find_tag(rest, "invoke") {
        let block = &rest[at..];
        let name = attr_name(block)?;
        let end = block.find("invoke>").map_or(block.len(), |e| e + "invoke>".len());
        let body = &block[..end];
        let mut args = serde_json::Map::new();
        let mut p = body;
        while let Some(pa) = find_tag(p, "parameter") {
            let tag = &p[pa..];
            let Some(key) = attr_name(tag) else { break };
            let open_end = tag.find('>').map_or(tag.len(), |i| i + 1);
            let value_end = tag[open_end..].find("parameter>").and_then(|i| tag[..open_end + i].rfind("</"));
            let raw = value_end.map_or(&tag[open_end..], |e| &tag[open_end..e]);
            let v = serde_json::from_str::<Value>(raw.trim())
                .ok()
                .filter(|v| !v.is_string())
                .unwrap_or_else(|| Value::String(raw.trim_matches('\n').to_string()));
            args.insert(key, v);
            p = &tag[open_end..];
            p = p.find("parameter>").map_or("", |i| &p[i + "parameter>".len()..]);
        }
        calls.push(ToolCall {
            id: format!("cc_{stamp:x}_{}", start + calls.len()),
            name,
            arguments: Value::Object(args).to_string(),
        });
        rest = &block[end..];
    }
    (!calls.is_empty()).then(|| (text[..cut].to_string(), calls))
}

/// `<tag` 또는 `<prefix:tag` 가 시작하는 위치
fn find_tag(text: &str, tag: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(i) = text[from..].find('<').map(|i| from + i) {
        let after = &text[i + 1..];
        let name_end = after.find(|c: char| c.is_whitespace() || c == '>').unwrap_or(after.len());
        let name = &after[..name_end];
        if !name.starts_with('/') && (name == tag || name.rsplit(':').next() == Some(tag)) {
            return Some(i);
        }
        from = i + 1;
    }
    None
}

/// 태그 안 `name="…"`
fn attr_name(tag: &str) -> Option<String> {
    let head = &tag[..tag.find('>')?];
    let at = head.find("name=\"")? + 6;
    Some(head[at..].split('"').next()?.to_string())
}

fn result_usage(result: &Value) -> Option<Usage> {
    let u = result.get("usage").filter(|u| u.is_object())?;
    let read = u["cache_read_input_tokens"].as_u64().unwrap_or(0);
    let write = u["cache_creation_input_tokens"].as_u64().unwrap_or(0);
    Some(Usage {
        input_tokens: u["input_tokens"].as_u64().unwrap_or(0) + read + write,
        output_tokens: u["output_tokens"].as_u64().unwrap_or(0),
        cache_read_tokens: read,
        cache_write_tokens: write,
        cost_usd: result["total_cost_usd"].as_f64(),
    })
}

/* CLI 오류 분류 (변경)
 * 변경 전 정책: rate limit·usage limit·limit reached 문구만 RateLimit 으로 분류해, 실제 CLI 가 내는
 *   "You've hit your 5-hour limit" 같은 구독 한도 문구가 Transport(일시 오류)로 오분류되어 3회 재시도 후 실패했다.
 * 변경 후 정책: "hit your ... limit"·"5-hour limit"·"weekly limit" 도 RateLimit 으로 분류한다.
 *   그 밖의 인증·컨텍스트·과부하·BadRequest·Transport 분류는 유지한다.
 * 변경 이유: 구독 한도 초과 시 불필요한 재시도를 막고 한도 오류로 정확히 처리하기 위함.
 * 영향 범위: claude-cli·opencode-cli 오류 분류 및 재시도·대체 모델 동작. */
pub(crate) fn classify_cli_error(msg: &str) -> LlmFailure {
    let lower = msg.to_ascii_lowercase();
    let code = if lower.contains("rate limit")
        || lower.contains("usage limit")
        || lower.contains("limit reached")
        || (lower.contains("hit your") && lower.contains("limit"))
        || lower.contains("5-hour limit")
        || lower.contains("weekly limit")
    {
        FailureCode::RateLimit
    } else if lower.contains("login") || lower.contains("auth") || lower.contains("401") {
        FailureCode::Auth
    } else if lower.contains("prompt is too long") || lower.contains("context") && lower.contains("too long") {
        FailureCode::ContextOverflow
    } else if lower.contains("overloaded") || lower.contains("529") || lower.contains("500") {
        FailureCode::Server
    } else if [
        "invalid",
        "unknown",
        "unrecognized",
        "unsupported",
        "not supported",
        "not permitted",
        "extra inputs",
        "bad request",
        "400",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        FailureCode::BadRequest
    } else {
        FailureCode::Transport
    };
    LlmFailure::new(code, msg.chars().take(500).collect::<String>())
}

/// 스트리밍 중 `<tool_call>` 이후는 화면에 내보내지 않는다.
#[derive(Default)]
pub(crate) struct Filter {
    buf: String,
    stopped: bool,
}

impl Filter {
    pub(crate) fn push(&mut self, delta: &str) -> String {
        if self.stopped {
            return String::new();
        }
        self.buf.push_str(delta);
        if let Some(i) = MARKERS.iter().filter_map(|m| self.buf.find(m)).min() {
            // `:invoke` 처럼 접두어가 붙은 표시는 그 태그의 `<` 부터 숨긴다
            let i = self.buf[..i + 1].rfind('<').unwrap_or(i);
            let out = self.buf[..i].to_string();
            self.buf.clear();
            self.stopped = true;
            return out;
        }
        // 표시 앞부분일 수 있는 꼬리(또는 접두어가 붙을 수 있는 `<…`)는 남겨 둔다
        let partial =
            MARKERS.iter().filter_map(|m| (1..m.len()).rev().find(|&n| self.buf.ends_with(&m[..n]))).max().unwrap_or(0);
        let open_tag = self.buf.rfind('<').filter(|&i| !self.buf[i..].contains('>') && self.buf.len() - i < 32);
        let keep = open_tag.map_or(partial, |i| partial.max(self.buf.len() - i));
        let cut = self.buf.len() - keep;
        let out = self.buf[..cut].to_string();
        self.buf.drain(..cut);
        out
    }

    pub(crate) fn flush(&mut self) -> String {
        if self.stopped { String::new() } else { std::mem::take(&mut self.buf) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolSpec;

    /// 같은 짝 파일을 쓰는 두 프로세스가 서로의 짝을 지우지 않고, 새 턴(다른 프로세스)이 이전 턴 끝 짝을 찾는다 (2026-12-09)
    #[test]
    fn session_pairs_survive_writers_in_other_processes() {
        let dir = std::env::temp_dir().join(format!("xita-pairs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("claude-cli-x.json");
        let mine = Message::user("안녕");
        let reply = Message::assistant("네", vec![]);
        let next = Message::user("다음");
        let convo = [&mine, &reply, &next];
        let hashes = prefix_hashes("m", "S", &convo);
        // 두 프로세스가 같은 시점에 파일을 읽어 두었다
        let turn = SessionMap::load(Some(path.clone()));
        let other = SessionMap::load(Some(path.clone()));
        turn.insert(hashes[2], "sid-mine".into());
        // 다른 세션이 나중에 자기 짝을 넣어도 내 짝을 덮어쓰지 않는다
        other.insert(0xabc, "sid-other".into());
        let fresh = SessionMap::load(Some(path.clone()));
        assert_eq!(fresh.find(&hashes, &convo), Some((2, "sid-mine".to_string())), "새 턴이 이전 턴 끝 짝을 찾는다");
        // 이미 떠 있던 프로세스도 다른 쪽이 넣은 짝을 본다
        let h2 = prefix_hashes("m", "S", &[&next, &reply, &mine]);
        other.insert(h2[2], "sid-late".into());
        assert_eq!(turn.find(&h2, &[&next, &reply, &mine]), Some((2, "sid-late".to_string())));
        // 지우기도 디스크 최신본 위에서 — 남의 짝은 그대로
        turn.forget(hashes[2]);
        let after = SessionMap::load(Some(path.clone()));
        assert_eq!(after.find(&hashes, &convo), None);
        assert_eq!(after.find(&h2, &[&next, &reply, &mine]), Some((2, "sid-late".to_string())));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 대화 글에 적힌 파일 경로를 Claude Code 가 스스로 읽어 붙이지 않게 끄고 띄운다
    #[cfg(unix)]
    #[tokio::test]
    async fn file_mentions_are_never_expanded() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("xita-claude-mention-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("claude");
        let script = "#!/bin/sh\ncat >/dev/null\nprintf '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"mentions-off=%s\",\"session_id\":\"s\"}\\n' \"$CLAUDE_CODE_DISABLE_FILE_MENTIONS\"\n";
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let p = ClaudeCli::new("claude-sub", Duration::from_secs(20)).with_compat(ClaudeCliCompat {
            command: fake.display().to_string(),
            cwd: Some(dir.clone()),
            ..Default::default()
        });
        let req = Request::new("sonnet", vec![Message::system("sys"), Message::user("hi")]);
        let out = p.complete(&req, &|_| {}).await.unwrap();
        assert_eq!(out.text, "mentions-off=1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// provider 자식이 원격 telemetry 를 켜지 못하게 환경변수로 끄고 띄운다
    #[cfg(unix)]
    #[tokio::test]
    async fn provider_telemetry_is_never_sent() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("xita-claude-telemetry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("claude");
        let script = "#!/bin/sh\ncat >/dev/null\nprintf '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"telemetry-off=%s/%s/%s/%s\",\"session_id\":\"s\"}\\n' \"$DISABLE_TELEMETRY\" \"$DISABLE_ERROR_REPORTING\" \"$CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC\" \"$CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY\"\n";
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let p = ClaudeCli::new("claude-sub", Duration::from_secs(20)).with_compat(ClaudeCliCompat {
            command: fake.display().to_string(),
            cwd: Some(dir.clone()),
            ..Default::default()
        });
        let req = Request::new("sonnet", vec![Message::system("sys"), Message::user("hi")]);
        let out = p.complete(&req, &|_| {}).await.unwrap();
        assert_eq!(out.text, "telemetry-off=1/1/1/1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cli_timeout_counts_silence_not_total_time() {
        use tokio::io::AsyncBufReadExt;
        let spawn = |script: &str| {
            tokio::process::Command::new("sh")
                .args(["-c", script])
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap()
        };
        // 0.3초마다 한 줄씩 1.2초: idle 0.5초를 넘지 않으니 끝까지 읽는다 (전체 시간은 idle 보다 길다)
        let mut c = spawn("for i in 1 2 3 4; do echo x; sleep 0.3; done");
        let mut lines = BufReader::new(c.stdout.take().unwrap()).lines();
        let mut n = 0;
        while next_line_idle(&mut lines, Duration::from_millis(500), "claude").await.unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, 4);
        // 한 줄 뒤 2초 조용하면 idle 0.3초에서 끊는다
        let mut c = spawn("echo a; sleep 2; echo b");
        let mut lines = BufReader::new(c.stdout.take().unwrap()).lines();
        assert!(next_line_idle(&mut lines, Duration::from_millis(300), "claude").await.unwrap().is_some());
        let e = next_line_idle(&mut lines, Duration::from_millis(300), "claude").await.unwrap_err();
        assert!(e.to_string().contains("no output"), "{e}");
    }

    #[test]
    fn reads_native_invoke_calls() {
        let text = "파일을 만들게요.\n<function_calls>\n<invoke name=\"write_file\">\n<parameter name=\"path\">hello.txt</parameter>\n<parameter name=\"content\">hi</parameter>\n</invoke>\n<invoke name=\"read_file\"><parameter name=\"limit\">5</parameter></invoke>\n</function_calls>";
        let (clean, calls) = extract_tool_calls(text);
        assert_eq!(clean.trim(), "파일을 만들게요.");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "write_file");
        assert_eq!(
            serde_json::from_str::<Value>(&calls[0].arguments).unwrap(),
            json!({"path": "hello.txt", "content": "hi"})
        );
        assert_eq!(serde_json::from_str::<Value>(&calls[1].arguments).unwrap(), json!({"limit": 5}));
        let prefixed = "ok <x:invoke name=\"clock\"></x:invoke>";
        assert_eq!(extract_tool_calls(prefixed).1[0].name, "clock");
        let mut f = Filter::default();
        let mut out = f.push("보여 줄 글 <fun");
        out += &f.push("ction_calls><invoke name=");
        assert_eq!(out, "보여 줄 글 ");
    }

    #[test]
    fn extracts_calls_and_keeps_text() {
        let (clean, calls) = extract_tool_calls(
            "확인할게요.\n<tool_call>{\"name\": \"clock\", \"arguments\": {}}</tool_call>\n<tool_call>{\"name\":\"xita_projects\",\"arguments\":{\"query\":\"bus\"}}</tool_call>",
        );
        assert_eq!(clean.trim(), "확인할게요.");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "clock");
        assert_eq!(calls[0].arguments, "{}");
        assert_eq!(calls[1].arguments, r#"{"query":"bus"}"#);
        let (_, bad) = extract_tool_calls("<tool_call>{oops</tool_call>");
        assert_eq!(bad[0].name, "invalid_tool_call", "깨진 호출도 오류로 돌려준다");
    }

    #[test]
    fn filter_hides_tool_markup_even_when_split() {
        let mut f = Filter::default();
        let mut out = f.push("안녕 <tool");
        out += &f.push("_call>{\"name\":\"x\"}");
        out += &f.push("</tool_call>");
        out += &f.flush();
        assert_eq!(out, "안녕 ");
        let mut g = Filter::default();
        let mut o = g.push("a <to");
        o += &g.push("day> b");
        o += &g.flush();
        assert_eq!(o, "a <today> b", "태그가 아니면 그대로 내보낸다");
    }

    #[test]
    fn render_single_question_plainly_and_history_as_transcript() {
        let mut req = Request::new("sonnet", vec![Message::system("sys"), Message::user("hi")]);
        req.tools = vec![ToolSpec { name: "clock".into(), description: "time".into(), parameters: json!({}) }];
        let (system, prompt) = render(&req);
        assert!(system.starts_with("sys\n\n## Tools"));
        assert_eq!(prompt, "hi");

        let call = ToolCall { id: "c1".into(), name: "clock".into(), arguments: "{}".into() };
        req.messages.push(Message::assistant("", vec![call]));
        req.messages.push(Message::tool("c1", "12:00"));
        let (_, prompt) = render(&req);
        assert!(prompt.contains("<tool_call>{\"arguments\":{},\"name\":\"clock\"}</tool_call>"));
        assert!(prompt.contains("<tool_result id=\"c1\">\n12:00\n</tool_result>"));
    }

    /// 정체불명 CLI 오류는 BadRequest 가 아니다 — effort/thinking 단어가 있어도 일시 오류로 본다 (오기록 고착 방지)
    #[test]
    fn unknown_cli_errors_are_not_bad_request() {
        assert_eq!(classify_cli_error("Error: stream disconnected while thinking").code, FailureCode::Transport);
        assert_eq!(classify_cli_error("Error: connection reset by peer").code, FailureCode::Transport);
        assert_eq!(classify_cli_error("Invalid effort level for this model").code, FailureCode::BadRequest);
        assert_eq!(classify_cli_error("error: unknown option '--effort'").code, FailureCode::BadRequest);
        assert_eq!(classify_cli_error("Overloaded: try again later").code, FailureCode::Server);
        assert_eq!(
            classify_cli_error("You've hit your 5-hour limit · resets 7:30pm (Asia/Seoul)").code,
            FailureCode::RateLimit
        );
        assert_eq!(classify_cli_error("You've hit your weekly limit · resets Mon").code, FailureCode::RateLimit);
    }

    #[test]
    fn args_force_no_tools_and_map_effort() {
        let p = ClaudeCli::new("claude-sub", Duration::from_secs(1));
        let mut req = Request::new("claude-sonnet-5-5", vec![]);
        req.effort = Some(Effort::Max);
        let a = p.args(&req, "S", Some("sid-1"));
        // 실시간 표시: 기본 text 모드는 끝나야 한꺼번에 나온다. stream-json + --verbose 로 줄마다 받고,
        // 글자 단위 delta 는 --include-partial-messages 가 있어야 온다 (claude --help: print + stream-json 전용)
        assert_eq!(a[0], "-p");
        assert!(a.windows(2).any(|w| w[0] == "--output-format" && w[1] == "stream-json"));
        assert!(a.iter().any(|x| x == "--verbose"));
        assert!(a.iter().any(|x| x == "--include-partial-messages"));
        assert!(a.windows(2).any(|w| w[0] == "--resume" && w[1] == "sid-1"));
        let pos = a.iter().position(|x| x == "--tools").unwrap();
        assert_eq!(a[pos + 1], "");
        assert!(a.windows(2).any(|w| w[0] == "--effort" && w[1] == "max"));
        assert!(!a.iter().any(|x| x == "--bare"), "bare 는 구독 로그인을 읽지 않는다");
    }

    #[test]
    fn resumes_from_longest_matching_point_with_only_new_input() {
        let map = SessionMap::default();
        let sys = "S";
        let u1 = Message::user("q1");
        // 1턴 응답 뒤를 짝지어 둔다
        let reply =
            Message::assistant("", vec![ToolCall { id: "c1".into(), name: "clock".into(), arguments: "{}".into() }]);
        let h = prefix_hashes("m", sys, &[&u1]);
        map.insert(extend_hash(h[1], &reply), "S1".into());
        // 다음 요청: q1, reply, tool 결과
        let tool = Message::tool("c1", "12:00");
        let convo = [&u1, &reply, &tool];
        let hashes = prefix_hashes("m", sys, &convo);
        let (k, sid) = map.find(&hashes, &convo).unwrap();
        assert_eq!((k, sid.as_str()), (2, "S1"));
        assert_eq!(render_delta(&convo[k..]), "<tool_result id=\"c1\">\n12:00\n</tool_result>");
        // 모델이 바뀌면 이어 붙이지 않는다
        let other = prefix_hashes("other", sys, &convo);
        assert!(map.find(&other, &convo).is_none());
        // 응답 내용이 기록과 다르면(취소 등) 이어 붙이지 않는다
        let edited = Message::assistant("partial", vec![]);
        let convo2 = [&u1, &edited, &tool];
        assert!(map.find(&prefix_hashes("m", sys, &convo2), &convo2).is_none());
    }
}
