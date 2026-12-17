//! `agent`: 일을 서브에이전트에게 맡긴다. 자식은 따로 된 세션에서 돌고, 마지막 보고만 돌려준다.
//!
//! - `explore`: 읽기·검색 도구만 (read_file·grep·glob·web·recall). 여러 개를 한 번에 병렬로 띄울 수 있다.
//! - `general`: `agent`·`todo_write` 를 뺀 모든 도구. 혼자 돈다 (파일을 바꿀 수 있어서).
//! - `research`: 설정 `[tools] research_command` 의 외부 리서치 에이전트(예: Aside 브라우저 에이전트)에 맡긴다.
//!   로그인된 브라우저로 여러 페이지를 돌아보는 조사용. 병렬 가능, 최대 20분.
//! - `background: true`: 과제 id 를 즉시 돌려주고 메인은 계속 작업한다. 자식은 프로세스 안에서 따로 돌고
//!   (데몬 턴이면 CLI 를 꺼도 유지), 끝나면 노트로 알리며 보고는 `task_check` 로 받는다. 세션을 바꾸면 끊는다.
//! - 자식 세션은 부모 세션 폴더 `agents/` 아래 남는다. 자식은 다시 서브에이전트를 부르지 못한다.
//! - 자식의 시작·진행은 `subagent/start`·`subagent/progress` 이벤트로 부모 화면에 흐르고, 과제 표지는
//!   자식 폴더 `task.json` 에 남는다 (기록 전문은 자식 세션 파일).
//! - 난이도(`weight`: light · normal · heavy)와 종류가 자식의 모델·시작 effort 를 정한다 (`plan` 함수). 부모 = 세션의 provider·모델·effort.
//!   - explore light·normal: 모델은 기본이 세션 모델 — `[subagent] model_routing` 을 켜면 속도표가 고른 빠른 모델([`crate::model_speed`]),
//!     `[subagent] explore_model` 로 고정할 수도 있다. effort 는 `[subagent] effort_floor`(기본 low) 부터 신호에 따라 올린다
//!     ([`crate::adaptive`], 상한 = 세션 effort).
//!   - explore heavy: 세션 모델 · effort 바닥 low 부터 (같은 적응).
//!   - general: 모델은 언제나 세션 모델. light·normal 은 세션 effort 한 단계 아래부터 같은 적응(`[subagent] general_step_down`, 기본 켜짐),
//!     heavy 는 세션 effort 그대로.
//!
//! ## Model Experience
//! - What the model sees: `agent` 스키마 (약 250 토큰, `weight` enum 포함) 과 explore 자식 안내문 한 문장(`ESCALATE` 안내).
//!   결과는 자식의 마지막 보고 + 단계·도구 수 한 줄 — explore 에는 단계별 effort 사용 요약이, 모델이 세션 모델과 다르면
//!   `model <id>` 가 붙는다. 고른 `weight` 는 `agent` 호출 인자로 부모 세션 로그에 남는다.
//! - Token effect: 큰 탐색의 중간 결과가 부모 맥락에 쌓이지 않는다 (보고만 들어온다). 자식 비용은 따로 든다.
//! - KV Cache effect: 자식은 부모와 같은 system 앞부분을 쓴다. 세션 모델로 도는 자식은 그대로 provider 캐시를 나눠 쓴다.
//!   모델이 다른 자식은 부모의 프롬프트 캐시 접두사를 같이 쓰지 않는다 — 캐시는 모델별이라 그 자식의 첫 요청은 전체 입력 단가로
//!   나가고, 2번째 요청부터 자식 세션 안에서 쌓인 자기 접두사를 쓴다. 부모 쪽 캐시는 영향을 받지 않는다.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use xita_llm::{BoxFuture, Effort, Provider, ToolSpec};
use xita_loop::{Agent, AgentEvent, Cancel, Hook, LoopConfig, SharedEmit};
use xita_session::{Event, Session};
use xita_tools::{Concurrency, Registry, Tool, ToolOutput};

use crate::config::{Config, ProviderSection};

/// explore 자식이 쓰는 도구
const EXPLORE_TOOLS: &[&str] = &["read_file", "grep", "glob", "web_fetch", "web_search", "context_recall", "clock"];
/// general 자식에게도 주지 않는 도구
const NEVER: &[&str] = &["agent", "task_check", "todo_write", "memory_write", "memory_delete"];
/// 자식 한 번의 단계 상한 (폭주 방지. 반복 감지도 따로 돈다)
const CHILD_STEPS: u64 = 150;
/// task.json 에 남기는 과제 본문의 최대 글자
const TASK_PROMPT_CHARS: usize = 4_000;

/*
 * 난이도 인자 (새, 2026-11-25)
 * 변경 전 정책: `agent` 에 난이도 인자가 없었다. 모든 위임이 같은 취급을 받았고 모델은 "이 일이 가벼운지" 를 알릴 길이 없었다.
 * 변경 후 정책: 선택 인자 `weight` 를 받는다 — light(단순 조회·요약) · normal(기본) · heavy(설계·까다로운 디버깅·대규모 수정).
 *   값은 [`plan`] 이 자식의 모델·시작 effort 를 정하는 데 쓴다. 없거나 null 이면 normal. 그 밖의 값은 자식을 띄우지 않고
 *   도구 오류로 돌려준다(fail loud). 선택은 `agent` 호출 인자로 부모 세션 로그에 남는다.
 * 변경 이유: 단순 조회에 큰 모델·높은 effort 를 쓰지 않게 (소유자 2026-11-25).
 * 영향 범위: `agent` 도구 스키마(+속성 하나) 와 그 인자를 받는 explore·general 실행. research 는 보지 않는다(틀린 값은 오류).
 */
/// `agent` 도구의 `weight` 인자 — 과제가 얼마나 어려운지
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Weight {
    /// 단순 조회·요약
    Light,
    /// 기본
    Normal,
    /// 설계·까다로운 디버깅·대규모 수정
    Heavy,
}

impl Weight {
    /// 인자가 없거나 null 이면 `Normal`. 다른 값은 도구 오류
    fn parse(v: Option<&Value>) -> Result<Self, String> {
        let Some(v) = v.filter(|v| !v.is_null()) else { return Ok(Self::Normal) };
        match v.as_str() {
            Some("light") => Ok(Self::Light),
            Some("normal") => Ok(Self::Normal),
            Some("heavy") => Ok(Self::Heavy),
            _ => {
                let shown: String = v.to_string().chars().take(40).collect();
                Err(format!("invalid argument weight: {shown} (light|normal|heavy)"))
            }
        }
    }
}

/// 자식 하나를 어떻게 띄울지 — 순수 함수 [`plan`] 이 정한다. 부모 = 세션의 provider·모델·effort
#[derive(Debug, Clone, PartialEq)]
struct Plan {
    /// 부모와 다른 모델 (None = 세션 모델)
    model: Option<String>,
    /// 적응 effort 컨트롤러 설정 (None = 세션 effort 그대로)
    adaptive: Option<crate::adaptive::Settings>,
    /// 턴이 끝난 뒤 마무리 검사로 한 번 이어서 도는가 — explore 만
    finish: bool,
}

/*
 * 난이도 → 모델·시작 effort (새, 2026-11-25)
 * 변경 전 정책: 자식은 언제나 세션 모델이었다 — explore 는 effort_floor 부터 적응, general 은 세션 effort 그대로.
 * 변경 후 정책: 부모 = 세션의 provider·모델·effort 라 하고,
 *   - explore light·normal: 모델은 속도표가 고른 빠른 모델(`fast`, `[subagent] model_routing` · 없으면 세션 모델) · effort 바닥 =
 *     effort_floor · 적응 상한 = 세션 effort.
 *   - explore heavy: 세션 모델 · effort 바닥 effort_floor(기본 low) — 기존 적응 그대로.
 *   - general (general_step_down = false): 모든 weight 에서 세션 모델 + 세션 effort.
 *   - general (기본, general_step_down = true) light·normal: 세션 모델, 세션보다 한 단계 낮은 값에서 시작해 기존 적응 컨트롤러
 *     (실행 중 신호 올림·내림, 상한 = 세션 effort)를 쓴다. heavy: 세션 모델 + 세션 effort.
 *   마무리 검사(빈 보고·도구 0회·근거 없음·ESCALATE 로 이어서 돌기)는 explore 에만 적용한다 — general 은 도구 없이 답하는 일이
 *   정상일 수 있다. effort 가 세션 effort 를 넘지 않는 것은 컨트롤러의 상한이 보장한다 (바닥이 세션 값보다 높거나 세션 effort 가
 *   없으면 조절하지 않는 기존 동작 유지).
 * 변경 이유: 이름(flash)·출시일이 아니라 실측 속도로 explore 모델을 고르고, 가벼운 일부터 낮은 단계로 시작하게 (소유자 2026-11-25).
 * 영향 범위: explore light·normal 자식의 모델, general light·normal 자식의 시작 effort(general_step_down 을 끄면 세션 effort). 커널은 바뀌지 않는다.
 */
/// 종류·난이도·설정으로 자식의 모델·적응 effort·마무리 검사 여부를 정한다. `fast` 는 이미 골라 둔 explore 용 모델
fn plan(
    explore: bool,
    weight: Weight,
    settings: crate::adaptive::Settings,
    session: Option<Effort>,
    fast: Option<String>,
) -> Plan {
    if explore {
        return Plan {
            model: if weight == Weight::Heavy { None } else { fast },
            adaptive: Some(settings),
            finish: true,
        };
    }
    // general 은 파일을 바꾸는 자식이라 모델은 세션 것. 도구 없이 답하는 일이 정상일 수 있어 마무리 검사는 하지 않는다
    let below = session.and_then(Effort::lower);
    Plan {
        model: None,
        adaptive: (settings.general_step_down && weight != Weight::Heavy && below.is_some())
            .then_some(crate::adaptive::Settings { enabled: true, floor: below.unwrap_or(Effort::Low), ..settings }),
        finish: false,
    }
}

/*
 * 변경 전 정책: 자식의 LoopConfig 는 세션 것에서 max_steps 만 바꿨다 — 모델은 언제나 세션 모델이었다.
 * 변경 후 정책: 모델이 다른 자식은 `model` 과 함께 그 모델의 요청 필드(`model_extra`)·beta 헤더(`model_betas`)도 세션 provider 행에서
 *   그 모델 것으로 바꾼다. 루프가 `config.model` 로 요청을 만들고 같은 값으로 `request/header` 를 남기므로 헤더에는 처음부터 실제로
 *   보낸 모델이 적힌다 (Model-visible ⟺ logged) — provider 래퍼 안에서 몰래 바꾸지 않는다.
 * 변경 이유: 세션 모델의 전용 필드(예: Claude 의 beta 헤더)가 다른 모델 요청에 실려 가는 것을 막고, 로그만으로 요청을 다시 만들게.
 * 영향 범위: 모델이 바뀐 자식의 요청 body·헤더. 모델이 같으면 전과 같다.
 */
/// 자식의 요청 설정. `model` 이 세션 모델과 다르면 그 모델(과 그 모델의 요청 필드)로 바꾼다
fn child_config(base: &LoopConfig, section: Option<&ProviderSection>, model: Option<&str>) -> LoopConfig {
    let Some(model) = model.filter(|m| *m != base.model) else { return base.clone() };
    let extra = section
        .and_then(|s| s.model_extra.get(model))
        .and_then(|t| serde_json::to_value(t).ok())
        .and_then(|v| v.as_object().cloned());
    LoopConfig {
        model: model.to_string(),
        request_extra: extra.unwrap_or_default(),
        betas: section.and_then(|s| s.model_betas.get(model)).cloned().unwrap_or_default(),
        ..base.clone()
    }
}

/*
 * 변경 전 정책: 서브에이전트 도구는 세션 provider 와 모델을 알지 못했다 — 자식은 언제나 세션 모델이었다.
 * 변경 후 정책: `Routing` 이 세션 provider 의 행(후보 모델 목록·모델별 요청 필드·창 크기), 그중 후보가 되는 모델(부모와 다르고
 *   models.dev 에서 폐기되지 않았고 도구 호출을 지원하는 것 — `model_limits::usable_models`), 모델 라우팅 설정, 속도표 캐시가 있는
 *   홈을 들고 있다. 자동 선택을 쓰지 않을 때(끄거나 explore_model 고정)는 models.dev 캐시를 읽지 않는다.
 * 변경 이유: explore 자식의 모델을 실측 속도로 고르게 (소유자 2026-11-25).
 * 영향 범위: `agent` 도구를 만들 때 models.dev 캐시 파일 하나를 읽는다 (자동 선택을 쓸 때만). 고른 모델이 없는 세션은 후보가 없다.
 */
/// explore 자식의 모델을 고르는 데 필요한 것 (`[subagent]` model_* 키)
pub struct Routing {
    pub settings: crate::model_speed::Settings,
    /// 세션 provider 행. 고른 모델이 없으면 None — 후보도 없다 (자식은 언제나 세션 모델)
    pub section: Option<ProviderSection>,
    /// 후보 모델 id (세션 provider 의 다른 모델 중 쓸 수 있는 것)
    pub candidates: Vec<String>,
    /// 속도표 캐시(`cache/model-speed.json`)·학습된 창·수동 `/context-window` 값을 읽는 홈
    pub home: PathBuf,
}

impl Default for Routing {
    /// 후보 없음 — 자식은 언제나 세션 모델 (테스트·고른 모델이 없는 세션)
    fn default() -> Self {
        Self { settings: Default::default(), section: None, candidates: vec![], home: PathBuf::new() }
    }
}

impl Routing {
    /// 설정은 `[subagent]` 에서 읽는다 (`build_agent` 가 쓴다)
    pub fn new(cfg: &Config, section: Option<&ProviderSection>, parent: &str, home: &Path) -> Self {
        Self::with_settings(crate::model_speed::Settings::from_config(&cfg.subagent), section, parent, home)
    }

