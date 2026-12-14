//! explore 자식의 적응 effort — 낮은 단계로 시작했다가 품질 신호가 나면 한 단계씩 올린다 (새, 2026-11-23).
//!
//! 루프는 바꾸지 않는다. 신호는 루프가 화면에 흘리는 이벤트(`ToolCall`·`ToolResult`·`StepEnd`)에서 읽고, effort 는
//! provider 래퍼([`Adaptive`])가 요청마다 바꾼다 — 자리는 협상 래퍼(`effort::Negotiating`)의 바깥이다.
//!
//! - 시작: [`Settings::floor`] (기본 `low`). 세션 effort 가 바닥보다 낮거나 없으면 조절하지 않는다.
//! - 올림(즉시, 한 단계): 도구 실패(결과가 OK 가 아님) · 같은 호출 반복(직전 스텝과 호출이 같음) · 찾기 실패 2회 연속
//!   (grep·glob 결과 없음) · 예산 초과([`Settings::budget_steps`], 한 번만).
//! - 내림(천천히): 올린 뒤 [`Settings::settle_steps`] 스텝 연속 신호가 없으면 한 단계.
//! - 상한: 세션 effort. 자식이 부모보다 높아지지 않는다.
//! - 모델이 거부한 단계는 협상 래퍼가 낮춰 보낸다 — 래퍼가 그걸 보고(`effort_sent`) 다음 올림에서 그 단계를 건너뛴다.
//! - 턴이 끝난 뒤 보고가 비었거나 · 반복·최대 스텝으로 끝났거나 · 도구를 한 번도 쓰지 않고 답했거나 · 근거를 요구한 위임인데
//!   경로가 없거나 · 첫 줄이 `ESCALATE` 면 한 단계 올려 같은 자식 세션을 한 번 이어서 돈다 ([`continuation_reason`]·[`nudge`]).
//!   이 마무리 검사는 explore 자식만 한다.
//! - general 자식은 light·normal 만 이 컨트롤러를 쓴다(`[subagent] general_step_down`, 기본 켜짐) — 바닥이 세션 effort 한 단계 아래라는 것만
//!   다르고 올림·내림·상한은 같다 (어느 자식에 켜는지는 `subagent::plan` 이 정한다).
//!
//! 심판 모델을 부르지 않는다 — 품질을 판단하라고 모델을 하나 더 부르면 low 로 아낀 만큼을 그 호출에 쓴다.
//! 에러 없이 근거까지 갖춘 조용한 오답은 여기서 못 잡는다. 주 세션이 보고를 읽을 때와 중요 작업의 독립 검증이 맡는다.
//!
//! ## Model Experience
//! - What the model sees: 프롬프트는 바뀌지 않는다. 요청 파라미터 `effort` 만 스텝마다 달라지고, 실제 보낸 값은
//!   assistant 이벤트의 `effort_sent` 에 남는다 (model-visible = logged). 요청 헤더의 `effort` 는 세션 값 그대로다.
//! - Token effect: 낮은 단계 스텝의 출력(추론) 토큰이 줄어든다 — A/B(2026-11-23, glm-5.3 explore): low 1,822 vs max 7,247.
//! - KV Cache effect: effort 는 요청 파라미터라 프롬프트 캐시 접두사를 바꾸지 않는다.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

use xita_llm::{BoxFuture, Completion, Effort, LlmFailure, Provider, Request, StreamSink, ToolCall};
use xita_loop::TurnEndReason;
use xita_session::Outcome;

use crate::config::SubagentSection;

/// 설정값 (`[subagent]`). 검증은 `config::validate` 가 하므로 여기서는 값만 옮긴다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    /// 시작 단계. 세션 effort 가 이보다 낮거나 없으면 조절하지 않는다
    pub floor: Effort,
    /// 올린 뒤 이 스텝 수만큼 신호가 없으면 한 단계 내린다
    pub settle_steps: u32,
    /// 이 스텝 수를 넘기면 한 번 올린다 (0 = 끔)
    pub budget_steps: u64,
    /// general 자식(light·normal)을 세션 effort 한 단계 아래에서 시작하게 한다. explore 에는 이미 켜져 있다 (`enabled`)
    pub general_step_down: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { enabled: true, floor: Effort::Low, settle_steps: 3, budget_steps: 30, general_step_down: true }
    }
}

