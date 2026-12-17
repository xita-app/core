use std::collections::VecDeque;
use std::sync::atomic::AtomicUsize;

use serde_json::json;
use xita_llm::{BoxFuture, StreamSink, ToolSpec};
use xita_tools::Tool;

use super::*;

struct Scripted {
    replies: Mutex<VecDeque<Result<Completion, LlmFailure>>>,
    seen: Mutex<Vec<usize>>,
}

impl Scripted {
    fn new(replies: Vec<Result<Completion, LlmFailure>>) -> Arc<Self> {
        Arc::new(Self { replies: Mutex::new(replies.into()), seen: Mutex::new(vec![]) })
    }
}

impl Provider for Scripted {
    fn id(&self) -> &str {
        "scripted"
    }
    fn api(&self) -> &'static str {
        "test"
    }
    fn complete<'a>(&'a self, req: &'a Request, sink: StreamSink<'a>) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
        self.seen.lock().unwrap().push(req.messages.len());
        let r = self.replies.lock().unwrap().pop_front().expect("script exhausted");
        if let Ok(c) = &r
            && !c.text.is_empty()
        {
            sink(StreamEvent::Text(c.text.clone()));
        }
        Box::pin(async move { r })
    }
}

#[derive(Default)]
struct Gauge {
    now: AtomicUsize,
    max: AtomicUsize,
}

struct Probe {
    name: &'static str,
    conc: Concurrency,
    gauge: Arc<Gauge>,
    cancel_on_run: Option<Cancel>,
}

impl Tool for Probe {
    fn spec(&self) -> ToolSpec {
        ToolSpec { name: self.name.into(), description: "probe".into(), parameters: json!({"type": "object"}) }
    }
    fn concurrency(&self, _args: &serde_json::Value) -> Concurrency {
        self.conc
    }
    fn execute<'a>(&'a self, _args: serde_json::Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let n = self.gauge.now.fetch_add(1, Ordering::SeqCst) + 1;
            self.gauge.max.fetch_max(n, Ordering::SeqCst);
            if let Some(c) = &self.cancel_on_run {
                c.cancel();
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
            self.gauge.now.fetch_sub(1, Ordering::SeqCst);
            ToolOutput::ok(format!("{} ran", self.name))
        })
    }
}

fn call(id: &str, name: &str) -> ToolCall {
    ToolCall { id: id.into(), name: name.into(), arguments: "{}".into() }
}

fn calls(cs: Vec<ToolCall>) -> Completion {
    Completion { tool_calls: cs, ..Default::default() }
}

fn text(t: &str) -> Completion {
    Completion { text: t.into(), ..Default::default() }
}

fn session() -> Session {
    let root = std::env::temp_dir().join(format!("xita-loop-test-{}-{}", std::process::id(), rand_suffix()));
    Session::create(&root).unwrap()
}

fn rand_suffix() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
}

fn agent(provider: Arc<dyn Provider>, tools: Vec<Arc<dyn Tool>>, hooks: Vec<Arc<dyn Hook>>) -> Agent {
    let mut reg = Registry::default();
    for t in tools {
        reg.register(t).unwrap();
    }
    Agent {
        provider,
        tools: reg,
        hooks,
        config: LoopConfig::new("m"),
        approver: None,
        steer: None,
        context_guard: None,
    }
}

fn results(s: &Session) -> Vec<(String, Outcome)> {
    s.records()
        .iter()
        .filter_map(|r| match &r.event {
            Event::ToolResult { call_id, outcome, .. } => Some((call_id.clone(), *outcome)),
            _ => None,
        })
        .collect()
}

/* handoff 이벤트 왕복 (새, 2026-11-20): 데몬 SSE 를 받는 화면이 파싱할 수 있어야 한다 */
#[test]
fn session_handoff_event_roundtrips() {
    let e = AgentEvent::SessionHandoff { from: "s-old".into(), to: "s-new".into() };
    let v = e.to_json();
    assert_eq!(v["type"], "session/handoff");
    assert_eq!(AgentEvent::from_json(&v), Some(e));
}

