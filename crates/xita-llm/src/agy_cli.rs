//! Google Antigravity CLI(`agy`) 구독 로그인을 쓰는 adapter. `agy -p --output-format stream-json` 을 실행해 읽는다.
//!
//! 2026-12-05 실험(agy 1.5.25)으로 정한 방식:
//! - 시스템 내용: `agy` 는 시스템 프롬프트를 바꿀 수 없고 작업 폴더의 규칙 파일을 덧붙인다. 그래서 xita system + 도구 규약을
//!   `<state>/work/<해시>/.agents/rules/xita-NN.md` (frontmatter `trigger: always_on`, 파일당 24KB 한도라 18KB 로 나눔)로 쓰고
//!   그 폴더에서 실행한다. 프롬프트 첫 블록에 system 을 넣으면 무시된다.
//! - 도구 호출: claude-cli 와 같은 `tool_call` 텍스트 블록 규약. 모델이 그 형식 한 블록만 내고 멈추는 것을 확인했다.
//! - 내장 도구 차단: 요청마다 `--settings` 로 permissions.deny 를 건다 (command·파일 읽기/쓰기·URL·mcp 전부 `(*)`).
//!   기본 모드에서도 내장 `run_command` 가 실제로 실행되므로 필수다. 내장 `search_web` 은 deny 대상이 없어 막지 못한다 —
//!   규칙 파일에서 xita 웹 도구를 쓰라고 지시한다 (강제 아님).
//! - 이어가기: 대화 지점 해시 ↔ `conversation_id` 짝 ([`SessionMap`]). 이어지면 `--conversation <id>` 로 새 메시지만 보낸다.
//! - 프롬프트 크기: `-p` 인자는 약 120KB 까지 정상, 400KB 는 뒷부분이 잘렸다 (stdin stream-json 도 같은 한도).
//!   한도를 넘으면 ContextOverflow 로 돌려 xita 가 압축하게 한다. 그림은 보낼 길이 없어 BadRequest.
//! - 인증: 구독 로그인(터미널에서 `agy` 한 번)을 쓴다. 로그인이 없으면 agy 가 60초 기다리다 실패하고, 그 오류를 Auth 로 분류한다.
//!
//! ## Model Experience
//! - What the model sees: agy 내장 시스템 프롬프트와 도구 스키마(빈 대화에도 입력 약 13.5K 토큰) 위에 xita 규칙 파일이 덧붙고,
//!   `<transcript>` 로 감싼 대화록 또는 이어지는 새 메시지. 내장 도구는 deny 로 막혀 호출해도 오류가 돌아온다.
//! - Token effect: 내장 프롬프트 약 13.5K + 규칙 파일(system + 도구 규약). 추론은 다시 보내지 않는다.
//! - KV Cache effect: agy 가 자기 대화를 들고 있어 이어지면 cache_read 가 크다. system·모델이 바뀌면 새 대화.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

use crate::claude_cli::{
    FNV_SEED, Filter, SessionMap, classify_cli_error, extend_hash, extract_tool_calls, fnv, images_of,
    is_missing_session, next_line_idle, prefix_hashes, render, render_delta,
};
use crate::{
    BoxFuture, Completion, Effort, FailureCode, LlmFailure, Message, Provider, Request, Role, StreamEvent, StreamSink,
    Usage,
};

/*
 * 주입 위치를 규칙 파일에서 첫 프롬프트로 (정책 변경, 2026-12-05)
 * 변경 전 정책: xita system + 도구 규약을 작업 폴더 .agents/rules 안의 always_on 규칙 파일로 넣었다.
 *   규칙 합계 상한 56,000B 를 넘으면 BadRequest 로 크게 실패했다.
 * 변경 후 정책: 규칙 파일을 쓰지 않고, 새 대화를 여는 첫 호출의 `-p` 프롬프트 앞에 PREFACE + system 을 붙여 넣는다.
 *   이어가는 호출(--conversation)은 새 메시지만 보낸다 — system 은 대화 첫머리에 그대로 남는다.
 * 변경 이유: agy 의 always_on 규칙 합산 예산은 약 20,000 토큰이라 45KB 안팎에서 잘렸다(실측: 40KB 는 온전, 56KB 는 잘림),
 *   xita system + tools 는 96KB 여서 규칙으로는 못 넣는다. `-p` 인자는 150KB 까지 끝까지 전달됨을 실측했다
 *   (210KB 는 꼬리 33KB 잘림, 250KB 는 58KB 잘림).
 * 영향 범위: agy-cli provider 의 모든 턴. 첫 호출 프롬프트가 커지고, 대화 지점 해시 규약(render 기준)은 그대로다.
 */

/// `-p` 인자 전체(system 을 포함한 첫 호출 기준) 상한. 150KB 는 꼬리까지 전달됨을 실측했다
const PROMPT_MAX: usize = 150_000;

/// 막는 내장 권한 (agy 권한 문서의 action 전부)
const DENY: [&str; 8] = [
    "command(*)",
    "unsandboxed(*)",
    "write_file(*)",
    "read_file(*)",
    "read_url(*)",
    "execute_url(*)",
    "download_url(*)",
    "mcp(*)",
];

/// 규칙 파일 맨 앞에 붙이는 고정 안내
const PREFACE: &str = "# xita\n\n\
You are running inside xita, an agent harness, through the Antigravity CLI. Follow every xita rule file.\n\
The built-in Antigravity tools (run_command, view_file, write_to_file, browser_*, ...) are disabled and always fail; never use them.\n\
Use only the tools listed in the Tools section, called with the tool-call block format described there.\n\
For web research use the xita web tools listed there (web_search, web_fetch, or the aside browser tools), not the built-in search_web.\n\n";