    /// 세션 provider 의 모델 중 부모와 다른 것을 models.dev 캐시로 거른다. 자동 선택을 쓰지 않으면(끄거나 `explore_model` 고정) 읽지 않는다
    pub fn with_settings(
        settings: crate::model_speed::Settings,
        section: Option<&ProviderSection>,
        parent: &str,
        home: &Path,
    ) -> Self {
        let candidates = match section {
            Some(s) if settings.routing && settings.explore_model.is_empty() => {
                let others: Vec<&str> = s.models.iter().map(String::as_str).filter(|m| *m != parent).collect();
                crate::model_limits::usable_models(home, &s.id, &others)
            }
            _ => vec![],
        };
        Self { settings, section: section.cloned(), candidates, home: home.to_path_buf() }
    }
}

/// 백그라운드 서브에이전트 과제 상태 (세션 하나). 자식은 이 프로세스 안에서 돌므로 프로세스가 꺼지면 함께 끊긴다
/// (자식 세션 로그는 남는다). 목록·보고는 세션 폴더 `tasks.json` 에 남겨 다시 열어도 보이게 한다 — [`Tasks::open`].
/// 완료 알림은 `Workbench` 노트로 다음 턴에 모델에게 가고, 보고 전문은 `task_check` 로 한 번 돌려준다.
#[derive(Default)]
pub struct Tasks(Mutex<TasksInner>);

#[derive(Default)]
struct TasksInner {
    next: u64,
    list: Vec<Task>,
    /// 과제 기록 (`<세션>/tasks.json`). 없으면 기록하지 않는다 (테스트).
    record: Option<PathBuf>,
}

pub struct Task {
    pub id: String,
    pub description: String,
    pub kind: String,
    pub session: String,
    /// `Ok(보고)` · `Err(사유)` — None 이면 아직 도는 중
    pub done: Option<Result<String, String>>,
    handle: Option<tokio::task::AbortHandle>,
}

/*
 * 백그라운드 과제 영속화·복구 (새, 2026-11-19, C3)
 * 변경 전 정책: 과제 목록·보고가 메모리뿐이었다(Tasks::default). 자식은 데몬 프로세스 안 tokio 작업이라 데몬이
 *   다시 뜨면 함께 죽는데, 완료 노트는 notes.json 에 남는다. 그래서 "task_check 로 보고를 읽으라" 는 노트만 남고
 *   보고는 사라졌으며(task_check → "그런 과제 없습니다"), 돌던 과제는 아무 흔적 없이 없어졌다.
 * 변경 후 정책: 과제를 <세션>/tasks.json 에 적고(add·finish·kill_all·drain), 같은 세션을 다시 열 때 읽는다.
 *   돌던 과제는 끊긴 것으로 표시하고 노트로 알린다(자식 세션 id 를 함께). 끝나고 아직 안 읽은 보고는 그대로 남겨
 *   task_check 가 받을 수 있게 한다. 과제 번호는 이어서 센다. 같은 폴더의 jobs.json 과 같은 방식.
 * 변경 이유: 데몬 재시작이 과제 보고를 조용히 삼켰다 (분석 xita-9-core-desktop-12 의 C3, 소유자 지시 2026-11-19).
 * 영향 범위: 세션 폴더에 파일 하나(tasks.json)가 늘고, 다시 열 때 끊긴 과제 알림이 노트로 붙는다. 자식을 되살리지는
 *   않는다(같은 과제가 두 번 돌 수 있어 비용·중복 위험). 동기 agent 호출·research 는 그대로.
 */
/// 기록에 남기는 보고 최대 글자 (자식 보고가 비정상적으로 커도 세션 파일이 자라지 않게)
const REPORT_CHARS: usize = 64_000;

/// 끊긴 과제의 자식 폴더 표지에 상태를 적는다 (목록이 이 값을 보고 "끊김" 으로 보인다)
fn mark_child_interrupted(session_dir: &std::path::Path, child: &str) {
    if child.is_empty() {
        return;
    }
    let path = session_dir.join("agents").join(child).join("task.json");
    let mut v: Value =
        std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({}));
    v["state"] = json!("interrupted");
    if let Ok(text) = serde_json::to_string(&v) {
        let _ = std::fs::write(path, text);
    }
}

impl Tasks {
    /// 세션 폴더의 과제 기록을 읽어 연다. 돌던 과제는 끊긴 것으로 표시하고, 알릴 노트를 함께 돌려준다.
    pub fn open(session_dir: &std::path::Path) -> (Self, Vec<String>) {
        let path = session_dir.join("tasks.json");
        let saved: Vec<Value> =
            std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let mut list = Vec::new();
        let mut notes = Vec::new();
        let mut next = 0_u64;
        for v in saved {
            let id = v["id"].as_str().unwrap_or_default().to_string();
            if id.is_empty() {
                continue;
            }
            next = next.max(id.trim_start_matches('t').parse::<u64>().unwrap_or(0));
            let description = v["description"].as_str().unwrap_or_default().to_string();
            let session = v["session"].as_str().unwrap_or_default().to_string();
            let done = match v["state"].as_str() {
                Some("done") => Some(Ok(v["report"].as_str().unwrap_or_default().to_string())),
                Some("failed") => Some(Err(v["error"].as_str().unwrap_or_default().to_string())),
                // 돌던 과제는 이 프로세스와 함께 죽었다 — 다시 띄우지 않고 끊긴 사실만 남긴다
                _ => {
                    let why = crate::tr!(
                        "끊김: 에이전트 프로세스가 다시 시작되었습니다 (자식 세션 {session} 기록은 남음)",
                        "interrupted: the agent process restarted (child session {session} keeps its log)"
                    );
                    // 자식 폴더에도 남긴다 — 목록(/agents·웹)이 turn/end 만 보고 영원히 "진행 중" 으로 보이지 않게
                    mark_child_interrupted(session_dir, &session);
                    notes.push(crate::tr!(
                        "백그라운드 과제 {id} ({description}) 가 에이전트 프로세스가 다시 시작되면서 끊겼습니다 — 자식 세션 {session} 기록은 남아 있습니다. 필요하면 같은 과제를 다시 맡기세요.",
                        "background task {id} ({description}) was interrupted when the agent process restarted — child session {session} keeps its log. Delegate it again if you still need it."
                    ));
                    Some(Err(why))
                }
            };
            list.push(Task {
                id,
                description,
                kind: v["kind"].as_str().unwrap_or_default().to_string(),
                session,
                done,
                handle: None,
            });
        }
        let tasks = Self(Mutex::new(TasksInner { next, list, record: Some(path) }));
        if !notes.is_empty() {
            let inner = tasks.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.save();
        }
        (tasks, notes)
    }

    fn add(&self, description: &str, kind: &str, session: &str) -> String {
        let mut inner = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.next += 1;
        let id = format!("t{}", inner.next);
        inner.list.push(Task {
            id: id.clone(),
            description: description.to_string(),
            kind: kind.to_string(),
            session: session.to_string(),
            done: None,
            handle: None,
        });
        inner.save();
        id
    }

    fn set_handle(&self, id: &str, handle: tokio::task::AbortHandle) {
        if let Some(t) =
            self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).list.iter_mut().find(|t| t.id == id)
        {
            t.handle = Some(handle);
        }
    }

    fn finish(&self, id: &str, result: Result<String, String>) {
        let mut inner = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(t) = inner.list.iter_mut().find(|t| t.id == id) {
            t.done = Some(result);
            t.handle = None;
        }
        inner.save();
    }

    /// 세션을 닫거나 바꿀 때 돌던 과제를 끊는다 (자식 세션 로그는 그 시점까지 남는다)
    pub fn kill_all(&self) {
        let mut inner = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for t in inner.list.iter_mut() {
            if let Some(h) = t.handle.take() {
                h.abort();
                t.done.get_or_insert(Err("cancelled: the session moved on".into()));
            }
        }
        inner.save();
    }

    /// 도는 과제가 하나라도 있나
    pub fn any_running(&self) -> bool {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).list.iter().any(|t| t.done.is_none())
    }

    /// `task_check` 출력. 끝난 과제는 보고를 한 번 돌려주고 목록에서 지운다(모델 맥락이 다시 차지 않게).
    fn drain(&self, want: Option<&str>) -> Vec<String> {
        let mut inner = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let picks: Vec<usize> =
            inner.list.iter().enumerate().filter(|(_, t)| want.is_none_or(|w| t.id == w)).map(|(i, _)| i).collect();
        let mut out = Vec::new();
        for i in picks.into_iter().rev() {
            let t = &inner.list[i];
            let line = match &t.done {
                None => crate::tr!(
                    "{} · 도는 중 · {} ({} subagent · session {})",
                    "{} · running · {} ({} subagent · session {})",
                    &t.id,
                    &t.description,
                    &t.kind,
                    &t.session
                ),
                Some(Ok(report)) => {
                    let l =
                        crate::tr!("{} · 마침 · {}\n\n{report}", "{} · done · {}\n\n{report}", &t.id, &t.description);
                    inner.list.remove(i);
                    l
                }
                Some(Err(e)) => {
                    let l = crate::tr!("{} · 실패 · {} — {e}", "{} · failed · {} — {e}", &t.id, &t.description);
                    inner.list.remove(i);
                    l
                }
            };
            out.push(line);
        }
        out.reverse();
        if let Some(w) = want
            && out.is_empty()
        {
            out.push(crate::tr!("그런 백그라운드 과제가 없습니다: {w}", "no such background task: {w}"));
        }
        // 보고를 건네준 과제는 기록에서도 뺀다 (다시 열 때 또 나오지 않게)
        inner.save();
        out
    }
}

impl TasksInner {
    /// 지금 목록을 세션 폴더에 적는다. 남은 과제가 없으면 파일을 지운다 (jobs.json 과 같은 방식).
    fn save(&self) {
        let Some(path) = &self.record else { return };
        if self.list.is_empty() {
            let _ = std::fs::remove_file(path);
            return;
        }
        let rows: Vec<Value> = self
            .list
            .iter()
            .map(|t| {
                let (state, report, error) = match &t.done {
                    None => ("running", String::new(), String::new()),
                    Some(Ok(r)) => {
                        let kept: String = r.chars().take(REPORT_CHARS).collect();
                        // 잘렸으면 알린다 — 모델이 잘린 보고를 전문으로 오해하지 않게
                        let report = if kept.chars().count() < r.chars().count() {
                            format!("{kept}\n\n[…보고가 길어 {REPORT_CHARS}자에서 잘렸습니다. 전문은 자식 세션 기록에 있습니다.]")
                        } else {
                            kept
                        };
                        ("done", report, String::new())
                    }
                    Some(Err(e)) => ("failed", String::new(), e.clone()),
                };
                json!({
                    "id": t.id,
                    "description": t.description,
                    "kind": t.kind,
                    "session": t.session,
                    "state": state,
                    "report": report,
                    "error": error,
                })
            })
            .collect();
        if let Ok(text) = serde_json::to_string(&rows) {
            let _ = std::fs::write(path, text);
        }
    }
}

/// 백그라운드 서브에이전트 과제를 확인하고 끝난 보고를 받는다.
pub struct TaskCheck {
    pub bench: Arc<crate::workbench::Workbench>,
}

impl Tool for TaskCheck {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "task_check".into(),
            description: "Check background subagent tasks (started with the agent tool's background option). \
                Without id, lists every task of this session; a finished task's full report is returned once and \
                removed. Use it between steps instead of waiting."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "task id like t1 (omit for all)"}
                },
                "additionalProperties": false
            }),
        }
    }
    fn concurrency(&self, _args: &Value) -> Concurrency {
        Concurrency::Safe
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let lines = self.bench.tasks.drain(args["id"].as_str());
            if lines.is_empty() {
                return ToolOutput::ok(crate::tr!(
                    "백그라운드 과제가 없습니다 (agent 도구에 background 옵션으로 띄운다)",
                    "no background tasks (start one with the agent tool's background option)"
                ));
            }
            ToolOutput::ok(lines.join("\n\n"))
        })
    }
}

/// 이번 턴의 화면 이벤트 싱크. Runner 가 턴을 시작할 때 화면 emit 을 넣고, 서브에이전트가 자식 진행을 흘린다.
/// 턴이 없으면 아무 일도 하지 않는다 (Local CLI·데몬·테스트 모두 같은 경로).
#[derive(Default)]
pub struct SubProgress(Mutex<Option<SharedEmit>>);

impl SubProgress {
    pub fn set(&self, f: SharedEmit) {
        *self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(f);
    }
    fn clear(&self) {
        *self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
    fn send(&self, e: AgentEvent) {
        if let Some(f) = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
            f(e);
        }
    }
}

/// 턴이 끝나면 싱크를 비운다 (early return 에도 남지 않게)
pub(crate) struct SinkGuard(Arc<SubProgress>);

impl SinkGuard {
    pub(crate) fn new(sink: Arc<SubProgress>) -> Self {
        Self(sink)
    }
}

impl Drop for SinkGuard {
    fn drop(&mut self) {
        self.0.clear();
    }
}

/*
 * 변경 전 정책: 모든 일을 메인 대화 하나에서 했다. 큰 탐색의 중간 결과(파일 내용·검색 결과)가 메인 맥락을 채웠다.
 * 변경 후 정책: `agent` 도구로 서브에이전트를 띄운다. 같은 provider·모델, 따로 된 세션, 마지막 보고만 돌려준다.
 *   explore 는 읽기 전용이라 병렬로, general 은 파일을 바꿀 수 있어 혼자 돈다. 권한: plan 모드에서는 explore 만,
 *   ask 모드에서는 general 을 띄울 때 한 번 묻는다 (허용하면 그 자식 안의 도구는 다시 묻지 않는다).
 * 변경 이유: 여러 저장소·수십 개 파일을 훑는 조사, 서로 독립적인 큰 작업을 메인 맥락 밖에서 하게 (사용자 요청).
 * 영향 범위: 도구 목록 (+1개, 약 200 토큰). 자식 세션은 부모 세션 폴더 agents/ 에 남는다.
 */