/* 턴 중간 압축 체크 (새, 2026-11-20): 요청 직전 guard 가 세션을 고치면 그 내용이 요청에 실리고 로그에 남는다 */
#[tokio::test]
async fn context_guard_edits_session_before_every_request() {
    struct Marker(Arc<AtomicUsize>);
    impl ContextGuard for Marker {
        fn before_request<'a>(&'a self, session: &'a mut Session) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                session.append(Event::User { text: format!("guard {n}"), images: vec![] }).unwrap();
            })
        }
    }
    let p = Scripted::new(vec![Ok(calls(vec![call("1", "a")])), Ok(text("done"))]);
    let mut a = agent(p.clone(), vec![probe("a")], vec![]);
    let hits = Arc::new(AtomicUsize::new(0));
    a.context_guard = Some(Arc::new(Marker(hits.clone())));
    let mut s = session();
    let r = a.run_turn(&mut s, Some("go"), &|_| {}, &Cancel::default()).await.unwrap();
    assert_eq!(r.reason, TurnEndReason::Completed);
    assert_eq!(hits.load(Ordering::SeqCst), 2, "매 요청 직전에 부른다");
    // 첫 요청: go + guard 0. 둘째 요청: go + guard 0 + assistant + tool result + guard 1
    assert_eq!(*p.seen.lock().unwrap(), vec![2, 5], "guard 가 넣은 메시지가 요청에 실린다");
    assert!(
        s.records().iter().any(|r| matches!(&r.event, Event::User { text, .. } if text == "guard 1")),
        "로그에 남는다"
    );
}

#[tokio::test]
async fn safe_calls_run_together_and_exclusive_alone_in_call_order() {
    let gauge = Arc::new(Gauge::default());
    let excl_gauge = Arc::new(Gauge::default());
    let p = Scripted::new(vec![
        Ok(calls(vec![call("1", "read_a"), call("2", "read_b"), call("3", "write"), call("4", "read_a")])),
        Ok(text("done")),
    ]);
    let a = agent(
        p.clone(),
        vec![
            Arc::new(Probe { name: "read_a", conc: Concurrency::Safe, gauge: gauge.clone(), cancel_on_run: None }),
            Arc::new(Probe { name: "read_b", conc: Concurrency::Safe, gauge: gauge.clone(), cancel_on_run: None }),
            Arc::new(Probe {
                name: "write",
                conc: Concurrency::Exclusive,
                gauge: excl_gauge.clone(),
                cancel_on_run: None,
            }),
        ],
        vec![],
    );
    let mut s = session();
    let r = a.run_turn(&mut s, Some("go"), &|_| {}, &Cancel::default()).await.unwrap();

    assert_eq!(r.reason, TurnEndReason::Completed);
    assert_eq!(r.text, "done");
    assert_eq!(r.steps, 2);
    assert_eq!(gauge.max.load(Ordering::SeqCst), 2, "read_a·read_b 는 동시에");
    assert_eq!(excl_gauge.max.load(Ordering::SeqCst), 1);
    let ids: Vec<_> = results(&s).into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, vec!["1", "2", "3", "4"], "결과는 호출 순서대로 기록");
    // 두 번째 요청 = user + assistant(4 calls) + tool 결과 4개
    assert_eq!(*p.seen.lock().unwrap(), vec![1, 6]);
    // 재구성: 다시 연 세션의 메시지가 마지막 요청 + 마지막 응답과 같다
    let reopened = Session::open(s.dir()).unwrap();
    assert_eq!(reopened.messages(), s.messages());
}