#[derive(Debug, Clone)]
pub struct AgyCliCompat {
    /// 실행 파일 (기본 `agy`)
    pub command: String,
    /// xita 전용 상태 폴더 (작업 폴더·설정·세션 짝)
    pub state_dir: PathBuf,
    /// 덧붙일 인자
    pub extra_args: Vec<String>,
}

impl Default for AgyCliCompat {
    fn default() -> Self {
        Self { command: "agy".into(), state_dir: std::env::temp_dir().join("xita-agy-cli"), extra_args: vec![] }
    }
}

#[derive(Clone)]
pub struct AgyCli {
    pub id: String,
    pub timeout: Duration,
    pub compat: AgyCliCompat,
    sessions: Arc<SessionMap>,
    totals: Arc<UsageTotals>,
}

impl AgyCli {
    pub const API: &'static str = "agy-cli";

    pub fn new(id: impl Into<String>, timeout: Duration) -> Self {
        Self {
            id: id.into(),
            timeout,
            compat: AgyCliCompat::default(),
            sessions: Default::default(),
            totals: Default::default(),
        }
    }

    pub fn with_compat(mut self, compat: AgyCliCompat) -> Self {
        self.sessions = Arc::new(SessionMap::load(Some(compat.state_dir.join("sessions.json"))));
        self.totals = Arc::new(UsageTotals::load(compat.state_dir.join("usage-totals.json")));
        self.compat = compat;
        self
    }

    fn settings_path(&self) -> PathBuf {
        self.compat.state_dir.join("settings.json")
    }

    /// 이 system 의 작업 폴더를 만든다 (deny 설정). 같은 system 이면 같은 폴더라 agy 대화를 이어 쓴다.
    /// system 본문은 규칙 파일이 아니라 첫 호출 프롬프트로 간다 (위 정책 주석).
    fn prepare(&self, system: &str) -> Result<PathBuf, LlmFailure> {
        let dir = self
            .compat
            .state_dir
            .join("work")
            .join(format!("{:016x}", fnv(FNV_SEED, format!("{PREFACE}{system}").as_bytes())));
        let io = |p: &Path, e: std::io::Error| LlmFailure::new(FailureCode::Transport, format!("{}: {e}", p.display()));
        std::fs::create_dir_all(&dir).map_err(|e| io(&dir, e))?;
        let settings = json!({"permissions": {"deny": DENY}}).to_string();
        let sp = self.settings_path();
        write_if_changed(&sp, &settings).map_err(|e| io(&sp, e))?;
        Ok(dir)
    }

    /// 새 대화의 첫 프롬프트: xita 안내 + system(도구 규약 포함) + 전체 대화록
    fn first_prompt(&self, system: &str, full: &str) -> String {
        format!("{PREFACE}{system}\n\n{full}")
    }

    pub fn args(&self, req: &Request, prompt: &str, resume: Option<&str>) -> Vec<String> {
        /*
         * 모델·강도 (정책 변경, 2026-12-06)
         * 변경 전 정책: `agy models` 의 슬러그를 그대로 모델로 쓰고, 슬러그에 강도가 붙어 있으면(gemini-4-neon-high)
         *   --effort 를 보내지 않았다 — 세션의 추론 설정이 조용히 무시됐다.
         * 변경 후 정책: 슬러그의 강도 접미사를 떼고 가족 모델(gemini-4-neon)로 보내고, 세션 추론 설정을 --effort 로
         *   보낸다. 모델이 받지 못하는 강도(xhigh 없는 carbon 등)는 agy 가 거절하고 xita 의 effort 협상(한 단계씩
         *   낮춤)이 맞춘다. 설정이 없으면 agy 기본값.
         * 변경 이유: 모델 선택과 추론 강도를 따로 고를 수 있어야 한다 (소유자 지적: 슬러그에 강도가 포함되면 설정 무시).
         *   실측: `--model gemini-4-neon --effort high` 은 받아들이고, 슬러그·강도가 어긋나면 명확히 거절한다.
         * 영향 범위: agy-cli provider 의 모든 호출. 옛 슬러그(강도 붙은 id)도 접미사를 떼어 같은 방식으로 처리된다.
         */
        let (family, _) = split_effort(&req.model);
        // `-p` 값은 붙여서 준다 (`-p 값` 은 값이 `-` 로 시작하면 다음 플래그로 읽는다)
        let mut a: Vec<String> = vec![
            format!("-p={prompt}"),
            "--output-format".into(),
            "stream-json".into(),
            "--settings".into(),
            self.settings_path().display().to_string(),
            "--model".into(),
            family.to_string(),
        ];
        // 강도 없음(none)은 agy 에 보낼 방법이 없어 기본값으로 둔다
        if let Some(e) = req.effort.filter(|e| *e != Effort::Off) {
            a.push("--effort".into());
            a.push(e.as_str().into());
        }
        if let Some(id) = resume {
            a.push("--conversation".into());
            a.push(id.to_string());
        }
        a.extend(self.compat.extra_args.iter().cloned());
        a
    }

    async fn run(&self, req: &Request, sink: StreamSink<'_>) -> Result<Completion, LlmFailure> {
        let (system, full) = render(req);
        let convo: Vec<&Message> = req.messages.iter().filter(|m| m.role != Role::System).collect();
        if !images_of(&convo).is_empty() {
            return Err(LlmFailure::new(
                FailureCode::BadRequest,
                "agy-cli cannot take images (headless mode accepts text only); pick another model for image turns",
            ));
        }
        let hashes = prefix_hashes(&req.model, &system, &convo);
        if let Some((k, sid)) = self.sessions.find(&hashes, &convo) {
            let delta = render_delta(&convo[k..]);
            match self.exec(req, &system, &delta, Some(&sid), sink).await {
                Ok((c, new_sid)) => return Ok(self.remember(c, new_sid, &hashes)),
                // agy 대화가 없어졌으면 짝을 지우고 전체 대화록으로 다시
                Err(f) if is_missing_conversation(&f) => self.sessions.forget(hashes[k]),
                Err(f) => return Err(f),
            }
        }
        let (c, sid) = self.exec(req, &system, &self.first_prompt(&system, &full), None, sink).await?;
        Ok(self.remember(c, sid, &hashes))
    }