impl Settings {
    pub fn from_config(s: &SubagentSection) -> Self {
        Self {
            enabled: s.adaptive_effort,
            floor: Effort::parse(&s.effort_floor).unwrap_or(Effort::Low),
            settle_steps: s.settle_steps,
            budget_steps: s.budget_steps,
            general_step_down: s.general_step_down,
        }
    }
}

/// 턴이 끝난 뒤 같은 자식 세션을 이어서 돌 이유
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Continuation {
    /// 보고 첫 줄이 `ESCALATE` — 판단이 필요하다는 자식의 알림
    Escalate,
    /// 보고가 비었다
    EmptyReport,
    /// 같은 호출 반복·최대 스텝으로 끝났다
    Stuck,
    /// 도구를 한 번도 쓰지 않고 글로만 답했다 — 읽기 전용 조사가 읽지 않았다
    NoToolUse,
    /// 근거를 요구한 위임인데 보고에 파일 경로·줄번호가 없다
    NoEvidence,
}

impl Continuation {
    /// 결과 요약에 쓰는 이름 (영어 — 결과 꼬리 줄이 영어다)
    pub fn name(self) -> &'static str {
        match self {
            Self::Escalate => "escalate",
            Self::EmptyReport => "empty report",
            Self::Stuck => "stuck",
            Self::NoToolUse => "no tool use",
            Self::NoEvidence => "no evidence",
        }
    }
}

/// 이 턴을 이어서 돌아야 하나. `brief` 는 부모가 준 과제 원문, `report` 는 자식의 마지막 답변, `calls` 는 이 턴의 도구 호출 수.
pub fn continuation_reason(reason: &TurnEndReason, report: &str, brief: &str, calls: u64) -> Option<Continuation> {
    let report = report.trim();
    let first = report.lines().next().unwrap_or_default().trim_start_matches(['-', '*', '#', '`', ' ']);
    // `get` 으로 자른다 — 다바이트 문자로 시작하는 줄을 바이트 단위로 자르면 패닉한다
    if first.get(.."ESCALATE".len()).is_some_and(|p| p.eq_ignore_ascii_case("ESCALATE")) {
        return Some(Continuation::Escalate);
    }
    if report.is_empty() {
        return Some(Continuation::EmptyReport);
    }
    if matches!(reason, TurnEndReason::Repeating | TurnEndReason::MaxSteps) {
        return Some(Continuation::Stuck);
    }
    // explore 는 읽기·검색만 하는 자식이다 — 아무것도 부르지 않은 답은 조사가 아니다 (근거 없음보다 앞선, 더 분명한 신호)
    if calls == 0 {
        return Some(Continuation::NoToolUse);
    }
    if asks_evidence(brief) && !report.split_whitespace().any(is_citation) {
        return Some(Continuation::NoEvidence);
    }
    None
}