pub struct SubAgent {
    pub provider: Arc<dyn Provider>,
    pub config: LoopConfig,
    /// 부모의 system 메시지 (자식도 같은 지침·실행 환경으로 일한다)
    pub system: Option<String>,
    /// 자식이 쓸 수 있는 도구 (부모 도구에서 고른다)
    pub tools: Registry,
    /// 재시도·하네스 훅 (권한 훅은 넣지 않는다: 띄울 때 이미 판단했다)
    pub hooks: Vec<Arc<dyn Hook>>,
    pub spill: crate::config::SpillSection,
    /// 자식 세션을 만들 곳 (`<부모 세션>/agents`)
    pub root: PathBuf,
    /// research 종류를 맡길 외부 명령 (비면 research 없음)
    pub research: Vec<String>,
    /// 이번 턴의 화면 싱크 (자식 시작·진행 이벤트를 부모 화면으로 흘린다)
    pub progress: Arc<SubProgress>,
    /// 세션 상태 — 백그라운드 과제 등록·완료 노트
    pub bench: Arc<crate::workbench::Workbench>,
    /// 자식의 압축 정책 (부모와 같은 창·설정) — 넘침 복구에 쓴다
    pub policy: crate::compact::Policy,
    /// 켜져 있으면 자식도 턴 중간 압축 체크를 한다 (부모와 같은 설정)
    pub auto_compact: bool,
    /// 자식의 적응 effort 설정 (`[subagent]`, [`crate::adaptive`])
    pub adaptive: crate::adaptive::Settings,
    /// explore 자식의 모델 자동 선택 (`[subagent]` model_* 키, [`crate::model_speed`])
    pub routing: Routing,
}

/// 외부 리서치 에이전트 한 번의 시간 제한
const RESEARCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20 * 60);
/// 돌려줄 보고의 최대 글자 (넘으면 끝부분)
const RESEARCH_CHARS: usize = 40_000;

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for d in chars.by_ref() {
                    if d.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/*
 * 변경 전 정책: 서브에이전트는 xita 안의 모델(explore·general)뿐이었다.
 * 변경 후 정책: `[tools] research_command` 가 있으면 `agent` 에 research 종류를 더한다. 과제 앞에 "조사만, 보내기·결제·수정 금지,
 *   출처 URL 과 함께 보고" 를 붙여 그 명령의 마지막 인자로 넘기고, stdout(ANSI 제거, 4만 자까지)을 보고로 돌려준다.
 *   20분 안에 끝나지 않거나 실패하면 오류. 권한 모드에서는 읽기로 본다 (plan 에서도 쓸 수 있다).
 * 변경 이유: 로그인된 브라우저로 여러 사이트를 오래 조사하는 일은 Aside 같은 브라우저 에이전트가 낫다 (사용자 요청).
 * 영향 범위: research_command 를 적은 사용자의 `agent` 도구 스키마·실행. 외부 에이전트의 비용·로그인은 그쪽 설정을 따른다.
 */
impl SubAgent {
    async fn research(&self, prompt: &str) -> Result<String, String> {
        let (prog, rest) = self.research.split_first().ok_or("research_command is not set")?;
        let task = format!(
            "Research task (read and gather information only: do not submit forms, send messages, post, buy, \
             delete or change anything). When done, report the findings concisely with source URLs.\n\n{prompt}"
        );
        let mut cmd = tokio::process::Command::new(prog);
        cmd.args(rest)
            .arg(task)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let out = tokio::time::timeout(RESEARCH_TIMEOUT, cmd.output())
            .await
            .map_err(|_| format!("{prog} did not finish within {} minutes", RESEARCH_TIMEOUT.as_secs() / 60))?
            .map_err(|e| format!("cannot run {prog}: {e}"))?;
        let text = strip_ansi(&String::from_utf8_lossy(&out.stdout)).trim().to_string();
        if !out.status.success() || text.is_empty() {
            let err = strip_ansi(&String::from_utf8_lossy(&out.stderr));
            let tail: String = err.trim().chars().rev().take(2000).collect::<Vec<_>>().into_iter().rev().collect();
            return Err(format!("{prog} failed ({}): {tail}", out.status));
        }
        let n = text.chars().count();
        let report = if n > RESEARCH_CHARS {
            format!(
                "[last {RESEARCH_CHARS} of {n} chars]\n{}",
                text.chars().skip(n - RESEARCH_CHARS).collect::<String>()
            )
        } else {
            text
        };
        Ok(format!("{report}\n\n[research subagent · {prog}]"))
    }
}

fn pick(all: &Registry, explore: bool) -> Registry {
    let mut r = all.clone();
    for spec in all.specs() {
        let keep =
            if explore { EXPLORE_TOOLS.contains(&spec.name.as_str()) } else { !NEVER.contains(&spec.name.as_str()) };
        if !keep {
            r.remove(&spec.name);
        }
    }
    r
}

impl SubAgent {
    /*
     * 서브에이전트 진행 공개 (변경)
     * 변경 전 정책: 자식이 무엇을 하는지는 자식 세션 파일에만 남고, 부모 화면에는 최종 보고 한 번만 돌아왔다.
     *   자식 세션은 세션 목록에도 나오지 않아 진행·기록을 들여다볼 길이 없었다.
     * 변경 후 정책: 자식을 만들 때 `subagent/start`(세션 id·kind·설명) 를, 자식이 도는 동안 스텝·도구 수가
     *   바뀔 때마다 `subagent/progress` 를 부모 화면으로 흘린다. 자식 폴더에는 task.json(부모 id·kind·설명·과제) 을
     *   남겨 목록·기록 보기(`/agents`, 데몬 API)에 쓴다. 세션 로그 포맷은 그대로 (라이브 이벤트는 기록하지 않는다).
     * 변경 이유: 서브에이전트가 도는지·뭘 하는지 CLI·웹·앱에서 보이게 (소유자 요청 2026-11-16).
     * 영향 범위: `agent` 도구(explore·general) 실행 중 이벤트 2종과 자식 폴더 파일 하나. research 는 세션이 없어 그대로.
     */
    async fn run(&self, args: &Value) -> Result<String, String> {
        let prompt = args["prompt"].as_str().unwrap_or_default().trim();
        if prompt.is_empty() {
            return Err("missing argument: prompt".into());
        }
        let weight = Weight::parse(args.get("weight"))?;
        let description = args["description"].as_str().unwrap_or_default().trim().to_string();
        if args["kind"].as_str() == Some("research") {
            return self.research(prompt).await;
        }
        let explore = args["kind"].as_str() != Some("general");
        let kind = if explore { "explore" } else { "general" };
        let mut session = Session::create(&self.root).map_err(|e| e.to_string())?;
        let role = if explore {
            "You are a read-only research subagent working for the main agent. Read and search to answer the task \
             below; you cannot change anything."
        } else {
            "You are a subagent working for the main agent. Do the task below completely with your tools."
        };
        let mut preamble = format!(
            "{role} The main agent sees only your final reply, so end with a concise report: what you found or \
             changed, with file paths (and line numbers where useful), and anything left undone."
        );
        if explore {
            // ESCALATE 로 시작하는 보고는 하네스가 한 단계 높은 추론 강도로 같은 자식을 이어서 돌린다 (`adaptive::continuation_reason`)
            preamble.push_str(
                " If the task turns out to need a judgment that reading cannot settle (a design trade-off, an \
                 ambiguous requirement), start your report with ESCALATE and say what is undecided.",
            );
        }
        let system = match &self.system {
            Some(s) => format!("{s}\n\n# Subagent\n{preamble}"),
            None => preamble,
        };
        session.append(Event::System { text: system }).map_err(|e| e.to_string())?;
        // 목록·기록 보기가 쓸 과제 표지 (세션 로그 포맷은 건드리지 않는다)
        let parent = self
            .root
            .parent()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let _ = std::fs::write(
            session.dir().join("task.json"),
            json!({
                "parent": parent,
                "kind": kind,
                "description": description,
                "prompt": prompt.chars().take(TASK_PROMPT_CHARS).collect::<String>(),
            })
            .to_string(),
        );
        self.progress.send(AgentEvent::SubagentStart {
            session: session.id.clone(),
            kind: kind.to_string(),
            description: description.clone(),
        });
        let mut hooks = self.hooks.clone();
        hooks.push(Arc::new(crate::hooks::Spill::new(self.spill.clone(), session.dir().to_path_buf())));
        /* 모델·시작 effort (새, 2026-11-25): 난이도와 종류가 정한다 (`plan` 의 정책 주석). 모델은 자식 설정(config.model) 에서 정한다 —
         * 루프가 그 값으로 요청을 만들고 같은 값으로 request/header 를 남긴다. provider 래퍼 안에서 바꾸지 않는다 (Model-visible ⟺ logged). */
        let fast = if explore && weight != Weight::Heavy { self.fast_model() } else { None };
        let plan = plan(explore, weight, self.adaptive, self.config.effort, fast);
        let mut config = child_config(&self.config, self.routing.section.as_ref(), plan.model.as_deref());
        config.max_steps = CHILD_STEPS;
        // 모델이 바뀐 자식은 그 모델의 창으로 압축한다 (예약·유지 비율은 세션 설정 그대로)
        let policy = self.child_policy(&config.model);
        /* 자식 컨텍스트 보호 (새, 2026-11-20)
         * 변경 전 정책: 자식은 압축·넘침 복구 없이 raw 루프를 돌렸다 — 큰 과제에서 자식도 ContextOverflow 로 죽었다.
         * 변경 후 정책: 부모와 같은 설정으로 턴 중간 압축 체크(guard)를 붙이고, 넘치면 압축 후 한 번 이어서 돈다.
         * 변경 이유: 서브세션 위임이 컨텍스트 문제의 안전한 피난처가 되게 (소유자 요청 2026-11-20).
         * 영향 범위: explore·general 자식. research(외부 명령)는 세션이 없어 그대로. */
        let context_guard: Option<Arc<dyn xita_loop::ContextGuard>> = if self.auto_compact {
            Some(Arc::new(crate::compact::ContextCompactor {
                provider: self.provider.clone(),
                model: config.model.clone(),
                policy,
                prune: crate::prune::PrunePolicy::default(),
                bench: None,
            }))
        } else {
            None
        };
        /* explore 자식 적응 effort (새, 2026-11-23)
         * 변경 전 정책: 자식은 세션의 effort 를 그대로 받아 모든 스텝을 그 단계로 돌았다 — 읽기·검색만 하는 explore 도 최고 단계였다.
         * 변경 후 정책: explore 자식은 `[subagent] effort_floor`(기본 low) 로 시작하고, 도구 실패 · 같은 호출 반복 · 찾기 실패 2회 연속 ·
         *   예산 초과가 나면 한 단계씩 올린다(상한은 세션 effort). 올린 뒤 3스텝 연속 신호가 없으면 한 단계 내린다. 턴이 끝난 뒤
         *   보고가 비었거나 · 반복·최대 스텝으로 끝났거나 · 도구를 한 번도 쓰지 않고 답했거나 · 근거를 요구했는데 경로가 없으면
         *   한 단계 올려 같은 자식 세션을 한 번 이어서 돌린다. 보고 첫 줄이 ESCALATE 면(판단이 필요하다는 자식의 알림) 같은 길로
         *   한 번 올린다. general 자식은 light·normal 만 세션 effort 한 단계 아래부터 — `plan`, 기본 켜짐(general_step_down).
         * 변경 이유: A/B(2026-11-23) 에서 같은 조사를 low 71초 · medium 126초 · max 214초 에 끝냈고 정답은 셋 다 5/5 였다 —
         *   읽기 전용 자식의 최고 단계는 시간·토큰만 썼다. 품질 신호는 로그에서 바로 판정한다: 심판 모델을 부르면 low 로
         *   아낀 만큼을 그 호출에 쓴다 (소유자 2026-11-23 "단순 읽기는 low로 하되 품질이 낮으면 올리도록", 결정 xita-d-effort).
         * 영향 범위: explore 자식의 요청 effort — 스텝마다 assistant 이벤트의 `effort_sent` 에 남는다. 프롬프트는 안내문 한 문장만
         *   바뀐다. 세션 effort 가 바닥보다 낮거나 없으면, general 자식(기본)·research 에는 전과 같다. 루프는 바뀌지 않는다. */
        let tuning = Tuning {
            ctl: plan.adaptive.and_then(|s| crate::adaptive::Controller::start(s, config.effort)),
            finish: plan.finish,
        };
        let child_provider: Arc<dyn Provider> = match &tuning.ctl {
            Some(ctl) => Arc::new(crate::adaptive::Adaptive { inner: self.provider.clone(), ctl: ctl.clone() }),
            None => self.provider.clone(),
        };
        // 결과 꼬리에 모델을 적을지 — 세션 모델과 다를 때만
        let model_note = (config.model != self.config.model).then(|| format!(" · model {}", config.model));
        // 모델을 바꾼 자식이 실패하면(속도표가 고른 모델을 provider 가 더 받지 않는 등) 세션 모델로 다시 맡기는 길을 알린다
        let routed = plan.model;
        let hint = move |e: String| match &routed {
            Some(m) => format!(
                "{e} (this subagent ran on model {m} chosen for it; hand the task back with weight \"heavy\" to use the \
                 session model)"
            ),
            None => e,
        };
        let raw = self.provider.clone();
        let child = Agent {
            provider: child_provider,
            tools: pick(&self.tools, explore),
            hooks,
            config,
            // 자식 안에서는 묻지 않는다 (plan 은 explore 만 허용, ask 는 띄울 때 물었다)
            approver: None,
            steer: None,
            context_guard,
        };
        /*
         * 백그라운드 위임 (새, 2026-11-16)
         * 변경 전 정책: agent 호출은 항상 같은 스텝에서 기다렸다가 최종 보고를 받았다.
         * 변경 후 정책: background 옵션을 주면 과제 id 를 즉시 돌려주고 메인은 계속 작업한다. 자식은 프로세스 안에서
         *   따로 돌고(데몬 턴이면 CLI 를 꺼도 유지), 끝나면 다음 턴에 노트로 알리고 보고 전문은 task_check 로 한 번 받는다.
         * 변경 이유: 클로드처럼 서브세션에 미루고 메인 세션은 계속 작업하게 (소유자 요청 2026-11-16).
         * 영향 범위: background 를 준 agent 호출. 동기 호출·research·권한 규칙은 그대로. 세션을 바꾸거나 닫으면 과제도 끊는다.
         */
        if args["background"].as_bool().unwrap_or(false) {
            let bench = self.bench.clone();
            let desc = description.clone();
            let id = bench.tasks.add(&description, kind, &session.id);
            let prompt = prompt.to_string();
            let progress = self.progress.clone();
            let bench_for_task = bench.clone();
            let sid = session.id.clone();
            let task_id = id.clone();
            let tuning = tuning.clone();
            let spawned = tokio::spawn(async move {
                let r = run_child(child, raw, &mut session, &prompt, progress, policy, tuning).await.map_err(hint);
                // 노트는 한 줄만(보고 전문은 task_check 로 — 두 번 들어오지 않게)
                let note = match &r {
                    Ok(_) => crate::tr!(
                        "백그라운드 과제 {task_id} ({desc}) 가 끝났습니다 — task_check 로 보고를 읽으세요.",
                        "background task {task_id} ({desc}) finished — read its report with task_check."
                    ),
                    Err(e) => crate::tr!(
                        "백그라운드 과제 {task_id} ({desc}) 실패: {e}",
                        "background task {task_id} ({desc}) failed: {e}"
                    ),
                };
                bench_for_task.note(note);
                bench_for_task.tasks.finish(&task_id, r.map(|(report, ..)| report));
            });
            bench.tasks.set_handle(&id, spawned.abort_handle());
            return Ok(crate::tr!(
                "백그라운드 과제 {id} 시작: {description}. 여기서 계속 작업하세요 — 끝나면 task_check 로 보고를 읽습니다. (subagent {kind} · session {sid})",
                "Background task {id} started: {description}. Keep working here; read its report with task_check when done. (subagent {kind} · session {sid})"
            ));
        }
        let (report, reason, steps, calls, effort) =
            run_child(child, raw, &mut session, prompt, self.progress.clone(), policy, tuning).await.map_err(hint)?;
        // 적응 effort 가 켜진 자식은 단계별 사용 요약을 꼬리에 싣는다 (주 에이전트가 본다)
        let effort = effort.map(|e| format!(" · {e}")).unwrap_or_default();
        let model_note = model_note.unwrap_or_default();
        Ok(format!(
            "{report}\n\n[subagent {kind} · {reason} · {steps} steps · {calls} tool calls{model_note}{effort} · session {}]",
            session.id
        ))
    }

    /// explore light·normal 자식이 쓸 모델: 설정으로 고정(`explore_model`)했으면 그것(`model_routing` 과 무관), 아니면 자동 선택이 켜져
    /// 있을 때 속도표에서 고른다. `None` = 세션 모델
    fn fast_model(&self) -> Option<String> {
        let s = &self.routing.settings;
        // 사용자가 명시한 고정값을 자동 선택 스위치가 덮지 않는다
        if !s.explore_model.is_empty() {
            return Some(s.explore_model.clone());
        }
        // 자동 선택이 꺼져 있거나(기본) 쓸 수 있는 다른 모델이 없으면(고른 모델이 없는 세션 포함) 세션 로그도 읽지 않는다
        if !s.routing || self.routing.candidates.is_empty() {
            return None;
        }
        let provider = self.provider.id();
        crate::model_speed::pick(&self.routing.home, provider, &self.config.model, &self.routing.candidates, s)
    }

    /// 자식의 압축 정책. 모델이 세션 모델과 다르면 창 크기만 그 모델의 것으로 바꾼다 (예약·유지 비율·임계치는 세션 설정 그대로)
    fn child_policy(&self, model: &str) -> crate::compact::Policy {
        if model == self.config.model {
            return self.policy;
        }
        crate::compact::Policy {
            window: crate::effective_window(
                self.routing.section.as_ref().map_or(131_072, |s| s.window_for(model)),
                self.provider.id(),
                model,
                &self.routing.home,
            ),
            ..self.policy
        }
    }
}

/// 자식의 적응 effort — 컨트롤러(없으면 세션 effort 그대로)와 턴 끝 마무리 검사 여부
#[derive(Clone, Default)]
struct Tuning {
    ctl: Option<Arc<crate::adaptive::Controller>>,
    /// 턴이 끝난 뒤 보고를 검사해 한 번 이어서 돌지 — explore 만 (general 은 도구 없이 답하는 일이 정상일 수 있다)
    finish: bool,
}

/// 자식 도구 호출 인자에서 화면 진행 줄에 붙일 짧은 작업 대상 요약(최대 80자, 비밀값 가림)을 뽑는다.
fn tool_detail(args: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(args) else { return String::new() };
    let raw = ["path", "pattern", "command", "query", "url", "description", "title", "id"]
        .iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()));
    let Some(raw) = raw else { return String::new() };
    let first = raw.lines().next().unwrap_or(raw).split_whitespace().collect::<Vec<_>>().join(" ");
    let (safe, _) = crate::leak::redact(&first);
    let mut chars = safe.chars();
    let clipped: String = chars.by_ref().take(80).collect();
    if chars.next().is_some() { format!("{clipped}…") } else { clipped }
}