    fn remember(&self, c: Completion, conversation: Option<String>, hashes: &[u64]) -> Completion {
        if let Some(id) = conversation {
            let reply = Message::assistant(c.text.clone(), c.tool_calls.clone());
            self.sessions.insert(extend_hash(*hashes.last().expect("seed hash"), &reply), id);
        }
        c
    }

    async fn exec(
        &self,
        req: &Request,
        system: &str,
        prompt: &str,
        resume: Option<&str>,
        sink: StreamSink<'_>,
    ) -> Result<(Completion, Option<String>), LlmFailure> {
        if prompt.len() > PROMPT_MAX {
            /*
             * 넘침 안내에 로그 예산을 실어 보낸다 (정책 변경, 2026-12-06)
             * 변경 전 정책: 바이트 수와 한도만 알렸다 — 하네스는 거절 시점의 세션 크기로 실효 창을 학습하는데,
             *   1.5MB 세션이면 수십만 토큰을 학습해 다음 시도도 또 넘쳤다 (실제 대형 세션 실측).
             * 변경 후 정책: `-p` 인자 한도에서 PREFACE+system 을 빼고, 보수적으로 글자 4바이트당 토큰 1개로
             *   환산한 대화록 예산(토큰)을 같이 알린다. 하네스가 이 값을 바로 실효 창으로 학습해
             *   한 번의 압축으로 한도 안에 들어온다.
             * 변경 이유: agy 는 새 대화를 열 때 전체 대화록을 인자에 실어야 하므로, 대화록이 언제나
             *   (한도 − system) 안에 있어야 모델을 바꾸거나 대화가 끊겨도 이어갈 수 있다.
             * 영향 범위: agy-cli 의 ContextOverflow 메시지와 거절 학습 값. 정상 호출은 그대로다. */
            let overhead = PREFACE.len() + system.len() + 16;
            let usable = PROMPT_MAX.saturating_sub(overhead) / 4;
            return Err(LlmFailure::new(
                FailureCode::ContextOverflow,
                format!(
                    "prompt is too long for agy -p: {} bytes (limit {PROMPT_MAX}); usable conversation ≈ {usable} tokens",
                    prompt.len()
                ),
            ));
        }
        let dir = self.prepare(system)?;
        let mut child = Command::new(&self.compat.command)
            .args(self.args(req, prompt, resume))
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                LlmFailure::new(FailureCode::Transport, format!("cannot run `{}`: {e}", self.compat.command))
            })?;
        let mut stderr = child.stderr.take().expect("piped stderr");
        let err_task = tokio::spawn(async move {
            let mut s = String::new();
            let _ = stderr.read_to_string(&mut s).await;
            s
        });

        let mut filter = Filter::default();
        let mut streamed = String::new();
        let mut result: Option<Value> = None;
        let mut lines = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
        while let Some(line) = next_line_idle(&mut lines, self.timeout, "agy").await? {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            match v["event"].as_str() {
                Some("step_update") => {
                    let s = &v["step_update"];
                    if s["step_type"] == "agent_response"
                        && let Some(t) = s["text_delta"].as_str()
                    {
                        streamed.push_str(t);
                        let out = filter.push(t);
                        if !out.is_empty() {
                            sink(StreamEvent::Text(out));
                        }
                    }
                }
                Some("result") => result = Some(v["result"].clone()),
                _ => {}
            }
        }
        let status = child.wait().await.map_err(|e| LlmFailure::new(FailureCode::Transport, e.to_string()))?;
        let stderr = err_task.await.unwrap_or_default();

        let Some(result) = result else {
            let msg = if stderr.trim().is_empty() { format!("agy exited with {status}") } else { stderr };
            return Err(classify_agy(&msg));
        };
        let error = result["error"].as_str().unwrap_or_default();
        if result["status"].as_str().is_some_and(|s| s != "SUCCESS") || !error.is_empty() {
            return Err(classify_agy(&format!("{error} {stderr}")));
        }

        let rest = filter.flush();
        if !rest.is_empty() {
            sink(StreamEvent::Text(rest));
        }
        let text = if streamed.trim().is_empty() {
            result["response"].as_str().unwrap_or_default().to_string()
        } else {
            streamed
        };
        let (clean, tool_calls) = extract_tool_calls(&text);
        if clean.trim().is_empty() && tool_calls.is_empty() {
            return Err(LlmFailure::new(FailureCode::EmptyResponse, "agy returned no text and no tool calls"));
        }
        let conversation = result["conversation_id"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
        let c = Completion {
            text: clean.trim().to_string(),
            finish_reason: Some(if tool_calls.is_empty() { "stop".into() } else { "tool_calls".into() }),
            tool_calls,
            reasoning: None,
            usage: usage_of(self.totals.per_request(conversation.as_deref(), raw_usage(&result["usage"]))),
            effort_sent: None,
            rate_limits: Vec::new(),
        };
        Ok((c, conversation))
    }
}

