//! 에이전트가 사용자에게 묻는 객관식 질문 — `ask_user` 도구.
//!
//! 질문을 위한 이벤트는 따로 없다. 화면은 이미 받는 `tool/call`(이름 `ask_user`, 인자 = 질문)을 보고 그 호출 id 로
//! 입력창 자리에 질문 카드를 띄우고, 답을 [`Questions::answer`] 로 넣는다 (데몬 `POST /v1/sessions/{id}/answer`,
//! xita cli Local 은 직접). 같은 id 의 `tool/result` 가 오면 카드를 닫는다.
//! 도구는 자기 호출 id 를 모르므로 실행 직전 [`ArmHook`] 이 id 를 적어 두고, 도구가 같은 인자로 찾아 간다
//! (도구가 Exclusive 라 둘이 섞여 돌지 않는다). 답이 도구 실행보다 먼저 와도(앞의 도구가 도는 동안 답함) 잃지 않는다.
//! 사람이 답할 화면이 없거나(attended 아님) 무인 처리(hands-off) 중이면 기다리지 않고 바로 돌아온다.
//!
//! ## Model Experience
//! - What the model sees: `ask_user` 도구 스키마 하나, 그리고 그 결과 — 소유자가 고른 답·직접 쓴 답, 답하지 않음, 답할 사람 없음.
//! - Token effect: 도구 스키마(약 400 토큰)가 모든 요청의 도구 목록에 더해진다. 결과는 질문당 두 줄 안팎.
//! - KV Cache effect: 도구 목록이 한 번 바뀐다(이름순 고정이라 그 뒤로는 그대로). 질문·답은 보통의 도구 호출·결과로 기록된다.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use xita_llm::{BoxFuture, ToolCall, ToolSpec};
use xita_loop::{Hook, PreTool};
use xita_tools::{Tool, ToolOutput};

use crate::permissions::Approvals;

/// 도구 이름 (화면이 `tool/call` 에서 이 이름을 보고 질문 카드를 띄운다)
pub const TOOL: &str = "ask_user";
/// 끝난 질문·먼저 온 답을 기억하는 개수 (오래된 것부터 버린다)
const KEEP: usize = 32;

/// 질문 하나의 답: 고른 선택지 label 들과 직접 쓴 말
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Answer {
    #[serde(default)]
    pub selected: Vec<String>,
    #[serde(default)]
    pub text: Option<String>,
}

/// 화면의 답
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// 질문마다 하나씩 (질문 순서대로)
    Answers(Vec<Answer>),
    /// 답하지 않고 닫았다
    Dismissed,
}

/// 기다리는 질문들. [`Approvals`] 안에 있어 Runner·데몬·xita cli 가 같은 것을 본다.
#[derive(Default)]
pub struct Questions {
    /// 호출 id → 답을 보낼 곳 (도구가 기다리는 중)
    pending: Mutex<HashMap<String, oneshot::Sender<Reply>>>,
    /// 실행 직전 적어 둔 호출 (정규화한 인자, 호출 id)
    armed: Mutex<VecDeque<(String, String)>>,
    /// 도구가 기다리기 전에 온 답 (호출 id, 답)
    early: Mutex<VecDeque<(String, Reply)>>,
    /// 끝난 질문 id (늦게 온 답을 받지 않게)
    done: Mutex<VecDeque<String>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 같은 인자를 같은 글자로 (키 순서·공백 차이를 없앤다)
fn canon(args: &str) -> String {
    serde_json::from_str::<Value>(args).map(|v| v.to_string()).unwrap_or_else(|_| args.to_string())
}

fn push_bounded<T>(q: &mut VecDeque<T>, v: T) {
    q.push_back(v);
    while q.len() > KEEP {
        q.pop_front();
    }
}

impl Questions {
    /// 실행 직전: 이 호출 id 를 적어 둔다 ([`ArmHook`])
    fn arm(&self, call: &ToolCall) {
        push_bounded(&mut lock(&self.armed), (canon(&call.arguments), call.id.clone()));
    }