/// 이어서 돌 때 사용자 메시지로 남기는 말 (자식 세션 로그에 그대로 남는다)
pub fn nudge(c: Continuation) -> String {
    match c {
        Continuation::Escalate => crate::tr!(
            "ESCALATE 를 받아 한 단계 높은 추론 강도로 이어간다. 읽어서 정할 수 있는 부분은 끝까지 확인하고, 정해지지 않은 것은 분명히 적은 뒤 최종 보고를 완성하라.",
            "Your ESCALATE was received: continue now at a higher reasoning effort. Settle by reading everything you can, state plainly what remains undecided, and finish with the complete report."
        ),
        Continuation::EmptyReport => crate::tr!(
            "보고가 비었다. 찾은 것을 근거(파일 경로·줄번호)와 함께 보고하라. 끝내기 전에 빠진 항목이 없는지 다시 확인하라.",
            "Your reply carried no report. Report what you found with evidence (file paths and line numbers), and check for anything left unanswered before you finish."
        ),
        Continuation::Stuck => crate::tr!(
            "같은 호출이 반복되어 멈췄다. 남은 부분은 다른 방법으로 확인하고, 지금까지 찾은 것과 막힌 이유를 함께 보고하라.",
            "The turn stopped because the same calls kept repeating. Take a different route for what is left, then report both what you found and what blocked you."
        ),
        Continuation::NoToolUse => crate::tr!(
            "읽거나 찾지 않고 답했다. 실제로 파일을 읽어 확인한 뒤 근거(파일 경로·줄번호)와 함께 다시 보고하라.",
            "You answered without reading anything. Read the files to verify, then report again with evidence (file paths and line numbers)."
        ),
        Continuation::NoEvidence => crate::tr!(
            "보고에 파일 경로·줄번호 근거가 없다. 각 결론이 어디서 나온 것인지 확인해 근거와 함께 다시 보고하라.",
            "The report cites no file paths or line numbers. Verify where each conclusion comes from and report again with them."
        ),
    }
}

/// 과제가 파일 경로·줄번호를 요구하는가 (그런 위임만 "근거 없음" 을 본다)
fn asks_evidence(brief: &str) -> bool {
    let lower = brief.to_lowercase();
    ["줄번호", "줄 번호", "라인 번호", "파일 경로", "line number", "file path", "path:line", "file:line"]
        .iter()
        .any(|k| lower.contains(k))
}

/// 토큰이 파일 경로·줄번호 인용인가 (`a/b.rs:30` · `a/b.rs` · `b.rs:30` · URL). 시각(`10:30`)은 아니다.
fn is_citation(token: &str) -> bool {
    let t = token.trim_matches(|c: char| {
        matches!(c, '`' | '"' | '\'' | '(' | ')' | '[' | ']' | ',' | '*' | '<' | '>' | '\u{201c}' | '\u{201d}')
    });
    let dotted = t.contains('.') && !t.starts_with('.');
    if t.contains('/') {
        return dotted;
    }
    match t.rsplit_once(':') {
        Some((head, tail)) if !head.is_empty() => dotted && tail.chars().next().is_some_and(|c| c.is_ascii_digit()),
        _ => false,
    }
}

struct State {
    level: Effort,
    /// 신호 없이 연속으로 끝난 스텝 수 (올린 상태에서만 센다)
    clean: u32,
    /// 이번 스텝에 신호가 있었나
    dirty: bool,
    /// 연속으로 빈 검색 결과 수
    empties: u32,
    calls_now: Vec<(String, String)>,
    calls_prev: Vec<(String, String)>,
    budget_hit: bool,
    /// 모델이 거부해서 협상 래퍼가 낮춰 보낸 단계 — 다음 올림에서 건너뛴다
    blocked: BTreeSet<Effort>,
    /// 단계별로 실제 보낸 요청 수
    used: BTreeMap<Effort, u64>,
    /// 신호 이름별 발생 횟수
    signals: BTreeMap<&'static str, u32>,
    /// 끝에서 이미 한 번 이어서 돌았나
    ended: bool,
}

/// 한 자식의 적응 상태. 루프 이벤트로 갱신되고 provider 래퍼가 요청마다 읽는다.
pub struct Controller {
    settings: Settings,
    ceiling: Effort,
    state: Mutex<State>,
}