/// agy usage 원값 `[input, output, cache_read]`. input 은 캐시 적중을 뺀 값, output 은 thinking 을 포함한다
fn raw_usage(u: &Value) -> [u64; 3] {
    let n = |k: &str| u[k].as_u64().unwrap_or(0);
    [n("input_tokens"), n("output_tokens"), n("cache_read_tokens")]
}

/// 요청 하나의 원값 → xita Usage (입력은 캐시 적중을 더한 전체)
fn usage_of(raw: [u64; 3]) -> Usage {
    let [input, output, read] = raw;
    Usage { input_tokens: input + read, output_tokens: output, cache_read_tokens: read, ..Default::default() }
}

/*
 * agy usage 는 대화 누적치다 — 직전 누적치를 빼서 요청별 값으로 (정책 변경, 2026-12-08)
 * 변경 전 정책: agy 가 준 usage 를 그 요청의 사용량으로 그대로 썼다.
 * 변경 후 정책: 대화(conversation_id)마다 마지막 누적치를 기억하고, 같은 대화의 다음 결과에서 그 값을 빼
 *   요청별 사용량으로 만든다. 누적치는 state_dir/usage-totals.json 에 저장해 데몬 재시작 뒤에도 이어 뺀다.
 *   어느 값이든 직전보다 작으면(agy 쪽 초기화) 그 결과를 새 시작으로 보고 그대로 쓴다.
 * 변경 이유: agy 는 이어가는 호출에서 input·output·cache_read 를 모두 대화 누적으로 준다
 *   (실측 2026-12-08: 같은 대화 3회 input 13,528 → 15,813 → 18,089, cache_read 0 → 11,471 → 23,178, output 20 → 39 → 58).
 *   그대로 쓰면 한 턴 15 요청에 실제 약 14.6만 토큰인 컨텍스트가 149만(1M 창의 149%)으로 표시되고,
 *   압축 가드가 매 요청 임계를 넘었다고 보고 할 일 없는 압축을 불렀다 (실측 대형 세션).
 * 영향 범위: agy-cli provider 의 usage — 컨텍스트 표시·압축 판단·사용량 집계. 새 대화의 첫 결과는 전과 같다.
 *   저장 파일이 없어진 채 이어가는 첫 호출 하나만 누적치가 그대로 잡힌다.
 */
/// 대화별 마지막 누적 usage. 오래된 것부터 지워 [`UsageTotals::CAP`] 개까지만 둔다.
#[derive(Default)]
struct UsageTotals {
    path: Option<PathBuf>,
    /// conversation_id → (기록 순번, 누적 원값)
    map: std::sync::Mutex<std::collections::HashMap<String, (u64, [u64; 3])>>,
}

impl UsageTotals {
    const CAP: usize = 300;

    fn load(path: PathBuf) -> Self {
        let map = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        Self { path: Some(path), map: std::sync::Mutex::new(map) }
    }

    /* 누적치 파일은 여러 프로세스가 함께 쓴다 — 디스크 최신본 위에 고친다 (정책 변경, 2026-12-14)
     * 변경 전 정책: 프로세스가 시작할 때 파일을 한 번 읽고, 결과마다 자기 메모리 전체로 파일을 덮어썼다.
     * 변경 후 정책: 잠금 파일(`usage-totals.lock`)을 잡은 채 디스크 최신본을 읽어 그 위에 반영하고,
     *   임시 파일 → rename 으로 원자적으로 저장한다 (SessionMap::update 와 같은 방식). 파일이 없거나 깨졌으면 메모리 값을 쓴다.
     * 변경 이유: 데몬·턴 워커·서브에이전트가 서로의 누적치를 지워, 새 사용자 턴(새 턴 워커)의 첫 요청이
     *   이어가는 대화의 누적치를 못 찾고 대화 전체 누적(실측 822만 토큰)을 요청 하나로 썼다 —
     *   컨텍스트가 1M 창의 800% 넘게 표시됐다 (세션 1a2623868bb 턴 29, 사용자 2026-12-14).
     * 영향 범위: agy-cli provider 의 요청별 usage 계산. 파일 형식은 그대로. */
    /// 이번 결과의 누적치를 기록하고 요청별 값을 돌려준다
    fn per_request(&self, conversation: Option<&str>, total: [u64; 3]) -> [u64; 3] {
        let Some(id) = conversation else { return total };
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let lock = self.path.as_ref().and_then(|p| {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(p.with_extension("lock")).ok()
        });
        if let Some(l) = &lock {
            let _ = l.lock();
        }
        if let Some(disk) =
            self.path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|s| serde_json::from_str(&s).ok())
        {
            *map = disk;
        }
        let seq = map.values().map(|(s, _)| *s).max().unwrap_or(0) + 1;
        let prev = map.insert(id.to_string(), (seq, total)).map(|(_, p)| p);
        while map.len() > Self::CAP {
            let Some(oldest) = map.iter().min_by_key(|(_, (s, _))| *s).map(|(k, _)| k.clone()) else { break };
            map.remove(&oldest);
        }
        if let (Some(p), Ok(body)) = (&self.path, serde_json::to_string(&*map)) {
            let tmp = p.with_extension(format!("tmp{}", std::process::id()));
            if std::fs::write(&tmp, body).is_ok() && std::fs::rename(&tmp, p).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
        if let Some(l) = &lock {
            let _ = l.unlock();
        }
        match prev {
            Some(p) if total.iter().zip(p).all(|(t, p)| *t >= p) => [total[0] - p[0], total[1] - p[1], total[2] - p[2]],
            _ => total,
        }
    }
}

fn is_missing_conversation(f: &LlmFailure) -> bool {
    let m = f.message.to_ascii_lowercase();
    is_missing_session(f) || (m.contains("conversation") && (m.contains("not found") || m.contains("no such")))
}