/* 서브에이전트 진행 상세 발행 (변경)
 * 변경 전 정책: SubagentProgress 가 단계·도구 수·도구 이름만 실어, 자식이 어떤 파일·명령을 다루는지 화면에 보이지 않았다.
 * 변경 후 정책: 도구 호출 인자에서 비밀값을 가린 짧은 작업 대상 요약(detail, 최대 80자)을 함께 실어 보낸다.
 * 변경 이유: 서브에이전트 진행 내역을 별도로 열지 않아도 바로 파악할 수 있게.
 * 영향 범위: subagent/progress 라이브 이벤트 및 이를 표시하는 CLI·웹·데스크탑 화면. 세션 로그 포맷은 그대로. */
/// 자식 에이전트를 세션에서 돌고 (보고, 끝난 사유, 단계 수, 도구 호출 수, 적응 effort 요약) 를 돌려준다. 진행 이벤트는 싱크로 흘린다.
/// `raw` 는 적응 래퍼를 씌우지 않은 provider 다 — 넘침 압축 요약은 세션 effort 로 보낸다. `policy` 는 자식 모델의 창이다.
async fn run_child(
    child: Agent,
    raw: Arc<dyn Provider>,
    session: &mut Session,
    prompt: &str,
    progress: Arc<SubProgress>,
    policy: crate::compact::Policy,
    tuning: Tuning,
) -> Result<(String, String, u64, u64, Option<String>), String> {
    let calls = AtomicU64::new(0);
    let steps = AtomicU64::new(0);
    let last_tool = Mutex::new(String::new());
    let last_detail = Mutex::new(String::new());
    let sid = session.id.clone();
    let emit = |e: AgentEvent| match &e {
        AgentEvent::ToolCall(c) => {
            calls.fetch_add(1, Ordering::Relaxed);
            let detail = tool_detail(&c.arguments);
            *last_tool.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = c.name.clone();
            *last_detail.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = detail.clone();
            progress.send(AgentEvent::SubagentProgress {
                session: sid.clone(),
                steps: steps.load(Ordering::Relaxed),
                tool_calls: calls.load(Ordering::Relaxed),
                last_tool: c.name.clone(),
                detail,
            });
            if let Some(a) = &tuning.ctl {
                a.on_call(c);
            }
        }
        AgentEvent::ToolResult { name, outcome, content, .. } => {
            if let Some(a) = &tuning.ctl {
                a.on_result(name, *outcome, content);
            }
        }
        AgentEvent::StepEnd { step, .. } => {
            steps.store(*step, Ordering::Relaxed);
            progress.send(AgentEvent::SubagentProgress {
                session: sid.clone(),
                steps: *step,
                tool_calls: calls.load(Ordering::Relaxed),
                last_tool: last_tool.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
                detail: last_detail.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
            });
            if let Some(a) = &tuning.ctl {
                a.on_step_end(*step);
            }
        }
        _ => {}
    };
    // 부모가 취소하면 이 future 가 버려져 자식도 멈춘다 (백그라운드 과제는 프로세스가 끊을 때까지 돈다)
    // 넘치면 압축 후 한 번 이어서 돈다 (Runner 의 overflow 복구와 같은 방식 — 자식도 교착에서 스스로 빠져나오게)
    let r = match child.run_turn(session, Some(prompt), &emit, &Cancel::default()).await {
        Err(xita_loop::LoopError::Llm(f)) if f.code == xita_llm::FailureCode::ContextOverflow => {
            let forced = crate::compact::Policy { retain_ratio: 0.0, ..policy };
            match crate::compact::compact(raw.as_ref(), &child.config.model, session, forced).await {
                Ok(Some(_)) => {
                    child.run_turn(session, None, &emit, &Cancel::default()).await.map_err(|e| e.to_string())?
                }
                _ => return Err(f.to_string()),
            }
        }
        other => other.map_err(|e| e.to_string())?,
    };
    let mut steps_total = r.steps;
    let mut r = r;
    /* 마무리 검사·ESCALATE: 보고가 비었거나 · 반복·최대 스텝으로 끝났거나 · 도구를 한 번도 쓰지 않고 답했거나 · 근거를 요구했는데
     * 경로가 없거나 · 첫 줄이 ESCALATE 면 한 단계 올려 같은 자식 세션을 한 번 이어서 돈다. 이유는 사용자 메시지로 남는다
     * (model-visible = logged). 도구 호출 수는 이 시점까지의 합이다 — 아직 이어서 돈 턴이 없다. explore 자식만 한다 (`Tuning::finish`). */
    if tuning.finish
        && let Some(a) = &tuning.ctl
        && let Some(why) =
            crate::adaptive::continuation_reason(&r.reason, &r.text, prompt, calls.load(Ordering::Relaxed))
        && a.raise_for_end(why.name())
    {
        let nudge = crate::adaptive::nudge(why);
        let again =
            child.run_turn(session, Some(&nudge), &emit, &Cancel::default()).await.map_err(|e| e.to_string())?;
        steps_total += again.steps;
        r = again;
    }
    let report = if r.text.trim().is_empty() {
        "(the subagent ended without a report)".to_string()
    } else {
        r.text.trim().to_string()
    };
    let effort = tuning.ctl.as_ref().map(|a| a.summary());
    Ok((report, format!("{:?}", r.reason), steps_total, calls.load(Ordering::Relaxed), effort))
}

