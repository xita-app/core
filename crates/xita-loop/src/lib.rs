//! xita-loop — turn/step 루프. 커널의 심장이고, 동작 추가는 [`Hook`] 으로만 한다
//! ("plugins, not loop changes").
//!
//! - **step** = 모델 요청 1회 + 그 요청이 부른 도구들.
//! - **turn** = 사용자 입력 1개에서 시작해, 더 갚을 도구 결과가 없을 때 닫힌다.
//! - 도구: 연속된 Safe 호출은 최대 `max_parallel` 개까지 동시에, Exclusive 는 혼자 (순서 barrier).
//! - 실패·취소에도 tool call/result 짝을 맞춘다. 결과가 불확실한 도구는 자동 재시도하지 않는다.
//! - 재시도는 프롬프트를 다시 조립하지 않고 같은 요청을 다시 보낸다.
//!
//! ## Model Experience
//! - What the model sees: 세션 메시지 전부 + 등록된 도구 스키마. 루프는 로그 밖의 것을 끼워 넣지 않는다. 지난 턴이 프로세스 사망으로
//!   결과 없는 도구 호출을 남겼으면, 턴 시작 때 그 호출의 `TOOL_OUTCOME_UNKNOWN` 결과를 로그에 덧붙인 뒤 보낸다(로그에 남는다).
//! - Token effect: 요청 직전 `ContextGuard`(하네스가 넣음)가 압축으로 줄일 수 있다. spill 은 하네스 hook 의 몫.
//! - KV Cache effect: 요청은 항상 `session.messages()` 그대로라 이전 요청이 prefix 로 남는다.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{FutureExt, StreamExt};
use tokio::sync::Notify;
use xita_llm::{
    BoxFuture, Completion, Effort, FailureCode, LlmFailure, Provider, Request, StreamEvent, ToolCall, Usage,
};
use xita_session::{Event, Outcome, Session, SessionError};
use xita_tools::{Concurrency, Registry, ToolOutput};

/// 화면(CLI·데몬)에 흘려보내는 live 이벤트. durable 기록은 세션이 따로 한다.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    TurnStart {
        turn: u64,
    },
    StepStart {
        turn: u64,
        step: u64,
    },
    Text(String),
    Reasoning(String),
    ToolCall(ToolCall),
    ToolResult {
        call_id: String,
        name: String,
        outcome: Outcome,
        content: String,
    },
    RequestError {
        attempt: u32,
        code: FailureCode,
        message: String,
    },
    /// 실패한 요청을 `delay_ms` 뒤에 다시 보낸다. 이번 시도에서 흘린 텍스트·추론은 버려진다(다시 처음부터 온다).
    Retry {
        attempt: u32,
        delay_ms: u64,
    },
    /// 자동 복구 같은 조용한 안내 한 줄. 화면은 notice 스타일로, 세션 로그에는 남지 않는다.
    Notice {
        text: String,
    },
    /// stop 훅이 턴 종료를 막았다. 사유는 사용자 메시지로 기록되고 루프가 이어진다.
    StopBlocked {
        reason: String,
    },
    /// 턴 도중에 사용자가 보낸 말(steer)을 다음 모델 요청에 넣었다. 사용자 메시지로 기록된다.
    Steered {
        text: String,
    },
    /// 하네스가 실패한 턴을 다음 모델(`[fallback] chain`)로 이어서 돌린다. `from`·`to` = `provider/model`.
    Fallback {
        from: String,
        to: String,
        reason: String,
    },
    /// 도구를 실행해도 될지 사람에게 묻는다. 답은 [`Approver`] 로 온다 (`id` = 도구 호출 id).
    /// `scope` 는 "이 세션 동안·항상 허용" 이 덮는 범위를 화면에 보일 글자 — 루프는 비워 보내고, 범위를 아는 하네스가 채운다.
    ApprovalRequest {
        id: String,
        name: String,
        summary: String,
        scope: Option<String>,
    },
    /// 답이 와서 닫힌 카드 (`kind` = `question`·`approval`, `id` = 도구 호출 id). 루프는 내지 않는다 — 답을 받은 데몬이
    /// 지켜보는 화면과 턴을 보낸 화면에 보내, 같은 카드를 띄워 둔 다른 화면도 닫게 한다.
    CardClosed {
        id: String,
        kind: String,
    },
    /// 서브에이전트(`agent` 도구) 자식 하나가 세션을 만들어 시작했다. `session` = 자식 세션 id.
    /// 화면 진행 표시용 라이브 이벤트라 세션 로그에는 남지 않고, 자식 기록 전문은 자식 세션 파일에 있다.
    SubagentStart {
        session: String,
        kind: String,
        description: String,
    },
    /// 서브에이전트 자식의 진행 요약 (스텝 수·도구 호출 수·마지막 도구 이름·짧은 작업 대상 요약).
    SubagentProgress {
        session: String,
        steps: u64,
        tool_calls: u64,
        last_tool: String,
        detail: String,
    },
    /// 컨텍스트 한도로 새 세션으로 이어간다 (handoff). `from`·`to` = 세션 id.
    /// 화면은 이 이벤트로 지금 세션을 `to` 로 바꾼다. 루프는 내지 않는다 — 하네스 Runner가 압축으로도
    /// 넘칠 때 내고, 데몬은 같은 스트림으로 흘린다. 라이브 이벤트라 세션 로그에는 남지 않는다(링크는 세션 폴더 파일).
    SessionHandoff {
        from: String,
        to: String,
    },
    StepEnd {
        turn: u64,
        step: u64,
        usage: Usage,
    },
    TurnEnd {
        turn: u64,
        reason: TurnEndReason,
    },
}