struct RetryTransient;
impl Hook for RetryTransient {
    fn on_request_error(&self, f: &LlmFailure, attempt: u32) -> RetryDecision {
        if f.code.is_transient() && attempt <= 2 { RetryDecision::Retry { delay_ms: 0 } } else { RetryDecision::GiveUp }
    }
}

#[tokio::test]
async fn retry_hook_resends_same_request() {
    let p = Scripted::new(vec![Err(LlmFailure::new(FailureCode::RateLimit, "slow down")), Ok(text("ok"))]);
    let a = agent(p.clone(), vec![], vec![Arc::new(RetryTransient)]);
    let mut s = session();
    let r = a.run_turn(&mut s, Some("hi"), &|_| {}, &Cancel::default()).await.unwrap();
    assert_eq!(r.reason, TurnEndReason::Completed);
    assert_eq!(*p.seen.lock().unwrap(), vec![1, 1], "같은 요청을 다시 보낸다");
    let attempts = s.records().iter().filter(|r| matches!(r.event, Event::Attempt { .. })).count();
    assert_eq!(attempts, 1);
}

#[tokio::test]
async fn non_transient_failure_gives_up_and_closes_turn() {
    let p = Scripted::new(vec![Err(LlmFailure::new(FailureCode::Auth, "bad key"))]);
    let a = agent(p, vec![], vec![Arc::new(RetryTransient)]);
    let mut s = session();
    let err = a.run_turn(&mut s, Some("hi"), &|_| {}, &Cancel::default()).await.unwrap_err();
    assert!(matches!(err, LoopError::Llm(f) if f.code == FailureCode::Auth));
    assert!(matches!(s.records().last().unwrap().event, Event::TurnEnd { ref reason, .. } if reason == "failed"));
}

#[tokio::test]
async fn overflow_failure_stays_quiet_in_the_log() {
    // 넘침 거절은 assistant/attempt 기록을 남기지 않는다 — 하네스가 학습·압축·재시도로 복구하기 때문 (2026-12-06)
    let p = Scripted::new(vec![Err(LlmFailure::new(FailureCode::ContextOverflow, "too long")), Ok(text("ok"))]);
    let a = agent(p, vec![], vec![]);
    let mut s = session();
    let err = a.run_turn(&mut s, Some("hi"), &|_| {}, &Cancel::default()).await.unwrap_err();
    assert!(matches!(err, LoopError::Llm(f) if f.code == FailureCode::ContextOverflow));
    let attempts = s.records().iter().filter(|r| matches!(r.event, Event::Attempt { .. })).count();
    assert_eq!(attempts, 0, "넘침 거절은 시도 기록을 남기지 않는다");
}

#[tokio::test]
async fn cancel_synthesizes_results_and_keeps_pairs() {
    let cancel = Cancel::default();
    let p = Scripted::new(vec![Ok(calls(vec![call("1", "stopper"), call("2", "read")]))]);
    let a = agent(
        p,
        vec![
            Arc::new(Probe {
                name: "stopper",
                conc: Concurrency::Exclusive,
                gauge: Arc::new(Gauge::default()),
                cancel_on_run: Some(cancel.clone()),
            }),
            Arc::new(Probe {
                name: "read",
                conc: Concurrency::Safe,
                gauge: Arc::new(Gauge::default()),
                cancel_on_run: None,
            }),
        ],
        vec![],
    );
    let mut s = session();
    let r = a.run_turn(&mut s, Some("go"), &|_| {}, &cancel).await.unwrap();
    assert_eq!(r.reason, TurnEndReason::Cancelled);
    assert_eq!(
        results(&s),
        vec![("1".into(), Outcome::ToolOutcomeUnknown), ("2".into(), Outcome::AbortedBeforeDispatch)],
        "취소돼도 call/result 짝을 맞춘다"
    );
}