    /// 도구가 자기 인자로 적어 둔 호출 id 를 찾아 간다
    fn take(&self, args: &Value) -> Option<String> {
        let key = args.to_string();
        let mut armed = lock(&self.armed);
        let i = armed.iter().position(|(k, _)| *k == key)?;
        armed.remove(i).map(|(_, id)| id)
    }

    /// 화면의 답을 넣는다. 그 질문이 기다리는 중이거나 아직 시작 전이면 true, 이미 끝난 질문이면 false
    pub fn answer(&self, id: &str, reply: Reply) -> bool {
        if let Some(tx) = lock(&self.pending).remove(id) {
            return tx.send(reply).is_ok();
        }
        if lock(&self.done).iter().any(|d| d == id) {
            return false;
        }
        let mut early = lock(&self.early);
        early.retain(|(e, _)| e != id);
        push_bounded(&mut early, (id.to_string(), reply));
        true
    }

    /// 답을 기다리는 질문 id (화면이 다시 붙었을 때 볼 수 있게)
    pub fn waiting(&self) -> Vec<String> {
        let mut v: Vec<String> = lock(&self.pending).keys().cloned().collect();
        v.sort();
        v
    }

    /// 이 질문의 답을 기다린다. 먼저 온 답이 있으면 바로 쓴다. 돌려준 [`Waiting`] 이 사라지면(취소) 기다림도 치운다
    pub fn open(&self, id: &str) -> (oneshot::Receiver<Reply>, Waiting<'_>) {
        let (tx, rx) = oneshot::channel();
        let early = {
            let mut e = lock(&self.early);
            e.iter().position(|(x, _)| x == id).and_then(|i| e.remove(i)).map(|(_, r)| r)
        };
        match early {
            Some(r) => {
                let _ = tx.send(r);
            }
            None => {
                lock(&self.pending).insert(id.to_string(), tx);
            }
        }
        (rx, Waiting { q: self, id: id.to_string() })
    }
}

/// 기다림 손잡이: 끝나거나 취소되면(future 를 버림) 기다리는 질문에서 빼고 끝난 질문으로 적는다
pub struct Waiting<'a> {
    q: &'a Questions,
    id: String,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        lock(&self.q.pending).remove(&self.id);
        push_bounded(&mut lock(&self.q.done), self.id.clone());
    }
}

#[derive(Debug, Deserialize)]
struct Args {
    questions: Vec<Question>,
}

#[derive(Debug, Deserialize)]
struct Question {
    question: String,
    #[serde(default)]
    header: Option<String>,
    options: Vec<Choice>,
    #[serde(default)]
    multi_select: bool,
}

#[derive(Debug, Deserialize)]
struct Choice {
    label: String,
    /// 에이전트가 가장 추천하는 선택지 — 화면이 배지로 보인다 (하네스는 검증만, 화면은 원본 인자에서 읽는다)
    #[serde(default)]
    #[allow(dead_code)]
    recommended: bool,
}

/// 인자 확인: 질문 1–4개, 질문마다 선택지 2–4개(label 이 비지 않고 겹치지 않음)
fn parse(args: &Value) -> Result<Args, String> {
    let a: Args = serde_json::from_value(args.clone()).map_err(|e| format!("invalid arguments: {e}"))?;
    if a.questions.is_empty() || a.questions.len() > 4 {
        return Err("ask 1 to 4 questions at a time".into());
    }
    for (i, q) in a.questions.iter().enumerate() {
        let n = i + 1;
        if q.question.trim().is_empty() {
            return Err(format!("question {n} is empty"));
        }
        if q.options.len() < 2 || q.options.len() > 4 {
            return Err(format!("question {n} needs 2 to 4 options (the owner can always type their own answer)"));
        }
        let mut seen = std::collections::HashSet::new();
        for o in &q.options {
            if o.label.trim().is_empty() || !seen.insert(o.label.trim()) {
                return Err(format!("question {n} has an empty or repeated option label"));
            }
        }
    }
    Ok(a)
}