impl AgentEvent {
    /// 화면·데몬이 쓰는 JSON 표현 (`type` 필드로 구분)
    pub fn to_json(&self) -> serde_json::Value {
        use serde_json::json;
        match self {
            Self::TurnStart { turn } => json!({"type": "turn/start", "turn": turn}),
            Self::StepStart { turn, step } => json!({"type": "step/start", "turn": turn, "step": step}),
            Self::Text(t) => json!({"type": "text", "text": t}),
            Self::Reasoning(t) => json!({"type": "reasoning", "text": t}),
            Self::ToolCall(c) => json!({"type": "tool/call", "id": c.id, "name": c.name, "arguments": c.arguments}),
            Self::ToolResult { call_id, name, outcome, content } => {
                json!({"type": "tool/result", "id": call_id, "name": name, "outcome": outcome, "content": content})
            }
            Self::RequestError { attempt, code, message } => {
                json!({"type": "request/error", "attempt": attempt, "code": code, "message": message})
            }
            Self::Retry { attempt, delay_ms } => {
                json!({"type": "request/retry", "attempt": attempt, "delay_ms": delay_ms})
            }
            Self::Notice { text } => json!({"type": "notice", "text": text}),
            Self::StopBlocked { reason } => json!({"type": "stop/blocked", "reason": reason}),
            Self::Fallback { from, to, reason } => {
                json!({"type": "request/fallback", "from": from, "to": to, "reason": reason})
            }
            Self::Steered { text } => json!({"type": "steered", "text": text}),
            Self::ApprovalRequest { id, name, summary, scope } => {
                json!({"type": "approval/request", "id": id, "name": name, "summary": summary, "scope": scope})
            }
            Self::CardClosed { id, kind } => json!({"type": "card/closed", "id": id, "kind": kind}),
            Self::SubagentStart { session, kind, description } => {
                json!({"type": "subagent/start", "session": session, "kind": kind, "description": description})
            }
            Self::SubagentProgress { session, steps, tool_calls, last_tool, detail } => json!({
                "type": "subagent/progress",
                "session": session,
                "steps": steps,
                "tool_calls": tool_calls,
                "last_tool": last_tool,
                "detail": detail
            }),
            Self::SessionHandoff { from, to } => json!({"type": "session/handoff", "from": from, "to": to}),
            Self::StepEnd { turn, step, usage } => {
                json!({"type": "step/end", "turn": turn, "step": step, "usage": usage})
            }
            Self::TurnEnd { turn, reason } => json!({"type": "turn/end", "turn": turn, "reason": reason.as_str()}),
        }
    }