impl Controller {
    /// 세션 effort(`session`) 가 바닥보다 높을 때만 켠다. 그 밖에는 `None` — 자식은 전처럼 세션 값을 그대로 쓴다.
    pub fn start(settings: Settings, session: Option<Effort>) -> Option<Arc<Self>> {
        let ceiling = session?;
        if !settings.enabled || ceiling <= settings.floor {
            return None;
        }
        Some(Arc::new(Self {
            settings,
            ceiling,
            state: Mutex::new(State {
                level: settings.floor,
                clean: 0,
                dirty: false,
                empties: 0,
                calls_now: vec![],
                calls_prev: vec![],
                budget_hit: false,
                blocked: BTreeSet::new(),
                used: BTreeMap::new(),
                signals: BTreeMap::new(),
                ended: false,
            }),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 신호를 남기고 올릴 수 있으면 한 단계 올린다. 상한·거부된 단계는 넘지 않는다.
    fn raise(st: &mut State, ceiling: Effort, why: &'static str) {
        st.dirty = true;
        *st.signals.entry(why).or_default() += 1;
        if let Some(next) = Effort::ALL.into_iter().find(|e| *e > st.level && *e <= ceiling && !st.blocked.contains(e))
        {
            st.level = next;
        }
    }

    /// 이번 스텝의 도구 호출 (반복 감지용) — 루프의 `ToolCall` 이벤트마다
    pub fn on_call(&self, call: &ToolCall) {
        self.lock().calls_now.push((call.name.clone(), call.arguments.clone()));
    }

    /// 도구 결과 — 루프의 `ToolResult` 이벤트마다. 실패면 바로 올리고, 검색이 빈 결과면 연속 횟수를 센다.
    pub fn on_result(&self, name: &str, outcome: Outcome, content: &str) {
        let mut st = self.lock();
        if outcome != Outcome::Ok {
            Self::raise(&mut st, self.ceiling, "tool failure");
            return;
        }
        if name == "grep" || name == "glob" {
            let head = content.trim_start();
            let empty = head.starts_with("no matches for") || head.starts_with("no files match");
            st.empties = if empty { st.empties + 1 } else { 0 };
            if empty && st.empties >= 2 {
                st.empties = 0;
                Self::raise(&mut st, self.ceiling, "empty search");
            }
        }
    }

    /// 스텝이 끝났다 — 루프의 `StepEnd` 이벤트마다. 직전 스텝과 호출이 같으면 올리고, 신호가 없던 스텝은 내림 카운트에 넣는다.
    pub fn on_step_end(&self, step: u64) {
        let mut st = self.lock();
        if !st.calls_now.is_empty() && st.calls_now == st.calls_prev {
            Self::raise(&mut st, self.ceiling, "repeat");
        }
        st.calls_prev = std::mem::take(&mut st.calls_now);
        if !st.budget_hit && self.settings.budget_steps > 0 && step >= self.settings.budget_steps {
            st.budget_hit = true;
            Self::raise(&mut st, self.ceiling, "budget");
        }
        if st.dirty {
            st.clean = 0;
            st.dirty = false;
        } else if st.level > self.settings.floor {
            st.clean += 1;
            if st.clean >= self.settings.settle_steps {
                st.level = st.level.lower().unwrap_or(self.settings.floor);
                st.clean = 0;
            }
        } else {
            st.clean = 0;
        }
    }

    /// 래퍼가 요청을 보내기 전에 부른다 — 이 요청에 쓸 단계
    pub fn request_level(&self) -> Effort {
        self.lock().level
    }

    /// 래퍼가 응답을 받은 뒤 부른다. 요청한 단계가 거부되어 낮춰 보내졌으면(협상) 그 단계는 다음부터 건너뛴다.
    pub fn sent(&self, requested: Effort, sent: Option<&str>) {
        let mut st = self.lock();
        let lowered = sent == Some("default");
        let actual = sent.and_then(Effort::parse).unwrap_or(requested);
        *st.used.entry(actual).or_default() += 1;
        if lowered || actual < requested {
            st.blocked.insert(requested);
        }
    }

    /// 턴이 끝난 뒤 한 번만: 올릴 수 있으면 한 단계 올리고 이어서 돈다. 이미 이어서 돌았으면 `false`.
    pub fn raise_for_end(&self, why: &'static str) -> bool {
        let mut st = self.lock();
        if st.ended {
            return false;
        }
        st.ended = true;
        Self::raise(&mut st, self.ceiling, why);
        true
    }

    /// 결과 꼬리에 붙일 요약: `effort low×7 medium×2` (+ ` (signals: tool failure 1)`)
    pub fn summary(&self) -> String {
        let st = self.lock();
        let mut s = String::from("effort");
        if st.used.is_empty() {
            s.push(' ');
            s.push_str(st.level.as_str());
        }
        for (e, n) in &st.used {
            s.push_str(&format!(" {}\u{d7}{n}", e.as_str()));
        }
        if !st.signals.is_empty() {
            let list: Vec<String> = st.signals.iter().map(|(k, n)| format!("{k} {n}")).collect();
            s.push_str(&format!(" (signals: {})", list.join(", ")));
        }
        s
    }
}

/// 세션의 provider 를 감싸 explore 자식의 요청마다 effort 를 바꾼다. 협상 래퍼 바깥에 둔다 — 거부는 그쪽이 처리한다.
pub struct Adaptive {
    pub inner: Arc<dyn Provider>,
    pub ctl: Arc<Controller>,
}

impl Provider for Adaptive {
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn api(&self) -> &'static str {
        self.inner.api()
    }
    fn complete<'a>(&'a self, req: &'a Request, sink: StreamSink<'a>) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
        Box::pin(async move {
            let level = self.ctl.request_level();
            let mut req = req.clone();
            req.effort = Some(level);
            let c = self.inner.complete(&req, sink).await?;
            self.ctl.sent(level, c.effort_sent.as_deref());
            Ok(c)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctl(settle: u32, session: Effort) -> Arc<Controller> {
        Controller::start(Settings { settle_steps: settle, ..Settings::default() }, Some(session)).unwrap()
    }

    /// 신호 없는 스텝들 — 스텝 번호는 `step` 부터 하나씩 늘고 호출은 매번 다르다 (반복 감지에 걸리지 않게)
    fn clean(ctl: &Controller, step: u64, n: u64) {
        for step in step..step + n {
            ctl.on_call(&ToolCall {
                id: "c".into(),
                name: "read_file".into(),
                arguments: format!("{{\"path\":\"f{step}.txt\"}}"),
            });
            ctl.on_result("read_file", Outcome::Ok, "x");
            ctl.on_step_end(step);
        }
    }

    #[test]
    fn starts_only_above_the_floor() {
        assert!(Controller::start(Settings::default(), None).is_none(), "세션 effort 가 없으면 그대로");
        assert!(Controller::start(Settings::default(), Some(Effort::Low)).is_none(), "바닥과 같으면 그대로");
        assert!(Controller::start(Settings::default(), Some(Effort::Off)).is_none());
        assert!(Controller::start(Settings { enabled: false, ..Settings::default() }, Some(Effort::Max)).is_none());
        assert_eq!(ctl(3, Effort::Max).request_level(), Effort::Low);
    }

    #[test]
    fn tool_failure_raises_at_once_and_clean_steps_lower_it() {
        let ctl = ctl(3, Effort::Max);
        ctl.on_call(&ToolCall { id: "c".into(), name: "read_file".into(), arguments: "{}".into() });
        ctl.on_result("read_file", Outcome::Error, "no such file");
        ctl.on_step_end(1);
        assert_eq!(ctl.request_level(), Effort::Medium, "실패한 스텝 다음 요청부터 한 단계 올라 있다");
        clean(&ctl, 2, 2);
        assert_eq!(ctl.request_level(), Effort::Medium, "2스텝으로는 안 내려간다");
        clean(&ctl, 4, 1);
        assert_eq!(ctl.request_level(), Effort::Low, "3스텝 연속 깨끗하면 한 단계");
    }

    #[test]
    fn repeat_and_empty_search_raise() {
        let ctl = ctl(3, Effort::Max);
        let call = ToolCall { id: "c".into(), name: "grep".into(), arguments: r#"{"pattern":"a"}"#.into() };
        ctl.on_call(&call);
        ctl.on_result("grep", Outcome::Ok, "a.txt:1: a");
        ctl.on_step_end(1);
        ctl.on_call(&call);
        ctl.on_result("grep", Outcome::Ok, "a.txt:1: a");
        ctl.on_step_end(2);
        assert_eq!(ctl.request_level(), Effort::Medium, "직전 스텝과 같은 호출이면 올린다");
        for step in 3.. {
            ctl.on_call(&ToolCall { arguments: format!("{{\"pattern\":\"p{step}\"}}"), ..call.clone() });
            ctl.on_result("grep", Outcome::Ok, "no matches for /x/");
            ctl.on_step_end(step);
            if step == 3 {
                assert_eq!(ctl.request_level(), Effort::Medium, "빈 결과 한 번은 올리지 않는다");
            }
            if step == 4 {
                assert_eq!(ctl.request_level(), Effort::High, "빈 결과 2회 연속이면 올린다");
                break;
            }
        }
        // 결과가 있으면 연속 카운트는 되돌아간다
        ctl.on_call(&ToolCall { arguments: "{\"pattern\":\"y\"}".into(), ..call.clone() });
        ctl.on_result("grep", Outcome::Ok, "no matches for /y/");
        ctl.on_call(&ToolCall { arguments: "{\"pattern\":\"z\"}".into(), ..call.clone() });
        ctl.on_result("grep", Outcome::Ok, "b.txt:2: z");
        ctl.on_step_end(5);
        assert_eq!(ctl.request_level(), Effort::High, "중간에 결과가 있으면 세지 않는다");
    }

    #[test]
    fn ceiling_budget_and_one_time_end_raise() {
        let ctl = Controller::start(Settings { budget_steps: 4, ..Settings::default() }, Some(Effort::High)).unwrap();
        for step in 1..=6 {
            ctl.on_call(&ToolCall {
                id: "c".into(),
                name: "read_file".into(),
                arguments: format!("{{\"path\":\"{step}\"}}"),
            });
            ctl.on_result("read_file", Outcome::Error, "boom");
            ctl.on_step_end(step);
        }
        assert_eq!(ctl.request_level(), Effort::High, "세션 effort 를 넘지 않는다");
        assert_eq!(ctl.summary(), "effort high (signals: budget 1, tool failure 6)");
        assert!(ctl.raise_for_end("empty report"));
        assert!(!ctl.raise_for_end("empty report"), "끝에서 이어서 도는 건 한 번뿐");
    }

    #[test]
    fn budget_step_raises_once() {
        let ctl = Controller::start(Settings { budget_steps: 2, ..Settings::default() }, Some(Effort::Max)).unwrap();
        clean(&ctl, 1, 3);
        assert_eq!(ctl.request_level(), Effort::Medium, "2스텝을 넘기면 한 번 올린다");
        clean(&ctl, 4, 3);
        assert_eq!(ctl.request_level(), Effort::Low, "깨끗하면 다시 내려오고 예산으로는 다시 올리지 않는다");
    }

    /// 요청한 단계를 모델이 거부해 협상 래퍼가 낮춰 보내면, 다음 올림은 그 단계를 건너뛴다
    #[test]
    fn a_level_the_model_rejects_is_skipped_next_time() {
        let ctl = ctl(3, Effort::Max);
        ctl.sent(Effort::Low, Some("low"));
        ctl.on_call(&ToolCall { id: "c".into(), name: "read_file".into(), arguments: "{}".into() });
        ctl.on_result("read_file", Outcome::Error, "boom");
        ctl.on_step_end(1);
        assert_eq!(ctl.request_level(), Effort::Medium);
        ctl.sent(Effort::Medium, Some("low"));
        assert_eq!(ctl.request_level(), Effort::Medium, "요청 단계는 그대로 — 보낸 값이 낮았을 뿐");
        ctl.on_result("read_file", Outcome::Error, "boom");
        ctl.on_step_end(2);
        assert_eq!(ctl.request_level(), Effort::High, "거부된 medium 은 건너뛴다");
        // 요약은 실제로 보낸 단계만 센다 — medium 은 거부되어 low 로 나갔다
        assert_eq!(ctl.summary(), "effort low\u{d7}2 (signals: tool failure 2)");
    }

    /// 래퍼는 매 요청의 effort 를 그때의 단계로 바꾼다 (id·api 는 안쪽 그대로)
    #[tokio::test]
    async fn wrapper_sets_each_request_to_the_current_level() {
        struct Echo(std::sync::Mutex<Vec<Option<Effort>>>);
        impl Provider for Echo {
            fn id(&self) -> &str {
                "zai"
            }
            fn api(&self) -> &'static str {
                "openai-chat"
            }
            fn complete<'a>(
                &'a self,
                req: &'a Request,
                _s: StreamSink<'a>,
            ) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
                self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(req.effort);
                Box::pin(async { Ok(Completion { text: "ok".into(), ..Default::default() }) })
            }
        }
        let echo = Arc::new(Echo(std::sync::Mutex::new(vec![])));
        let ctl = ctl(3, Effort::Max);
        let w = Adaptive { inner: echo.clone(), ctl: ctl.clone() };
        assert_eq!((w.id(), w.api()), ("zai", "openai-chat"));
        let req = Request::new("m", vec![xita_llm::Message::user("hi")]);
        w.complete(&req, &|_| {}).await.unwrap();
        ctl.on_result("read_file", Outcome::Error, "boom");
        w.complete(&req, &|_| {}).await.unwrap();
        assert_eq!(
            *echo.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![Some(Effort::Low), Some(Effort::Medium)]
        );
    }

    #[test]
    fn continuation_is_decided_from_the_report_and_the_brief() {
        let done = TurnEndReason::Completed;
        let stuck = TurnEndReason::Repeating;
        assert_eq!(
            continuation_reason(&done, "ESCALATE: a or b depends on the caller", "find x", 0),
            Some(Continuation::Escalate),
            "ESCALATE 는 도구 호출 수와 상관없이 먼저 본다"
        );
        assert_eq!(
            continuation_reason(&done, "**ESCALATE** — needs a decision", "find x", 2),
            Some(Continuation::Escalate)
        );
        assert_eq!(continuation_reason(&done, "   ", "find x", 0), Some(Continuation::EmptyReport));
        // 다바이트 문자로 시작하는 첫 줄은 판정 중 패닉하지 않는다 (바이트 경계)
        assert_eq!(continuation_reason(&done, "각각각각 ESCALATE 라는 단어만 쓴 보고", "find x", 3), None);
        assert_eq!(continuation_reason(&stuck, "partial", "find x", 1), Some(Continuation::Stuck));
        // 도구를 한 번도 안 쓴 답 — 근거를 요구한 위임이어도 더 분명한 쪽을 본다
        let brief = "파일 경로와 줄번호와 함께 보고하라";
        assert_eq!(continuation_reason(&done, "the answer is 42 (`a.txt:1`)", brief, 0), Some(Continuation::NoToolUse));
        assert_eq!(continuation_reason(&done, "the answer is 42", "find x", 0), Some(Continuation::NoToolUse));
        assert_eq!(continuation_reason(&done, "the answer is 42 (`a.txt:1`)", brief, 4), None, "읽었으면 그대로");
        assert_eq!(
            continuation_reason(&done, "a is 3 because the constant says so", brief, 3),
            Some(Continuation::NoEvidence)
        );
        assert_eq!(continuation_reason(&done, "a is 3 (`crates/a/b.rs:30`)", brief, 3), None);
        assert_eq!(continuation_reason(&done, "a is 3 (b.rs:30)", brief, 3), None);
        assert_eq!(continuation_reason(&done, "see https://example.com/a", brief, 1), None);
        assert_eq!(
            continuation_reason(&done, "no citations here", "find x", 3),
            None,
            "근거를 요구하지 않은 위임은 그대로 둔다"
        );
        assert!(!is_citation("10:30") && !is_citation("줄번호:") && !is_citation("..."));
    }

    #[test]
    fn nudge_text_names_what_is_missing() {
        assert!(
            nudge(Continuation::NoEvidence).contains("근거") || nudge(Continuation::NoEvidence).contains("evidence")
        );
        assert!(nudge(Continuation::NoToolUse).contains("읽") || nudge(Continuation::NoToolUse).contains("Read"));
        assert!(nudge(Continuation::Escalate).contains("ESCALATE"));
    }
}