#[tokio::test]
async fn unknown_tool_and_bad_json_become_errors_not_crashes() {
    let p = Scripted::new(vec![
        Ok(calls(vec![call("1", "nope"), ToolCall { id: "2".into(), name: "read".into(), arguments: "{bad".into() }])),
        Ok(text("sorry")),
    ]);
    let a = agent(
        p,
        vec![Arc::new(Probe {
            name: "read",
            conc: Concurrency::Safe,
            gauge: Arc::new(Gauge::default()),
            cancel_on_run: None,
        })],
        vec![],
    );
    let mut s = session();
    let r = a.run_turn(&mut s, Some("go"), &|_| {}, &Cancel::default()).await.unwrap();
    assert_eq!(r.reason, TurnEndReason::Completed);
    assert_eq!(results(&s), vec![("1".into(), Outcome::Error), ("2".into(), Outcome::Error)]);
}

struct DenyClock;
impl Hook for DenyClock {
    fn pre_tool<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, PreTool> {
        let deny = call.name == "stopper";
        Box::pin(async move { if deny { PreTool::Deny("not now".into()) } else { PreTool::Allow } })
    }
}

#[tokio::test]
async fn pre_tool_hook_blocks_without_running() {
    let gauge = Arc::new(Gauge::default());
    let p = Scripted::new(vec![Ok(calls(vec![call("1", "stopper"), call("2", "read")])), Ok(text("ok"))]);
    let a = agent(
        p,
        vec![
            Arc::new(Probe {
                name: "stopper",
                conc: Concurrency::Exclusive,
                gauge: gauge.clone(),
                cancel_on_run: None,
            }),
            Arc::new(Probe {
                name: "read",
                conc: Concurrency::Safe,
                gauge: Arc::new(Gauge::default()),
                cancel_on_run: None,
            }),
        ],
        vec![Arc::new(DenyClock)],
    );
    let mut s = session();
    a.run_turn(&mut s, Some("go"), &|_| {}, &Cancel::default()).await.unwrap();
    assert_eq!(results(&s), vec![("1".into(), Outcome::Error), ("2".into(), Outcome::Ok)]);
    assert_eq!(gauge.max.load(Ordering::SeqCst), 0, "막힌 도구는 실행되지 않는다");
    let blocked = s.records().iter().find_map(|r| match &r.event {
        Event::ToolResult { call_id, content, .. } if call_id == "1" => Some(content.clone()),
        _ => None,
    });
    assert_eq!(blocked.as_deref(), Some("blocked by harness: not now"));
}

/// 항상 막는 stop 훅. 받은 active 값을 기록한다.
struct AlwaysReview(Mutex<Vec<bool>>);
impl Hook for AlwaysReview {
    fn on_stop<'a>(&'a self, active: bool, _last_text: &'a str) -> BoxFuture<'a, Option<String>> {
        self.0.lock().unwrap().push(active);
        Box::pin(async { Some("review your diff".to_string()) })
    }
}