impl Tool for SubAgent {
    fn spec(&self) -> ToolSpec {
        let research = !self.research.is_empty();
        let mut kinds = vec!["explore", "general"];
        let mut description = "Hand a self-contained task to a subagent that works in its own context and returns only a final report. Use kind \"explore\" (read/search only; several can run at once in one step) for broad investigation across many files, repos or web pages, so the details don't fill this conversation. Use kind \"general\" for an independent multi-step change.".to_string();
        if research {
            kinds.push("research");
            description.push_str(" Use kind \"research\" for web research that needs a real logged-in browser or many sites (slow: minutes; read-only).");
        }
        description.push_str(
            " Set background true to hand the task off and keep working here: you get a task id at once, the subagent \
             runs on its own (read its report later with task_check; it must not collide with what you are doing now).",
        );
        description.push_str(" Write the prompt as a full brief: goal, where to look, what to return. Don't use it for small lookups you can do with one or two tool calls.");
        ToolSpec {
            name: "agent".into(),
            description,
            parameters: json!({
                "type": "object",
                "properties": {
                    "description": {"type": "string", "description": "3-6 words, shown to the owner"},
                    "prompt": {"type": "string"},
                    "kind": {"type": "string", "enum": kinds, "description": "default explore"},
                    "weight": {"type": "string", "enum": ["light", "normal", "heavy"], "default": "normal",
                        "description": "How hard the task is. light: a simple lookup or summary. normal: everyday investigation or \
                            change. heavy: design trade-offs, stubborn debugging, large edits. For general subagents, light and \
                            normal start one reasoning-effort step below the session level and climb on failure signals, while \
                            heavy keeps the session effort. Explore subagents always start at the explore floor and climb. The \
                            model is the session's unless explore routing is configured."},
                    "background": {"type": "boolean", "description": "start it detached and keep working here (report via task_check)", "default": false}
                },
                "required": ["description", "prompt"],
                "additionalProperties": false
            }),
        }
    }
    fn concurrency(&self, args: &Value) -> Concurrency {
        // 백그라운드 시작은 즉시 돌아오니 같은 스텝에서 함께 띄워도 된다 (실제 일은 각자 따로 돈다)
        if args["background"].as_bool().unwrap_or(false) {
            return Concurrency::Safe;
        }
        if args["kind"].as_str() == Some("general") { Concurrency::Exclusive } else { Concurrency::Safe }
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
    use std::sync::Mutex;
    use xita_llm::{Completion, Effort, LlmFailure, Request, ToolCall};

    /// 첫 요청엔 read_file 을 부르고, 그다음엔 받은 도구 목록·결과로 보고한다
    struct Scripted {
        seen_tools: Mutex<Vec<Vec<String>>>,
    }

    impl Provider for Scripted {
        fn id(&self) -> &str {
            "s"
        }
        fn api(&self) -> &'static str {
            "test"
        }
        fn complete<'a>(
            &'a self,
            req: &'a Request,
            _sink: xita_llm::StreamSink<'a>,
        ) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
            self.seen_tools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(req.tools.iter().map(|t| t.name.clone()).collect());
            let first = !req.messages.iter().any(|m| m.role == xita_llm::Role::Tool);
            Box::pin(async move {
                Ok(if first {
                    Completion {
                        tool_calls: vec![ToolCall {
                            id: "c1".into(),
                            name: "read_file".into(),
                            arguments: r#"{"path":"a.txt"}"#.into(),
                        }],
                        ..Default::default()
                    }
                } else {
                    Completion { text: "found: hello".into(), ..Default::default() }
                })
            })
        }
    }

    #[tokio::test]
    async fn explore_child_reads_and_reports_with_read_only_tools() {
        let d = std::env::temp_dir().join(format!("xita-sub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let d = d.canonicalize().unwrap();
        std::fs::write(d.join("a.txt"), "hello").unwrap();
        let bench = Arc::new(crate::workbench::Workbench::new(&d.join(".s")));
        let mut tools = Registry::default();
        crate::fs_tools::register(&mut tools, &crate::fs_tools::Roots::new(d.clone(), &[]), &bench, true, true, None);
        let provider = Arc::new(Scripted { seen_tools: Mutex::new(vec![]) });
        let sub = SubAgent {
            provider: provider.clone(),
            config: LoopConfig::new("m"),
            system: Some("sys".into()),
            tools,
            hooks: vec![],
            spill: crate::config::SpillSection { max_inline_chars: 50_000 },
            root: d.join(".s/agents"),
            research: vec![],
            progress: Arc::new(SubProgress::default()),
            bench: bench.clone(),
            policy: crate::compact::Policy {
                window: 131_072,
                reserve_output: 8_192,
                retain_ratio: 0.16,
                threshold_ratio: 0.8,
            },
            auto_compact: false,
            adaptive: crate::adaptive::Settings::default(),
            routing: Routing::default(),
        };
        let out = sub.run(&json!({"description": "look", "prompt": "what is in a.txt?"})).await.unwrap();
        assert!(out.starts_with("found: hello") && out.contains("1 tool calls"), "{out}");
        let seen = provider.seen_tools.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[0].clone();
        assert!(seen.contains(&"grep".to_string()) && !seen.contains(&"shell".to_string()), "{seen:?}");
        assert!(!seen.contains(&"edit_file".to_string()), "explore 는 읽기만");
        assert_eq!(sub.concurrency(&json!({"kind": "general"})), Concurrency::Exclusive);
        assert!(!sub.spec().parameters.to_string().contains("research"), "설정이 없으면 research 없음");
    }

    #[tokio::test]
    async fn child_reports_progress_and_writes_task_json() {
        let d = std::env::temp_dir().join(format!("xita-sub-prog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let bench = Arc::new(crate::workbench::Workbench::new(&d.join(".s")));
        let mut tools = Registry::default();
        crate::fs_tools::register(&mut tools, &crate::fs_tools::Roots::new(d.clone(), &[]), &bench, true, true, None);
        let seen: Arc<Mutex<Vec<AgentEvent>>> = Arc::new(Mutex::new(vec![]));
        let sink = seen.clone();
        let progress = Arc::new(SubProgress::default());
        progress.set(Arc::new(move |e: AgentEvent| {
            sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(e);
        }));
        let sub = SubAgent {
            provider: Arc::new(Scripted { seen_tools: Mutex::new(vec![]) }),
            config: LoopConfig::new("m"),
            system: None,
            tools,
            hooks: vec![],
            spill: crate::config::SpillSection { max_inline_chars: 50_000 },
            root: d.join(".s/agents"),
            research: vec![],
            progress,
            bench: bench.clone(),
            policy: crate::compact::Policy {
                window: 131_072,
                reserve_output: 8_192,
                retain_ratio: 0.16,
                threshold_ratio: 0.8,
            },
            auto_compact: false,
            adaptive: crate::adaptive::Settings::default(),
            routing: Routing::default(),
        };
        let out = sub.run(&json!({"description": "코드 조사", "prompt": "what is in a.txt?"})).await.unwrap();
        let events = seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let (session, kind) = events
            .iter()
            .find_map(|e| match e {
                AgentEvent::SubagentStart { session, kind, description } => {
                    assert_eq!(description, "코드 조사");
                    Some((session.clone(), kind.clone()))
                }
                _ => None,
            })
            .expect("subagent/start 가 먼저 온다");
        assert_eq!(kind, "explore");
        assert!(
            events.iter().any(|e| matches!(e,
                AgentEvent::SubagentProgress { session: s, tool_calls: 1, last_tool, detail, .. }
                if *s == session && last_tool == "read_file" && detail == "a.txt")),
            "도구 호출마다 진행과 작업 대상 요약이 흐른다: {events:?}"
        );
        assert!(out.contains(&format!("session {session}")), "결과 꼬리가 같은 자식을 가리킨다: {out}");
        let task = std::fs::read_to_string(
            std::fs::read_dir(d.join(".s/agents")).unwrap().next().unwrap().unwrap().path().join("task.json"),
        )
        .unwrap();
        assert!(
            task.contains(r#""kind":"explore""#) && task.contains("코드 조사") && task.contains("parent"),
            "{task}"
        );
    }

    #[tokio::test]
    async fn background_task_returns_at_once_and_reports_via_task_check() {
        let d = std::env::temp_dir().join(format!("xita-sub-bg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let d = d.canonicalize().unwrap();
        std::fs::write(d.join("a.txt"), "hello").unwrap();
        let bench = Arc::new(crate::workbench::Workbench::new(&d.join(".s")));
        let mut tools = Registry::default();
        crate::fs_tools::register(&mut tools, &crate::fs_tools::Roots::new(d.clone(), &[]), &bench, true, true, None);
        let sub = SubAgent {
            provider: Arc::new(Scripted { seen_tools: Mutex::new(vec![]) }),
            config: LoopConfig::new("m"),
            system: None,
            tools,
            hooks: vec![],
            spill: crate::config::SpillSection { max_inline_chars: 50_000 },
            root: d.join(".s/agents"),
            research: vec![],
            progress: Arc::new(SubProgress::default()),
            bench: bench.clone(),
            policy: crate::compact::Policy {
                window: 131_072,
                reserve_output: 8_192,
                retain_ratio: 0.16,
                threshold_ratio: 0.8,
            },
            auto_compact: false,
            adaptive: crate::adaptive::Settings::default(),
            routing: Routing::default(),
        };
        // 백그라운드 시작은 즉시 돌아온다 (동기 호출과 달리 보고를 기다리지 않는다)
        let out = sub
            .run(&json!({"description": "뒤에서 조사", "prompt": "what is in a.txt?", "background": true}))
            .await
            .unwrap();
        assert!(out.contains("t1") && out.contains("task_check"), "{out}");
        assert_eq!(sub.concurrency(&json!({"background": true, "kind": "general"})), Concurrency::Safe);
        // 자식이 끝날 때까지 기다린다 (최대 5초)
        for _ in 0..500 {
            if !bench.tasks.any_running() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!bench.tasks.any_running(), "과제가 끝났다");
        // 완료 알림 노트 — 다음 턴에 모델에게 간다 (보고 전문은 아니다)
        let notes = bench.take_notes();
        assert!(notes.iter().any(|n| n.contains("t1") && n.contains("task_check")), "{notes:?}");
        // task_check 로 보고를 한 번 받는다
        let check = TaskCheck { bench: bench.clone() };
        let out = Tool::execute(&check, json!({})).await;
        assert!(!out.is_error && out.content.contains("found: hello"), "{}", out.content);
        // 받은 보고는 목록에서 지운다 — 두 번째 확인은 비어 있다
        let again = Tool::execute(&check, json!({})).await;
        assert!(again.content.contains("백그라운드 과제가 없습니다"), "{}", again.content);
        // 세션을 바꾸면 남은 과제를 끊는다
        bench.tasks.kill_all();
    }

    /// 데몬이 다시 떠도 끝나고 아직 안 읽은 보고는 task_check 로 받을 수 있다 (C3)
    #[tokio::test]
    async fn an_unread_report_survives_reopening_the_session() {
        let d = std::env::temp_dir().join(format!("xita-sub-reopen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let d = d.canonicalize().unwrap();
        std::fs::write(d.join("a.txt"), "hello").unwrap();
        let session_dir = d.join(".s");
        let bench = Arc::new(crate::workbench::Workbench::new(&session_dir));
        let mut tools = Registry::default();
        crate::fs_tools::register(&mut tools, &crate::fs_tools::Roots::new(d.clone(), &[]), &bench, true, true, None);
        let sub = SubAgent {
            provider: Arc::new(Scripted { seen_tools: Mutex::new(vec![]) }),
            config: LoopConfig::new("m"),
            system: None,
            tools,
            hooks: vec![],
            spill: crate::config::SpillSection { max_inline_chars: 50_000 },
            root: d.join(".s/agents"),
            research: vec![],
            progress: Arc::new(SubProgress::default()),
            bench: bench.clone(),
            policy: crate::compact::Policy {
                window: 131_072,
                reserve_output: 8_192,
                retain_ratio: 0.16,
                threshold_ratio: 0.8,
            },
            auto_compact: false,
            adaptive: crate::adaptive::Settings::default(),
            routing: Routing::default(),
        };
        sub.run(&json!({"description": "뒤에서 조사", "prompt": "what is in a.txt?", "background": true}))
            .await
            .unwrap();
        for _ in 0..500 {
            if !bench.tasks.any_running() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!bench.tasks.any_running());
        assert!(session_dir.join("tasks.json").exists(), "과제가 디스크에 남는다");
        // 보고를 읽기 전에 프로세스가 죽은 것과 같다 — 같은 세션 폴더로 새로 연다
        drop(bench);
        let reopened = Arc::new(crate::workbench::Workbench::new(&session_dir));
        let check = TaskCheck { bench: reopened.clone() };
        let out = Tool::execute(&check, json!({})).await;
        assert!(!out.is_error && out.content.contains("found: hello"), "보고가 살아남는다: {}", out.content);
        // 끊긴 것이 아니므로 끊김 알림은 없다
        assert!(!reopened.take_notes().iter().any(|n| n.contains("끊겼습니다")), "끝난 과제는 끊김이 아니다");
        // 건네준 보고는 기록에서도 빠진다
        assert!(!session_dir.join("tasks.json").exists(), "받은 보고는 파일에서도 지운다");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 과제 번호는 이어 세고, 긴 보고는 잘라 남기되 잘렸다고 알린다 (C3)
    #[tokio::test]
    async fn reopening_continues_task_ids_and_caps_a_long_report() {
        let d = std::env::temp_dir().join(format!("xita-sub-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let tasks = Tasks(Mutex::new(TasksInner { next: 0, list: vec![], record: Some(d.join("tasks.json")) }));
        let first = tasks.add("긴 보고", "explore", "child-9");
        assert_eq!(first, "t1");
        tasks.finish(&first, Ok("가".repeat(REPORT_CHARS + 500)));
        // 다시 열면 번호를 이어 쓰고, 잘린 보고에는 표시가 붙는다
        let (reopened, notes) = Tasks::open(&d);
        assert!(notes.is_empty(), "끝난 과제는 끊김 알림이 없다");
        assert_eq!(reopened.add("다음 과제", "explore", "child-10"), "t2", "번호를 이어 센다");
        let lines = reopened.drain(Some("t1"));
        assert!(lines[0].contains("잘렸습니다"), "잘림을 알린다: {}", &lines[0][..lines[0].len().min(80)]);
        assert!(lines[0].contains("자식 세션 기록"), "전문 위치를 알려 준다");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 돌던 과제는 다시 열 때 끊긴 것으로 표시되고 한 번만 알린다 (C3)
    #[tokio::test]
    async fn a_running_task_is_reported_interrupted_once() {
        let d = std::env::temp_dir().join(format!("xita-sub-interrupted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // 데몬이 돌던 과제를 남긴 채 죽었을 때의 기록 (TasksInner::save 가 쓰는 모양)
        std::fs::write(
            d.join("tasks.json"),
            json!([{"id":"t7","description":"긴 조사","kind":"explore","session":"child-1","state":"running",
                    "report":"","error":""}])
            .to_string(),
        )
        .unwrap();
        // 자식 세션 폴더 — 표지와 그 시점까지의 로그가 남아 있다 (turn/end 는 없다)
        let child = d.join("agents/child-1");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(
            child.join("task.json"),
            json!({"parent":"p","kind":"explore","description":"긴 조사","prompt":"find things"}).to_string(),
        )
        .unwrap();
        std::fs::write(child.join("session.v1.jsonl"), "{\"type\":\"step/end\"}\n").unwrap();
        let bench = crate::workbench::Workbench::new(&d);
        let notes = bench.take_notes();
        assert!(notes.iter().any(|n| n.contains("t7") && n.contains("끊겼습니다")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("child-1")), "자식 세션을 알려 준다: {notes:?}");
        assert!(!bench.tasks.any_running(), "죽은 과제를 도는 중으로 두지 않는다");
        // 자식 표지에도 끊김이 남아 목록이 "진행 중" 으로 보이지 않는다
        let rows = crate::commands::agent_children_json(&d);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["status"], "interrupted", "끊긴 자식은 끊김으로 보인다");
        assert_eq!(rows[0]["description"], "긴 조사", "표지의 다른 필드는 그대로");
        let check = TaskCheck { bench: Arc::new(bench) };
        let out = Tool::execute(&check, json!({})).await;
        assert!(out.content.contains("t7") && out.content.contains("실패"), "{}", out.content);
        // 다시 열어도 같은 알림을 반복하지 않는다 (이미 끊긴 것으로 적혔다)
        let again = crate::workbench::Workbench::new(&d);
        assert!(again.take_notes().is_empty(), "두 번째 열기에서는 알리지 않는다");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 자식 목록이 토큰·비용·소요 시간을 낸다 (C5, 2026-11-19)
    #[test]
    fn child_rows_carry_tokens_cost_and_elapsed() {
        let d = std::env::temp_dir().join(format!("xita-c5-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let child = d.join("agents").join("c1");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(
            child.join("task.json"),
            json!({"parent":"p","kind":"explore","description":"비용 조사","prompt":"x"}).to_string(),
        )
        .unwrap();
        // 두 스텝: 1,000초 → 1,130초 (130초 소요). 비용은 한 스텝만 알려 준다
        let log = [
            json!({"seq":1,"ts_ms":1_000_000,"type":"user/message","text":"x"}),
            json!({"seq":2,"ts_ms":1_010_000,"type":"step/end","turn":1,"step":1,
                   "usage":{"input_tokens":12_000,"output_tokens":800,"cache_read_tokens":4_000,"cost_usd":0.12}}),
            json!({"seq":3,"ts_ms":1_020_000,"type":"tool/result","id":"t","name":"read_file","content":"ok"}),
            json!({"seq":4,"ts_ms":1_130_000,"type":"step/end","turn":1,"step":2,
                   "usage":{"input_tokens":5_000,"output_tokens":440,"cache_read_tokens":0}}),
            json!({"seq":5,"ts_ms":1_130_000,"type":"turn/end","turn":1,"reason":"Stop"}),
        ]
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n");
        std::fs::write(child.join("session.v1.jsonl"), format!("{log}\n")).unwrap();
        let rows = crate::commands::agent_children_json(&d);
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r["status"], "done");
        assert_eq!((r["steps"].as_u64(), r["tool_calls"].as_u64()), (Some(2), Some(1)), "기존 집계는 그대로");
        assert_eq!(r["input_tokens"].as_u64(), Some(17_000), "스텝별 입력 토큰을 더한다");
        assert_eq!(r["output_tokens"].as_u64(), Some(1_240));
        assert_eq!(r["cache_read_tokens"].as_u64(), Some(4_000));
        assert_eq!(r["cost_usd"].as_f64(), Some(0.12), "아는 비용만 더한다");
        assert_eq!(r["elapsed_ms"].as_u64(), Some(130_000), "로그 처음·끝 시각 차");
        // 목록 줄에 사람이 읽을 표기로 붙는다
        let line = crate::commands::child_cost_span(r);
        assert!(line.contains("2m 10s") && line.contains("18,240") && line.contains("$0.12"), "{line}");
        // usage 도 시각도 없는 옛 로그는 아무것도 붙지 않는다
        std::fs::write(child.join("session.v1.jsonl"), "{\"type\":\"step/end\"}\n").unwrap();
        let old = crate::commands::agent_children_json(&d);
        assert_eq!(old[0]["input_tokens"].as_u64(), Some(0));
        assert!(old[0]["cost_usd"].is_null(), "모르는 비용은 null");
        assert_eq!(old[0]["elapsed_ms"].as_u64(), Some(0));
        assert_eq!(crate::commands::child_cost_span(&old[0]), "", "옛 로그의 줄은 지금과 같다");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 시간 표기는 CLI 메트릭과 같은 모양이다 (C5)
    #[test]
    fn child_span_matches_the_cli_wording() {
        use crate::commands::short_span;
        assert_eq!(short_span(820), "820ms");
        assert_eq!(short_span(1_300), "1.3s");
        assert_eq!(short_span(1_000), "1s");
        assert_eq!(short_span(42_000), "42s");
        assert_eq!(short_span(90_000), "1m 30s");
        assert_eq!(short_span(120_000), "2m");
        assert_eq!(short_span(3_900_000), "1h 5m");
        assert_eq!(short_span(3_600_000), "1h");
    }

    #[tokio::test]
    async fn research_kind_runs_the_configured_command() {
        let sub = SubAgent {
            provider: Arc::new(Scripted { seen_tools: Mutex::new(vec![]) }),
            config: LoopConfig::new("m"),
            system: None,
            tools: Registry::default(),
            hooks: vec![],
            spill: crate::config::SpillSection { max_inline_chars: 50_000 },
            root: std::env::temp_dir().join("xita-sub-research"),
            research: vec!["sh".into(), "-c".into(), "printf '\\033[2mfound\\033[0m: %s' \"$0\" | head -c 40".into()],
            progress: Arc::new(SubProgress::default()),
            bench: Arc::new(crate::workbench::Workbench::new(&std::env::temp_dir())),
            policy: crate::compact::Policy {
                window: 131_072,
                reserve_output: 8_192,
                retain_ratio: 0.16,
                threshold_ratio: 0.8,
            },
            auto_compact: false,
            adaptive: crate::adaptive::Settings::default(),
            routing: Routing::default(),
        };
        assert!(sub.spec().parameters.to_string().contains("research"));
        let out = sub.run(&json!({"description": "d", "prompt": "prices", "kind": "research"})).await.unwrap();
        assert!(out.starts_with("found: Research task") && !out.contains("\u{1b}"), "{out}");
        let bad = SubAgent { research: vec!["false".into()], ..sub };
        assert!(bad.run(&json!({"description": "d", "prompt": "x", "kind": "research"})).await.is_err());
    }

    /* 자식 넘침 복구 (새, 2026-11-20): 여러 단계 뒤 ContextOverflow 가 나면 압축하고 이어서 돌아 보고를 낸다 */
    #[tokio::test]
    async fn child_recovers_from_overflow_by_compacting() {
        struct OverflowOnce(std::sync::atomic::AtomicU32);
        impl Provider for OverflowOnce {
            fn id(&self) -> &str {
                "ov"
            }
            fn api(&self) -> &'static str {
                "test"
            }
            fn complete<'a>(
                &'a self,
                req: &'a Request,
                _sink: xita_llm::StreamSink<'a>,
            ) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
                let summary = req.messages.last().is_some_and(|m| m.content.contains("<conversation>"));
                let n = if summary { 0 } else { self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) };
                Box::pin(async move {
                    if summary {
                        return Ok(Completion { text: "- 요약".into(), ..Default::default() });
                    }
                    match n {
                        0..=4 => Ok(Completion {
                            tool_calls: vec![ToolCall {
                                id: format!("c{n}"),
                                name: "read_file".into(),
                                arguments: format!("{{\"path\":\"f{n}.txt\"}}"),
                            }],
                            ..Default::default()
                        }),
                        5 => Err(LlmFailure::new(xita_llm::FailureCode::ContextOverflow, "prompt is too long")),
                        _ => Ok(Completion { text: "recovered report".into(), ..Default::default() }),
                    }
                })
            }
        }
        let d = std::env::temp_dir().join(format!("xita-sub-ov-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let d = d.canonicalize().unwrap();
        for n in 0..5 {
            // 여러 줄이어야 read_file 이 줄당 2000자에서 자르지 않는다 (tail 이 max_tail 을 넘게)
            std::fs::write(d.join(format!("f{n}.txt")), format!("{}\n", "x".repeat(200)).repeat(30)).unwrap();
        }
        let bench = Arc::new(crate::workbench::Workbench::new(&d.join(".s")));
        let mut tools = Registry::default();
        crate::fs_tools::register(&mut tools, &crate::fs_tools::Roots::new(d.clone(), &[]), &bench, true, true, None);
        let sub = SubAgent {
            provider: Arc::new(OverflowOnce(std::sync::atomic::AtomicU32::new(0))),
            config: LoopConfig::new("m"),
            system: Some("sys".into()),
            tools,
            hooks: vec![],
            spill: crate::config::SpillSection { max_inline_chars: 50_000 },
            root: d.join(".s/agents"),
            research: vec![],
            progress: Arc::new(SubProgress::default()),
            bench: bench.clone(),
            policy: crate::compact::Policy {
                window: 12_000,
                reserve_output: 512,
                retain_ratio: 0.16,
                threshold_ratio: 0.8,
            },
            auto_compact: false,
            adaptive: crate::adaptive::Settings::default(),
            routing: Routing::default(),
        };
        let out = sub.run(&json!({"description": "ov", "prompt": "read the files"})).await.unwrap();
        assert!(out.starts_with("recovered report"), "넘침 뒤 압축하고 이어서 보고해야 한다: {out}");
        let child = std::fs::read_dir(d.join(".s/agents")).unwrap().next().unwrap().unwrap().path();
        let log = std::fs::read_to_string(child.join("session.v1.jsonl")).unwrap();
        assert!(log.contains("context/compaction"), "자식 세션에 압축 기록이 남는다");
        let _ = std::fs::remove_dir_all(&d);
    }

    /* explore 자식 적응 effort (새, 2026-11-23): low 로 시작해 실패한 도구 뒤에 올리고, 빈 보고·근거 없음·ESCALATE 는 한 번 이어서 돈다 */
    enum Reply {
        Read(&'static str),
        Text(&'static str),
    }

    /// 받은 effort 를 전부 기록하고(`effort_sent` 로도 돌려준다) 응답 스크립트대로 답하는 가짜 provider. 스크립트가 끝나면 빈 보고.
    /// 요청의 모델도 전부 기록한다.
    struct Stepped {
        efforts: Mutex<Vec<Option<Effort>>>,
        replies: Mutex<Vec<Reply>>,
        models: Mutex<Vec<String>>,
    }

    impl Provider for Stepped {
        fn id(&self) -> &str {
            "s"
        }
        fn api(&self) -> &'static str {
            "test"
        }
        fn complete<'a>(
            &'a self,
            req: &'a Request,
            _sink: xita_llm::StreamSink<'a>,
        ) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
            let sent = req.effort.map(|e| e.as_str().to_string());
            let mut efforts = self.efforts.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let n = efforts.len();
            efforts.push(req.effort);
            drop(efforts);
            self.models.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(req.model.clone());
            let mut replies = self.replies.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let reply = if replies.is_empty() { None } else { Some(replies.remove(0)) };
            Box::pin(async move {
                Ok(match reply {
                    Some(Reply::Read(path)) => Completion {
                        tool_calls: vec![ToolCall {
                            id: format!("c{n}"),
                            name: "read_file".into(),
                            arguments: format!("{{\"path\":\"{path}\"}}"),
                        }],
                        effort_sent: sent,
                        ..Default::default()
                    },
                    Some(Reply::Text(t)) => Completion { text: t.into(), effort_sent: sent, ..Default::default() },
                    None => Completion { effort_sent: sent, ..Default::default() },
                })
            })
        }
    }

    fn adaptive_fixture(
        tag: &str,
        replies: Vec<Reply>,
        effort: Option<Effort>,
    ) -> (SubAgent, Arc<Stepped>, std::path::PathBuf) {
        let d = std::env::temp_dir().join(format!("xita-sub-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let d = d.canonicalize().unwrap();
        std::fs::write(d.join("a.txt"), "hello").unwrap();
        let bench = Arc::new(crate::workbench::Workbench::new(&d.join(".s")));
        let mut tools = Registry::default();
        crate::fs_tools::register(&mut tools, &crate::fs_tools::Roots::new(d.clone(), &[]), &bench, true, true, None);
        let stepped =
            Arc::new(Stepped { efforts: Mutex::new(vec![]), replies: Mutex::new(replies), models: Mutex::new(vec![]) });
        let mut config = LoopConfig::new("m");
        config.effort = effort;
        let sub = SubAgent {
            provider: stepped.clone(),
            config,
            system: None,
            tools,
            hooks: vec![],
            spill: crate::config::SpillSection { max_inline_chars: 50_000 },
            root: d.join(".s/agents"),
            research: vec![],
            progress: Arc::new(SubProgress::default()),
            bench,
            policy: crate::compact::Policy {
                window: 131_072,
                reserve_output: 8_192,
                retain_ratio: 0.16,
                threshold_ratio: 0.8,
            },
            auto_compact: false,
            adaptive: crate::adaptive::Settings::default(),
            routing: Routing::default(),
        };
        (sub, stepped, d)
    }

    fn sent_efforts(p: &Stepped) -> Vec<Option<Effort>> {
        p.efforts.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    fn sent_models(p: &Stepped) -> Vec<String> {
        p.models.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    fn child_log(d: &std::path::Path) -> String {
        let child = std::fs::read_dir(d.join(".s/agents")).unwrap().next().unwrap().unwrap().path();
        std::fs::read_to_string(child.join("session.v1.jsonl")).unwrap()
    }

    fn header_models(log: &str) -> Vec<String> {
        log.lines()
            .filter(|l| l.contains(r#""type":"request/header""#))
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["model"].as_str().unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn explore_child_starts_low_and_raises_after_a_failed_tool() {
        let (sub, p, d) = adaptive_fixture(
            "adaptive-raise",
            vec![Reply::Read("missing.txt"), Reply::Read("a.txt"), Reply::Text("found: hello")],
            Some(Effort::Max),
        );
        let out = sub.run(&json!({"description": "look", "prompt": "what is in a.txt?"})).await.unwrap();
        assert!(out.starts_with("found: hello"), "{out}");
        assert_eq!(
            sent_efforts(&p),
            vec![Some(Effort::Low), Some(Effort::Medium), Some(Effort::Medium)],
            "실패한 도구 다음 요청부터 한 단계 올라 있고, 깨끗한 2스텝으로는 아직 안 내려간다"
        );
        assert!(out.contains("effort low\u{d7}1 medium\u{d7}2 (signals: tool failure 1)"), "{out}");
        let log = child_log(&d);
        assert!(
            log.contains("\"effort\":\"low\"") && log.contains("\"effort\":\"medium\""),
            "스텝마다 보낸 값이 로그에 남는다: {log}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn an_empty_report_gets_one_continuation_at_a_higher_level() {
        let (sub, p, d) = adaptive_fixture(
            "adaptive-empty",
            vec![Reply::Read("a.txt"), Reply::Text(""), Reply::Text("found: hello")],
            Some(Effort::High),
        );
        let out = sub.run(&json!({"description": "look", "prompt": "what is in a.txt?"})).await.unwrap();
        assert!(out.starts_with("found: hello") && out.contains("3 steps"), "빈 보고 뒤 한 번 이어서 돈다: {out}");
        assert!(out.contains("signals: empty report 1"), "{out}");
        assert_eq!(sent_efforts(&p), vec![Some(Effort::Low), Some(Effort::Low), Some(Effort::Medium)]);
        let log = child_log(&d);
        let nudge = crate::adaptive::nudge(crate::adaptive::Continuation::EmptyReport);
        assert!(
            log.contains(&nudge.chars().take(12).collect::<String>()),
            "이어서 도는 이유가 사용자 메시지로 남는다: {log}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn an_escalate_report_and_a_report_without_evidence_also_continue_once() {
        let (sub, p, d) = adaptive_fixture(
            "adaptive-escalate",
            vec![
                Reply::Text("ESCALATE: whether to keep the old flag depends on the caller"),
                Reply::Text("final: hello"),
            ],
            Some(Effort::Max),
        );
        let out = sub.run(&json!({"description": "look", "prompt": "compare the two flags"})).await.unwrap();
        assert!(out.starts_with("final: hello") && out.contains("signals: escalate 1"), "{out}");
        assert_eq!(sent_efforts(&p), vec![Some(Effort::Low), Some(Effort::Medium)]);
        let _ = std::fs::remove_dir_all(&d);
        let (sub, p, d) = adaptive_fixture(
            "adaptive-evidence",
            vec![Reply::Read("a.txt"), Reply::Text("the answer is 42"), Reply::Text("the answer is 42 (`a.txt:1`)")],
            Some(Effort::Max),
        );
        let out = sub
            .run(&json!({"description": "look", "prompt": "파일 경로와 줄번호와 함께 a.txt 의 내용을 보고하라"}))
            .await
            .unwrap();
        assert!(out.starts_with("the answer is 42 (`a.txt:1`)") && out.contains("signals: no evidence 1"), "{out}");
        assert_eq!(sent_efforts(&p), vec![Some(Effort::Low), Some(Effort::Low), Some(Effort::Medium)]);
        // 근거를 요구하지 않은 위임이면 같은 보고도 그대로 받는다
        let (sub, p, _) = adaptive_fixture(
            "adaptive-evidence-ok",
            vec![Reply::Read("a.txt"), Reply::Text("the answer is 42"), Reply::Text("unused")],
            Some(Effort::Max),
        );
        let out = sub.run(&json!({"description": "look", "prompt": "what is in a.txt?"})).await.unwrap();
        assert!(out.starts_with("the answer is 42") && !out.contains("signals:"), "{out}");
        assert_eq!(sent_efforts(&p), vec![Some(Effort::Low), Some(Effort::Low)]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn general_children_step_down_by_default_and_a_session_effort_at_the_floor_is_left_alone() {
        let (sub, p, d) =
            adaptive_fixture("adaptive-general", vec![Reply::Read("a.txt"), Reply::Text("done")], Some(Effort::Max));
        let out = sub.run(&json!({"description": "g", "prompt": "read a.txt", "kind": "general"})).await.unwrap();
        // general 자식도 기본으로 한 단계 아래(Xhigh) 에서 시작한다 — 모델은 세션 것
        assert!(
            out.starts_with("done") && !out.contains(" · model ") && out.contains("effort xhigh\u{d7}2"),
            "general 자식은 기본으로 한 단계 아래: {out}"
        );
        assert_eq!(sent_efforts(&p), vec![Some(Effort::Xhigh), Some(Effort::Xhigh)]);
        let _ = std::fs::remove_dir_all(&d);
        let (sub, p, d) =
            adaptive_fixture("adaptive-floor", vec![Reply::Read("a.txt"), Reply::Text("done")], Some(Effort::Low));
        let out = sub.run(&json!({"description": "e", "prompt": "read a.txt"})).await.unwrap();
        assert!(
            out.starts_with("done") && !out.contains(" · effort "),
            "세션 effort 가 바닥이면 조절하지 않는다: {out}"
        );
        assert_eq!(sent_efforts(&p), vec![Some(Effort::Low), Some(Effort::Low)]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /* 도구를 한 번도 쓰지 않고 글로만 답한 explore 보고는 그대로 받지 않는다 — 한 단계 올려 한 번 다시 묻는다 (2026-11-25) */
    #[tokio::test]
    async fn a_report_written_without_using_any_tool_is_asked_once_more() {
        let (sub, p, d) = adaptive_fixture(
            "adaptive-no-tools",
            vec![Reply::Text("the answer is 42"), Reply::Read("a.txt"), Reply::Text("found: hello (`a.txt:1`)")],
            Some(Effort::High),
        );
        // 위임문이 근거를 요구하지 않아도, 읽지 않고 쓴 답은 다시 묻는다
        let out = sub.run(&json!({"description": "look", "prompt": "what is in a.txt?"})).await.unwrap();
        assert!(out.starts_with("found: hello") && out.contains("signals: no tool use 1"), "{out}");
        assert_eq!(sent_efforts(&p), vec![Some(Effort::Low), Some(Effort::Medium), Some(Effort::Medium)]);
        let nudge = crate::adaptive::nudge(crate::adaptive::Continuation::NoToolUse);
        assert!(child_log(&d).contains(&nudge.chars().take(10).collect::<String>()), "다시 묻는 이유가 로그에 남는다");
        let _ = std::fs::remove_dir_all(&d);
    }

    /* 난이도·모델 라우팅·general 한 단계 아래 (새, 2026-11-25) */

    /// 세션 provider 행 (id `s` — 가짜 provider 와 같다). models.dev 캐시·속도표가 있을 홈은 `d/.home`
    fn routing_fixture(
        tag: &str,
        replies: Vec<Reply>,
        effort: Option<Effort>,
        settings: crate::model_speed::Settings,
        models: &[&str],
    ) -> (SubAgent, Arc<Stepped>, std::path::PathBuf) {
        let (sub, stepped, d) = adaptive_fixture(tag, replies, effort);
        let list = models.iter().map(|m| format!("{m:?}")).collect::<Vec<_>>().join(", ");
        let section: crate::config::ProviderSection =
            toml::from_str(&format!("id = \"s\"\nmodels = [{list}]\ntimeout_secs = 30\n")).unwrap();
        let home = d.join(".home");
        // models.dev 상태 캐시: fast·sluggish 는 살아 있고 도구를 부른다 · gone 은 폐기 · no-tools 는 도구 불가 · unknown 은 없다
        let facts = json!({"fetched_at": 1, "value": {
            "fast": {"s": {"tool_call": true}}, "sluggish": {"s": {"tool_call": true}},
            "gone": {"s": {"tool_call": true, "status": "deprecated"}}, "no-tools": {"s": {"tool_call": false}},
        }});
        std::fs::create_dir_all(home.join("cache/models")).unwrap();
        std::fs::write(home.join("cache/models/models-dev-facts.json"), facts.to_string()).unwrap();
        let sub = SubAgent { routing: Routing::with_settings(settings, Some(&section), "m", &home), ..sub };
        (sub, stepped, d)
    }

    /// `home/sessions/<id>/session.v1.jsonl` 에 모델 `model` 의 스텝 `n` 개(각 `secs` 초)를 남긴다 — 속도표의 재료
    fn logged_steps(home: &std::path::Path, id: &str, model: &str, n: usize, secs: u64) {
        let dir = home.join("sessions").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let mut log =
            json!({"seq": 0, "ts_ms": 0, "type": "request/header", "provider": "s", "model": model}).to_string();
        log.push('\n');
        for i in 0..n {
            let t = 1_000 + i as u64 * 10_000_000;
            log.push_str(&json!({"seq": 0, "ts_ms": t, "type": "step/start"}).to_string());
            log.push('\n');
            log.push_str(
                &json!({"seq": 0, "ts_ms": t + secs * 1_000, "type": "assistant/message", "text": "ok"}).to_string(),
            );
            log.push('\n');
        }
        std::fs::write(dir.join("session.v1.jsonl"), log).unwrap();
    }

    fn look(weight: &str) -> Value {
        json!({"description": "look", "prompt": "what is in a.txt?", "weight": weight})
    }

    #[tokio::test]
    async fn weight_is_optional_and_rejects_other_values() {
        let (sub, p, d) = adaptive_fixture("weight", vec![], Some(Effort::High));
        let spec = sub.spec().parameters.to_string();
        assert!(
            spec.contains(r#""weight":{"default":"normal""#)
                && spec.contains(r#""enum":["light","normal","heavy"],"type":"string""#),
            "{spec}"
        );
        for bad in [json!("medium"), json!("HEAVY"), json!(""), json!(3), json!({"a": 1}), json!("x".repeat(80))] {
            let mut args = look("normal");
            args["weight"] = bad.clone();
            let err = sub.run(&args).await.unwrap_err();
            let shown: String = bad.to_string().chars().take(40).collect();
            assert_eq!(err, format!("invalid argument weight: {shown} (light|normal|heavy)"));
        }
        assert!(sent_efforts(&p).is_empty(), "틀린 값은 자식을 띄우기 전에 도구 오류로 돌려준다");
        let _ = std::fs::remove_dir_all(&d);
        // 없음·null 도 normal 이다
        for weight in [None, Some(Value::Null), Some(json!("normal"))] {
            let (sub, p, d) = adaptive_fixture(
                "weight-ok",
                vec![Reply::Read("a.txt"), Reply::Text("found: hello (`a.txt:1`)")],
                Some(Effort::High),
            );
            let mut args = json!({"description": "look", "prompt": "what is in a.txt?"});
            if let Some(w) = weight {
                args["weight"] = w;
            }
            let out = sub.run(&args).await.unwrap();
            assert!(
                out.starts_with("found: hello") && out.contains("effort low\u{d7}2") && !out.contains(" · model "),
                "{out}"
            );
            assert_eq!(sent_models(&p), ["m", "m"], "후보가 없으면 세션 모델");
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    /// 로그가 특정 모델을 빠르다고 말하면 explore light 는 그 모델을 쓰고, 요청 헤더에도 그 모델이 남는다
    #[tokio::test]
    async fn explore_light_uses_the_measured_fast_model_and_logs_it_in_the_header() {
        let (sub, p, d) = routing_fixture(
            "route-fast",
            vec![Reply::Read("a.txt"), Reply::Text("found: hello (`a.txt:1`)")],
            Some(Effort::Max),
            // 자동 선택은 기본으로 꺼져 있다 — 이 경로를 보는 테스트는 켠다
            crate::model_speed::Settings { routing: true, ..Default::default() },
            &["m", "fast", "sluggish", "gone", "no-tools", "unknown"],
        );
        assert_eq!(
            sub.routing.candidates,
            ["fast", "sluggish"],
            "폐기·도구 불가·models.dev 에 없는 모델은 후보가 아니다"
        );
        let home = d.join(".home");
        // 세션 모델 m 은 10초, fast 는 4초, sluggish 는 9초(0.85 배 8.5 초를 넘는다)
        logged_steps(&home, "a", "m", 100, 10);
        logged_steps(&home, "b", "fast", 40, 4);
        logged_steps(&home, "c", "sluggish", 40, 9);
        let out = sub.run(&look("light")).await.unwrap();
        assert!(
            out.starts_with("found: hello") && out.contains("1 tool calls · model fast · effort low\u{d7}2"),
            "{out}"
        );
        assert_eq!(sent_models(&p), ["fast", "fast"], "provider 에 보낸 요청의 모델");
        let log = child_log(&d);
        assert_eq!(header_models(&log), ["fast"], "자식 세션 헤더에는 실제로 보낸 모델이 처음부터 적힌다: {log}");
        assert!(log.contains(r#""model":"fast""#) && !log.contains(r#""model":"m""#), "{log}");
        // normal 도 같다. 캐시가 신선하면 세션 로그를 다시 읽지 않는다
        let cache = std::fs::read_to_string(home.join("cache/model-speed.json")).unwrap();
        std::fs::remove_dir_all(home.join("sessions")).unwrap();
        p.replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend([Reply::Read("a.txt"), Reply::Text("found: hello (`a.txt:1`)")]);
        let out = sub.run(&look("normal")).await.unwrap();
        assert!(out.contains("1 tool calls · model fast ·"), "{out}");
        assert_eq!(sent_models(&p), ["fast", "fast", "fast", "fast"]);
        assert_eq!(std::fs::read_to_string(home.join("cache/model-speed.json")).unwrap(), cache);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn explore_stays_on_the_session_model_without_enough_samples_or_for_heavy() {
        let replies = || vec![Reply::Read("a.txt"), Reply::Text("found: hello (`a.txt:1`)")];
        let settings = crate::model_speed::Settings::default();
        // 후보 표본이 모자라면 (29 < 30)
        let (sub, p, d) = routing_fixture("route-few", replies(), Some(Effort::Max), settings.clone(), &["m", "fast"]);
        let home = d.join(".home");
        logged_steps(&home, "a", "m", 100, 10);
        logged_steps(&home, "b", "fast", 29, 4);
        let out = sub.run(&look("light")).await.unwrap();
        assert!(out.contains("1 tool calls · effort low\u{d7}2") && !out.contains(" · model "), "{out}");
        assert_eq!(sent_models(&p), ["m", "m"]);
        let _ = std::fs::remove_dir_all(&d);
        // 세션 모델 표본이 모자라면 비교 자체를 하지 않는다
        let (sub, p, d) =
            routing_fixture("route-untested", replies(), Some(Effort::Max), settings.clone(), &["m", "fast"]);
        logged_steps(&d.join(".home"), "b", "fast", 40, 4);
        let out = sub.run(&look("light")).await.unwrap();
        assert!(!out.contains(" · model "), "{out}");
        assert_eq!(sent_models(&p), ["m", "m"]);
        let _ = std::fs::remove_dir_all(&d);
        // heavy 는 빠른 모델이 있어도 세션 모델 (적응 effort 는 그대로)
        let (sub, p, d) = routing_fixture("route-heavy", replies(), Some(Effort::Max), settings, &["m", "fast"]);
        let home = d.join(".home");
        logged_steps(&home, "a", "m", 100, 10);
        logged_steps(&home, "b", "fast", 40, 4);
        let out = sub.run(&look("heavy")).await.unwrap();
        assert!(out.contains("1 tool calls · effort low\u{d7}2") && !out.contains(" · model "), "{out}");
        assert_eq!(sent_models(&p), ["m", "m"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 고정값(explore_model) 은 후보 검사·속도표 없이 그대로 쓰고, model_routing 이 꺼져 있어도(기본) 쓴다.
    /// 고정값 없이 꺼져 있으면 속도표가 빠른 모델을 가리켜도 세션 모델이다
    #[tokio::test]
    async fn explore_model_pins_the_model_even_when_model_routing_is_off() {
        let replies = || vec![Reply::Read("a.txt"), Reply::Text("found: hello (`a.txt:1`)")];
        let pinned = crate::model_speed::Settings { explore_model: "pinned".into(), ..Default::default() };
        let (sub, p, d) = routing_fixture("route-pin", replies(), Some(Effort::Max), pinned, &["m", "fast"]);
        let home = d.join(".home");
        assert!(sub.routing.candidates.is_empty(), "고정값이 있으면 후보를 거르지 않는다");
        let out = sub.run(&look("light")).await.unwrap();
        assert!(out.contains("1 tool calls · model pinned · effort low\u{d7}2"), "후보에 없어도 그대로: {out}");
        assert_eq!(sent_models(&p), ["pinned", "pinned"]);
        assert!(!home.join("cache/model-speed.json").exists(), "속도표는 읽지 않는다");
        let out = sub.run(&look("heavy")).await.unwrap();
        assert!(!out.contains(" · model "), "heavy 는 고정값과 무관하게 세션 모델: {out}");
        assert_eq!(sent_models(&p), ["pinned", "pinned", "m", "m"]);
        let _ = std::fs::remove_dir_all(&d);
        let off = crate::model_speed::Settings { routing: false, ..Default::default() };
        let (sub, p, d) = routing_fixture("route-off", replies(), Some(Effort::Max), off, &["m", "fast"]);
        assert!(sub.routing.candidates.is_empty(), "꺼져 있으면 models.dev 캐시를 읽지도 않는다");
        let home = d.join(".home");
        logged_steps(&home, "a", "m", 100, 10);
        logged_steps(&home, "b", "fast", 40, 4);
        let out = sub.run(&look("light")).await.unwrap();
        assert!(!out.contains(" · model "), "{out}");
        assert_eq!(sent_models(&p), ["m", "m"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// general 은 기본으로 light·normal 이 세션 effort 한 단계 아래에서 시작한다 (2026-11-25 A/B: 세션 값 그대로 3회·한 단계 아래 3회
    /// 모두 통과, 자식 모델 시간 64→54초). general_step_down 을 끄면 어떤 weight 든 세션 모델 + 세션 effort 다
    #[tokio::test]
    async fn general_children_step_down_by_default_only_for_light_and_normal() {
        let settings = crate::model_speed::Settings::default();
        // 꺼 두면: 어떤 weight 든 세션 모델 + 세션 effort (가짜 provider 의 응답 스크립트는 실행마다 2개)
        let (mut sub, p, d) = routing_fixture(
            "route-general",
            vec![
                Reply::Read("a.txt"),
                Reply::Text("done"),
                Reply::Read("a.txt"),
                Reply::Text("done"),
                Reply::Read("a.txt"),
                Reply::Text("done"),
            ],
            Some(Effort::Max),
            settings.clone(),
            &["m", "fast"],
        );
        sub.adaptive = crate::adaptive::Settings { general_step_down: false, ..Default::default() };
        let general =
            |weight: &str| json!({"description": "g", "prompt": "read a.txt", "kind": "general", "weight": weight});
        let home = d.join(".home");
        logged_steps(&home, "a", "m", 100, 10);
        logged_steps(&home, "b", "fast", 40, 4);
        for weight in ["light", "normal", "heavy"] {
            let out = sub.run(&general(weight)).await.unwrap();
            assert!(
                out.starts_with("done") && !out.contains(" · model ") && !out.contains(" · effort "),
                "{weight}: {out}"
            );
        }
        assert_eq!(sent_models(&p), vec!["m"; 6]);
        assert_eq!(sent_efforts(&p), vec![Some(Effort::Max); 6]);
        let _ = std::fs::remove_dir_all(&d);

        let on = crate::adaptive::Settings::default();
        // 기본(켜짐): light 는 한 단계 아래(Xhigh) 에서 시작해 도구 실패에 Max 로 올린다
        let (mut sub, p, d) = routing_fixture(
            "route-step-down",
            vec![Reply::Read("missing.txt"), Reply::Read("a.txt"), Reply::Text("done")],
            Some(Effort::Max),
            settings.clone(),
            &["m", "fast"],
        );
        sub.adaptive = on;
        let out = sub.run(&general("light")).await.unwrap();
        assert!(
            out.starts_with("done") && out.contains("effort xhigh\u{d7}1 max\u{d7}2 (signals: tool failure 1)"),
            "{out}"
        );
        assert!(!out.contains(" · model "), "모델은 언제나 세션 모델: {out}");
        assert_eq!(sent_efforts(&p), [Some(Effort::Xhigh), Some(Effort::Max), Some(Effort::Max)]);
        let _ = std::fs::remove_dir_all(&d);
        // 상한: 세션 effort High 에서 계속 실패해도 그 위로 올라가지 않는다
        let (mut sub, p, d) = routing_fixture(
            "route-step-down-cap",
            vec![Reply::Read("missing.txt"), Reply::Read("missing-2.txt"), Reply::Read("a.txt"), Reply::Text("done")],
            Some(Effort::High),
            settings.clone(),
            &["m"],
        );
        sub.adaptive = on;
        let out = sub.run(&general("normal")).await.unwrap();
        assert!(out.contains("effort medium\u{d7}1 high\u{d7}3 (signals: tool failure 2)"), "{out}");
        assert_eq!(
            sent_efforts(&p),
            [Some(Effort::Medium), Some(Effort::High), Some(Effort::High), Some(Effort::High)]
        );
        let _ = std::fs::remove_dir_all(&d);
        // heavy 는 켜도 세션 effort 그대로
        let (mut sub, p, d) = routing_fixture(
            "route-step-down-heavy",
            vec![Reply::Read("missing.txt"), Reply::Read("a.txt"), Reply::Text("done")],
            Some(Effort::Max),
            settings,
            &["m"],
        );
        sub.adaptive = on;
        let out = sub.run(&general("heavy")).await.unwrap();
        assert!(out.starts_with("done") && !out.contains(" · effort "), "{out}");
        assert_eq!(sent_efforts(&p), [Some(Effort::Max), Some(Effort::Max), Some(Effort::Max)]);
        let _ = std::fs::remove_dir_all(&d);
        // 마무리 검사는 하지 않는다 — 도구 없이 쓴 답을 그대로 받는다 (explore 였으면 한 번 더 묻는다)
        let (mut sub, p, d) = routing_fixture(
            "route-step-down-plain",
            vec![Reply::Text("done without tools"), Reply::Text("unused")],
            Some(Effort::Max),
            Default::default(),
            &["m"],
        );
        sub.adaptive = on;
        let out = sub.run(&general("normal")).await.unwrap();
        assert!(out.starts_with("done without tools") && !out.contains("signals:") && out.contains("1 steps"), "{out}");
        assert_eq!(sent_efforts(&p), [Some(Effort::Xhigh)]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `accept` 모델만 받고 다른 모델 요청은 거부하는 가짜 provider (속도표가 고른 모델을 provider 가 받지 않는 경우)
    struct Only(&'static str);

    impl Provider for Only {
        fn id(&self) -> &str {
            "s"
        }
        fn api(&self) -> &'static str {
            "test"
        }
        fn complete<'a>(
            &'a self,
            req: &'a Request,
            _sink: xita_llm::StreamSink<'a>,
        ) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
            if req.model != self.0 {
                return Box::pin(async move {
                    Err(LlmFailure::new(
                        xita_llm::FailureCode::BadRequest,
                        format!("model `{}` does not exist", req.model),
                    ))
                });
            }
            Box::pin(async move { Ok(Completion { text: format!("done on {}", req.model), ..Default::default() }) })
        }
    }

    /// 모델을 바꾼 자식이 실패하면 세션 모델로 다시 맡기는 길을 오류에 알린다
    #[tokio::test]
    async fn a_routed_child_that_fails_points_back_to_the_session_model() {
        let on = crate::model_speed::Settings { routing: true, ..Default::default() };
        let (sub, _, d) = routing_fixture("route-fail", vec![], Some(Effort::Max), on, &["m", "fast"]);
        let home = d.join(".home");
        logged_steps(&home, "a", "m", 100, 10);
        logged_steps(&home, "b", "fast", 40, 4);
        let sub = SubAgent { provider: Arc::new(Only("m")), ..sub };
        let hint = " (this subagent ran on model fast chosen for it; hand the task back with weight \"heavy\" to use the \
                    session model)";
        let err = sub.run(&look("light")).await.unwrap_err();
        assert!(
            err.starts_with(
                "llm: BadRequest: model `fast` does not exist (this subagent ran on model fast chosen for it;"
            ) && err.ends_with("the session model)"),
            "{err}"
        );
        // heavy 는 세션 모델이라 그대로 된다
        let out = sub.run(&look("heavy")).await.unwrap();
        assert!(out.starts_with("done on m") && !out.contains(" · model "), "{out}");
        // 백그라운드 과제의 실패 보고에도 같은 안내가 붙는다
        let mut args = look("light");
        args["background"] = json!(true);
        sub.run(&args).await.unwrap();
        for _ in 0..500 {
            if !sub.bench.tasks.any_running() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let check = TaskCheck { bench: sub.bench.clone() };
        let out = Tool::execute(&check, json!({})).await;
        assert!(out.content.contains("model `fast` does not exist") && out.content.contains(hint), "{}", out.content);
        // 세션 모델로 돌다 실패한 오류에는 안내가 붙지 않는다
        let sub = SubAgent { provider: Arc::new(Only("none")), ..sub };
        let err = sub.run(&look("heavy")).await.unwrap_err();
        assert_eq!(err, "llm: BadRequest: model `m` does not exist");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn weight_kind_and_settings_decide_the_child_plan() {
        let s = crate::adaptive::Settings::default();
        let on = crate::adaptive::Settings { general_step_down: true, ..s };
        let fast = Some("fast".to_string());
        // explore: light·normal 은 빠른 모델, heavy 는 세션 모델. 셋 다 바닥은 effort_floor·마무리 검사 있다
        for (w, model) in [(Weight::Light, Some("fast")), (Weight::Normal, Some("fast")), (Weight::Heavy, None)] {
            let p = plan(true, w, s, Some(Effort::Max), fast.clone());
            assert_eq!((p.model.as_deref(), p.adaptive, p.finish), (model, Some(s), true));
        }
        assert_eq!(plan(true, Weight::Light, s, Some(Effort::Max), None).model, None, "빠른 모델이 없으면 세션 모델");
        // general_step_down 을 끄면: 어떤 weight 든 세션 모델 · 세션 effort · 검사 없음
        let off = crate::adaptive::Settings { general_step_down: false, ..s };
        for w in [Weight::Light, Weight::Normal, Weight::Heavy] {
            assert_eq!(
                plan(false, w, off, Some(Effort::Max), fast.clone()),
                Plan { model: None, adaptive: None, finish: false }
            );
        }
        // general_step_down(기본): light·normal 은 세션 effort 한 단계 아래가 바닥, heavy 는 그대로. 모델은 언제나 세션 모델
        let below = crate::adaptive::Settings { enabled: true, floor: Effort::Xhigh, ..on };
        assert_eq!(
            plan(false, Weight::Light, on, Some(Effort::Max), fast.clone()),
            Plan { model: None, adaptive: Some(below), finish: false }
        );
        assert_eq!(
            plan(false, Weight::Normal, on, Some(Effort::High), None).adaptive.map(|a| a.floor),
            Some(Effort::Medium)
        );
        assert_eq!(plan(false, Weight::Heavy, on, Some(Effort::Max), fast).adaptive, None);
        // 세션 effort 가 없거나 none 이면 조절하지 않는다
        assert_eq!(plan(false, Weight::Light, on, None, None).adaptive, None);
        assert_eq!(plan(false, Weight::Light, on, Some(Effort::Off), None).adaptive, None);
    }

    #[test]
    fn a_routed_child_takes_its_own_models_request_fields() {
        let section: crate::config::ProviderSection = toml::from_str(
            "id = \"s\"\nmodels = [\"m\", \"fast\"]\ntimeout_secs = 30\nmodel_extra.m = { thinking = true }\n\
             model_extra.fast = { answer_format = \"text\" }\nmodel_betas.m = [\"beta-m\"]\n",
        )
        .unwrap();
        let mut base = LoopConfig::new("m");
        base.max_steps = 7;
        base.request_extra = json!({"thinking": true}).as_object().cloned().unwrap();
        base.betas = vec!["beta-m".into()];
        // 세션 모델이면 (인자가 없어도) 설정 전체가 그대로다
        for model in [Some("m"), None] {
            let same = child_config(&base, Some(&section), model);
            assert_eq!((same.model.as_str(), same.max_steps), ("m", 7));
            assert_eq!(same.request_extra, base.request_extra);
            assert_eq!(same.betas, base.betas);
        }
        let fast = child_config(&base, Some(&section), Some("fast"));
        assert_eq!(fast.model, "fast");
        assert_eq!(fast.request_extra, json!({"answer_format": "text"}).as_object().cloned().unwrap());
        assert!(fast.betas.is_empty(), "세션 모델의 beta 헤더는 실리지 않는다");
        assert_eq!((fast.max_steps, fast.effort), (7, None), "나머지는 세션 설정 그대로");
        // 그 모델의 필드가 행에 없으면 비운다
        let other = child_config(&base, Some(&section), Some("other"));
        assert_eq!(other.model, "other");
        assert!(other.request_extra.is_empty() && other.betas.is_empty());
        assert!(
            child_config(&base, None, Some("fast")).betas.is_empty(),
            "provider 행이 없어도 세션 모델의 필드는 싣지 않는다"
        );
    }

    #[test]
    fn routing_without_a_provider_row_has_no_candidates() {
        let home = crate::config::test_home("routing-empty");
        let cfg =
            crate::config::load(&crate::config::Layers { home: home.clone(), profile: None, patches: vec![] }).unwrap();
        let r = Routing::new(&cfg, None, "m", &home);
        assert!(r.candidates.is_empty() && r.section.is_none() && !r.settings.routing, "기본은 자동 선택 꺼짐");
    }
}