fn write_if_changed(path: &Path, body: &str) -> std::io::Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|old| old == body) {
        return Ok(());
    }
    std::fs::write(path, body)
}

/// 모델 슬러그 끝의 강도 접미사. orchestrator 계열의 `-neon` 등은 강도가 아니라 모델 이름이라 강도 접미사만 인정한다
const EFFORT_SUFFIXES: [&str; 5] = ["-low", "-medium", "-high", "-xhigh", "-max"];

/// 슬러그를 (가족, 강도 접미사) 로 나눈다. `gemini-4-neon-high` → `("gemini-4-neon", Some("high"))`
pub fn split_effort(model: &str) -> (&str, Option<&str>) {
    for s in EFFORT_SUFFIXES {
        if let Some(family) = model.strip_suffix(s) {
            return (family, Some(&s[1..]));
        }
    }
    (model, None)
}

/// 실측 창 크기 (models.dev 2026-12-06): Gemini 4 계열과 Claude 5.5 계열은 모두 1M. 모르는 모델은 없음(설정값을 따른다)
fn known_context(family: &str) -> Option<u64> {
    (family.starts_with("gemini-4-") || family == "claude-opus-5-5" || family == "claude-sonnet-5-5")
        .then_some(1_000_000)
}

/* `agy models` 읽기 (새, 2026-12-05 / 가족 슬러그·창 크기 2026-12-06)
 * 변경 전 정책: 없음 — 모델은 설정의 고정 목록만 있었다.
 * 변경 후 정책: `agy models` 의 탭 두 칸(slug, 설명) 줄을 읽어 강도 접미사를 떼고 가족 슬러그로 모은다
 *   (gemini-4-neon-low·medium·high → gemini-4-neon 하나). 창 크기는 알려진 계열의 실측값을 붙인다.
 *   탭이 없는 줄("Fetching...")은 건너뛴다.
 * 변경 이유: 강도는 모델 이름이 아니라 xita 의 추론 설정으로 고르는 것이라 가족만 나열하고, 창 크기는
 *   200K 임시값 대신 실측값을 쓰게.
 * 영향 범위: remote_models 의 agy-cli 목록 갱신. 호출 결과는 캐시에만 남는다. */