#[tokio::test]
async fn stop_hook_continues_turn_with_logged_reason_and_is_capped() {
    let p = Scripted::new(vec![Ok(text("done")), Ok(text("reviewed")), Ok(text("final"))]);
    let hook = Arc::new(AlwaysReview(Mutex::new(vec![])));
    let a = agent(p.clone(), vec![], vec![hook.clone()]);
    let mut s = session();
    let seen = Mutex::new(vec![]);
    let r = a.run_turn(&mut s, Some("go"), &|e| seen.lock().unwrap().push(e), &Cancel::default()).await.unwrap();
    assert_eq!(r.reason, TurnEndReason::Completed);
    assert_eq!(r.text, "final", "막힌 횟수만큼 더 돌고 끝난다");
    assert_eq!(*hook.0.lock().unwrap(), vec![false, true], "두 번째부터 active");
    let users: Vec<String> = s
        .records()
        .iter()
        .filter_map(|e| match &e.event {
            Event::User { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(users, vec!["go", "review your diff", "review your diff"], "사유는 세션에 기록된다");
    let blocked = seen.lock().unwrap().iter().filter(|e| matches!(e, AgentEvent::StopBlocked { .. })).count();
    assert_eq!(blocked, MAX_STOP_BLOCKS as usize);
}

/// 실행되면 steer 함에 말을 넣는 도구 (도구가 도는 사이 사용자가 보낸 것처럼)
struct SteerDuring(Arc<Steer>);

impl Tool for SteerDuring {
    fn spec(&self) -> ToolSpec {
        ToolSpec { name: "work".into(), description: "work".into(), parameters: json!({"type": "object"}) }
    }
    fn execute<'a>(&'a self, _args: serde_json::Value) -> BoxFuture<'a, ToolOutput> {
        self.0.push("use the other file");
        Box::pin(async { ToolOutput::ok("worked") })
    }
}

fn users(s: &Session) -> Vec<String> {
    s.records()
        .iter()
        .filter_map(|e| match &e.event {
            Event::User { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn steer_goes_in_after_tool_results_and_keeps_a_finished_turn_going() {
    // 도구가 도는 사이 들어온 말은 도구 결과 뒤 사용자 메시지로 다음 요청에 들어간다
    let steer = Arc::new(Steer::default());
    let p = Scripted::new(vec![Ok(calls(vec![call("c1", "work")])), Ok(text("switched"))]);
    let mut a = agent(p.clone(), vec![Arc::new(SteerDuring(steer.clone()))], vec![]);
    a.steer = Some(steer.clone());
    let mut s = session();
    let seen = Mutex::new(vec![]);
    let r = a.run_turn(&mut s, Some("go"), &|e| seen.lock().unwrap().push(e), &Cancel::default()).await.unwrap();
    assert_eq!(r.text, "switched");
    assert_eq!(users(&s), vec!["go", "use the other file"]);
    assert!(
        seen.lock().unwrap().iter().any(|e| matches!(e, AgentEvent::Steered { text } if text == "use the other file"))
    );
    let sizes = p.seen.lock().unwrap().clone();
    assert_eq!(sizes[1], sizes[0] + 3, "assistant + 도구 결과 + steer 가 다음 요청에 붙는다");

    // 답이 끝난 순간 남아 있던 말은 턴을 끝내지 않고 한 번 더 답하게 한다
    let p = Scripted::new(vec![Ok(text("first")), Ok(text("second"))]);
    let mut a = agent(p, vec![], vec![]);
    let steer = Arc::new(Steer::default());
    steer.push("and also this");
    a.steer = Some(steer.clone());
    let mut s = session();
    let r = a.run_turn(&mut s, Some("go"), &|_| {}, &Cancel::default()).await.unwrap();
    assert_eq!((r.reason, r.text.as_str()), (TurnEndReason::Completed, "second"));
    assert_eq!(users(&s), vec!["go", "and also this"]);
    assert!(steer.take().is_empty(), "넣은 말은 함에서 빠진다");
}

#[tokio::test]
async fn steer_skips_remaining_tool_groups() {
    struct CountTool {
        name: &'static str,
        runs: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl Tool for CountTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec { name: self.name.into(), description: String::new(), parameters: json!({"type": "object"}) }
        }
        fn execute<'a>(&'a self, _args: serde_json::Value) -> BoxFuture<'a, ToolOutput> {
            self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { ToolOutput::ok("ran") })
        }
    }

    let steer = Arc::new(Steer::default());
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // work(Exclusive) 실행 중 steer 가 들어오면 뒤의 second(Exclusive) 는 실행하지 않고 건너뛴다
    let p = Scripted::new(vec![Ok(calls(vec![call("c1", "work"), call("c2", "second")])), Ok(text("pivoted"))]);
    let mut a = agent(
        p,
        vec![Arc::new(SteerDuring(steer.clone())), Arc::new(CountTool { name: "second", runs: runs.clone() })],
        vec![],
    );
    a.steer = Some(steer);
    let mut s = session();
    let r = a.run_turn(&mut s, Some("go"), &|_| {}, &Cancel::default()).await.unwrap();
    assert_eq!(r.text, "pivoted");
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0, "남은 도구 그룹은 실행하지 않는다");
    let second_outcome = s.records().iter().find_map(|rec| match &rec.event {
        Event::ToolResult { call_id, outcome, .. } if call_id == "c2" => Some(*outcome),
        _ => None,
    });
    assert_eq!(second_outcome, Some(Outcome::AbortedBeforeDispatch));
    assert_eq!(users(&s), vec!["go", "use the other file"]);
}