const UNATTENDED: &str = "No one is here to answer (unattended run), so the question was not shown. \
    Proceed with the most sensible default and say what you assumed in your reply.";
const DISMISSED: &str = "The owner closed the question without answering. Don't ask it again; \
    proceed with the most sensible default and say what you assumed.";

/// 모델이 받는 답 글자: 질문마다 "N. 질문" 과 "→ 고른 것 — 직접 쓴 말"
fn reply_text(a: &Args, answers: &[Answer]) -> String {
    let mut out = String::from("The owner answered:");
    for (i, q) in a.questions.iter().enumerate() {
        let ans = answers.get(i).cloned().unwrap_or_default();
        let picked: Vec<&str> = ans.selected.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
        let text = ans.text.as_deref().map(str::trim).filter(|t| !t.is_empty());
        let line = match (picked.is_empty(), text) {
            (false, Some(t)) => format!("{} — {t}", picked.join(", ")),
            (false, None) => picked.join(", "),
            (true, Some(t)) => format!("(own answer) {t}"),
            (true, None) => "(no answer)".into(),
        };
        let head = q.header.as_deref().map(str::trim).filter(|h| !h.is_empty());
        out.push_str(&format!(
            "\n{}. {}{}\n   → {line}",
            i + 1,
            head.map(|h| format!("[{h}] ")).unwrap_or_default(),
            q.question.trim()
        ));
        if q.multi_select && picked.len() > 1 {
            out.push_str(" (several picked)");
        }
    }
    out
}

/// `ask_user` 도구
pub struct AskUser {
    pub approvals: Arc<Approvals>,
}

impl Tool for AskUser {
    fn spec(&self) -> ToolSpec {
        let option = json!({
            "type": "object",
            "properties": {
                "label": {"type": "string", "description": "1-5 words, shown as the choice"},
                "description": {"type": "string", "description": "what picking it means or its trade-off, one short sentence"},
                "recommended": {"type": "boolean", "description": "true for the option you recommend most; the card badges it"}
            },
            "required": ["label"],
            "additionalProperties": false
        });
        let question = json!({
            "type": "object",
            "properties": {
                "question": {"type": "string", "description": "the full question, in the owner's language"},
                "header": {"type": "string", "description": "very short topic label (max 12 characters)"},
                "options": {"type": "array", "items": option, "minItems": 2, "maxItems": 4},
                "multi_select": {"type": "boolean", "description": "true when several options can be picked together"}
            },
            "required": ["question", "options"],
            "additionalProperties": false
        });
        ToolSpec {
            name: TOOL.into(),
            description: "Ask the owner 1-4 multiple-choice questions and wait for the answer. Use it only when the answer \
                changes what you do and you cannot settle it from the request, the files or a sensible default \
                (which approach, which product, how far to go). Put the recommended option first and mark it \
                recommended: true so the card badges it. The owner can also \
                type their own answer or close the question. Don't use it to ask permission for tools (that is handled \
                for you), for facts you can look up, or to ask whether to continue work that is already in scope. \
                If no one is attending, it returns at once: then go on with a sensible default and say what you assumed."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {"questions": {"type": "array", "items": question, "minItems": 1, "maxItems": 4}},
                "required": ["questions"],
                "additionalProperties": false
            }),
        }
    }

    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a = match parse(&args) {
                Ok(a) => a,
                Err(e) => return ToolOutput::error(e),
            };
            if !self.approvals.attended() || self.approvals.hands_off() {
                return ToolOutput::ok(UNATTENDED);
            }
            // 실행 직전 훅이 적어 둔 호출 id — 없으면 이 질문을 띄울 화면이 없다 (훅 없이 도는 곳)
            let Some(id) = self.approvals.questions.take(&args) else { return ToolOutput::ok(UNATTENDED) };
            let (rx, _waiting) = self.approvals.questions.open(&id);
            match rx.await {
                Ok(Reply::Answers(ans)) => ToolOutput::ok(reply_text(&a, &ans)),
                Ok(Reply::Dismissed) => ToolOutput::ok(DISMISSED),
                Err(_) => ToolOutput::error("the question was closed before the owner answered"),
            }
        })
    }
}