pub async fn list_models(command: &str) -> Result<Vec<(String, Option<u64>)>, String> {
    use std::process::Stdio;
    let out = tokio::process::Command::new(command)
        .arg("models")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| format!("cannot run `{command} models`: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("`{command} models` failed: {}", err.lines().next().unwrap_or_default()));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut ids: Vec<(String, Option<u64>)> = Vec::new();
    for line in stdout.lines() {
        if let Some((slug, desc)) = line.split_once('\t')
            && !slug.is_empty()
            && !desc.trim().is_empty()
        {
            let (family, _) = split_effort(slug.trim());
            let family = family.to_string();
            if !ids.iter().any(|(id, _)| *id == family) {
                ids.push((family.clone(), known_context(&family)));
            }
        }
    }
    if ids.is_empty() {
        return Err(format!("`{command} models` gave no models"));
    }
    Ok(ids)
}

/* agy 오류 분류 (새, 2026-12-05)
 * 로그인이 없으면 "Authentication required"·"authentication failed or timed out", 쿼터가 바닥나면 quota/credits 문구가 온다.
 * 둘 다 기다려도 풀리지 않는 provider 단위 실패라 Auth (재시도 안 함, 대체 모델로는 넘어간다). 그 밖은 claude-cli 와 같은 분류. */
/* 사용량 한도 안내 (정책 변경, 2026-12-06)
 * 변경 전 정책: quota 문구가 오면 영어 원문을 그대로 Auth 로 돌려주었다 — 초기화 시각도 알 수 없었다.
 * 변경 후 정책: "Third-party quota reached … Resets in 4h55m43s" 같은 한도 문구는 우리말로 바꿔 주고
 *   ("Resets in …" 을 우리말 남은 시간으로), 초기화까지 기다리는 동안 다른 모델(폴백)로 이어지게 Auth 를 유지한다.
 * 변경 이유: 소유자가 agy 의 Claude·GPT 모델군 한도에 도달했을 때 원문만 봐서는 무슨 일인지 모르겠다.
 * 영향 범위: agy 의 한도·쿼터 오류 안내 문구. 분류(Auth)와 폴백 동작은 그대로다. */
/// "Resets in 4h55m43s" → "4시간 55분 43초" (없으면 None)
fn reset_in_text(msg: &str) -> Option<String> {
    let lower = msg.to_ascii_lowercase();
    let rest = lower.split("resets in ").nth(1)?;
    let mut secs = 0u64;
    let mut num = String::new();
    for c in rest.chars() {
        match c {
            '0'..='9' => num.push(c),
            'h' => {
                secs += num.parse::<u64>().ok()? * 3600;
                num.clear();
            }
            'm' => {
                secs += num.parse::<u64>().ok()? * 60;
                num.clear();
            }
            's' => {
                secs += num.parse::<u64>().ok()?;
                num.clear();
                break;
            }
            _ if num.is_empty() => continue,
            _ => break,
        }
    }
    (secs > 0).then(|| {
        let (h, r) = (secs / 3600, secs % 3600);
        let (m, s) = (r / 60, r % 60);
        match (h, m, s) {
            (0, 0, s) => format!("{s}초"),
            (0, m, s) => format!("{m}분 {s}초"),
            (h, m, s) => format!("{h}시간 {m}분 {s}초"),
        }
    })
}

fn classify_agy(msg: &str) -> LlmFailure {
    let lower = msg.to_ascii_lowercase();
    let short = |s: &str| s.trim().chars().take(500).collect::<String>();
    if lower.contains("authentication required")
        || lower.contains("authentication failed")
        || lower.contains("please sign in")
        || lower.contains("not authenticated")
    {
        return LlmFailure::new(
            FailureCode::Auth,
            format!("{} (run `agy` once in a terminal and sign in with your Google account)", short(msg)),
        );
    }
    if lower.contains("quota") && (lower.contains("exhaust") || lower.contains("exceed") || lower.contains("reached"))
        || lower.contains("out of credits")
    {
        // 초기화까지 남은 시간을 알려 주면 기다리는 쪽에서 판단하기 쉽다
        let reset = reset_in_text(msg).map(|s| format!(" — {s} 뒤에 초기화됩니다")).unwrap_or_default();
        return LlmFailure::new(
            FailureCode::Auth,
            format!("모델 구독 사용량 한도를 채웠어요{reset}. 지금은 다른 모델로 이어갑니다."),
        );
    }
    classify_cli_error(msg)
}

impl Provider for AgyCli {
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
                Err(_) => Err(LlmFailure::new(FailureCode::Timeout, format!("agy did not finish in {total:?}"))),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolSpec;
    use std::os::unix::fs::PermissionsExt;

    /// 가짜 agy: 받은 인자를 args.log 에 남기고, 프롬프트 말머리에 따라 인증 실패·도구 호출·일반 답을 낸다
    fn fake_agy(dir: &Path) -> PathBuf {
        let open = ["<tool", "_call>"].concat();
        let close = ["</tool", "_call>"].concat();
        let call = format!(r#"{open}{{\"name\":\"clock\",\"arguments\":{{}}}}{close}"#);
        let script = format!(
            r#"#!/bin/sh
# macOS sh 의 echo 는 백슬래시 열을 풀어 JSON 을 깨므로 printf 로 낸다
out() {{ printf '%s\n' "$1"; }}
printf '%s\n' "$*" >> "$(dirname "$0")/args.log"
pwd >> "$(dirname "$0")/cwd.log"
case "$*" in
  *AUTHFAIL*)
    echo 'Authentication required. Please visit the URL to log in' >&2
    out '{{"event":"result","result":{{"conversation_id":"","status":"ERROR","response":"","error":"authentication failed or timed out"}}}}'
    exit 0;;
  *3PQUOTA*)
    out '{{"event":"result","result":{{"conversation_id":"","status":"ERROR","response":"","error":"Third-party quota reached. Please switch to Gemini models or upgrade your subscription to increase your limits. Resets in 4h55m43s. error: Third-party quota reached."}}}}'
    exit 0;;
  *QUOTA*)
    out '{{"event":"result","result":{{"conversation_id":"","status":"ERROR","response":"","error":"Your quota has been exhausted"}}}}'
    exit 0;;
  *CALLTOOL*)
    out '{{"event":"step_update","step_update":{{"step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"확인할게요. {call}"}}}}'
    out '{{"event":"result","result":{{"conversation_id":"c-tool","status":"SUCCESS","response":"x","usage":{{"input_tokens":100,"output_tokens":10,"cache_read_tokens":50}}}}}}'
    exit 0;;
esac
out '{{"event":"init","conversation_id":"c1","init":{{}}}}'
out '{{"event":"step_update","step_update":{{"step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"안녕"}}}}'
out '{{"event":"step_update","step_update":{{"step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"\n"}}}}'
out '{{"event":"result","result":{{"conversation_id":"c1","status":"SUCCESS","response":"안녕\n","usage":{{"input_tokens":100,"output_tokens":10,"thinking_tokens":5,"cache_read_tokens":50,"total_tokens":110}}}}}}'
"#
        );
        let path = dir.join("agy");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xita-agy-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn provider(dir: &Path) -> AgyCli {
        let compat = AgyCliCompat {
            command: fake_agy(dir).display().to_string(),
            state_dir: dir.join("state"),
            extra_args: vec![],
        };
        AgyCli::new("gemini-sub", Duration::from_secs(20)).with_compat(compat)
    }

    fn req(text: &str) -> Request {
        let mut r = Request::new("gemini-4-neon-high", vec![Message::system("SYS"), Message::user(text)]);
        r.tools = vec![ToolSpec { name: "clock".into(), description: "time".into(), parameters: json!({}) }];
        r
    }

    #[test]
    fn list_models_groups_effort_slugs_into_families_and_attaches_context() {
        let dir = scratch("models");
        let path = dir.join("agy");
        std::fs::write(
            &path,
            "#!/bin/sh\nprintf 'Fetching available models...\\n'\nprintf 'gemini-4-neon-low\\tGemini 4 Neon (Low)\\n'\nprintf 'gemini-4-neon-xhigh\\tGemini 4 Neon (XHigh)\\n'\nprintf 'gemini-pro-orchestrator-neon\\tOrchestrator (Neon)\\n'\nprintf 'claude-opus-5-5-high\\tClaude Opus 5.5 (High)\\n'\nprintf 'no-tab-line\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ids = tokio::runtime::Runtime::new().unwrap().block_on(async { list_models(path.to_str().unwrap()).await });
        // 강도 접미사는 떼고 가족으로 모으고, orchestrator 의 -neon 은 모델 이름이라 그대로. 창 크기는 실측값
        assert_eq!(
            ids.unwrap(),
            [
                ("gemini-4-neon".to_string(), Some(1_000_000)),
                ("gemini-pro-orchestrator-neon".to_string(), None),
                ("claude-opus-5-5".to_string(), Some(1_000_000)),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn args_send_the_family_model_with_the_session_effort() {
        let p = AgyCli::new("g", Duration::from_secs(1));
        let mut r = Request::new("gemini-4-neon-high", vec![]);
        r.effort = Some(Effort::High);
        let a = p.args(&r, "- 하이픈으로 시작", Some("cid-1"));
        assert_eq!(a[0], "-p=- 하이픈으로 시작", "값을 붙여 줘야 다음 플래그로 읽히지 않는다");
        assert!(a.windows(2).any(|w| w[0] == "--output-format" && w[1] == "stream-json"));
        assert!(a.windows(2).any(|w| w[0] == "--conversation" && w[1] == "cid-1"));
        assert!(a.windows(2).any(|w| w[0] == "--settings"));
        // 옛 슬러그(-high 붙은 id)도 강도 접미사를 떼고, 세션 추론 설정을 --effort 로 보낸다
        let m = a.windows(2).find(|w| w[0] == "--model").unwrap();
        assert_eq!(m[1], "gemini-4-neon", "{a:?}");
        assert!(a.windows(2).any(|w| w[0] == "--effort" && w[1] == "high"));
        // 설정이 없으면 --effort 도 없다 (agy 기본값)
        r.effort = None;
        assert!(!p.args(&r, "x", None).iter().any(|x| x == "--effort"));
        // 강도 끔(none)은 agy 에 보낼 방법이 없어 기본값으로 둔다
        r.effort = Some(Effort::Off);
        assert!(!p.args(&r, "x", None).iter().any(|x| x == "--effort"));
        // 강도 접미사 없는 모델(orchestrator)도 같은 규칙
        r.model = "gemini-pro-orchestrator".into();
        r.effort = Some(Effort::High);
        assert!(p.args(&r, "x", None).windows(2).any(|w| w[0] == "--effort" && w[1] == "high"));
    }

    #[tokio::test]
    async fn sends_system_in_the_first_prompt_and_resumes_with_only_the_new_message() {
        let dir = scratch("run");
        let p = provider(&dir);
        let r1 = req("hi");
        let c = p.complete(&r1, &|_| {}).await.expect("일반 답");
        assert_eq!(c.text, "안녕");
        assert_eq!((c.usage.input_tokens, c.usage.output_tokens, c.usage.cache_read_tokens), (150, 10, 50));

        // 첫 호출: xita 안내 + system(도구 규약) 이 프롬프트 앞에 붙는다, 설정은 내장 권한을 전부 deny
        let log = std::fs::read_to_string(dir.join("args.log")).unwrap();
        assert!(log.starts_with("-p=# xita\n"), "{}", &log[..60.min(log.len())]);
        assert!(log.contains("You are running inside xita"));
        assert!(log.contains("SYS") && log.contains("## Tools"), "system 과 도구 규약이 들어간다");
        let settings: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("state/settings.json")).unwrap()).unwrap();
        assert_eq!(settings["permissions"]["deny"].as_array().unwrap().len(), DENY.len());

        // 이어서: 앞 답 + 새 사용자 말 → --conversation c1 + 새 메시지만 (system 을 다시 보내지 않는다)
        let mut r2 = req("hi");
        r2.messages.push(Message::assistant("안녕", vec![]));
        r2.messages.push(Message::user("둘째"));
        p.complete(&r2, &|_| {}).await.unwrap();
        let log = std::fs::read_to_string(dir.join("args.log")).unwrap();
        let second = log.lines().last().unwrap();
        assert!(second.contains("--conversation c1"), "{second}");
        assert!(second.contains("-p=둘째") && !second.contains("<transcript>"), "새 메시지만 보낸다: {second}");
        assert!(!second.contains("You are running inside xita"), "이어가는 호출엔 system 을 다시 넣지 않는다");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cumulative_usage_becomes_per_request_and_survives_a_restart() {
        let dir = scratch("usage");
        let path = dir.join("state/usage-totals.json");
        // 실측 값(2026-12-08, 같은 대화 3회): [input, output, cache_read] 누적
        let t = UsageTotals::load(path.clone());
        assert_eq!(t.per_request(Some("c1"), [13_528, 20, 0]), [13_528, 20, 0], "새 대화 첫 결과는 그대로");
        assert_eq!(t.per_request(Some("c1"), [15_813, 39, 11_471]), [2_285, 19, 11_471]);
        assert_eq!(usage_of([2_285, 19, 11_471]).input_tokens, 13_756, "요청 크기 = 새 입력 + 캐시 적중");
        // 다른 대화는 따로 센다
        assert_eq!(t.per_request(Some("c2"), [500, 5, 0]), [500, 5, 0]);
        // 데몬 재시작: 파일에서 읽어 이어 뺀다
        let t = UsageTotals::load(path);
        assert_eq!(t.per_request(Some("c1"), [18_089, 58, 23_178]), [2_276, 19, 11_707]);
        // 누적치가 줄면 agy 쪽 초기화로 보고 그대로 쓴다
        assert_eq!(t.per_request(Some("c1"), [100, 1, 0]), [100, 1, 0]);
        // 대화 id 가 없으면 기록하지 않고 그대로
        assert_eq!(t.per_request(None, [7, 1, 0]), [7, 1, 0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_totals_written_by_other_processes_are_not_lost() {
        let dir = scratch("usage-multi");
        let path = dir.join("state/usage-totals.json");
        // 데몬과 턴 워커처럼 같은 파일을 각자 먼저 읽어 둔 두 프로세스
        let daemon = UsageTotals::load(path.clone());
        let worker1 = UsageTotals::load(path.clone());
        assert_eq!(worker1.per_request(Some("c1"), [13_528, 20, 0]), [13_528, 20, 0]);
        // 데몬이 다른 대화를 기록해도 워커가 쓴 c1 을 지우지 않는다
        assert_eq!(daemon.per_request(Some("c2"), [500, 5, 0]), [500, 5, 0]);
        // 다음 사용자 턴은 새 워커 — 이어가는 c1 의 누적치를 빼서 요청별 값을 낸다
        let worker2 = UsageTotals::load(path.clone());
        assert_eq!(worker2.per_request(Some("c1"), [15_813, 39, 11_471]), [2_285, 19, 11_471]);
        // 먼저 떠 있던 데몬도 워커가 남긴 최신 누적치 위에서 뺀다
        assert_eq!(daemon.per_request(Some("c1"), [18_089, 58, 23_178]), [2_276, 19, 11_707]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resumed_calls_report_the_request_not_the_conversation_total() {
        let dir = scratch("cumul");
        // 가짜 agy: 호출마다 누적 usage 를 늘려서 준다 (실제 agy 와 같은 모양)
        let path = dir.join("agy");
        std::fs::write(
            &path,
            r#"#!/bin/sh
n=$(cat "$(dirname "$0")/n" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$(dirname "$0")/n"
printf '%s\n' "{\"event\":\"result\",\"result\":{\"conversation_id\":\"cz\",\"status\":\"SUCCESS\",\"response\":\"ok\",\"usage\":{\"input_tokens\":$((n*1000)),\"output_tokens\":$((n*10)),\"cache_read_tokens\":$(((n-1)*900))}}}"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let compat =
            AgyCliCompat { command: path.display().to_string(), state_dir: dir.join("state"), extra_args: vec![] };
        let p = AgyCli::new("gemini-sub", Duration::from_secs(20)).with_compat(compat);
        let mut r = req("hi");
        let mut sizes = vec![];
        for i in 0..3 {
            let c = p.complete(&r, &|_| {}).await.unwrap();
            sizes.push((c.usage.input_tokens, c.usage.output_tokens));
            r.messages.push(Message::assistant("ok", vec![]));
            r.messages.push(Message::user(format!("다음 {i}")));
        }
        // 누적(1000, 2900, 4800)이 아니라 요청별: 1000, 1000+900, 1000+900
        assert_eq!(sizes, [(1_000, 10), (1_900, 10), (1_900, 10)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reads_tool_call_blocks_and_hides_them_from_the_stream() {
        let dir = scratch("tool");
        let p = provider(&dir);
        let shown = std::sync::Mutex::new(String::new());
        let sink = |e: StreamEvent| {
            if let StreamEvent::Text(t) = e {
                shown.lock().unwrap().push_str(&t);
            }
        };
        let c = p.complete(&req("CALLTOOL"), &sink).await.unwrap();
        assert_eq!(c.tool_calls.len(), 1);
        assert_eq!(c.tool_calls[0].name, "clock");
        assert_eq!(c.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(shown.lock().unwrap().trim(), "확인할게요.", "도구 호출 표시는 화면에 흘리지 않는다");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn login_and_quota_failures_are_auth_and_images_are_refused() {
        let dir = scratch("fail");
        let p = provider(&dir);
        let e = p.complete(&req("AUTHFAIL"), &|_| {}).await.unwrap_err();
        assert_eq!(e.code, FailureCode::Auth);
        assert!(e.message.contains("run `agy`"), "{}", e.message);
        let e = p.complete(&req("QUOTA"), &|_| {}).await.unwrap_err();
        assert_eq!(e.code, FailureCode::Auth, "쿼터 소진은 재시도하지 않는다");
        // agy 의 Claude·GPT 모델군 한도: 초기화 시각을 우리말로 알려 준다 (실측 문구 2026-12-06)
        let e = p.complete(&req("3PQUOTA"), &|_| {}).await.unwrap_err();
        assert_eq!(e.code, FailureCode::Auth);
        assert!(e.message.contains("4시간 55분 43초"), "{}", e.message);
        assert!(e.message.contains("다른 모델"), "{}", e.message);
        let mut with_image = req("그림");
        with_image.messages[1].images.push(crate::Image { media_type: "image/png".into(), data: "AA==".into() });
        let e = p.complete(&with_image, &|_| {}).await.unwrap_err();
        assert_eq!(e.code, FailureCode::BadRequest);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn oversized_prompt_fails_loudly_instead_of_being_cut() {
        let dir = scratch("big");
        let p = provider(&dir);
        // 60,000 자 × 3B = 180KB → 150KB 상한을 넘는다
        let e = p.complete(&req(&"가".repeat(60_000)), &|_| {}).await.unwrap_err();
        assert_eq!(e.code, FailureCode::ContextOverflow, "xita 가 압축하도록");
        // 거절 안내에 로그 예산(토큰)이 실려 하네스가 바로 학습하게 — 한도에서 PREFACE+system 을 빼고 4바이트/토큰
        let big = req(&"가".repeat(60_000));
        let (system, _) = render(&big);
        let expect = (PROMPT_MAX - PREFACE.len() - system.len() - 16) / 4;
        let m = e.message.clone();
        let usable: u64 = m
            .split("usable conversation ≈")
            .nth(1)
            .and_then(|s| s.trim_start_matches(' ').split(' ').next())
            .and_then(|s| s.parse().ok())
            .expect("예산 토큰이 실려 온다: {m}");
        assert_eq!(usable, expect as u64, "예산: {usable}");
        // system 이 혼자 상한을 넘어도 같은 오류 (압축으로도 못 줄이는 시스템이지만 크게 실패한다)
        let mut big_system = req("hi");
        big_system.messages[0] = Message::system("s".repeat(PROMPT_MAX));
        let e = p.complete(&big_system, &|_| {}).await.unwrap_err();
        assert_eq!(e.code, FailureCode::ContextOverflow);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