#[tokio::test]
async fn steer_interrupts_streaming_request() {
    struct SlowThenFast {
        calls: std::sync::atomic::AtomicUsize,
        started: Arc<tokio::sync::Notify>,
    }
    impl Provider for SlowThenFast {
        fn id(&self) -> &str {
            "slow"
        }
        fn api(&self) -> &'static str {
            "mock"
        }
        fn complete<'a>(
            &'a self,
            _req: &'a Request,
            sink: StreamSink<'a>,
        ) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let started = self.started.clone();
            Box::pin(async move {
                if n == 0 {
                    sink(StreamEvent::Text("partial ".into()));
                    started.notify_one();
                    std::future::pending::<()>().await;
                }
                Ok(text("pivoted"))
            })
        }
    }

    let started = Arc::new(tokio::sync::Notify::new());
    let steer = Arc::new(Steer::default());
    let provider = Arc::new(SlowThenFast { calls: std::sync::atomic::AtomicUsize::new(0), started: started.clone() });
    let mut a = agent(provider, vec![], vec![]);
    a.steer = Some(steer.clone());
    let trigger = steer.clone();
    let waiter = started.clone();
    tokio::spawn(async move {
        waiter.notified().await;
        trigger.push("stop and switch");
    });
    let mut s = session();
    let r = a.run_turn(&mut s, Some("go"), &|_| {}, &Cancel::default()).await.unwrap();
    assert_eq!((r.reason, r.text.as_str()), (TurnEndReason::Completed, "pivoted"));
    assert_eq!(users(&s), vec!["go", "stop and switch"]);
    let assistant_texts: Vec<String> = s
        .records()
        .iter()
        .filter_map(|rec| match &rec.event {
            Event::Assistant { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(assistant_texts, vec!["partial ", "pivoted"]);
}

struct Crashes;

impl Tool for Crashes {
    fn spec(&self) -> ToolSpec {
        ToolSpec { name: "crash".into(), description: "crash".into(), parameters: json!({"type": "object"}) }
    }
    fn execute<'a>(&'a self, _args: serde_json::Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async { panic!("byte index 12 is not a char boundary") })
    }
}

#[tokio::test]
async fn a_panicking_tool_becomes_a_tool_error_and_the_turn_goes_on() {
    let p = Scripted::new(vec![Ok(calls(vec![call("c1", "crash")])), Ok(text("recovered"))]);
    let a = agent(p, vec![Arc::new(Crashes)], vec![]);
    let mut s = session();
    let seen = Mutex::new(vec![]);
    let r = a.run_turn(&mut s, Some("go"), &|e| seen.lock().unwrap().push(e), &Cancel::default()).await.unwrap();
    assert_eq!(r.text, "recovered");
    assert!(seen.lock().unwrap().iter().any(|e| matches!(e,
        AgentEvent::ToolResult { outcome: Outcome::Error, content, .. }
            if content.contains("the tool crashed") && content.contains("char boundary"))));
}