/// 실행 직전에 `ask_user` 호출 id 를 적어 둔다 (도구는 자기 id 를 모른다). 다른 훅이 막으면 여기까지 오지 않는다
pub struct ArmHook(pub Arc<Approvals>);

impl Hook for ArmHook {
    fn pre_tool<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, PreTool> {
        Box::pin(async move {
            if call.name == TOOL {
                self.0.questions.arm(call);
            }
            PreTool::Allow
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::Mode;

    fn args() -> Value {
        json!({"questions": [
            {"question": "어느 방식으로 할까요?", "header": "방식", "options": [{"label": "A", "description": "빠름"}, {"label": "B"}]},
            {"question": "범위는?", "options": [{"label": "웹만"}, {"label": "전부"}], "multi_select": true}
        ]})
    }

    fn call(id: &str, args: &Value) -> ToolCall {
        ToolCall { id: id.into(), name: TOOL.into(), arguments: args.to_string() }
    }

    fn attended() -> Arc<Approvals> {
        let a = Arc::new(Approvals::new(Mode::Auto));
        a.set_attended(true);
        a
    }

    #[test]
    fn rejects_malformed_questions() {
        assert!(parse(&json!({"questions": []})).is_err());
        assert!(parse(&json!({"questions": [{"question": "q", "options": [{"label": "only"}]}]})).is_err());
        assert!(
            parse(&json!({"questions": [{"question": "q", "options": [{"label": "a"}, {"label": "a"}]}]})).is_err()
        );
        assert!(
            parse(&json!({"questions": [{"question": " ", "options": [{"label": "a"}, {"label": "b"}]}]})).is_err()
        );
        assert!(parse(&args()).is_ok());
    }

    #[tokio::test]
    async fn unattended_or_hands_off_returns_at_once() {
        let a = Arc::new(Approvals::new(Mode::Auto));
        let tool = AskUser { approvals: a.clone() };
        assert_eq!(tool.execute(args()).await.content, UNATTENDED);
        a.set_attended(true);
        a.set_hands_off(true);
        assert_eq!(tool.execute(args()).await.content, UNATTENDED, "무인 처리 중에도 기다리지 않는다");
    }

    #[tokio::test]
    async fn waits_for_the_owner_and_formats_the_answer() {
        let a = attended();
        let tool = Arc::new(AskUser { approvals: a.clone() });
        let args = args();
        let _ = ArmHook(a.clone()).pre_tool(&call("c1", &args)).await;
        let run = tokio::spawn({
            let tool = tool.clone();
            async move { tool.execute(args).await }
        });
        // 도구가 기다릴 때까지
        for _ in 0..50 {
            if !a.questions.waiting().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(a.questions.waiting(), ["c1"]);
        let ans = vec![
            Answer { selected: vec!["A".into()], text: None },
            Answer { selected: vec!["웹만".into(), "전부".into()], text: Some("데스크탑은 다음에".into()) },
        ];
        assert!(a.questions.answer("c1", Reply::Answers(ans)));
        let out = run.await.unwrap();
        assert!(!out.is_error);
        assert_eq!(
            out.content,
            "The owner answered:\n1. [방식] 어느 방식으로 할까요?\n   → A\n2. 범위는?\n   → 웹만, 전부 — 데스크탑은 다음에 (several picked)"
        );
        assert!(a.questions.waiting().is_empty(), "끝나면 기다림에서 빠진다");
        assert!(!a.questions.answer("c1", Reply::Dismissed), "끝난 질문에 온 답은 받지 않는다");
    }

    #[tokio::test]
    async fn an_answer_before_the_tool_starts_is_kept_and_dismiss_is_reported() {
        let a = attended();
        let tool = AskUser { approvals: a.clone() };
        let args = args();
        assert!(a.questions.answer("c2", Reply::Dismissed), "앞의 도구가 도는 동안 온 답");
        let _ = ArmHook(a.clone()).pre_tool(&call("c2", &args)).await;
        assert_eq!(tool.execute(args).await.content, DISMISSED);
    }

    #[tokio::test]
    async fn cancelling_clears_the_wait() {
        let a = attended();
        let tool = AskUser { approvals: a.clone() };
        let args = args();
        let _ = ArmHook(a.clone()).pre_tool(&call("c3", &args)).await;
        let r = tokio::time::timeout(std::time::Duration::from_millis(30), tool.execute(args)).await;
        assert!(r.is_err(), "답이 없으면 기다린다");
        assert!(a.questions.waiting().is_empty(), "취소(future 를 버림)하면 기다림을 치운다");
        assert!(!a.questions.answer("c3", Reply::Dismissed));
    }

    /// 실제 루프 한 턴: 모델이 `ask_user` 를 부르고, 화면이 `tool/call` 을 보자마자(도구가 시작하기 전에) 답하면
    /// 그 답이 도구 결과로 모델에게 가고 턴이 이어진다 (승인 훅 → 적어 두는 훅 → 도구 순서 그대로)
    #[tokio::test]
    async fn a_real_turn_asks_and_continues_with_the_answer() {
        struct Script;
        impl xita_llm::Provider for Script {
            fn id(&self) -> &str {
                "s"
            }
            fn api(&self) -> &'static str {
                "test"
            }
            fn complete<'a>(
                &'a self,
                req: &'a xita_llm::Request,
                _sink: xita_llm::StreamSink<'a>,
            ) -> BoxFuture<'a, Result<xita_llm::Completion, xita_llm::LlmFailure>> {
                let result =
                    req.messages.iter().rev().find(|m| m.role == xita_llm::Role::Tool).map(|m| m.content.clone());
                Box::pin(async move {
                    Ok(match result {
                        None => xita_llm::Completion {
                            tool_calls: vec![ToolCall {
                                id: "q1".into(),
                                name: TOOL.into(),
                                arguments: args().to_string(),
                            }],
                            ..Default::default()
                        },
                        Some(r) => xita_llm::Completion { text: format!("got: {r}"), ..Default::default() },
                    })
                })
            }
        }
        let a = attended();
        a.set_mode(Mode::Ask);
        let mut tools = xita_tools::Registry::default();
        tools.register(Arc::new(AskUser { approvals: a.clone() })).unwrap();
        let agent = xita_loop::Agent {
            provider: Arc::new(Script),
            tools,
            hooks: vec![Arc::new(crate::permissions::PermissionHook(a.clone())), Arc::new(ArmHook(a.clone()))],
            config: xita_loop::LoopConfig::new("m"),
            approver: None,
            steer: None,
            context_guard: None,
        };
        let root = std::env::temp_dir().join(format!("xita-ask-turn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut session = xita_session::Session::create(&root).unwrap();
        let screen = a.clone();
        let emit = move |e: xita_loop::AgentEvent| {
            if let xita_loop::AgentEvent::ToolCall(c) = &e
                && c.name == TOOL
            {
                let ans = vec![Answer { selected: vec!["B".into()], text: None }];
                assert!(screen.questions.answer(&c.id, Reply::Answers(ans)), "도구가 시작하기 전에 온 답도 받는다");
            }
        };
        let r = agent.run_turn(&mut session, Some("시작"), &emit, &xita_loop::Cancel::default()).await.unwrap();
        assert!(r.text.starts_with("got: The owner answered:") && r.text.contains("→ B"), "{}", r.text);
        assert!(a.questions.waiting().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn own_answer_and_missing_answer() {
        let a = parse(&args()).unwrap();
        let t = reply_text(&a, &[Answer { selected: vec![], text: Some("C 로".into()) }]);
        assert!(t.contains("→ (own answer) C 로") && t.contains("→ (no answer)"), "{t}");
    }
}