    /// [`to_json`](Self::to_json) 의 역. 데몬 SSE 를 받는 클라이언트가 쓴다. 모르는 형식이면 None.
    pub fn from_json(v: &serde_json::Value) -> Option<Self> {
        use serde_json::from_value;
        let u = |k: &str| v[k].as_u64();
        let s = |k: &str| v[k].as_str().map(str::to_string);
        Some(match v["type"].as_str()? {
            "turn/start" => Self::TurnStart { turn: u("turn")? },
            "step/start" => Self::StepStart { turn: u("turn")?, step: u("step")? },
            "text" => Self::Text(s("text")?),
            "reasoning" => Self::Reasoning(s("text")?),
            "tool/call" => Self::ToolCall(ToolCall { id: s("id")?, name: s("name")?, arguments: s("arguments")? }),
            "tool/result" => Self::ToolResult {
                call_id: s("id")?,
                name: s("name")?,
                outcome: from_value(v["outcome"].clone()).ok()?,
                content: s("content")?,
            },
            "request/error" => Self::RequestError {
                attempt: u("attempt")? as u32,
                code: from_value(v["code"].clone()).ok()?,
                message: s("message")?,
            },
            "request/retry" => Self::Retry { attempt: u("attempt")? as u32, delay_ms: u("delay_ms")? },
            "notice" => Self::Notice { text: s("text")? },
            "stop/blocked" => Self::StopBlocked { reason: s("reason")? },
            "request/fallback" => Self::Fallback { from: s("from")?, to: s("to")?, reason: s("reason")? },
            "steered" => Self::Steered { text: s("text")? },
            "approval/request" => {
                Self::ApprovalRequest { id: s("id")?, name: s("name")?, summary: s("summary")?, scope: s("scope") }
            }
            "card/closed" => Self::CardClosed { id: s("id")?, kind: s("kind").unwrap_or_default() },
            "subagent/start" => Self::SubagentStart {
                session: s("session")?,
                kind: s("kind")?,
                description: s("description").unwrap_or_default(),
            },
            "subagent/progress" => Self::SubagentProgress {
                session: s("session")?,
                steps: u("steps")?,
                tool_calls: u("tool_calls")?,
                last_tool: s("last_tool").unwrap_or_default(),
                detail: s("detail").unwrap_or_default(),
            },
            "session/handoff" => Self::SessionHandoff { from: s("from")?, to: s("to")? },
            "step/end" => {
                Self::StepEnd { turn: u("turn")?, step: u("step")?, usage: from_value(v["usage"].clone()).ok()? }
            }
            "turn/end" => Self::TurnEnd { turn: u("turn")?, reason: TurnEndReason::parse(v["reason"].as_str()?)? },
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEndReason {
    Completed,
    Cancelled,
    MaxSteps,
    /// 같은 도구 호출이 같은 결과로 계속 반복돼 끊음
    Repeating,
    Failed,
}

impl TurnEndReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::MaxSteps => "max_steps",
            Self::Repeating => "repeating",
            Self::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Completed, Self::Cancelled, Self::MaxSteps, Self::Repeating, Self::Failed]
            .into_iter()
            .find(|r| r.as_str() == s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    Retry { delay_ms: u64 },
    GiveUp,
}

/// 도구 실행 전 판정
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreTool {
    Allow,
    /// 실행하지 않고 이 사유를 도구 오류로 돌려준다
    Deny(String),
    /// 사람에게 묻는다 (화면에 보일 요약). 답은 [`Agent::approver`] 가 기다린다.
    Ask(String),
}

/// 사람의 답
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approval {
    Allow,
    Deny(String),
}

/*
 * 변경 전 정책: 컨텍스트 정리는 턴이 끝난 뒤(하네스)이거나 넘친 뒤(복구)에만 했다. 턴 도중에는 체크가 없어
 *   긴 에이전틱 턴이 턴 안에서 창을 넘겼다.
 * 변경 후 정책: 요청 직전에 부르는 ContextGuard 확장점을 둔다. 세션을 고칠 수 있어(압축 이벤트 기록) Hook 으로는
 *   못 하는 일이라, 루프는 내용물을 모르는 채 하네스가 넣은 guard 를 부르기만 한다 (설계 원칙 3의 예외).
 * 변경 이유: 턴 중간에도 압축 체크를 넣게 (소유자 요청 2026-11-20).
 * 영향 범위: guard 를 넣은 Agent(Runner·서브에이전트)의 매 모델 요청 직전. 없으면(None) 전과 같다.
 */
/// 요청 직전 컨텍스트 정리(압축 등). 세션 가변 접근이 필요해 Hook 이 아니라 이 확장점으로 붙인다.
pub trait ContextGuard: Send + Sync {
    fn before_request<'a>(&'a self, session: &'a mut Session) -> BoxFuture<'a, ()>;
}

/// 승인 요청의 답을 기다리는 쪽 (화면·데몬이 답을 넣는다)
pub trait Approver: Send + Sync {
    /// `id` = 도구 호출 id. [`PreTool::Ask`] 를 낸 훅이 미리 등록해 둔다.
    fn wait<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Approval>;
}

/// 확장 지점. 기본 구현은 아무것도 하지 않는다.
pub trait Hook: Send + Sync {
    /// 요청 실패 시. 하나라도 Retry 를 주면 첫 번째 Retry 를 따른다.
    fn on_request_error(&self, _failure: &LlmFailure, _attempt: u32) -> RetryDecision {
        RetryDecision::GiveUp
    }
    /// 도구 실행 직전. 하나라도 Deny 면 실행하지 않는다.
    fn pre_tool<'a>(&'a self, _call: &'a ToolCall) -> BoxFuture<'a, PreTool> {
        Box::pin(async { PreTool::Allow })
    }
    /// 도구 결과가 세션에 기록되기 전 (spill, 훅 피드백 등). 결과를 바꿀 수 있다.
    fn post_tool<'a>(&'a self, _call: &'a ToolCall, output: ToolOutput) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move { output })
    }
    /// 모델이 도구 호출 없이 턴을 끝내려 할 때. `Some(사유)` 면 끝내지 않고 사유를 사용자 메시지로 남겨
    /// 이어서 돈다. `active` 는 이번 턴에 이미 막힌 적이 있는지 (Claude Code `stop_hook_active`).
    fn on_stop<'a>(&'a self, _active: bool, _last_text: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
}

/// 한 턴에서 stop 훅이 종료를 막을 수 있는 최대 횟수 (잘못 만든 훅의 무한 반복 방지)
pub const MAX_STOP_BLOCKS: u32 = 2;

/// 같은 호출이 같은 결과로 이 횟수째 오면 실행하지 않고 모델에게 방향을 바꾸라고 돌려준다
pub const REPEAT_WARN: u32 = 3;
/// 이 횟수째면 턴을 끝낸다
pub const REPEAT_STOP: u32 = 5;

/*
 * 변경 전 정책: 같은 도구 호출이 반복돼도 step 한도(기본 24)까지 그대로 실행했다.
 * 변경 후 정책: 한 턴 안에서 직전 단계와 호출(이름·인자)이 같고 결과까지 같으면 연속 횟수를 센다.
 *   3번째부터는 실행하지 않고 "반복 중이니 다른 방법을 쓰거나 막힌 이유를 보고하라" 는 오류 결과를 돌려주고,
 *   5번째면 턴을 Repeating 으로 끝낸다. 호출이나 결과가 하나라도 다르면 다시 1부터 센다.
 * 변경 이유: step 한도를 없앴으니(무제한) 약한 모델이 같은 호출에 갇히면 토큰을 끝없이 쓴다. 결과가 바뀌는 대기·폴링이나
 *   수정 뒤 같은 테스트를 다시 돌리는 정상 작업은 걸리지 않게 "연속 + 같은 결과" 만 센다.
 * 영향 범위: 모든 provider 의 도구 단계. 막힌 호출도 call/result 짝은 맞춰 세션에 남는다.
 */
#[derive(Default)]
struct Repeats {
    calls: Vec<(String, String)>,
    results: Vec<(Outcome, String)>,
    count: u32,
}

impl Repeats {
    fn signature(calls: &[ToolCall]) -> Vec<(String, String)> {
        calls.iter().map(|c| (c.name.clone(), c.arguments.clone())).collect()
    }

    /// 이번 호출을 실행하지 않고 막을지. 막으면 횟수를 올린다.
    fn block(&mut self, sig: &[(String, String)]) -> bool {
        if self.count + 1 >= REPEAT_WARN && self.calls == sig {
            self.count += 1;
            return true;
        }
        false
    }

    /// 실행한 결과를 기록한다
    fn record(&mut self, sig: Vec<(String, String)>, results: &[(Outcome, ToolOutput)]) {
        let results: Vec<_> = results.iter().map(|(o, out)| (*o, out.content.clone())).collect();
        self.count = if self.calls == sig && self.results == results { self.count + 1 } else { 1 };
        self.calls = sig;
        self.results = results;
    }
}

#[derive(Clone, Default)]
pub struct Cancel(Arc<(AtomicBool, Notify)>);

impl Cancel {
    pub fn cancel(&self) {
        self.0.0.store(true, Ordering::SeqCst);
        self.0.1.notify_waiters();
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.0.load(Ordering::SeqCst)
    }
    pub async fn cancelled(&self) {
        loop {
            let notified = self.0.1.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

/// 턴이 도는 중에 사용자가 끼워 넣은 말 (steer). 루프가 모델 스트리밍을 끊거나 다음 도구 그룹을 건너뛰고 사용자 메시지로 넣는다.
#[derive(Default)]
pub struct Steer {
    queue: std::sync::Mutex<Vec<String>>,
    notify: tokio::sync::Notify,
}

impl Steer {
    pub fn push(&self, text: impl Into<String>) {
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).push(text.into());
        self.notify.notify_waiters();
    }

    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.queue.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn has_pending(&self) -> bool {
        !self.queue.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// 새 steer 가 들어올 때까지 기다린다 (이미 대기 중이면 즉시 반환).
    pub async fn arrived(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.has_pending() {
                return;
            }
            notified.await;
        }
    }
}

async fn steer_arrived(steer: Option<&Steer>) {
    match steer {
        Some(s) => s.arrived().await,
        None => std::future::pending().await,
    }
}

#[derive(Debug, Clone)]
pub struct LoopConfig {
    pub model: String,
    /// 한 턴의 모델 요청 상한. 0 이면 무제한
    pub max_steps: u64,
    pub max_parallel: usize,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    /// None 이면 provider 기본값
    pub effort: Option<Effort>,
    /// 모델별 요청 필드·beta 헤더
    pub request_extra: serde_json::Map<String, serde_json::Value>,
    pub betas: Vec<String>,
}

impl LoopConfig {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            max_steps: 0,
            max_parallel: 10,
            max_tokens: None,
            temperature: None,
            effort: None,
            request_extra: serde_json::Map::new(),
            betas: vec![],
        }
    }

    /// 요청 헤더에 남길 파라미터. 모델에 영향을 주는 값은 전부 기록한다.
    fn params(&self, api: &str) -> serde_json::Value {
        serde_json::json!({
            "api": api,
            "effort": self.effort.map(Effort::as_str),
            "extra": self.request_extra,
            "betas": self.betas,
            "max_tokens": self.max_tokens,
            "temperature": self.temperature,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnResult {
    pub turn: u64,
    pub reason: TurnEndReason,
    /// 마지막 assistant 텍스트
    pub text: String,
    pub usage: Usage,
    pub steps: u64,
}

#[derive(Debug)]
pub enum LoopError {
    Session(SessionError),
    Llm(LlmFailure),
}

impl std::error::Error for LoopError {}

impl std::fmt::Display for LoopError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Session(e) => write!(f, "session: {e}"),
            Self::Llm(e) => write!(f, "llm: {e}"),
        }
    }
}

impl From<SessionError> for LoopError {
    fn from(e: SessionError) -> Self {
        Self::Session(e)
    }
}

pub type Emit<'a> = &'a (dyn Fn(AgentEvent) + Send + Sync);

/// 소유형 화면 싱크. 턴 밖(서브에이전트 진행 등)에서도 같은 싱크로 이벤트를 흘릴 때 쓴다.
pub type SharedEmit = Arc<dyn Fn(AgentEvent) + Send + Sync>;

pub struct Agent {
    pub provider: Arc<dyn Provider>,
    pub tools: Registry,
    pub hooks: Vec<Arc<dyn Hook>>,
    pub config: LoopConfig,
    /// [`PreTool::Ask`] 의 답을 기다리는 곳. 없으면 묻는 호출은 거절된다.
    pub approver: Option<Arc<dyn Approver>>,
    /// 턴 도중에 들어온 사용자 말. 없으면 끼워 넣지 않는다.
    pub steer: Option<Arc<Steer>>,
    /// 매 모델 요청 직전 컨텍스트 정리(압축 등). 없으면 부르지 않는다.
    pub context_guard: Option<Arc<dyn ContextGuard>>,
}

enum Attempted {
    Done(Completion),
    Cancelled(String),
    Steered(String),
    Failed(LlmFailure),
}

impl Agent {
    /// `input` 이 None 이면 사용자 입력 없이 이어서 돈다 (압축 후 재개 등).
    pub async fn run_turn(
        &self,
        session: &mut Session,
        input: Option<&str>,
        emit: Emit<'_>,
        cancel: &Cancel,
    ) -> Result<TurnResult, LoopError> {
        self.run_turn_with(session, input, vec![], emit, cancel).await
    }

    /// 그림을 붙인 사용자 입력으로 한 턴 (`images` 는 `input` 이 있을 때만 쓴다)
    pub async fn run_turn_with(
        &self,
        session: &mut Session,
        input: Option<&str>,
        images: Vec<xita_llm::Image>,
        emit: Emit<'_>,
        cancel: &Cancel,
    ) -> Result<TurnResult, LoopError> {
        let turn = session.turns() + 1;
        session.append(Event::TurnStart { turn })?;
        emit(AgentEvent::TurnStart { turn });
        /*
         * 지난 턴이 남긴 짝 없는 도구 호출 맞추기 (새, 2026-12-05)
         * 변경 전 정책: 짝 맞추기는 이 루프가 살아서 취소·실패를 볼 때만 했다. 턴을 돌던 프로세스가 강제로 죽으면(워커 SIGKILL·크래시)
         *   로그에 결과 없는 도구 호출이 남았고, 다음 턴이 그대로 보내 provider 가 요청을 거절했다.
         * 변경 후 정책: 턴을 시작할 때 모델에 보이는 짝 없는 호출마다 TOOL_OUTCOME_UNKNOWN 결과를 로그에 덧붙인다(사용자 말보다 앞).
         *   기존 로그는 고치지 않고 덧붙이기만 하므로 요청은 여전히 로그만으로 재현된다. 결과를 모르는 도구는 다시 돌리지 않는다.
         * 변경 이유: 워커 강제 종료 뒤 다음 턴이 깨지지 않게 (사용자 2026-12-05, 할 일 xita-c-mx8v0uofyvu).
         * 영향 범위: 짝 없는 호출이 남은 세션의 다음 턴. 보통 세션은 덧붙일 것이 없어 그대로다.
         */
        for call in session.unpaired_tool_calls() {
            session.append(Event::ToolResult {
                call_id: call.id,
                name: call.name,
                content: "the previous turn stopped before this tool returned; result unknown".into(),
                outcome: Outcome::ToolOutcomeUnknown,
            })?;
        }
        if let Some(text) = input {
            session.append(Event::User { text: text.to_string(), images })?;
        }
        let params = self.config.params(self.provider.api());

        let mut total = Usage::default();
        let mut last_text = String::new();
        let mut stop_blocks = 0u32;
        let mut repeats = Repeats::default();
        let specs = self.tools.specs();

        let limit = self.config.max_steps;
        for step in (1..).take_while(|s| limit == 0 || *s <= limit) {
            if cancel.is_cancelled() {
                return self.end(session, emit, turn, TurnEndReason::Cancelled, last_text, total, step - 1);
            }
            session.append(Event::StepStart { turn, step })?;
            emit(AgentEvent::StepStart { turn, step });
            session.ensure_header(self.provider.id(), &self.config.model, &specs, &params)?;
            // 요청 직전 컨텍스트 정리 — 압축 이벤트가 먼저 기록되고 요청은 그 뒤 messages() 로 만든다 (model-visible = logged)
            if let Some(g) = &self.context_guard {
                g.before_request(session).await;
            }

            let req = Request {
                model: self.config.model.clone(),
                messages: session.messages().to_vec(),
                tools: specs.clone(),
                max_tokens: self.config.max_tokens,
                temperature: self.config.temperature,
                effort: self.config.effort,
                extra: self.config.request_extra.clone(),
                betas: self.config.betas.clone(),
            };

            let completion = match self.request(session, &req, emit, cancel).await? {
                Attempted::Done(c) => c,
                Attempted::Cancelled(partial) => {
                    if !partial.is_empty() {
                        session.append(Event::Assistant {
                            text: partial.clone(),
                            tool_calls: vec![],
                            usage: Usage::default(),
                            reasoning: None,
                            effort: None,
                        })?;
                        last_text = partial;
                    }
                    session.append(Event::StepEnd { turn, step })?;
                    return self.end(session, emit, turn, TurnEndReason::Cancelled, last_text, total, step);
                }
                Attempted::Steered(partial) => {
                    if !partial.is_empty() {
                        session.append(Event::Assistant {
                            text: partial.clone(),
                            tool_calls: vec![],
                            usage: Usage::default(),
                            reasoning: None,
                            effort: None,
                        })?;
                        last_text = partial;
                    }
                    session.append(Event::StepEnd { turn, step })?;
                    emit(AgentEvent::StepEnd { turn, step, usage: Usage::default() });
                    if !cancel.is_cancelled() {
                        self.steer_in(session, emit)?;
                    }
                    continue;
                }
                Attempted::Failed(f) => {
                    session.append(Event::StepEnd { turn, step })?;
                    self.end(session, emit, turn, TurnEndReason::Failed, last_text, total, step)?;
                    return Err(LoopError::Llm(f));
                }
            };

            add_usage(&mut total, &completion.usage);
            last_text = completion.text.clone();
            session.append(Event::Assistant {
                text: completion.text.clone(),
                tool_calls: completion.tool_calls.clone(),
                usage: completion.usage.clone(),
                reasoning: completion.reasoning.clone(),
                effort: completion.effort_sent.clone(),
            })?;

            if completion.tool_calls.is_empty() {
                session.append(Event::StepEnd { turn, step })?;
                emit(AgentEvent::StepEnd { turn, step, usage: completion.usage });
                // 답하는 사이 들어온 steer 가 있으면 끝내지 않고 이어서 답한다
                if !cancel.is_cancelled() && (limit == 0 || step < limit) && self.steer_in(session, emit)? {
                    continue;
                }
                if stop_blocks < MAX_STOP_BLOCKS
                    && (limit == 0 || step < limit)
                    && !cancel.is_cancelled()
                    && let Some(reason) = self.stop_reason(stop_blocks > 0, &last_text).await
                {
                    // 모델에게 보이는 사유는 사용자 메시지로 기록한다 (model-visible = logged)
                    stop_blocks += 1;
                    session.append(Event::User { text: reason.clone(), images: vec![] })?;
                    emit(AgentEvent::StopBlocked { reason });
                    continue;
                }
                return self.end(session, emit, turn, TurnEndReason::Completed, last_text, total, step);
            }

            for call in &completion.tool_calls {
                emit(AgentEvent::ToolCall(call.clone()));
            }
            let sig = Repeats::signature(&completion.tool_calls);
            let results = if repeats.block(&sig) {
                let msg = format!(
                    "not run: you made this exact call {} times in a row and got the same result each time. \
                     Repeating it will not change anything. Try a different approach, or stop and report what is blocking you.",
                    repeats.count
                );
                completion.tool_calls.iter().map(|_| (Outcome::Error, ToolOutput::error(msg.clone()))).collect()
            } else {
                let results = self.run_tools(&completion.tool_calls, emit, cancel).await;
                repeats.record(sig, &results);
                results
            };
            for (call, (outcome, output)) in completion.tool_calls.iter().zip(results) {
                let mut output = output;
                for h in &self.hooks {
                    output = h.post_tool(call, output).await;
                }
                session.append(Event::ToolResult {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    content: output.content.clone(),
                    outcome,
                })?;
                emit(AgentEvent::ToolResult {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    outcome,
                    content: output.content,
                });
            }
            if !cancel.is_cancelled() {
                self.steer_in(session, emit)?;
            }
            session.append(Event::StepEnd { turn, step })?;
            emit(AgentEvent::StepEnd { turn, step, usage: completion.usage });
            if cancel.is_cancelled() {
                return self.end(session, emit, turn, TurnEndReason::Cancelled, last_text, total, step);
            }
            if repeats.count >= REPEAT_STOP {
                return self.end(session, emit, turn, TurnEndReason::Repeating, last_text, total, step);
            }
        }
        let steps = self.config.max_steps;
        self.end(session, emit, turn, TurnEndReason::MaxSteps, last_text, total, steps)
    }

    /*
     * 변경 전 정책: 턴이 도는 동안 사용자 말은 받지 않았다 (화면이 "Esc 로 멈춘 뒤 보내 주세요" 로 거절).
     * 변경 후 정책: steer 함에 들어온 말을 도구 결과 뒤·답이 끝난 직후에 사용자 메시지로 넣고 다음 요청에 보낸다.
     * 변경 이유: 대화 중 추가 메시지를 지금 턴에 끼워 넣는 steer 를 고를 수 있게 (사용자 요청).
     * 영향 범위: steer 함이 있는 Agent (harness Runner). 서브에이전트·테스트 Agent 는 None 이라 그대로.
     */
    /// steer 함의 말을 사용자 메시지로 넣는다. 넣은 게 있으면 true
    fn steer_in(&self, session: &mut Session, emit: Emit<'_>) -> Result<bool, LoopError> {
        let texts = self.steer.as_ref().map(|s| s.take()).unwrap_or_default();
        for text in &texts {
            session.append(Event::User { text: text.clone(), images: vec![] })?;
            emit(AgentEvent::Steered { text: text.clone() });
        }
        Ok(!texts.is_empty())
    }

    /// 첫 번째로 막은 훅의 사유
    async fn stop_reason(&self, active: bool, last_text: &str) -> Option<String> {
        for h in &self.hooks {
            if let Some(reason) = h.on_stop(active, last_text).await {
                return Some(reason);
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn end(
        &self,
        session: &mut Session,
        emit: Emit<'_>,
        turn: u64,
        reason: TurnEndReason,
        text: String,
        usage: Usage,
        steps: u64,
    ) -> Result<TurnResult, LoopError> {
        session.append(Event::TurnEnd { turn, reason: reason.as_str().into() })?;
        emit(AgentEvent::TurnEnd { turn, reason });
        Ok(TurnResult { turn, reason, text, usage, steps })
    }

    async fn request(
        &self,
        session: &mut Session,
        req: &Request,
        emit: Emit<'_>,
        cancel: &Cancel,
    ) -> Result<Attempted, LoopError> {
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let partial = Mutex::new(String::new());
            let sink = |e: StreamEvent| {
                if let StreamEvent::Text(t) = &e {
                    partial.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push_str(t);
                    emit(AgentEvent::Text(t.clone()));
                } else if let StreamEvent::Reasoning(r) = e {
                    emit(AgentEvent::Reasoning(r));
                }
            };
            /* 스트리밍 중 steer 즉시 인터럽트 (변경, 2026-12-18)
             * 변경 전 정책: 모델 요청 중에는 cancel 만 감시해 긴 추론·응답이 끝날 때까지 steer 가 반영되지 않았다.
             * 변경 후 정책: 모델 스트리밍·추론 중 steer 가 도착하면 요청을 즉시 중단(Attempted::Steered)하고
             *   지금까지 받은 부분 텍스트(있다면) 뒤에 steer 메시지를 붙여 다음 스텝으로 이어간다.
             *   cancel 이 최우선이며, 이미 완료된 응답은 그대로 받는다(biased).
             * 변경 이유: 작업이나 추론을 오래 물고 있을 때 사용자가 즉시 방향을 틀 수 있게 한다.
             * 영향 범위: steer 함이 있는 Agent 의 모델 요청 단계. 서브에이전트·테스트(steer: None)는 영향 없음.
             */
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(Attempted::Cancelled(partial.into_inner().expect("partial lock"))),
                r = self.provider.complete(req, &sink) => r,
                () = steer_arrived(self.steer.as_deref()) => {
                    return Ok(Attempted::Steered(partial.into_inner().expect("partial lock")));
                }
            };
            let failure = match result {
                Ok(c) => return Ok(Attempted::Done(c)),
                Err(f) => f,
            };
            /* 넘침 거절은 조용히 (정책 변경, 2026-12-06)
             * 변경 전 정책: 모든 실패를 assistant/attempt 기록 + request/error 오류 줄로 보였다 — ContextOverflow 는
             *   하네스가 예산 학습·압축·재시도로 바로 복구하는데도 붉은 오류 줄이 먼저 떴다.
             * 변경 후 정책: ContextOverflow 는 시도 기록·오류 줄을 만들지 않는다 — 복구가 성공하면 Notice 한 줄,
             *   실패하면 handoff·턴 종료 안내가 뒤따른다.
             * 변경 이유: 자동 복구되는 일을 오류로 보여 혼란 (소유자 2026-12-06: "시도 줄 덧그리기").
             * 영향 범위: ContextOverflow 의 화면 표시와 assistant/attempt 기록뿐. 다른 실패는 그대로다. */
            if failure.code != FailureCode::ContextOverflow {
                session.append(Event::Attempt { attempt, failure: failure.to_string() })?;
                emit(AgentEvent::RequestError { attempt, code: failure.code, message: failure.message.clone() });
            }
            let decision = self
                .hooks
                .iter()
                .map(|h| h.on_request_error(&failure, attempt))
                .find(|d| matches!(d, RetryDecision::Retry { .. }))
                .unwrap_or(RetryDecision::GiveUp);
            match decision {
                RetryDecision::GiveUp => return Ok(Attempted::Failed(failure)),
                RetryDecision::Retry { delay_ms } => {
                    emit(AgentEvent::Retry { attempt, delay_ms });
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                        () = cancel.cancelled() => return Ok(Attempted::Cancelled(String::new())),
                    }
                }
            }
        }
    }

    /// 호출 순서대로 결과를 돌려준다. 연속 Safe 는 묶어서 병렬, Exclusive 는 단독.
    /*
     * 변경 전 정책: pre_tool 훅은 허용·거절만 했다. 사람에게 물어볼 방법이 없었다.
     * 변경 후 정책: 훅이 `Ask(요약)` 을 내면 ApprovalRequest 이벤트를 화면에 보내고 [`Approver`] 의 답을 기다린다.
     *   허용이면 실행, 거절이면 사유를 도구 오류로 돌려준다. 기다리는 곳이 없으면 거절. 취소하면 기다림도 끝난다.
     * 변경 이유: 파일 수정·셸 실행 전에 확인받는 ask 모드 (사용자 요청 — 빠진 기본기).
     * 영향 범위: 훅이 Ask 를 낼 때만. 기존 훅(허용·거절)은 그대로다.
     */
    /*
     * 변경 전 정책: 도구가 패닉하면 턴 전체가 같이 죽었다. 턴 끝 알림이 오지 않아 화면은 스피너만 계속 돌았다.
     * 변경 후 정책: 도구 실행의 패닉을 잡아 그 호출만 도구 오류("the tool crashed (xita bug): …")로 돌려주고 턴은 이어 간다.
     * 변경 이유: web_fetch 가 한글 페이지에서 패닉해 xita cli 가 멈춘 것처럼 보였다 (사용자 제보).
     * 영향 범위: 모든 도구 호출. 패닉하지 않는 도구는 그대로다. 패닉 메시지는 프로세스의 패닉 훅으로도 그대로 간다.
     */
    async fn run_tools(&self, calls: &[ToolCall], emit: Emit<'_>, cancel: &Cancel) -> Vec<(Outcome, ToolOutput)> {
        let parsed: Vec<_> = calls
            .iter()
            .map(|c| {
                let tool = self.tools.get(&c.name);
                let args = serde_json::from_str::<serde_json::Value>(&c.arguments);
                let conc = match (&tool, &args) {
                    (Some(t), Ok(a)) => t.concurrency(a),
                    // 실행하지 않을 호출(모르는 도구·깨진 인자)은 Safe 로 둬도 부작용이 없다
                    _ => Concurrency::Safe,
                };
                (tool, args, conc)
            })
            .collect();

        let mut groups: Vec<Vec<usize>> = Vec::new();
        for (i, (_, _, conc)) in parsed.iter().enumerate() {
            match (conc, groups.last_mut()) {
                (Concurrency::Safe, Some(g)) if g.iter().all(|&j| parsed[j].2 == Concurrency::Safe) => g.push(i),
                _ => groups.push(vec![i]),
            }
        }

        let mut out: Vec<Option<(Outcome, ToolOutput)>> = vec![None; calls.len()];
        /* 도구 그룹 경계에서 steer 반영 (변경, 2026-12-18)
         * 변경 전 정책: run_tools 는 cancel 만 확인해 steer 가 들어와도 남은 도구 그룹을 끝까지 다 실행했다.
         * 변경 후 정책: 이미 시작된 그룹은 부작용 안전을 위해 마무리하되, 다음 그룹을 시작하기 전에
         *   대기 중인 steer 가 있으면 남은 도구들은 실행하지 않고 AbortedBeforeDispatch 로 짝을 맞춘 뒤
         *   바로 steer 메시지와 함께 다음 모델 요청으로 넘긴다.
         * 변경 이유: 여러 도구가 연속 실행되는 동안 steer 가 오래 밀리는 문제를 줄인다.
         * 영향 범위: steer 함이 있는 Agent 의 도구 배치 실행. 실행 중인 단일 도구는 중단하지 않는다.
         */
        for group in groups {
            if cancel.is_cancelled() {
                for i in group {
                    out[i] =
                        Some((Outcome::AbortedBeforeDispatch, ToolOutput::error("cancelled before the tool started")));
                }
                continue;
            }
            if self.steer.as_deref().is_some_and(Steer::has_pending) {
                for i in group {
                    out[i] = Some((
                        Outcome::AbortedBeforeDispatch,
                        ToolOutput::error("skipped before starting because the user sent a steer message"),
                    ));
                }
                continue;
            }
            let run = futures::stream::iter(group.iter().copied())
                .map(|i| {
                    let (tool, args, _) = &parsed[i];
                    let name = &calls[i].name;
                    async move {
                        let r = match (tool, args) {
                            (None, _) => (Outcome::Error, ToolOutput::error(format!("unknown tool: {name}"))),
                            (_, Err(e)) => {
                                (Outcome::Error, ToolOutput::error(format!("arguments are not valid JSON: {e}")))
                            }
                            (Some(t), Ok(a)) => {
                                let mut denied = None;
                                for h in &self.hooks {
                                    match h.pre_tool(&calls[i]).await {
                                        PreTool::Allow => {}
                                        PreTool::Deny(reason) => {
                                            denied = Some(reason);
                                            break;
                                        }
                                        PreTool::Ask(summary) => {
                                            emit(AgentEvent::ApprovalRequest {
                                                id: calls[i].id.clone(),
                                                name: name.clone(),
                                                summary,
                                                scope: None,
                                            });
                                            let answer = match &self.approver {
                                                Some(a) => a.wait(&calls[i].id).await,
                                                None => {
                                                    Approval::Deny("approval needed but nobody can answer here".into())
                                                }
                                            };
                                            if let Approval::Deny(reason) = answer {
                                                denied = Some(format!("the owner declined: {reason}"));
                                                break;
                                            }
                                        }
                                    }
                                }
                                match denied {
                                    Some(reason) => {
                                        (Outcome::Error, ToolOutput::error(format!("blocked by harness: {reason}")))
                                    }
                                    None => {
                                        let o = std::panic::AssertUnwindSafe(t.execute(a.clone()))
                                            .catch_unwind()
                                            .await
                                            .unwrap_or_else(|p| {
                                                ToolOutput::error(format!(
                                                    "the tool crashed (xita bug): {}",
                                                    panic_text(p.as_ref())
                                                ))
                                            });
                                        (if o.is_error { Outcome::Error } else { Outcome::Ok }, o)
                                    }
                                }
                            }
                        };
                        (i, r)
                    }
                })
                .buffer_unordered(self.config.max_parallel.max(1))
                .collect::<Vec<_>>();
            tokio::select! {
                done = run => {
                    for (i, r) in done {
                        out[i] = Some(r);
                    }
                }
                () = cancel.cancelled() => {
                    for i in group {
                        out[i] = Some((Outcome::ToolOutcomeUnknown, ToolOutput::error("cancelled while running; result unknown")));
                    }
                }
            }
        }
        out.into_iter()
            .map(|r| r.unwrap_or((Outcome::ToolNotStarted, ToolOutput::error("tool did not start"))))
            .collect()
    }
}

/// 패닉 값에서 메시지를 꺼낸다 (`panic!` 은 &str 이나 String 을 싣는다)
/*
 * 변경 전 정책: 패닉은 프로세스를 끝냈고, std Mutex 는 `.lock().expect(..)` 로 잠갔다.
 * 변경 후 정책: 도구·턴·명령·화면의 패닉을 잡아 계속 돈다. 그래서 잠근 채 패닉한 Mutex(독이 든 잠금)도 다음 잠금에서
 *   패닉하지 않고 안의 값을 그대로 쓴다 (`unwrap_or_else(PoisonError::into_inner)`, 모든 크레이트).
 * 변경 이유: 패닉 하나가 잠금을 타고 계속 번져 기능이 줄줄이 죽지 않게 (사용자 요청: 어떤 경로로도 터지지 않게).
 * 영향 범위: 패닉 뒤의 잠금만. 패닉이 없으면 동작은 같다.
 */
pub fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic".into())
}

fn add_usage(total: &mut Usage, u: &Usage) {
    total.input_tokens += u.input_tokens;
    total.output_tokens += u.output_tokens;
    total.cache_read_tokens += u.cache_read_tokens;
    total.cache_write_tokens += u.cache_write_tokens;
    total.add_cost(u.cost_usd);
}

#[cfg(test)]
mod tests;