#[test]
fn agent_event_json_round_trips() {
    let events = vec![
        AgentEvent::TurnStart { turn: 1 },
        AgentEvent::StepStart { turn: 1, step: 2 },
        AgentEvent::Text("hi".into()),
        AgentEvent::Reasoning("why".into()),
        AgentEvent::ToolCall(ToolCall { id: "c1".into(), name: "clock".into(), arguments: "{}".into() }),
        AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "clock".into(),
            outcome: Outcome::Ok,
            content: "t".into(),
        },
        AgentEvent::RequestError { attempt: 1, code: FailureCode::RateLimit, message: "slow".into() },
        AgentEvent::Retry { attempt: 1, delay_ms: 2000 },
        AgentEvent::StopBlocked { reason: "check".into() },
        AgentEvent::Steered { text: "also".into() },
        AgentEvent::ApprovalRequest { id: "c1".into(), name: "shell".into(), summary: "ls".into(), scope: None },
        AgentEvent::ApprovalRequest {
            id: "c2".into(),
            name: "shell".into(),
            summary: "$ cargo test".into(),
            scope: Some("`cargo` 로 시작하는 명령".into()),
        },
        AgentEvent::CardClosed { id: "q1".into(), kind: "question".into() },
        AgentEvent::StepEnd {
            turn: 1,
            step: 2,
            usage: Usage {
                input_tokens: 5,
                output_tokens: 1,
                cache_read_tokens: 3,
                cache_write_tokens: 0,
                cost_usd: Some(0.01),
            },
        },
        AgentEvent::TurnEnd { turn: 1, reason: TurnEndReason::MaxSteps },
    ];
    for e in events {
        assert_eq!(AgentEvent::from_json(&e.to_json()).as_ref(), Some(&e), "{e:?}");
    }
}

fn probe(name: &'static str) -> Arc<dyn Tool> {
    Arc::new(Probe { name, conc: Concurrency::Safe, gauge: Arc::default(), cancel_on_run: None })
}

#[tokio::test]
async fn default_has_no_step_limit() {
    let mut script: Vec<_> = (0..40).map(|i| Ok(calls(vec![call(&format!("c{i}"), "poll")]))).collect();
    script.push(Ok(text("done")));
    let a = agent(Scripted::new(script), vec![Arc::new(Counter(AtomicUsize::new(0)))], vec![]);
    let mut s = session();
    let r = a.run_turn(&mut s, Some("go"), &|_| {}, &Cancel::default()).await.unwrap();
    assert_eq!(r.reason, TurnEndReason::Completed, "40번 도구 왕복 뒤에도 모델이 끝낼 때까지 돈다");
    assert_eq!(results(&s).len(), 40);
}

#[tokio::test]
async fn configured_step_limit_still_stops() {
    let script: Vec<_> = (0..3).map(|i| Ok(calls(vec![call(&format!("c{i}"), "a")]))).collect();
    let mut a = agent(Scripted::new(script), vec![probe("a")], vec![]);
    a.config.max_steps = 3;
    let mut s = session();
    let r = a.run_turn(&mut s, Some("go"), &|_| {}, &Cancel::default()).await.unwrap();
    assert_eq!(r.reason, TurnEndReason::MaxSteps);
    assert_eq!(results(&s).len(), 3);
}

/// 부를 때마다 결과가 바뀌는 도구 (대기·폴링)
struct Counter(AtomicUsize);

impl Tool for Counter {
    fn spec(&self) -> ToolSpec {
        ToolSpec { name: "poll".into(), description: "poll".into(), parameters: json!({"type": "object"}) }
    }
    fn concurrency(&self, _args: &serde_json::Value) -> Concurrency {
        Concurrency::Safe
    }
    fn execute<'a>(&'a self, _args: serde_json::Value) -> BoxFuture<'a, ToolOutput> {
        let n = self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { ToolOutput::ok(format!("tick {n}")) })
    }
}

#[tokio::test]
async fn same_call_same_result_is_refused_then_stopped() {
    let script: Vec<_> = (0..REPEAT_STOP).map(|i| Ok(calls(vec![call(&format!("c{i}"), "a")]))).collect();
    let gauge = Arc::new(Gauge::default());
    let tool = Arc::new(Probe { name: "a", conc: Concurrency::Safe, gauge: gauge.clone(), cancel_on_run: None });
    let a = agent(Scripted::new(script), vec![tool], vec![]);
    let mut s = session();
    let r = a.run_turn(&mut s, Some("go"), &|_| {}, &Cancel::default()).await.unwrap();
    assert_eq!(r.reason, TurnEndReason::Repeating);
    assert_eq!(r.steps, REPEAT_STOP as u64);
    let res = results(&s);
    assert_eq!(res.len(), REPEAT_STOP as usize, "막힌 호출도 결과 짝이 있다");
    let refused = res.iter().filter(|(_, o)| *o == Outcome::Error).count();
    assert_eq!(refused, (REPEAT_STOP - REPEAT_WARN + 1) as usize, "3번째부터 실행하지 않는다");
}

#[tokio::test]
async fn repeat_resets_when_result_or_call_changes() {
    // 결과가 바뀌는 폴링은 몇 번이든 실행한다
    let mut script: Vec<_> = (0..8).map(|i| Ok(calls(vec![call(&format!("p{i}"), "poll")]))).collect();
    // 같은 호출 2번 → 다른 호출 → 같은 호출 2번: 연속이 끊겨 막히지 않는다
    for (i, name) in ["a", "a", "b", "a", "a"].iter().enumerate() {
        script.push(Ok(calls(vec![call(&format!("x{i}"), name)])));
    }
    script.push(Ok(text("done")));
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(Counter(AtomicUsize::new(0))), probe("a"), probe("b")];
    let a = agent(Scripted::new(script), tools, vec![]);
    let mut s = session();
    let r = a.run_turn(&mut s, Some("go"), &|_| {}, &Cancel::default()).await.unwrap();
    assert_eq!(r.reason, TurnEndReason::Completed);
    assert!(results(&s).iter().all(|(_, o)| *o == Outcome::Ok));
}

/// 모든 도구에 대해 묻는 훅
struct AskAll;

impl Hook for AskAll {
    fn pre_tool<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, PreTool> {
        Box::pin(async move { PreTool::Ask(format!("run {}", call.name)) })
    }
}

/// 호출 id 가 `ok` 로 시작하면 허용
struct ById;

impl Approver for ById {
    fn wait<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Approval> {
        Box::pin(async move { if id.starts_with("ok") { Approval::Allow } else { Approval::Deny("no".into()) } })
    }
}

#[tokio::test]
async fn ask_waits_for_the_approver() {
    let script = vec![Ok(calls(vec![call("ok1", "a"), call("no1", "a")])), Ok(text("done"))];
    let mut a = agent(Scripted::new(script), vec![probe("a")], vec![Arc::new(AskAll)]);
    a.approver = Some(Arc::new(ById));
    let seen = Arc::new(Mutex::new(vec![]));
    let log = seen.clone();
    let emit = move |e: AgentEvent| log.lock().unwrap().push(e);
    let mut s = session();
    a.run_turn(&mut s, Some("go"), &emit, &Cancel::default()).await.unwrap();
    assert_eq!(results(&s), vec![("ok1".into(), Outcome::Ok), ("no1".into(), Outcome::Error)]);
    let asked = seen.lock().unwrap().iter().filter(|e| matches!(e, AgentEvent::ApprovalRequest { .. })).count();
    assert_eq!(asked, 2);

    // 답할 곳이 없으면 거절
    let script = vec![Ok(calls(vec![call("ok2", "a")])), Ok(text("done"))];
    let a = agent(Scripted::new(script), vec![probe("a")], vec![Arc::new(AskAll)]);
    let mut s = session();
    a.run_turn(&mut s, Some("go"), &|_| {}, &Cancel::default()).await.unwrap();
    assert_eq!(results(&s), vec![("ok2".into(), Outcome::Error)]);
}
