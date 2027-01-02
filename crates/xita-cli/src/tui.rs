//! 채팅 TUI (ratatui). 화면은 그리기만 하고, 턴·명령은 [`Backend`](이 프로세스 또는 xitad)에 맡긴 별도 task 에서 돈다.
//!
//! 고르는 일(명령·모델·provider·effort·세션)은 모두 입력창 위 목록에서 하고, 대화 영역에는 대화와 정보 출력만 남긴다.
//! 실행 시간·TTFT·TPS·캐시·컨텍스트·현재 시각은 입력창 바로 위 한 줄에 둔다 ([`metrics`](crate::metrics)).
//!
//! 화면은 터미널 전체(대체 화면)다: 메트릭·입력창·상태 줄은 아래에 고정하고, 나머지가 대화 영역이다.
//! 대화 영역만 휠·PageUp/PageDown 으로 스크롤한다. 끝나면 어느 대화였는지와 이어 여는 명령 한 줄만 남긴다.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::FutureExt;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste, EnableFocusChange,
    EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseButton,
    MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use xita_harness::commands::{COMMANDS, CommandResult, EFFORT_ARGS, Line as ViewLine, Pick, PickItem, Status, Summary};
use xita_loop::{AgentEvent, Cancel};
use xita_session::Outcome;

use xita_harness::connect;

use crate::backend::{Backend, View};
use crate::theme::{self, th};
use crate::{metrics, render};
use xita_harness::i18n::{commas, t};
use xita_harness::questions::{Answer, Reply};
use xita_harness::tr;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    User,
    Assistant,
    Reasoning,
    Tool,
    /// 파일 수정 결과 (unified diff 를 색으로)
    Diff,
    /// 첫 실행 환영 로고 (줄을 그대로 그린다)
    Banner,
    Notice,
    Error,
}

/// 살아 있는 서브에이전트 하위 줄: 자식 세션 id → 묶음 안 위치 (agent 결과가 오면 지운다)
struct SubLine {
    session: String,
    label: String,
    group: usize,
    child: usize,
}

struct Entry {
    kind: Kind,
    text: String,
    /// 그린 줄 캐시: (폭, 글 길이) 가 같으면 다시 계산하지 않는다 (긴 대화에서 delta 마다 전부 다시 감싸지 않게).
    /// 테마·언어가 바뀌면 비운다.
    cache: Option<(EntryKey, Vec<Line<'static>>)>,
    /// 도구 결과를 펼쳤는지와 펼친 상자 안 스크롤 (줄)
    open: bool,
    scroll: usize,
    /// 도구 묶음 안의 항목들 (호출 `→ …` · 결과 `← …`). 비었으면 일반 항목이다.
    children: Vec<Entry>,
    /// 도구 호출의 인자 `path` (묶음 머리 줄에서 수정한 파일 수를 셀 때). 모르면 None
    path: Option<String>,
    /// 추론에 걸린 시간 (첫 추론 조각 → 추론이 아닌 다음 이벤트). 이어가기 화면처럼 모르면 None
    took: Option<Duration>,
    /// 이 줄의 시각(epoch ms) — 로그 또는 라이브 수신. 메시지·턴 시각 표시에 쓴다
    at: Option<u64>,
    /// 턴 끝 시각(epoch ms). 내 말 항목에만: 라이브는 턴 종료 때, 기록은 멤버 줄 시각으로 낸다
    end: Option<u64>,
}

/// 그린 줄 캐시 열쇠: (폭, 글 길이, 펼침, 상자 스크롤, 스트리밍 중, 시작 시각 있음, 끝 시각 있음)
/// 뒤의 두 칸은 사용자 카드의 시각 메타 줄이 생기는 때를 다시 그리게 한다
type EntryKey = (usize, usize, bool, usize, bool, bool, bool);

impl Entry {
    fn new(kind: Kind, text: String) -> Self {
        Entry {
            kind,
            text,
            cache: None,
            open: false,
            scroll: 0,
            children: Vec::new(),
            path: None,
            took: None,
            at: None,
            end: None,
        }
    }

    /// 연속된 도구 호출·결과를 하나로 묶은 항목인가
    fn is_tool_group(&self) -> bool {
        !self.children.is_empty()
    }
}

enum UiMsg {
    Agent(AgentEvent),
    /// 클립보드에서 읽은 그림
    Image(Result<xita_llm::Image, String>),
    TurnDone(Result<Summary, String>),
    /// 다음 말 제안 (어느 턴 뒤의 것인지, 제안)
    Suggestion(u64, String),
    /// (보낸 명령, 결과)
    CommandDone(String, CommandResult),
    /// 질문 답을 보낸 결과 (닿았을 때 대화에 남길 줄, 닿았나 · 이미 끝난 질문이면 false)
    Answered(String, Result<bool, String>),
    /// 데몬에서 이 세션에 이미 도는 턴이 있다 (그 사용자 말, 턴 시작 서버 시각) — 화면이 쉬는 중이면 그 턴에 붙는다
    Running(String, Option<u64>),
}

/// 선택기에서 고르면 할 일
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnPick {
    /// `"{command} {value}"` 실행 (값이 비면 닫기만)
    Command,
    /// /connect: provider 종류
    Preset,
    /// /connect: wire 형식 (custom)
    Api,
    /// `xita disconnect`: 고른 provider 를 해제하고 끝낸다
    Disconnect,
}

/// 명령이 돌려준(또는 화면이 만든) 선택지 목록
struct Picker {
    pick: Pick,
    filter: String,
    sel: usize,
    on: OnPick,
}

impl Picker {
    fn new(pick: Pick) -> Self {
        Self::with(pick, OnPick::Command)
    }

    fn with(pick: Pick, on: OnPick) -> Self {
        let sel = pick.items.iter().position(|i| i.current).unwrap_or(0);
        Self { pick, filter: String::new(), sel, on }
    }

    /// 거른 항목의 원래 index
    fn visible(&self) -> Vec<usize> {
        let q = self.filter.to_lowercase();
        self.pick
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| {
                q.is_empty()
                    || it.label.to_lowercase().contains(&q)
                    || it.value.to_lowercase().contains(&q)
                    || it.detail.to_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect()
    }
}

/// /connect 에서 받는 칸
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    Api,
    Url,
    Key,
}

/// 한 줄 입력 창 (이름·주소·키)
struct Prompt {
    title: String,
    hint: String,
    value: String,
    secret: bool,
    field: Field,
    error: Option<String>,
}

/// /connect 진행 상태
struct Wizard {
    preset: &'static connect::Preset,
    draft: connect::Draft,
}

/// 기록을 거슬러 올라가는 동안 맡아 둔 쓰던 입력: 글자·커서·첨부(그림·파일·붙여넣기)
struct InputDraft {
    input: Vec<char>,
    cursor: usize,
    attachments: Vec<(usize, xita_llm::Image)>,
    files: Vec<(usize, PathBuf)>,
    pastes: Vec<(usize, String)>,
}

/// 답을 기다리는 승인 요청 하나
struct PendingApproval {
    id: String,
    /// 도구 이름
    name: String,
    summary: String,
    /// 2·3번(이 세션 동안·항상)이 덮는 범위 글자 (예: "`cargo` 로 시작하는 명령"). 없으면 전처럼 "같은 종류" 만
    scope: Option<String>,
    /// 온 차례 ([`App::arrivals`])
    seq: u64,
}

/// 질문 카드의 질문 하나 (`ask_user` 인자에서 읽은 것)
#[derive(Debug, Clone, PartialEq)]
struct Ask {
    /// 보일 질문 글 (줄바꿈은 두고 제어 문자는 뺀다)
    question: String,
    /// 짧은 주제 칩
    header: Option<String>,
    /// (label, 설명). 답에는 label 을 그대로 보낸다
    options: Vec<(String, Option<String>)>,
    /// 추천 선택지 번호(0부터). 표시가 없으면 첫 선택지(관례)
    rec: usize,
    multi: bool,
}

/// 답을 기다리는 질문 카드 (`ask_user` 호출 하나 = 질문 1–4개)
struct QuestionCard {
    /// 도구 호출 id (답을 보낼 곳, 같은 id 의 결과가 오면 닫는다)
    id: String,
    /// 온 차례 ([`App::arrivals`])
    seq: u64,
    asks: Vec<Ask>,
    /// 지금 보는 질문 번호 (0부터)
    at: usize,
    /// 고른 줄 (0..선택지 수, 선택지 수 = "직접 입력")
    pick: usize,
    /// 질문마다 확정한 답 (← 로 돌아가 바꿀 수 있다)
    answers: Vec<Option<Answer>>,
    /// 질문마다 켠 선택지 (여러 개 고르기)
    checked: Vec<Vec<bool>>,
    /// "직접 입력" 한 줄 입력칸 (글자, 커서). Some 이면 입력 중
    typing: Option<(Vec<char>, usize)>,
}

struct App {
    entries: Vec<Entry>,
    /// 지금 이어 붙이는 스트림 항목 종류
    streaming: Option<Kind>,
    input: Vec<char>,
    cursor: usize,
    /// ↑↓ 로 줄을 옮긴 뒤의 커서 자리와 지키려는 칸 (커서가 그 자리에 있을 때만 쓴다)
    goal_col: Option<(usize, usize)>,
    /// 마지막으로 그린 입력창의 글자 폭과 맨 위에 보인 줄
    input_width: usize,
    input_top: usize,
    history: Vec<String>,
    hist_pos: Option<usize>,
    /// 기록을 처음 ↑ 로 거슬러 올라갈 때 맡아 둔 쓰던 입력 (↓ 로 끝까지 내려오면 되돌린다)
    draft: Option<InputDraft>,
    /// 지금 이어 받는 추론 항목 (항목 번호, 첫 조각을 받은 때). 추론이 아닌 이벤트가 오면 걸린 시간을 적는다
    reasoning_since: Option<(usize, Instant)>,
    /// `@` 자동완성이 본 폴더와 그 안 항목 (이름, 폴더인가). 폴더가 바뀔 때만 다시 읽는다
    at_dir: Option<(PathBuf, Vec<(String, bool)>)>,
    /// 다음 그리기 전에 화면을 지운다 (/clear·Ctrl+L)
    clear_screen: bool,
    /// 시작하자마자 보낼 말 (한 번만)
    first: Option<String>,
    /// 대화 영역을 위로 올려 본 때 맨 위 줄 번호. None 이면 맨 아래(새 출력)를 따라간다
    scroll_top: Option<usize>,
    /// 지난 그리기의 대화 줄 수·영역 높이 (스크롤 계산용)
    view_total: usize,
    view_height: usize,
    /// 지난 그리기의 대화 영역 화면 위치와 맨 위 줄 번호 (마우스 선택 계산용)
    body_rect: Rect,
    /// 지난 그리기의 '최신으로' 단추 자리 (위로 올려 볼 때만, 누르면 맨 아래로)
    jump_rect: Option<Rect>,
    view_top: usize,
    /// 지난 그리기의 항목별 대화 줄 범위 (시작, 끝, 항목 번호, 묶음 안 항목 번호). 클릭·휠이 어느 항목 위인지 찾는다
    entry_spans: Vec<(usize, usize, usize, Option<usize>)>,
    /// 마우스로 끌어 고른 글 (대화 줄 번호·칸). 놓으면 클립보드로 복사한다
    sel: Option<Sel>,
    /// 다음 그리기에서 고른 글을 복사한다
    copy_sel: bool,
    /// 응답 중에 지금 턴으로 보낸 말 (steer). 루프가 받아 넣으면(`steered`) 뺀다
    steering: Vec<String>,
    /// 응답이 끝나면 차례로 보낼 말 (queue). (글, 대화 영역에 사용자 카드를 이미 그렸나)
    queued: Vec<(String, bool)>,
    /// 지난 그리기의 대화 영역 (맨 위 줄, 전체 줄 수, 폭, 높이)과 떠 있는 목록·입력창 모양. 바뀌면 화면 전체를 다시 쓴다
    last_view: (usize, usize, u16, u16, u64),
    /// 마지막으로 보낸 터미널 탭 제목 (바뀔 때만 다시 보낸다)
    tab_title: String,
    busy: Option<(Option<Cancel>, Instant, String)>,
    /// 지금 응답이 이 화면이 보낸 턴이 아니라 이미 돌던 턴을 따라가는 것이다 ([`join_running`])
    following: bool,
    spinner: usize,
    quit_armed: bool,
    status: Status,
    exit: bool,
    /// /reload: 끝난 뒤 같은 세션으로 xita 를 다시 실행한다
    reload: bool,
    /// /update: 끝난 뒤 업데이트하고 같은 세션으로 다시 실행한다
    update: bool,
    /// 빈 입력창에 흐리게 보이는 다음 말 제안 (→ 로 채운다)
    suggestion: Option<String>,
    /// 사용자 정의 슬래시 명령 (`/이름`, 설명)
    commands: Vec<(String, String)>,
    /// `/rename` 으로 붙인 세션 이름 (탭 제목에 첫 메시지 대신)
    title: String,
    /// 터미널 창이 앞에 있는지 (포커스 이벤트). 모르면 앞에 있다고 본다
    focused: bool,
    /// 보낸 턴 번호 (늦게 온 제안이 다음 턴에 붙지 않게)
    turn_seq: u64,
    /// 입력창 제목에 잠깐 띄우는 안내 (대화 기록을 끊지 않는다)
    flash: Option<(String, Instant)>,
    /// 자동완성 후보 출처 (view 를 받을 때마다 갱신)
    models: Vec<String>,
    sessions: Vec<String>,
    /// 명령 팝업에서 고른 줄
    pick: usize,
    /// Esc 로 닫은 입력 (입력이 바뀌면 다시 뜬다)
    pick_closed: Option<String>,
    picker: Option<Picker>,
    /// 진행 중이거나 마지막 턴의 메트릭
    turn: Option<metrics::Turn>,
    /// 이미 알린 effort 다운그레이드 쌍 — 같은 안내를 턴마다 반복하지 않는다
    effort_noted: Option<(String, String)>,
    /// 현지 시각 계산용 UTC 차이(초)
    utc_offset: i64,
    prompt: Option<Prompt>,
    wizard: Option<Wizard>,
    /// 실행 중인 도구 이름 (ToolCall 에 넣고 ToolResult 에 뺀다)
    running: Vec<String>,
    /// 데몬 대기열에 넣은 내 말(202) — 화면에 이미 그렸다. 데몬이 그 턴을 시작할 때 다시 그리지 않는다 (`take_daemon_queued`)
    daemon_queued: Vec<String>,
    /// 살아 있는 서브에이전트 하위 줄 (진행 이벤트마다 그 줄을 갱신한다)
    subs: Vec<SubLine>,
    /// 재시도 대기가 끝나는 시각
    retry_until: Option<Instant>,
    /// 이번 시도가 시작된 entries 위치. 재시도하면 여기까지 되돌린다 (흘린 글이 두 번 보이지 않게).
    mark: usize,
    /// `xita connect`·`xita disconnect` (인자 없음): 연결·해제만 하고 끝낸다. 끝나면 결과 줄이 여기 담긴다.
    oneshot: bool,
    outcome: Vec<String>,
    /// settings.toml 이 있는 곳 (테마 저장)
    home: PathBuf,
    /// 연결로 만든 프로필 (id, 프리셋)
    profiles: Vec<(String, String)>,
    /// 답을 기다리는 승인 요청. 맨 앞 것을 띄운다.
    approvals: std::collections::VecDeque<PendingApproval>,
    /// 답을 기다리는 질문 카드 (`ask_user` 호출). 승인과 섞이면 먼저 온 것부터 ([`question_first`])
    questions: std::collections::VecDeque<QuestionCard>,
    /// 승인·질문이 온 차례를 매기는 번호
    arrivals: u64,
    /// 승인 목록에서 고른 번호 (1–5, [`APPROVAL_CHOICES`])
    approval_pick: u8,
    /// 5번(다르게 하라고 말하기)의 메모 입력칸 (글자, 커서). Some 이면 입력 중
    approval_note: Option<(Vec<char>, usize)>,
    /// 다음 메시지에 붙일 그림 (번호, 그림). 입력에 `[Image #번호]` 가 남아 있는 것만 보낸다.
    attachments: Vec<(usize, xita_llm::Image)>,
    next_image: usize,
    /// 다음 메시지에 붙일 파일 (번호, 경로). 입력에 `[File #번호:` 표시가 남아 있는 것만 보낸다.
    files: Vec<(usize, PathBuf)>,
    next_file: usize,
    /// 다음 메시지에 접어 둔 붙여넣기 (번호, 원문). 입력에 `[Paste #번호` 표시가 남아 있는 것만 보낸다.
    pastes: Vec<(usize, String)>,
    next_paste: usize,
}

impl App {
    fn new(home: PathBuf) -> Self {
        Self {
            home,
            profiles: vec![],
            approvals: std::collections::VecDeque::new(),
            questions: std::collections::VecDeque::new(),
            arrivals: 0,
            approval_pick: 1,
            approval_note: None,
            attachments: vec![],
            next_image: 0,
            files: vec![],
            next_file: 0,
            pastes: vec![],
            next_paste: 0,
            entries: vec![],
            scroll_top: None,
            first: None,
            view_total: 0,
            view_height: 0,
            last_view: (0, 0, 0, 0, 0),
            body_rect: Rect::default(),
            jump_rect: None,
            view_top: 0,
            entry_spans: Vec::new(),
            steering: Vec::new(),
            queued: Vec::new(),
            sel: None,
            copy_sel: false,
            tab_title: String::new(),
            streaming: None,
            input: vec![],
            cursor: 0,
            goal_col: None,
            input_width: usize::MAX,
            input_top: 0,
            history: vec![],
            hist_pos: None,
            draft: None,
            reasoning_since: None,
            at_dir: None,
            clear_screen: false,
            busy: None,
            following: false,
            spinner: 0,
            quit_armed: false,
            status: Status::default(),
            exit: false,
            reload: false,
            update: false,
            suggestion: None,
            commands: vec![],
            title: String::new(),
            focused: true,
            turn_seq: 0,
            flash: None,
            models: vec![],
            sessions: vec![],
            pick: 0,
            pick_closed: None,
            picker: None,
            turn: None,
            effort_noted: None,
            utc_offset: utc_offset(),
            prompt: None,
            wizard: None,
            running: vec![],
            daemon_queued: vec![],
            subs: vec![],
            retry_until: None,
            mark: 0,
            oneshot: false,
            outcome: vec![],
        }
    }

    /*
     * 변경 전 정책: 오류 줄은 같은 글이 연달아 와도 매번 새 항목으로 쌓였다.
     * 변경 후 정책: 바로 앞 항목이 같은 글의 오류면 새로 넣지 않는다 ([`repeats_error`]). 다른 항목이 사이에 있으면 다시 넣는다.
     * 변경 이유: 같은 오류가 대화를 채우지 않게.
     * 영향 범위: TUI 대화 영역의 오류 항목(턴 실패·`!` 로 시작하는 명령 결과). 도구 실패(묶음 안)·안내는 그대로.
     */
    fn push(&mut self, kind: Kind, text: impl Into<String>) {
        let text = text.into();
        self.streaming = None;
        if repeats_error(self.entries.last(), kind, &text) {
            return;
        }
        self.entries.push(Entry::new(kind, text));
    }

    /*
     * 변경 전 정책: 도구 호출(`→ …`)과 결과(`← …`·diff)를 각각 대화 항목으로 밀어 넣어, 도구를 많이 쓰면
     *   호출·결과 줄이 대화를 채웠다 (결과는 각자 접히지만 머리 줄은 매번 남았다).
     * 변경 후 정책: 연속된 도구 항목은 하나의 묶음 항목에 children 으로 쌓는다. 대화에는 "▸ 도구 N개 · 이름×N …"
     *   머리 한 줄만 남고, 클릭하면 항목들이 펼쳐진다 (항목을 다시 클릭하면 결과 상자가 열린다).
     *   답·추론·안내 같은 다른 항목이 오면 묶음이 끊긴다. todo_write 가 들어오면 진행을 보라고 묶음을 펼쳐 둔다.
     * 변경 이유: 도구 사용 내역이 대화를 지저분하게 만든다고 소유자가 지적 (2026-11-09).
     * 영향 범위: TUI 대화 영역의 도구 표시. 세션 기록·데몬 이벤트·도구 실행 자체는 그대로.
     */
    fn push_tool(&mut self, kind: Kind, text: impl Into<String>) {
        self.push_tool_entry(Entry::new(kind, text.into()));
    }

    /// 도구 호출 항목: 수정한 파일 수를 셀 수 있게 인자 `path` 를 같이 둔다
    fn push_tool_call(&mut self, text: String, path: Option<String>) {
        let mut e = Entry::new(Kind::Tool, text);
        e.path = path;
        self.push_tool_entry(e);
    }

    fn push_tool_entry(&mut self, child: Entry) {
        if !self.entries.last().is_some_and(|e| e.is_tool_group()) {
            self.entries.push(Entry::new(Kind::Tool, String::new()));
        }
        let g = self.entries.last_mut().expect("tool group");
        g.children.push(child);
        g.open |= g.children.last().is_some_and(|c| c.text.starts_with("← todo_write"));
        g.text = tool_group_header(&g.children, false);
        self.streaming = None;
    }

    fn stream(&mut self, kind: Kind, delta: &str) {
        if self.streaming == Some(kind)
            && let Some(last) = self.entries.last_mut()
        {
            last.text.push_str(delta);
            return;
        }
        self.entries.push(Entry::new(kind, delta.to_string()));
        self.streaming = Some(kind);
    }

    fn input_text(&self) -> String {
        self.input.iter().collect()
    }

    fn set_input(&mut self, s: &str) {
        self.input = s.chars().collect();
        self.cursor = self.input.len();
    }
}

/// 다시 불러오기(/reload)를 고르면 이어갈 세션 id 와 모드를 돌려준다
pub struct Reload {
    pub session: String,
    pub mode: String,
    /// 다시 띄우기 전에 `xita update` 를 한다 (/update)
    pub update: bool,
}

/// 다시 불러온 프로세스라는 표시
pub const RELOADED_ENV: &str = "XITA_RELOADED";
/// /update 뒤 다시 뜬 프로세스에 보여 줄 업데이트 결과 한 줄
pub const UPDATED_ENV: &str = "XITA_UPDATED";

/// 첫 실행 로고를 보여 줬는지 표시하는 파일 (`$XITA_HOME/state/welcome`)
const WELCOME_MARKER: &str = "state/welcome";

/// 터미널이 넓을 때의 로고
const LOGO_BIG: [&str; 6] = [
    "██╗  ██╗██╗████████╗ █████╗",
    "╚██╗██╔╝██║╚══██╔══╝██╔══██╗",
    " ╚███╔╝ ██║   ██║   ███████║",
    " ██╔██╗ ██║   ██║   ██╔══██║",
    "██╔╝ ██╗██║   ██║   ██║  ██║",
    "╚═╝  ╚═╝╚═╝   ╚═╝   ╚═╝  ╚═╝",
];

/// 좁은 터미널에서 쓰는 로고
const LOGO_SMALL: [&str; 3] = ["╦ ╦╦╔╦╗╔═╗", "╠═╣║ ║ ╠═╣", "╩ ╩╩ ╩ ╩ ╩"];

/// 아주 좁을 때의 로고
const LOGO_TINY: [&str; 1] = ["XITA"];

fn welcome_seen(home: &Path) -> bool {
    home.join(WELCOME_MARKER).is_file()
}

fn mark_welcome_seen(home: &Path) {
    let path = home.join(WELCOME_MARKER);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, b"1");
}

fn welcome_text() -> String {
    let tagline = tr!("· 말로 시키고, 기록은 xita가.", "· say it; xita keeps the record.");
    format!("{}\n{tagline}", LOGO_BIG.join("\n"))
}

/// 폭에 맞는 로고 줄과 설명 한 줄
fn banner_lines(inner: usize) -> Vec<String> {
    let art: &[&str] = if inner >= 30 {
        &LOGO_BIG
    } else if inner >= 14 {
        &LOGO_SMALL
    } else {
        &LOGO_TINY
    };
    let mut lines: Vec<String> = art.iter().map(|l| (*l).to_string()).collect();
    lines.push(tr!("· 말로 시키고, 기록은 xita가.", "· say it; xita keeps the record."));
    lines
}

/// `first`: 화면이 뜨자마자 보낼 말 (`xita chat "/work <id>"`, xita 데스크탑의 '에이전트에게 맡기기')
pub async fn run(
    backend: Backend,
    home: PathBuf,
    first: Option<String>,
) -> Result<Option<Reload>, xita_harness::Error> {
    let mut app = App::new(home);
    app.first = first.filter(|t| !t.trim().is_empty());
    let view = backend.view().await?;
    load_transcript(&mut app, &view.transcript);
    let reloaded = std::env::var_os(RELOADED_ENV).is_some();
    if reloaded {
        // SAFETY: 아직 다른 스레드가 환경을 읽지 않는 시작 단계 (이 표시는 한 번만 쓴다)
        unsafe { std::env::remove_var(RELOADED_ENV) };
        // /reload 는 같은 인자로 다시 뜨므로 첫 말을 또 보내지 않는다
        app.first = None;
    }
    if app.first.is_none() && !reloaded && view.transcript.is_empty() && !welcome_seen(&app.home) {
        app.push(Kind::Banner, welcome_text());
        mark_welcome_seen(&app.home);
    }
    let via = if backend.is_remote() { " · xitad" } else { "" };
    app.push(Kind::Notice, tr!("{}{via} · / 를 치면 명령 목록", "{}{via} · type / for commands", view.status_line));
    if let Some(tag) = crate::update::pending(&app.home) {
        app.push(Kind::Notice, tr!("새 버전 {tag} 이 있다: xita update", "new version {tag} available: xita update"));
    }
    if reloaded {
        app.push(Kind::Notice, tr!("↻ 다시 불러옴 · 같은 세션을 이어간다", "↻ reloaded · continuing the same session"));
    }
    if let Some(note) = std::env::var_os(UPDATED_ENV) {
        // SAFETY: 위 RELOADED_ENV 와 같은 시작 단계
        unsafe { std::env::remove_var(UPDATED_ENV) };
        let note = note.to_string_lossy();
        let v = crate::update::version_text();
        app.push(
            Kind::Notice,
            if note.is_empty() {
                tr!("⇣ /update · 지금 xita {v}", "⇣ /update · now xita {v}")
            } else {
                tr!("⇣ /update · 지금 xita {v} · {note}", "⇣ /update · now xita {v} · {note}")
            },
        );
    }
    set_view(&mut app, view);
    backend.set_attended();
    show(&mut app, backend).await?;
    Ok(app.reload.then(|| Reload {
        session: app.status.session.clone(),
        mode: app.status.mode.clone(),
        update: app.update,
    }))
}

/*
 * 변경 전 정책: `xita auth set` 은 키 이름(`ZAI_API_KEY` 등)을 꼭 받아 그 값만 저장했다.
 *   provider 를 더하려면 `xita connect`(줄 단위 질문) 또는 대화 TUI 의 /connect 를 써야 했다.
 * 변경 후 정책: 이름 없이 부르면 /connect 와 같은 선택기·입력 창만 띄운다 (세션을 만들지 않는다).
 *   연결이 끝나거나 Esc 로 취소하면 화면을 닫고 결과를 터미널에 남긴다. 이름을 주면 예전처럼 그 키만 저장한다.
 * 변경 이유: provider 추가도 다른 선택과 같이 TUI 로 고르게.
 * 영향 범위: `xita auth set` 인자 없음 + 터미널일 때. 저장 규칙은 `xita_harness::connect::connect` 그대로.
 */
pub async fn connect_only(backend: Backend, home: PathBuf) -> Result<Vec<String>, xita_harness::Error> {
    let mut app = App::new(home);
    app.oneshot = true;
    app.push(
        Kind::Notice,
        tr!(
            "provider 연결 · ↑↓ 고르기 · 글자로 거르기 · Enter 다음 · Esc 취소",
            "Connect a provider · ↑↓ select · type to filter · Enter next · Esc cancel"
        ),
    );
    let view = backend.view().await?;
    set_view(&mut app, view);
    app.picker = Some(connect_picker(&app.profiles));
    show(&mut app, backend).await?;
    Ok(app.outcome)
}

/// `xita disconnect` (id 없음): 연결한 provider 목록에서 골라 해제한다 (세션을 만들지 않는다).
pub async fn disconnect_only(backend: Backend, home: PathBuf) -> Result<Vec<String>, xita_harness::Error> {
    let list = connect::connected(&home);
    if list.is_empty() {
        return Ok(vec![tr!("연결한 provider 가 없다 (xita connect)", "no connected providers (xita connect)")]);
    }
    let mut app = App::new(home);
    app.oneshot = true;
    app.push(
        Kind::Notice,
        tr!(
            "provider 해제 · ↑↓ 고르기 · 글자로 거르기 · Enter 해제 · Esc 취소",
            "Disconnect a provider · ↑↓ select · type to filter · Enter disconnect · Esc cancel"
        ),
    );
    let view = backend.view().await?;
    set_view(&mut app, view);
    let items = list
        .into_iter()
        .map(|(id, url)| PickItem { label: id.clone(), detail: url, value: id, ..Default::default() })
        .collect();
    app.picker = Some(Picker::with(
        Pick {
            title: t("provider 해제", "Disconnect provider").into(),
            command: String::new(),
            items,
            ..Default::default()
        },
        OnPick::Disconnect,
    ));
    show(&mut app, backend).await?;
    Ok(app.outcome)
}

/*
 * 변경 전 정책: 인라인 화면. 끝난 항목은 터미널 스크롤백으로 내보내고, 스크롤·휠은 터미널이 했다
 *   (그래서 휠을 굴리면 입력창·메트릭·상태 줄까지 같이 밀려 올라갔다).
 * 변경 후 정책: 터미널 전체(대체 화면)를 쓴다. 메트릭·입력창·상태 줄은 아래에 고정하고, 그 위 전부가 대화 영역이다.
 *   대화 영역만 휠·PageUp/PageDown 으로 스크롤한다. 위로 올려 보는 동안 새 출력이 와도 그 자리에 머물고
 *   ("↓ 아래 N줄" 표시), 맨 아래로 내리면 다시 새 출력을 따라간다. 끝나면 대화를 터미널 기록에 글자로 남긴다.
 *   마우스를 받으므로 글 선택은 터미널의 Option(또는 Shift)+드래그로 한다.
 * 변경 이유: 입력·상태는 늘 보이고 대화만 스크롤되게 (사용자 요청).
 * 영향 범위: `xita`·`xita chat`·`xita connect`·`xita disconnect` 화면. 창 폭이 바뀌면 대화를 그 폭으로 다시 감싼다.
 */
async fn show(app: &mut App, backend: Backend) -> Result<(), xita_harness::Error> {
    let runner = Arc::new(backend);
    let closer = runner.clone();
    // 대체 화면 전체를 쓴다. 휠은 대화 영역 스크롤, 드래그는 글 선택·복사로 받는다 (터미널의 Option/Shift+드래그도 된다)
    let log = app.home.join("logs").join("xita-cli.log");
    let stderr_to_log = StderrToLog::start(&log);
    let mut terminal = ratatui::init();
    let restore_hook = quiet_panics(log);
    execute!(std::io::stdout(), EnableBracketedPaste, EnableFocusChange, EnableMouseCapture).ok();
    /*
     * 변경 전 정책: 입력창 개행은 Shift+Enter·Option+Enter·Ctrl+J 로 받게 돼 있었지만, 터미널이 Shift 를 알려 주지 않아
     *   대부분의 터미널에서 Shift+Enter 가 그냥 Enter(보내기)로 들어왔다.
     * 변경 후 정책: 대체 화면에 들어간 뒤 키보드 확장(kitty 프로토콜, 모호한 키 구분만)을 켜 달라고 보낸다. 지원하는 터미널
     *   (Ghostty·kitty·WezTerm·iTerm2·foot·Alacritty …)은 Shift+Enter 를 따로 보내 개행이 된다. 모르는 터미널은 무시한다.
     *   응답을 기다리는 질의는 하지 않는다 (DSR 금지). 확장 단계 스택은 화면마다 따로라 대체 화면을 나오면 원래대로 돌아가고, 끝날 때도 끈다.
     * 변경 이유: CLI 에서 Shift+Enter 로 개행 (소유자 요청 2026-11-02).
     * 영향 범위: TUI 키 입력. Terminal.app 처럼 지원하지 않는 터미널은 전과 같다 (Ctrl+J·Option+Enter 로 개행).
     */
    execute!(std::io::stdout(), PushKeyboardEnhancementFlags(KEYBOARD_FLAGS)).ok();
    // ```svg 그림: 환경 변수로 kitty graphics(유니코드 자리표시) 지원을 보고 켠다. 질의·응답 대기는 하지 않는다
    crate::graphics::start();
    // 원래 탭 제목을 터미널 제목 스택에 넣어 두고 끝날 때 되돌린다 (xterm CSI 22/23 t)
    let oneshot = app.oneshot;
    if !oneshot {
        write_raw("\x1b[22;0t");
    }
    // 무슨 일이 있어도 아래 정리(대체 화면 나가기·마우스 끄기·raw 모드 풀기)는 한다
    let result = std::panic::AssertUnwindSafe(event_loop(&mut terminal, app, runner))
        .catch_unwind()
        .await
        .unwrap_or_else(|p| Err(format!("xita bug: {}", xita_loop::panic_text(p.as_ref())).into()));
    if !oneshot {
        write_raw("\x1b[23;0t");
    }
    execute!(
        std::io::stdout(),
        PopKeyboardEnhancementFlags,
        DisableBracketedPaste,
        DisableFocusChange,
        DisableMouseCapture
    )
    .ok();
    ratatui::restore();
    crate::graphics::stop();
    std::panic::set_hook(Box::new(move |info| restore_hook(info)));
    drop(stderr_to_log);
    /* 끝날 때 남기는 것
     * 변경 전 정책: 대체 화면을 나오면 대화 전체를 글자로 터미널에 찍어 스크롤백에 그대로 남았다.
     * 변경 후 정책: 대화는 찍지 않고, 어느 대화였는지(제목·세션 id)와 이어 여는 명령(`xita -s <id>`) 한 줄만 남긴다.
     *   말을 한 번도 하지 않았으면 아무것도 남기지 않는다. 연결·해제 화면(oneshot)과 /reload 는 전처럼 아무것도 찍지 않는다.
     * 변경 이유: 종료 뒤 대화가 터미널에 길게 남아 지저분했다 (소유자 2026-11-13).
     * 영향 범위: `xita`·`xita chat` TUI 종료. 대화는 세션에 저장돼 있어 `xita -s <id>`·/resume 으로 다시 본다.
     */
    if !oneshot
        && !app.reload
        && let Some(line) = exit_line(app)
    {
        println!("{line}");
    }
    closer.shutdown().await;
    result
}

type PanicHook = Arc<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync>;

/*
 * 변경 전 정책: ratatui 가 건 패닉 훅이 어느 스레드의 패닉이든 터미널을 원래대로 되돌리고 메시지를 화면에 찍었다.
 *   백그라운드 작업(도구 등)이 패닉해도 앱은 살아 있어서, 원래 화면 위에 계속 그리며 화면이 깨졌다.
 * 변경 후 정책: TUI 가 떠 있는 동안 패닉은 어느 스레드든 `~/.xita/logs/xita-cli.log` 에만 남기고 화면은 건드리지 않는다.
 *   메인 스레드 패닉은 이벤트 루프가 잡아 계속 돌고, 끝내야 할 때도 `show` 가 터미널을 정리한다. 화면을 나오면 원래 훅으로 되돌린다.
 * 변경 이유: web_fetch 패닉 메시지가 화면에 쏟아지고 스피너·타이머만 보이게 깨졌다 (사용자 제보).
 * 영향 범위: TUI 가 떠 있는 동안의 패닉. 줄 단위 모드·데몬은 그대로다.
 */
fn quiet_panics(log: PathBuf) -> PanicHook {
    let restore: PanicHook = Arc::from(std::panic::take_hook());
    std::panic::set_hook(Box::new(move |info| {
        use std::io::Write;
        let thread = std::thread::current().name().unwrap_or("?").to_string();
        if let Some(dir) = log.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
            let _ = writeln!(f, "{} thread '{thread}' {info}", clock(0));
        }
    }));
    restore
}

/*
 * 변경 전 정책: TUI 가 떠 있어도 표준 오류(fd 2)는 터미널이었다. 라이브러리나 자식 프로세스가 stderr 에 쓰면
 *   그리던 화면 위에 글자가 섞였다.
 * 변경 후 정책: TUI 가 떠 있는 동안 fd 2 를 `~/.xita/logs/xita-cli.log` 로 돌리고, 화면을 나오면 되돌린다.
 *   로그 파일을 열지 못하면 /dev/null 로 돌린다.
 * 변경 이유: 어떤 경로로도 터미널 화면이 깨지지 않게 (사용자 요청).
 * 영향 범위: TUI 동안 이 프로세스와 stderr 를 물려받는 자식 프로세스의 오류 출력. 화면을 나온 뒤의 출력은 그대로다.
 */
struct StderrToLog(Option<i32>);

impl StderrToLog {
    fn start(log: &std::path::Path) -> Self {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            if let Some(dir) = log.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log)
                .or_else(|_| std::fs::OpenOptions::new().write(true).open("/dev/null"));
            let Ok(file) = file else { return Self(None) };
            // SAFETY: fd 2 를 복제해 두고 같은 번호에 로그 파일을 덮어쓴다. 실패하면 아무것도 바꾸지 않는다
            unsafe {
                let saved = libc::dup(2);
                if saved < 0 {
                    return Self(None);
                }
                if libc::dup2(file.as_raw_fd(), 2) < 0 {
                    libc::close(saved);
                    return Self(None);
                }
                Self(Some(saved))
            }
        }
        #[cfg(not(unix))]
        {
            let _ = log;
            Self(None)
        }
    }
}

impl Drop for StderrToLog {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(saved) = self.0.take() {
            // SAFETY: start 에서 복제해 둔 원래 stderr 를 되돌리고 복제본을 닫는다
            unsafe {
                libc::dup2(saved, 2);
                libc::close(saved);
            }
        }
    }
}

/// 끝날 때 남기는 한 줄: 어느 대화였는지 + 이어 여는 명령. 말을 한 번도 하지 않았으면 None
fn exit_line(app: &App) -> Option<String> {
    let id = app.status.session.trim();
    if id.is_empty() || !app.entries.iter().any(|e| e.kind == Kind::User) {
        return None;
    }
    Some(match topic(app) {
        Some(topic) => tr!(
            "xita · \"{topic}\" ({id}) · 이어서 열기: xita -s {id}",
            "xita · \"{topic}\" ({id}) · resume: xita -s {id}"
        ),
        None => tr!("xita · {id} · 이어서 열기: xita -s {id}", "xita · {id} · resume: xita -s {id}"),
    })
}

fn write_raw(seq: &str) {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
}

/*
 * 변경 전 정책: 응답이 끝나거나 승인을 기다려도 터미널을 보고 있지 않으면 알 수 없었다 (훅을 직접 걸어야 했다).
 * 변경 후 정책: 터미널이 뒤에 있을 때(포커스 이벤트) 턴이 끝나거나 승인을 기다리면 벨을 울리고 macOS 알림을 띄운다.
 *   `settings.toml` 의 `notify = false` 로 끈다. 포커스 이벤트를 안 주는 터미널은 늘 앞에 있다고 보고 알리지 않는다.
 * 변경 이유: 다른 창에서 일하다 돌아올 때를 알게 (사용자 요청).
 * 영향 범위: TUI. 줄 단위 모드·xita 데스크탑은 그대로다.
 */
fn notify(app: &App, message: &str) {
    if app.focused || app.oneshot || xita_harness::settings::load(&app.home).notify == Some(false) {
        return;
    }
    write_raw("\x07");
    if cfg!(target_os = "macos") {
        let title = tab_title(app);
        let title = title.trim_start_matches(|c: char| !c.is_alphanumeric()).trim();
        if let Some(url) = xita_app().and_then(|_| notify_url(title, message)) {
            let _ = std::process::Command::new("open")
                .args(["-g", "-b", XITA_APP_ID, &url])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            return;
        }
        let script = format!("display notification {} with title {}", applescript_str(message), applescript_str(title));
        let _ = std::process::Command::new("osascript")
            .args(["-e", &script])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

const XITA_APP_ID: &str = "app.xita.desktop";

/// 설치된 Xita.app (없으면 알림은 전처럼 osascript 로)
fn xita_app() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    [Some(std::path::PathBuf::from("/Applications")), home.map(|h| h.join("Applications"))]
        .into_iter()
        .flatten()
        .map(|d| d.join("Xita.app"))
        .find(|p| p.is_dir())
}

/* 알림 주소 (xita 데스크탑이 받아 띄운다)
 * 변경 전 정책: 알림을 `osascript` 의 display notification 으로 띄웠다. macOS 는 이 알림을 '스크립트 편집기' 것으로 보아,
 *   누르면 스크립트 편집기가 열렸다.
 * 변경 후 정책: Xita.app 이 있으면 `xita://notify?title&message&run&app&tty` 를 Xita.app 에 넘겨 Xita 이름으로 띄운다.
 *   누르면 작업 터미널(`XITA_RUN_ID`)이면 xita 데스크탑의 그 작업 터미널을, 아니면 이 터미널 앱(`__CFBundleIdentifier`)을
 *   앞으로 가져오고 Terminal·iTerm 이면 이 탭(tty)을 고른다. Xita.app 이 없으면 전처럼 osascript.
 * 변경 이유: 알림을 누르면 응답이 끝난 그 터미널로 가야 한다 (소유자 2026-11-03).
 * 영향 범위: TUI 알림(턴 끝·승인 대기)의 표시 주체와 누른 뒤 동작. 언제 알리는지는 그대로.
 */
fn notify_url(title: &str, message: &str) -> Option<String> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty()).unwrap_or_default();
    let tty = {
        let mut buf = [0 as libc::c_char; 128];
        // SAFETY: buf 는 길이를 함께 넘기는 지역 버퍼다 (ttyname_r 은 스레드에 안전하다)
        if unsafe { libc::ttyname_r(0, buf.as_mut_ptr(), buf.len()) } == 0 {
            unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().into_owned()
        } else {
            String::new()
        }
    };
    reqwest::Url::parse_with_params(
        "xita://notify",
        &[
            ("title", title.to_string()),
            ("message", message.to_string()),
            ("run", env("XITA_RUN_ID")),
            ("app", env("__CFBundleIdentifier")),
            ("tty", tty),
        ],
    )
    .ok()
    .map(String::from)
}

fn applescript_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/*
 * 변경 전 정책: 터미널 탭 제목을 건드리지 않았다 (셸이 정한 제목 그대로).
 * 변경 후 정책: 대화 중에는 탭 제목을 `✳ 주제` 로 둔다. 주제는 이 대화의 첫 메시지(40자), 없으면 `xita · 폴더`.
 *   턴이 도는 동안은 앞 기호가 스피너(⠋⠙⠹…)로 돈다. 끝나면 원래 제목으로 되돌린다(제목 스택).
 * 변경 이유: 탭 여러 개에서 어느 탭이 무슨 대화고 지금 일하는 중인지 보이게 (사용자 요청).
 * 영향 범위: xita TUI 가 떠 있는 터미널 탭·창 제목(OSC 0). 연결·해제 화면(oneshot)은 바꾸지 않는다.
 */
fn tab_title(app: &App) -> String {
    let topic = topic(app).unwrap_or_else(|| {
        let cwd = std::path::Path::new(&app.status.cwd).file_name().map(|n| n.to_string_lossy().into_owned());
        format!("xita · {}", cwd.unwrap_or_default())
    });
    let mark = if app.busy.is_some() { SPIN[app.spinner % SPIN.len()] } else { "✳" };
    format!("{mark} {topic}")
}

/// 대화 제목: `/rename` 으로 붙인 이름이 첫 메시지보다 먼저다 (한 줄, 40자)
fn topic(app: &App) -> Option<String> {
    Some(app.title.clone())
        .filter(|t| !t.is_empty())
        .or_else(|| app.entries.iter().find(|e| e.kind == Kind::User).map(|e| e.text.clone()))
        .map(|e| {
            let one: String = e.split_whitespace().collect::<Vec<_>>().join(" ");
            let one: String = one.chars().filter(|c| !c.is_control()).collect();
            if one.chars().count() > 40 { format!("{}…", one.chars().take(40).collect::<String>()) } else { one }
        })
        .filter(|t| !t.is_empty())
        .or_else(|| (!app.title.is_empty()).then(|| app.title.clone()))
}

fn set_tab_title(app: &mut App) {
    if app.oneshot {
        return;
    }
    let title = tab_title(app);
    if title != app.tab_title {
        write_raw(&format!("\x1b]0;{title}\x07"));
        app.tab_title = title;
    }
}

/// /clear·Ctrl+L: 화면을 지우고 맨 아래로 돌아간다
fn clear_if_needed(terminal: &mut DefaultTerminal, app: &mut App) -> std::io::Result<()> {
    if app.clear_screen {
        app.clear_screen = false;
        app.scroll_top = None;
        repaint(terminal)?;
    }
    Ok(())
}

/*
 * 변경 전 정책: 화면 전체를 다시 쓸 때 `Terminal::clear()` 를 불렀다. 이 함수는 지우기 전에 터미널에 커서 위치를
 *   묻고(`ESC[6n`) 답을 최대 2초 기다린다. 대화가 한 줄만 밀려도 불렀으므로 스트리밍 중엔 줄마다 물었다.
 * 변경 후 정책: 커서 위치를 묻지 않는다. 같은 크기로 `resize` 해서 화면을 지우고 이전 버퍼를 비워, 다음 프레임이
 *   모든 칸을 다시 쓰게 한다 (전체 화면이라 커서 복원이 필요 없다).
 * 변경 이유: 원격 Muxy 처럼 답이 늦는 터미널에서 답을 못 받으면 그리기가 오류로 끝나 xita 가 꺼졌고,
 *   늦게 온 답(`ESC[행;열R`)이 셸에 글자로 쏟아져 페인이 깨지거나 죽었다 (사용자 제보).
 * 영향 범위: TUI 의 전체 다시 그리기(대화가 밀릴 때, 떠 있는 창이 바뀔 때, /clear·Ctrl+L). 화면에 보이는 결과는 같다.
 */
fn repaint(terminal: &mut DefaultTerminal) -> std::io::Result<()> {
    let size = terminal.size()?;
    terminal.resize(Rect::new(0, 0, size.width, size.height))
}

/*
 * 변경 전 정책: 매 프레임 바뀐 칸만 다시 썼다 (ratatui 기본 diff).
 * 변경 후 정책: 대화 영역이 밀리면(새 줄·스크롤·창 크기) 그 프레임은 화면 전체를 다시 쓴다. 모든 그리기는
 *   동기화 출력(DEC 2026)으로 감싸 터미널이 한 번에 보여 준다 (지운 화면이 깜빡이지 않게).
 * 변경 이유: 한글 같은 2칸 글자가 다른 줄로 밀릴 때 바뀐 칸만 쓰면, 일부 터미널(Muxy 등)이 반쪽 칸을 남겨
 *   얼룩덜룩하게 보였다 (사용자 제보).
 *   명령 목록·선택기·승인 창이 열리고 닫히거나 바뀔 때, 입력이 바뀔 때도 같다 (목록이 덮었던 한글 자리에 얼룩이 남았다).
 * 영향 범위: TUI 그리기. 글자가 한 줄 안에서만 늘어나는 스트리밍은 그대로 diff 로 그린다.
 */
/* 키보드 확장 유지
 * 변경 전 정책: 키보드 확장(Shift+Enter 구분)은 화면을 열 때 한 번만 요청했다.
 * 변경 후 정책: 그릴 때마다 같은 값을 다시 알린다 (`CSI = 값 ; 1 u`, 쌓이지 않고 지금 값을 정한다). 쉬는 중에도 1초마다 그린다.
 * 변경 이유: 터미널이 도중에 요청을 잊으면(원격 화면을 다시 붙일 때 등) Shift+Enter 가 xita 가 읽지 못하는
 *   신호(`CSI 27;2;13~`)로 와서 개행도 전송도 되지 않았다.
 * 영향 범위: TUI 가 떠 있는 동안의 키 입력. 확장을 모르는 터미널은 무시한다. 커서가 움직여도 되게 그리기 전에 쓴다. */
fn redraw(terminal: &mut DefaultTerminal, app: &mut App) -> std::io::Result<()> {
    use ratatui::crossterm::style::Print;
    use ratatui::crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
    // `@` 완성 후보: 폴더가 바뀌었을 때만 읽는다 (팝업 크기가 overlay_key 에 들어가므로 그 전에)
    refresh_at_dir(app);
    let size = terminal.size()?;
    let [body, ..] = layout(Rect::new(0, 0, size.width, size.height), app);
    let total = entries_lines(app, 0..app.entries.len(), body.width as usize).len();
    let h = body.height as usize;
    let max_top = total.saturating_sub(h);
    let top = app.scroll_top.filter(|t| *t < max_top).unwrap_or(max_top);
    let view = (top, total, body.width, body.height, overlay_key(app));
    execute!(std::io::stdout(), BeginSynchronizedUpdate, Print(format!("\x1b[={};1u", KEYBOARD_FLAGS.bits())))?;
    if view != app.last_view {
        app.last_view = view;
        repaint(terminal)?;
    }
    /* svg 그림 전송 (새, 2026-12-08)
     * 변경 전 정책: 그리기 전에 터미널로 따로 쓰는 것이 없었다.
     * 변경 후 정책: 이번 프레임까지 새로 생긴 svg 그림(PNG)을 kitty graphics APC 로 ratatui 그리기 바깥에서 먼저 쓴다.
     *   그림마다 한 번만 쓰고(graphics 캐시), 화면에는 자리표시 글자만 그린다. 화면 지우기(repaint)는 가상 배치를
     *   지우지 않아 다시 보내지 않는다. 쓰기 실패는 무시한다(그림 자리가 비어 보일 뿐 그리기는 계속된다).
     * 변경 이유: ratatui 버퍼 diff 는 칸을 덮어쓰므로 이미지 바이트를 버퍼로 그릴 수 없다 (svg 그림 추가 2026-12-08).
     * 영향 범위: kitty graphics 를 켠 TUI 에서 새 svg 그림이 생긴 프레임만. 그 밖의 프레임은 전과 같다. */
    crate::graphics::flush(&mut std::io::stdout());
    let drawn = terminal.draw(|f| draw(f, app)).map(|_| ());
    execute!(std::io::stdout(), EndSynchronizedUpdate)?;
    drawn
}

/// 떠 있는 것(명령 목록·선택기·입력 창·승인)과 입력의 모양. 바뀌면 화면 전체를 다시 쓴다
fn overlay_key(app: &App) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    app.input.hash(&mut h);
    app.pick.hash(&mut h);
    popup_items(app).len().hash(&mut h);
    app.picker.as_ref().map(|p| (p.sel, p.visible().len())).hash(&mut h);
    app.prompt.is_some().hash(&mut h);
    app.approvals.len().hash(&mut h);
    app.approval_pick.hash(&mut h);
    app.approval_note.hash(&mut h);
    // 질문 카드: 개수·보는 질문·고른 줄·켠 선택지·직접 입력 (승인과 어느 쪽이 위인지도)
    app.questions.len().hash(&mut h);
    app.questions.front().map(|c| (c.at, c.pick, &c.checked, &c.typing)).hash(&mut h);
    question_first(app).hash(&mut h);
    // `@` 완성 낱말 (커서만 움직여도 후보가 바뀐다)
    at_word(&app.input, app.cursor).hash(&mut h);
    // 대기열 목록의 글이 바뀌어도 (같은 줄 수라도) 전체를 다시 쓴다
    app.steering.hash(&mut h);
    app.queued.iter().map(|(t, _)| t).for_each(|t| t.hash(&mut h));
    h.finish()
}

/*
 * 변경 전 정책: 화면은 대화 · 빈 줄 · 메트릭 · 입력창 · 상태 줄이었다. 대기열은 입력창 제목에 "대기열 N개" 로만 보였다.
 * 변경 후 정책: 반영 전 steer·대기열이 있으면 빈 줄과 메트릭 줄 사이에 그 목록 줄([`queue_rows`], 최대 3개 + "+N개 더")을 둔다.
 *   그만큼 대화 영역이 줄고, 대화 영역 높이가 바뀌면 전처럼 화면 전체를 다시 쓴다.
 * 변경 이유: 무엇이 대기 중인지 보이게.
 * 영향 범위: TUI 화면 나누기. 대기열이 비면 전과 같다.
 */
/* 메타 줄 높이는 너비에 맞춰 (변경, 2026-12-09)
 * 변경 전 정책: 메트릭 줄(입력창 위)과 상태 줄(입력창 아래)은 높이 1 로 고정해 한 줄만 그렸다. 폰처럼 좁은 화면에선 넘친 부분이 잘렸다.
 * 변경 후 정책: 두 줄 모두 `wrap_spans` 로 너비에 맞춰 나눈 줄 수만큼(각 최대 [`META_ROWS`]) 높이를 잡는다. 한 줄에 들어가면 전과 같다.
 * 변경 이유: 입력창은 줄바꿈되는데 위아래 메타 정보는 잘렸다 (사용자 2026-12-09, 모바일).
 * 영향 범위: TUI 화면 나누기. 넓은 화면은 그대로, 좁으면 대화 영역이 그만큼 준다. */
/// 화면 나누기: 대화 · 빈 줄(+ 대기열 목록) · 메트릭 · 입력창 · 상태 줄
fn layout(area: Rect, app: &App) -> [Rect; 5] {
    let width = area.width.max(10) as usize;
    let input_lines = wrap_chars(&app.input, width.saturating_sub(2 + SIDE * 2)).len().clamp(1, 8) as u16;
    let queue = queue_height(app.steering.len() + app.queued.len());
    let meter = metrics_lines(app, width).len().clamp(1, META_ROWS) as u16;
    let status = wrap_spans(status_line(app), width).len().clamp(1, META_ROWS) as u16;
    // 본문과 메트릭 줄 사이에 한 줄을 띄운다 (붙어 있으면 읽기 힘들다)
    Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(1 + queue),
        Constraint::Length(meter),
        Constraint::Length(input_lines + 2),
        Constraint::Length(status),
    ])
    .areas(area)
}

/// 메트릭·상태 줄이 좁은 화면에서 차지할 수 있는 최대 줄 수
const META_ROWS: usize = 4;

/// 메타 정보 한 줄을 너비에 맞게 여러 줄로. span 경계에서 끊고(줄 끝·줄 머리의 ` · ` 구분자와 공백은 버린다),
/// 한 span 이 한 줄보다 길면 글자 단위로 나눈다. 다 들어가면 그대로 한 줄.
fn wrap_spans(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    let width = width.max(SIDE + 4);
    if line.spans.iter().map(|s| s.content.width()).sum::<usize>() <= width {
        return vec![line];
    }
    let is_sep = |t: &str| t.trim().is_empty() || t.trim() == "·";
    // 새 줄 머리에 올 글: 앞 공백·구분자(`· `)를 버린다
    let head = |t: &str| t.trim_start().trim_start_matches('·').trim_start().to_string();
    let mut rows: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut used = 0;
    for sp in line.spans {
        let style = sp.style;
        let mut text = sp.content.into_owned();
        loop {
            let w = text.width();
            if used + w <= width {
                // 맨 앞 들여쓰기는 두고, 줄 머리의 구분자만 버린다
                if !(used == 0 && text.trim() == "·") {
                    used += w;
                    rows.last_mut().expect("row").push(Span::styled(text, style));
                }
                break;
            }
            // 줄을 넘는다: 구분자면 버리고, 아니면 새 줄에서 (앞 공백은 들여쓰기로 바꾼다)
            if is_sep(&text) {
                break;
            }
            if used > SIDE {
                rows.push(vec![Span::raw(" ".repeat(SIDE))]);
                used = SIDE;
                text = head(&text);
                continue;
            }
            // 새 줄에서도 넘치면 남은 칸만큼 자른다 (그 안에 공백이 있으면 마지막 공백에서)
            let mut cut = String::new();
            let mut cw = 0;
            let mut tail = String::new();
            let mut rest = text.chars();
            for c in rest.by_ref() {
                let x = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                if used + cw + x > width {
                    tail.push(c);
                    tail.extend(rest.by_ref());
                    break;
                }
                cw += x;
                cut.push(c);
            }
            if let Some(p) = cut.rfind(' ').filter(|p| *p > 0 && !tail.is_empty()) {
                tail = format!("{}{tail}", cut.split_off(p));
            }
            if cut.trim().is_empty() {
                break;
            }
            rows.last_mut().expect("row").push(Span::styled(cut, style));
            rows.push(vec![Span::raw(" ".repeat(SIDE))]);
            used = SIDE;
            text = head(&tail);
            if text.is_empty() {
                break;
            }
        }
    }
    rows.into_iter()
        .map(|mut r| {
            while r.last().is_some_and(|s| is_sep(&s.content)) {
                r.pop();
            }
            Line::from(r)
        })
        .filter(|l| l.spans.iter().any(|s| !s.content.trim().is_empty()))
        .collect()
}

/// 대기열 목록에 보일 줄 수 (앞 3개 + 더 있으면 한 줄)
const QUEUE_SHOWN: usize = 3;

fn queue_height(total: usize) -> u16 {
    (total.min(QUEUE_SHOWN) + usize::from(total > QUEUE_SHOWN)) as u16
}

/// 대기열 목록 줄: 반영 전 steer 먼저, 그다음 대기열. 앞 3개를 한 줄씩 폭에 맞게 자르고 더 있으면 "+N개 더"
fn queue_rows(steering: &[String], queued: &[(String, bool)], width: usize) -> Vec<String> {
    let lead = " ".repeat(SIDE);
    let items: Vec<(&str, &str)> = steering
        .iter()
        .map(|s| ("↳ steer · ", s.as_str()))
        .chain(queued.iter().map(|(s, _)| (t("⋯ 대기 · ", "⋯ queued · "), s.as_str())))
        .collect();
    let mut rows: Vec<String> = items
        .iter()
        .take(QUEUE_SHOWN)
        .map(|(mark, text)| {
            let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let room = width.saturating_sub(lead.width() + mark.width() + SIDE);
            format!("{lead}{mark}{}", clip_width(&one, room))
        })
        .collect();
    if items.len() > QUEUE_SHOWN {
        rows.push(format!("{lead}{}", tr!("+{}개 더", "+{} more", commas((items.len() - QUEUE_SHOWN) as u64))));
    }
    rows
}

/// 표시 폭 `width` 칸에 맞게 자른다 (넘치면 끝을 …로). 2칸 글자는 반으로 자르지 않는다
fn clip_width(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw + 1 > width {
            break;
        }
        out.push(c);
        w += cw;
    }
    if width > 0 {
        out.push('…');
    }
    out
}

/* 변경 전 정책: 휠 한 칸 3줄, PageUp/PageDown 은 화면 한 장(높이 − 2줄).
 * 변경 후 정책: 휠 한 칸 2줄, PageUp/PageDown 은 반 화면.
 * 변경 이유: 휠을 PageUp/PageDown 으로 바꿔 보내는 터미널에서 한 장씩 뛰어 스크롤이 어색했다 (사용자 지적).
 * 영향 범위: TUI 대화 영역 스크롤 폭. */
const WHEEL_LINES: isize = 2;

fn half_page(app: &App) -> isize {
    (app.view_height / 2).max(1) as isize
}

/*
 * 변경 전 정책: 휠 스크롤을 받으려고 마우스를 잡아서, 터미널의 드래그 글 선택이 되지 않았다 (Option·Shift+드래그만 됨).
 * 변경 후 정책: 대화 영역에서 끌면 xita cli 가 직접 고른 칸을 반전해 보여 주고, 놓으면 그 글을 클립보드(pbcopy)로 복사한다.
 *   선택은 대화 줄 번호로 들고 있어 휠로 움직여도 유지되고, 위·아래 끝으로 끌면 한 줄씩 따라 스크롤한다.
 *   클릭만 하거나 키를 누르면 표시를 거둔다. 터미널 자체 선택(Option·Shift+드래그)도 그대로 된다.
 * 변경 이유: 마우스 드래그로 내용을 고를 수 없었다 (사용자 지적).
 * 영향 범위: TUI 대화 영역의 왼쪽 버튼 마우스 이벤트. 입력창·상태 줄은 고르지 않는다.
 */
#[derive(Clone, Copy, PartialEq, Debug)]
struct Sel {
    /// (대화 줄 번호, 칸)
    anchor: (usize, u16),
    head: (usize, u16),
    dragging: bool,
}

impl Sel {
    /// 앞 · 뒤 순서로
    fn ordered(&self) -> ((usize, u16), (usize, u16)) {
        if self.anchor <= self.head { (self.anchor, self.head) } else { (self.head, self.anchor) }
    }
}

fn body_point(app: &App, col: u16, row: u16) -> (usize, u16) {
    let b = app.body_rect;
    let r = row.clamp(b.y, (b.y + b.height).saturating_sub(1)) - b.y;
    let c = col.clamp(b.x, (b.x + b.width).saturating_sub(1)) - b.x;
    (app.view_top + r as usize, c)
}

fn select_start(app: &mut App, col: u16, row: u16) {
    let b = app.body_rect;
    app.sel = (b.contains(Position::new(col, row))).then(|| {
        let p = body_point(app, col, row);
        Sel { anchor: p, head: p, dragging: true }
    });
}

fn select_drag(app: &mut App, col: u16, row: u16) {
    let Some(mut s) = app.sel.filter(|s| s.dragging) else { return };
    let b = app.body_rect;
    // 대화 영역 위·아래로 끌면 한 줄씩 따라 올리고 내린다
    if row < b.y {
        scroll_body(app, -1);
    } else if row >= b.y + b.height {
        scroll_body(app, 1);
    }
    app.view_top = app.scroll_top.unwrap_or(app.view_total.saturating_sub(app.view_height));
    s.head = body_point(app, col, row);
    app.sel = Some(s);
}

fn select_end(app: &mut App) {
    let Some(mut s) = app.sel.filter(|s| s.dragging) else { return };
    // 끌지 않고 누른 것은 클릭: 도구 결과면 접거나 편다
    if s.anchor == s.head {
        app.sel = None;
        toggle_fold(app, s.anchor.0);
        return;
    }
    s.dragging = false;
    app.sel = Some(s);
    app.copy_sel = true;
}

/// 표시 칸 `[from, to)` 에 걸친 글 (2칸 글자가 걸치면 넣는다)
fn cols_slice(text: &str, from: usize, to: usize) -> String {
    let mut out = String::new();
    let mut col = 0;
    for ch in text.chars() {
        let w = ch.width().unwrap_or(0);
        if col + w > from && col < to {
            out.push(ch);
        }
        col += w;
        if col >= to {
            break;
        }
    }
    out
}

/* 고른 범위의 글. 줄 끝 공백은 지운다
 * 변경 전 정책: 화면 줄의 글자를 그대로 모았다.
 * 변경 후 정책: svg 그림 자리표시(U+10EEEE + 결합 문자)는 빼고 모은다. 그림만 있는 줄은 통째로 뺀다.
 * 변경 이유: 그림 자리를 끌어 복사하면 읽을 수 없는 자리표시 글자가 클립보드에 들어간다 (svg 그림 추가 2026-12-08).
 * 영향 범위: TUI 드래그 복사. 그림이 없는 줄은 전과 같다. */
fn selected_text(lines: &[Line], s: &Sel) -> String {
    let ((l0, c0), (l1, c1)) = s.ordered();
    (l0..=l1.min(lines.len().saturating_sub(1)))
        .filter_map(|i| {
            let text: String = lines[i].spans.iter().map(|sp| sp.content.as_ref()).collect();
            let from = if i == l0 { c0 as usize } else { 0 };
            let to = if i == l1 { c1 as usize + 1 } else { usize::MAX };
            let picked = cols_slice(&text, from, to);
            match crate::graphics::strip_placeholders(&picked) {
                Some(rest) if rest.trim().is_empty() => None,
                Some(rest) => Some(rest.trim_end().to_string()),
                None => Some(picked.trim_end().to_string()),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/* 고른 글 복사 (변경 2026-11-15)
 * 변경 전 정책: 이 기계 클립보드(macOS `pbcopy`, 리눅스 `wl-copy`·`xclip`·`xsel`)에만 넣고, 그게 되면 "N자 복사함", 아니면 "복사하지 못함".
 * 변경 후 정책: 이 기계 클립보드에 넣고 OSC 52 도 터미널로 보낸다 (clip::osc52). 이 기계에 들어갔으면 "N자 복사함",
 *   이 기계는 못 넣었지만 OSC 52 를 보냈으면(SSH 등) "N자를 터미널 클립보드로 보냄", 둘 다 아니면 "복사하지 못함".
 * 변경 이유: SSH 로 접속한 머신의 xita 에서 고른 글도 보고 있는 기기 클립보드에 들어오게 (소유자 2026-11-15).
 * 영향 범위: TUI 대화 영역 드래그 복사의 결과와 안내 문구.
 */
fn copy_selection(text: &str) -> String {
    if text.is_empty() {
        return t("복사하지 못함", "could not copy").to_string();
    }
    let (n, local, remote) = put_clipboard(text);
    copy_message(n, local, remote)
}

/// 글을 클립보드에 넣는다: 이 기계(pbcopy 등)와 터미널(OSC 52)에. (글자 수, 이 기계에 넣었나, 터미널로 보냈나)
fn put_clipboard(text: &str) -> (usize, bool, bool) {
    let local = crate::clip::copy_text(text);
    let remote = crate::clip::osc52(text).map(|seq| write_raw(&seq)).is_some();
    (text.chars().count(), local, remote)
}

/// 질문 카드의 글([`question_text`])을 클립보드에 넣고 결과 안내 (입력창 제목에 잠깐 보인다)
fn copy_question(asks: &[Ask]) -> String {
    let (n, local, remote) = put_clipboard(&question_text(asks));
    question_copy_message(n, local, remote)
}

/// 질문 복사 결과 안내: 복사한 대상이 질문이라는 것만 [`copy_message`] 와 다르다
fn question_copy_message(n: usize, local: bool, remote: bool) -> String {
    match (local, remote) {
        (true, _) => tr!("질문 {n}자 복사함", "question · copied {n} chars"),
        (false, true) => {
            tr!("질문 {n}자를 터미널 클립보드로 보냄", "question · sent {n} chars to the terminal clipboard")
        }
        (false, false) => t("질문을 복사하지 못함", "could not copy the question").to_string(),
    }
}

fn copy_message(n: usize, local: bool, remote: bool) -> String {
    match (local, remote) {
        (true, _) => tr!("{n}자 복사함", "copied {n} chars"),
        (false, true) => tr!("{n}자를 터미널 클립보드로 보냄", "sent {n} chars to the terminal clipboard"),
        (false, false) => t("복사하지 못함", "could not copy").to_string(),
    }
}

/// 대화 영역을 `delta` 줄 움직인다 (음수 = 위로). 맨 아래에 닿으면 다시 새 출력을 따라간다
fn scroll_body(app: &mut App, delta: isize) {
    let max_top = app.view_total.saturating_sub(app.view_height);
    let cur = app.scroll_top.unwrap_or(max_top) as isize;
    let next = (cur + delta).clamp(0, max_top as isize) as usize;
    app.scroll_top = (next < max_top).then_some(next);
}

/// `date +%z` 한 번으로 UTC 차이를 얻는다 (새 의존성 없이 현지 시각 표시)
fn utc_offset() -> i64 {
    let out = std::process::Command::new("date").arg("+%z").output().ok();
    let s = out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let (sign, digits) = match s.split_at_checked(1) {
        Some(("-", d)) => (-1, d),
        Some(("+", d)) => (1, d),
        _ => return 0,
    };
    let num = |r: std::ops::Range<usize>| digits.get(r).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
    sign * (num(0..2) * 3600 + num(2..4) * 60)
}

fn clock(offset: i64) -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let day = (secs + offset).rem_euclid(86_400);
    format!("{:02}:{:02}", day / 3600, day % 3600 / 60)
}

/// 지금 시각(epoch ms) — 라이브 턴의 시작·끝을 적는다
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0))
}

/// 현지 UTC 차이(초)를 한 번만 잰다 (화면 그리기마다 `date` 를 띄우지 않게)
fn local_offset() -> i64 {
    static OFFSET: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *OFFSET.get_or_init(utc_offset)
}

/// 일 수(1970-01-01 부터)를 그레고리력 연·월·일로 (Howard Hinnant civil_from_days)
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/* 메시지·턴 시각 포맷 (변경)
 * 변경 전 정책: 오늘 HH:mm · 어제 '어제 HH:mm' · 그 밖 'MM-DD HH:mm' 의 상대 표기였다.
 * 변경 후 정책: 늘 풀포맷 'YYYY-MM-DD HH:mm'. 웹·데스크탑·CLI 같은 규칙.
 * 변경 이유: 터미널 세션은 계속 떠 있고 스크롤 버퍼는 다시 그리지 않아, 날이 바뀌면 상대 표기가 틀려진다 (소유자 지시).
 * 영향 범위: 사용자 카드의 턴 시각 메타 줄. */
fn when_at(ms: u64, now: u64) -> String {
    when_at_off(ms, now, local_offset())
}

/// when_at 의 순수 부분 (offset 주입) — 테스트가 현지 시계와 무관하게 검증한다
fn when_at_off(ms: u64, _now: u64, off: i64) -> String {
    let local = (ms / 1000) as i64 + off;
    let hm = format!("{:02}:{:02}", local.rem_euclid(86_400) / 3600, local.rem_euclid(86_400) % 3600 / 60);
    let (y, m, d) = civil_from_days(local.div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02} {hm}")
}

/// 터미널에 켜 달라고 하는 키보드 확장 (모호한 키 구분만)
const KEYBOARD_FLAGS: KeyboardEnhancementFlags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;

/// 연달아 이만큼 실패하면 (약 5초) 터미널이 사라진 것으로 보고 끝낸다
const MAX_IO_FAILS: u32 = 50;
/// 같은 패닉이 프레임마다 되풀이되면 화면을 정리하고 끝낸다 (계속 깨진 화면을 보이지 않게)
const MAX_PANICS: u32 = 20;

/*
 * 변경 전 정책: 그리기가 한 번 실패하거나(쓰기·크기 오류) 화면·입력 처리 중 패닉하면 xita 가 그대로 꺼졌다.
 *   키 읽기 스레드는 오류가 한 번 나면 조용히 멈춰 키가 안 먹었다.
 * 변경 후 정책: 한 프레임 단위로 패닉과 오류를 잡는다. 패닉은 기록하고 "내부 오류가 났지만 계속한다" 를 띄운 뒤
 *   화면 전체를 다시 그린다. 쓰기 오류는 0.1초 쉬고 다시 그린다. 연달아 50번(오류) 또는 20번(패닉) 실패할 때만
 *   화면을 정리하고 끝낸다. 키 읽기는 오류가 나도 쉬었다가 계속 읽는다.
 * 변경 이유: 어떤 이유로도 터미널(페인)이 죽거나 깨지지 않게 (사용자 요청).
 * 영향 범위: TUI 이벤트 루프 전체. 정상 동작은 그대로다.
 */
async fn event_loop(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    runner: Arc<Backend>,
) -> Result<(), xita_harness::Error> {
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<UiMsg>();
    let (key_tx, mut key_rx) = mpsc::unbounded_channel::<Event>();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_reader = stop.clone();
    std::thread::spawn(move || {
        // 읽기 오류가 나도 그만두지 않는다 (그만두면 키가 안 먹는 화면만 남는다). 오류 뒤에는 잠깐 쉬어 헛돌지 않게 한다
        while !stop_reader.load(Ordering::Relaxed) {
            match event::poll(Duration::from_millis(100)) {
                Ok(false) => {}
                Ok(true) => match event::read() {
                    Ok(ev) => {
                        if key_tx.send(ev).is_err() {
                            break;
                        }
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                },
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    });
    let mut tick = tokio::time::interval(Duration::from_millis(120));
    // 시각이 멈춰 보이지 않게 쉬는 중에도 가끔 다시 그린다
    let mut idle = tokio::time::interval(Duration::from_secs(1));

    if let Some(text) = app.first.take() {
        app.set_input(&text);
        submit(app, &runner, &ui_tx);
    }
    // 화면이 떠 있는 동안 세션을 지켜본다: 열 때·/reload 뒤·데몬 재시작 뒤·다른 화면이 턴을 시작할 때, 쉬는 중이면 그 턴에 붙는다
    {
        let (w, tx) = (runner.clone(), ui_tx.clone());
        tokio::spawn(async move {
            w.watch_turns(move |input, started| {
                let _ = tx.send(UiMsg::Running(input, started));
            })
            .await;
        });
    }
    let (mut io_fails, mut panics) = (0u32, 0u32);
    loop {
        let step = std::panic::AssertUnwindSafe(async {
            clear_if_needed(terminal, app)?;
            redraw(terminal, app)?;
            set_tab_title(app);
            tokio::select! {
                Some(ev) = key_rx.recv() => on_terminal_event(app, ev, &runner, &ui_tx),
                Some(msg) = ui_rx.recv() => on_ui_msg(app, msg, &runner, &ui_tx).await,
                _ = tick.tick(), if app.busy.is_some() || app.flash.is_some() => {
                    app.spinner = app.spinner.wrapping_add(1);
                    if app.flash.as_ref().is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(4)) {
                        app.flash = None;
                    }
                }
                _ = idle.tick() => {}
            }
            /*
             * 이벤트를 전부 소비한 뒤 한 번만 그린다 (새)
             * 변경 전 정책: 이벤트(UI·키) 하나를 받을 때마다 루프를 돌아 매번 화면을 그렸다. 추론 스트리밍 조각이
             *   초당 수천 개로 몰리면 redraw 도 초당 수천 번으로 늘어(2026-11-09 실측: BSU/ESU 초당 약 4,500회,
             *   초당 650KB) 터미널이 따라가지 못해 밀렸다.
             * 변경 후 정책: select 로 깨어난 뒤 큐에 쌓여 있는 나머지 이벤트를 논블로킹으로 전부 소비하고 나서
             *   루프 처음으로 돌아가 마지막 상태로 딱 한 번 그린다. 그리기 횟수는 이벤트 수가 아니라
             *   "이벤트 소비 + 그리기에 걸리는 시간"으로 자연히 정해진다 — 시간 상한(스로틀)은 두지 않는다.
             * 변경 이유: 이벤트마다 다시 그리는 구조 자체가 원인. 스로틀은 증상 억제일 뿐이라는 소유자 지적 (2026-11-10).
             * 영향 범위: TUI 이벤트 루프의 그리기 빈도만. 이벤트 순서·처리 내용은 그대로 (키·UI 이벤트가 drain 중에도 다 반영된다).
             */
            loop {
                if let Ok(msg) = ui_rx.try_recv() {
                    on_ui_msg(app, msg, &runner, &ui_tx).await;
                    continue;
                }
                if let Ok(ev) = key_rx.try_recv() {
                    on_terminal_event(app, ev, &runner, &ui_tx);
                    continue;
                }
                break;
            }
            Ok::<(), std::io::Error>(())
        })
        .catch_unwind()
        .await;
        match step {
            Ok(Ok(())) => (io_fails, panics) = (0, 0),
            // 쓰기·크기 읽기 오류는 잠깐 기다렸다 다시 그린다. 계속 실패할 때만(터미널이 사라짐) 끝낸다
            Ok(Err(e)) => {
                io_fails += 1;
                if io_fails >= MAX_IO_FAILS {
                    return Err(e.into());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            // 화면·입력 처리 중 패닉: 기록은 패닉 훅이 남겼다. 그리다 멈춘 화면을 풀고 다음 프레임에 전부 다시 그린다
            Err(p) => {
                panics += 1;
                let msg = xita_loop::panic_text(p.as_ref());
                if panics >= MAX_PANICS {
                    return Err(format!("xita bug: {msg}").into());
                }
                use ratatui::crossterm::terminal::EndSynchronizedUpdate;
                execute!(std::io::stdout(), EndSynchronizedUpdate).ok();
                app.last_view = (usize::MAX, 0, 0, 0, 0);
                app.flash = Some((
                    t(
                        "내부 오류가 났지만 계속한다 · ~/.xita/logs/xita-cli.log",
                        "internal error, carrying on · ~/.xita/logs/xita-cli.log",
                    )
                    .to_string(),
                    Instant::now(),
                ));
            }
        }
        if app.exit {
            break;
        }
    }
    stop.store(true, Ordering::Relaxed);
    Ok(())
}

fn on_terminal_event(app: &mut App, ev: Event, runner: &Arc<Backend>, tx: &mpsc::UnboundedSender<UiMsg>) {
    match ev {
        Event::Mouse(m) => {
            match m.kind {
                MouseEventKind::ScrollUp => {
                    if !scroll_fold(app, m.column, m.row, -WHEEL_LINES) {
                        scroll_body(app, -WHEEL_LINES)
                    }
                }
                MouseEventKind::ScrollDown => {
                    if !scroll_fold(app, m.column, m.row, WHEEL_LINES) {
                        scroll_body(app, WHEEL_LINES)
                    }
                }
                MouseEventKind::Down(MouseButton::Left)
                    if app.jump_rect.is_some_and(|r| r.contains(Position::new(m.column, m.row))) =>
                {
                    app.scroll_top = None;
                    app.sel = None;
                }
                MouseEventKind::Down(MouseButton::Left) => select_start(app, m.column, m.row),
                MouseEventKind::Drag(MouseButton::Left) => select_drag(app, m.column, m.row),
                MouseEventKind::Up(MouseButton::Left) => select_end(app),
                _ => {}
            }
            return;
        }
        // 키를 누르면 고른 글 표시를 거둔다
        Event::Key(k) if k.kind == KeyEventKind::Press && app.sel.is_some_and(|s| !s.dragging) => {
            app.sel = None;
        }
        Event::FocusGained => {
            app.focused = true;
            // 자리를 비운 사이 외관(라이트/다크)이 바뀌었으면 Mermaid 그림을 새 색으로 다시 그린다
            if crate::graphics::refresh_appearance() {
                for e in &mut app.entries {
                    e.cache = None;
                    for c in &mut e.children {
                        c.cache = None;
                    }
                }
            }
            return;
        }
        Event::FocusLost => {
            app.focused = false;
            return;
        }
        _ => {}
    }
    if question_first(app) {
        on_question_event(app, ev, runner, tx);
        return;
    }
    if !app.approvals.is_empty() {
        on_approval_event(app, ev, runner);
        return;
    }
    if app.prompt.is_some() {
        on_prompt_event(app, ev, runner, tx);
        return;
    }
    if app.picker.is_some() {
        on_picker_event(app, ev, runner, tx);
        return;
    }
    let before = app.input.clone();
    if let Event::Key(k) = &ev
        && k.kind == KeyEventKind::Press
        && on_popup_key(app, *k, runner, tx)
    {
        return;
    }
    on_edit_event(app, ev, runner, tx);
    if app.input != before {
        app.pick = 0;
    }
}

/*
 * 변경 전 정책: 도구는 묻지 않고 실행돼 화면이 끼어들 일이 없었다.
 * 변경 후 정책: ask 모드에서 승인 요청이 오면 입력창 위에 띄우고 y(허용)·a(이 세션 동안 같은 종류 허용)·n/Esc(거절)를 받는다.
 *   여러 개가 오면 차례로 띄운다. 떠 있는 동안 다른 키는 받지 않는다 (Ctrl+C 는 거절 + 턴 멈춤).
 * 변경 이유: 수정·명령 전 확인 (사용자 요청 — 빠진 기본기).
 * 영향 범위: ask 모드의 TUI. auto·plan 은 묻지 않는다.
 */
/* 승인 목록 (변경)
 * 변경 전 정책: 승인 창은 글자키(y 허용·a 이 세션 동안·r 항상·n/Esc 거절)만 받았고, 무엇을 고를 수 있는지 한 줄 안내로만 보였다.
 * 변경 후 정책: 고정 번호 목록으로 보인다 — 1 예, 이번만 · 2 예, 이 세션 동안 같은 종류는 묻지 않기 · 3 예, 앞으로 항상 묻지 않기 ·
 *   4 아니요 · 5 아니요, 다르게 하라고 말하기. ↑↓(k/j)로 고르고 ↩ 로 확정, 숫자 1–5 는 바로 확정, y/a/r/n 도 그대로 받는다.
 *   Esc 는 4(거절), Ctrl+C 는 거절 + 턴 멈춤. 심각한 작업(요약이 "⚠ 다시 확인" 으로 시작)은 3번을 숨기고 3·r 키를 무시한다
 *   (심각한 작업의 지속 허용은 원래 세션 안에서만이라 그 뜻을 그대로 보인다). 5번은 상자 안에 한 줄 입력칸을 열어 ↩ 로
 *   거절 + 메모를 보내고(빈 칸이면 그냥 거절), Esc 로 목록에 돌아간다. 답한 뒤 대화에 고른 항목(5번이면 메모 앞부분)을 한 줄 남긴다.
 * 변경 이유: 선택지를 바로 보이고, 거절하면서 다르게 하라고 말하게 (2026-11-13).
 * 영향 범위: TUI 의 승인 요청 (ask 모드, 심각한 작업 재확인). 여러 개면 맨 앞부터 차례로.
 */
/// 승인 목록의 선택지 (번호, 한국어, 영어). 번호는 고정이다
const APPROVAL_CHOICES: [(u8, &str, &str); 5] = [
    (1, "예, 이번만", "Yes, just this once"),
    (2, "예, 이 세션 동안 같은 종류는 묻지 않기", "Yes, and don't ask again for this kind in this session"),
    (3, "예, 앞으로 항상 묻지 않기", "Yes, and don't ask again for this kind"),
    (4, "아니요", "No"),
    (5, "아니요, 다르게 하라고 말하기", "No, and tell xita what to do instead"),
];

/// 이 요청에 보일 번호 (심각한 작업은 3번을 숨긴다)
fn approval_choices(summary: &str) -> Vec<u8> {
    let severe = summary.starts_with("⚠ 다시 확인");
    APPROVAL_CHOICES.iter().map(|c| c.0).filter(|n| !(severe && *n == 3)).collect()
}

/// 다시 묻는 요청인가 (심각한 작업, 처음 보는 주소) — 경고색과 이유 줄로 그린다
fn approval_warns(summary: &str) -> bool {
    summary.starts_with("⚠ 다시 확인") || summary.starts_with("⚠ 처음 보는 주소")
}

/// 맨 앞 요청에서 처음 고를 번호. 처음 보는 주소는 한 번 허용하면 다시 묻지 않게 3번(앞으로 항상)부터
fn first_pick(app: &App) -> u8 {
    if app.approvals.front().is_some_and(|a| a.summary.starts_with("⚠ 처음 보는 주소")) { 3 } else { 1 }
}

/* 승인 범위 표시 (새)
 * 변경 전 정책: 2·3번은 "같은 종류" 라고만 적혀, 실제로 무엇을 더 묻지 않게 되는지 보이지 않았다.
 * 변경 후 정책: 승인 요청에 범위(`scope`, 예: "`cargo` 로 시작하는 명령"·"파일 수정 전부"·"`xita_deploy` 도구", 심각한 작업은
 *   그 종류)가 있으면 2·3번 글자 뒤에 " · {범위}" 를 붙인다. 백틱으로 감싼 부분은 백틱을 빼고 강조색으로 그린다.
 *   범위가 없으면 전과 같다. 심각한 작업의 3번 숨김은 그대로다.
 * 변경 이유: 무엇을 허용하는지 보고 고르게 (2026-11-14).
 * 영향 범위: TUI 승인 창의 2·3번 글자. 고른 뒤 보내는 결정·대화에 남기는 줄은 그대로.
 */
/// 승인 목록 한 줄의 글자 (번호 제외). 2·3번은 범위가 있으면 " · {범위}" 를 붙인다
fn approval_choice_text(n: u8, scope: Option<&str>) -> String {
    let Some((_, ko, en)) = APPROVAL_CHOICES.iter().find(|c| c.0 == n) else { return String::new() };
    let base = t(ko, en);
    match scope.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) if n == 2 || n == 3 => format!("{base} · {}", one_line(s)),
        _ => base.to_string(),
    }
}

/// 백틱으로 감싼 부분은 백틱을 빼고 `code` 색으로, 나머지는 `base` 로 나눈다
fn code_spans(text: &str, base: Style, code: Style) -> Vec<Span<'static>> {
    text.split('`')
        .enumerate()
        .filter(|(_, part)| !part.is_empty())
        .map(|(i, part)| Span::styled(part.to_string(), if i % 2 == 1 { code } else { base }))
        .collect()
}

/// 한 줄로: 공백·줄바꿈을 한 칸으로 모으고 제어 문자를 뺀다 (선택지·칩·범위 글자)
fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).collect()
}

fn on_approval_event(app: &mut App, ev: Event, runner: &Arc<Backend>) {
    if app.approval_note.is_some() {
        on_approval_note(app, ev, runner);
        return;
    }
    let Event::Key(k) = ev else { return };
    if k.kind != KeyEventKind::Press {
        return;
    }
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let choices = app.approvals.front().map(|a| approval_choices(&a.summary)).unwrap_or_default();
    let at = choices.iter().position(|n| *n == app.approval_pick).unwrap_or(0);
    let n = choices.len().max(1);
    let pick = match k.code {
        KeyCode::Char('c') if ctrl => {
            if let Some((Some(c), ..)) = &app.busy {
                c.cancel();
            }
            4
        }
        _ if ctrl => return,
        KeyCode::Up | KeyCode::Char('k') => {
            app.approval_pick = choices.get((at + n - 1) % n).copied().unwrap_or(1);
            return;
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.approval_pick = choices.get((at + 1) % n).copied().unwrap_or(1);
            return;
        }
        KeyCode::Enter => choices.get(at).copied().unwrap_or(1),
        KeyCode::Char(c @ '1'..='5') => c as u8 - b'0',
        KeyCode::Char('y') => 1,
        KeyCode::Char('a') => 2,
        KeyCode::Char('r') => 3,
        KeyCode::Char('n') | KeyCode::Esc => 4,
        _ => return,
    };
    // 숨긴 번호(심각한 작업의 3번)는 받지 않는다
    if !choices.contains(&pick) {
        return;
    }
    if pick == 5 {
        app.approval_pick = 5;
        app.approval_note = Some((Vec::new(), 0));
        return;
    }
    answer_approval(app, runner, pick, None);
}

/// 5번의 메모 입력칸: 글자·붙여넣기는 한 줄로, ↩ 보내기, Esc 목록으로, Ctrl+C 거절 + 턴 멈춤
fn on_approval_note(app: &mut App, ev: Event, runner: &Arc<Backend>) {
    if let Event::Key(k) = &ev
        && k.kind == KeyEventKind::Press
    {
        match k.code {
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some((Some(c), ..)) = &app.busy {
                    c.cancel();
                }
                answer_approval(app, runner, 4, None);
                return;
            }
            KeyCode::Esc => {
                app.approval_note = None;
                return;
            }
            KeyCode::Enter => {
                let note: String = app.approval_note.take().map(|(t, _)| t.into_iter().collect()).unwrap_or_default();
                let note = note.trim().to_string();
                // 빈 칸에서 ↩ 는 그냥 거절
                if note.is_empty() {
                    answer_approval(app, runner, 4, None);
                } else {
                    answer_approval(app, runner, 5, Some(note));
                }
                return;
            }
            _ => {}
        }
    }
    let Some((text, cur)) = app.approval_note.as_mut() else { return };
    edit_line(text, cur, ev);
}

/// 한 줄 입력칸 편집: 글자·붙여넣기(한 줄로)·지우기·커서 이동 (↩·Esc·Ctrl+C 는 부르는 쪽이 먼저 받는다)
fn edit_line(text: &mut Vec<char>, cur: &mut usize, ev: Event) {
    match ev {
        Event::Paste(s) => {
            for c in s.chars().map(|c| if c.is_whitespace() { ' ' } else { c }).filter(|c| !c.is_control()) {
                text.insert(*cur, c);
                *cur += 1;
            }
        }
        Event::Key(k) if k.kind == KeyEventKind::Press => {
            let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
            match k.code {
                KeyCode::Char('u') if ctrl => {
                    text.drain(..*cur);
                    *cur = 0;
                }
                KeyCode::Char('a') if ctrl => *cur = 0,
                KeyCode::Char('e') if ctrl => *cur = text.len(),
                KeyCode::Char(c) if !ctrl => {
                    text.insert(*cur, c);
                    *cur += 1;
                }
                KeyCode::Backspace if *cur > 0 => {
                    *cur -= 1;
                    text.remove(*cur);
                }
                KeyCode::Delete if *cur < text.len() => {
                    text.remove(*cur);
                }
                KeyCode::Left => *cur = cur.saturating_sub(1),
                KeyCode::Right => *cur = (*cur + 1).min(text.len()),
                KeyCode::Home => *cur = 0,
                KeyCode::End => *cur = text.len(),
                _ => {}
            }
        }
        _ => {}
    }
}

/// 맨 앞 승인 요청에 답하고 대화에 고른 것을 한 줄 남긴다 (`pick` = 목록 번호, 5번은 메모와 함께 거절)
fn answer_approval(app: &mut App, runner: &Arc<Backend>, pick: u8, note: Option<String>) {
    use xita_harness::permissions::Decision;
    app.approval_note = None;
    let Some(PendingApproval { id, name, .. }) = app.approvals.pop_front() else { return };
    app.approval_pick = first_pick(app);
    let (decision, mark) = match (pick, &note) {
        (1, _) => (Decision::Allow, t("허용 (이번만)", "allowed (this once)").to_string()),
        (2, _) => (Decision::Always, t("이 세션 동안 같은 종류 허용", "allowed this kind for the session").to_string()),
        (3, _) => (
            Decision::Remember,
            t("앞으로 항상 허용 (/permissions 로 해제)", "always allowed (undo with /permissions)").to_string(),
        ),
        (_, Some(n)) => {
            let one: String = n.chars().take(60).collect();
            let one = if n.chars().count() > 60 { format!("{one}…") } else { one };
            (Decision::Deny, tr!("거절 · 다르게: {one}", "declined · instead: {one}"))
        }
        (_, None) => (Decision::Deny, t("거절", "declined").to_string()),
    };
    app.push(Kind::Notice, format!("? {name} · {mark}"));
    let runner = runner.clone();
    tokio::spawn(async move { runner.approve(&id, decision, note.as_deref()).await });
}

/// 승인 요청 창: 도구·요약(심각한 작업은 경고색)·번호 목록·키 안내 (5번을 고르면 메모 입력칸)
fn draw_approval(f: &mut ratatui::Frame, app: &App, over: Rect) {
    let Some(PendingApproval { name, summary, scope, .. }) = app.approvals.front() else { return };
    let severe = approval_warns(summary);
    let choices = approval_choices(summary);
    let note = app.approval_note.as_ref();
    // 테두리·제목·목록·(입력칸)·안내는 늘 보이게 하고, 요약은 남는 자리만큼 (최대 8줄)
    let fixed = 3 + choices.len() + usize::from(note.is_some());
    let room = (over.height as usize).saturating_sub(fixed).min(8);
    let body: Vec<&str> = summary.lines().take(room).collect();
    let h = ((fixed + body.len()) as u16).min(over.height);
    if h < 3 {
        return;
    }
    let area = Rect { y: over.y + over.height - h, height: h, ..over };
    let dim = Style::default().fg(th().muted);
    let accent = Style::default().fg(th().accent);
    let edge = if severe { th().orange } else { th().yellow };
    let title = tr!(" {name} 실행을 허용할까요?", " Allow {name} to run?");
    let mut head = vec![Span::styled(title.clone(), Style::default().fg(edge).add_modifier(Modifier::BOLD))];
    push_waiting(&mut head, app, area.width as usize, title.width());
    let mut lines = vec![Line::from(head)];
    lines.extend(body.iter().enumerate().map(|(i, l)| {
        let style = match (severe, i) {
            (true, 0) => Style::default().fg(th().orange).add_modifier(Modifier::BOLD),
            (true, _) if ["왜:", "감지:"].iter().any(|p| l.starts_with(p)) => Style::default().fg(th().yellow),
            _ => Style::default(),
        };
        Line::styled(format!("   {l}"), style)
    }));
    // 메모 입력칸: 커서가 보이게 앞을 잘라 낸 한 줄
    let note_w = (area.width as usize).saturating_sub(10).max(1);
    let (shown, cursor_x) = match note {
        Some((text, cur)) => line_view(text, *cur, note_w),
        None => (String::new(), 0),
    };
    for (n, ..) in APPROVAL_CHOICES.iter().filter(|c| choices.contains(&c.0)) {
        let on = *n == app.approval_pick;
        let style = if on {
            Style::default().fg(th().sel_fg).bg(th().accent).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        // 범위의 백틱 부분은 강조색 (고른 줄은 고른 색 그대로)
        let code = if on { style } else { accent };
        let mut row = vec![Span::styled(if on { " › " } else { "   " }, accent)];
        row.extend(code_spans(&format!("{n}. {}", approval_choice_text(*n, scope.as_deref())), style, code));
        lines.push(Line::from(row));
        if *n == 5 && note.is_some() {
            lines.push(Line::from(vec![Span::styled("      › ", accent), Span::raw(shown.clone())]));
        }
    }
    lines.push(Line::styled(
        if note.is_some() {
            t(
                "  어떻게 다르게 할지 적어 주세요 (↩ 보내기 · Esc 뒤로)",
                "  Tell xita what to do instead (↩ send · Esc back)",
            )
        } else if severe {
            t(
                "  ↑↓ 고르기 · ↩ 확정 · 1·2·4·5 바로 · Esc 거절",
                "  ↑↓ choose · ↩ confirm · 1·2·4·5 direct · Esc decline",
            )
        } else {
            t("  ↑↓ 고르기 · ↩ 확정 · 1–5 바로 · Esc 거절", "  ↑↓ choose · ↩ confirm · 1–5 direct · Esc decline")
        },
        dim,
    ));
    let block = Block::default().borders(Borders::TOP).border_style(Style::default().fg(edge));
    clear(f, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
    // 한글 조합(IME)이 입력칸 자리에 뜨게 커서를 둔다
    if note.is_some() {
        let row = area.y + 2 + (body.len() + choices.len()) as u16;
        let x = area.x + 8 + cursor_x.min(note_w) as u16;
        if row < area.y + area.height && x < area.x + area.width {
            f.set_cursor_position(Position::new(x, row));
        }
    }
}

/// 머리 줄 오른쪽에 뒤에서 기다리는 승인·질문 수 "(+N 대기)" 를 붙인다
fn push_waiting(head: &mut Vec<Span<'static>>, app: &App, width: usize, used: usize) {
    let others = (app.approvals.len() + app.questions.len()).saturating_sub(1);
    if others == 0 {
        return;
    }
    let more = tr!("(+{} 대기)", "(+{} waiting)", others);
    let gap = width.saturating_sub(used + more.width() + 1).max(2);
    head.push(Span::raw(" ".repeat(gap)));
    head.push(Span::styled(more, Style::default().fg(th().muted)));
}

/// 한 줄 입력칸에 보일 글: 커서가 폭 안에 들게 앞을 잘라 낸 글과 커서 앞 표시 폭 (char·표시 폭 기준)
fn line_view(text: &[char], cur: usize, width: usize) -> (String, usize) {
    let cur = cur.min(text.len());
    let mut from = 0;
    while from < cur && text[from..cur].iter().map(|c| c.width().unwrap_or(0)).sum::<usize>() >= width {
        from += 1;
    }
    let before: usize = text[from..cur].iter().map(|c| c.width().unwrap_or(0)).sum();
    (text[from..].iter().collect(), before)
}

/* 질문 카드 (새)
 * 변경 전 정책: 에이전트가 소유자에게 물을 화면이 없어, 답 대신 추측하거나 답 글에 질문을 적고 턴을 끝냈다.
 * 변경 후 정책: `ask_user` 도구 호출(`tool/call`)이 오면 그 인자(질문 1–4개, 선택지 2–4개)를 읽어 승인 창과 같은 자리·모양의
 *   질문 카드를 입력창 위에 띄운다 (못 읽는 인자면 띄우지 않는다). 머리 "질문 i/n" + 주제 칩, 질문 글, 선택지 1..k(설명은 옅게),
 *   k+1 "직접 입력"(한 줄 입력칸, ↩ 로 그 질문의 답). ↑↓ 고르기 · ↩ 확정 · 숫자 바로 · ← 이전 질문 · Esc 답하지 않기(닫기) ·
 *   Ctrl+C 닫기 + 턴 멈춤. 여러 개 고르기는 숫자·Space 로 켜고 끄고 ↩ 로 확정(하나도 없으면 확정 안 함). 마지막 질문을 확정하면
 *   답을 보내고 대화에 "? 질문 · 답 / 답"(60자)을, 닫으면 "? 질문 · 답하지 않음"을, 이미 끝난 질문이면 반영되지 않았다고 남긴다.
 *   같은 id 의 도구 결과가 오거나 턴이 끝나면 닫는다. 승인 요청과 함께 기다리면 먼저 온 것부터 띄운다.
 *   터미널이 뒤에 있으면 승인 대기와 같은 알림(벨·macOS 알림)으로 "질문에 답을 기다립니다" 를 보낸다.
 * 변경 이유: 대화형 질문 카드 지원 (2026-11-14).
 * 영향 범위: TUI 의 `ask_user` 호출 표시·키 입력·알림. 도구 묶음 줄과 승인 창 동작은 그대로 (승인 창의 대기 수에 질문도 센다).
 */
/// 질문과 승인이 함께 기다리면 먼저 온 것을 띄운다. 질문 카드를 띄울 차례면 true
fn question_first(app: &App) -> bool {
    match (app.questions.front(), app.approvals.front()) {
        (Some(q), Some(a)) => q.seq < a.seq,
        (q, _) => q.is_some(),
    }
}

/// 질문 칩 최대 글자 (넘으면 … 로 줄인다)
const HEADER_MAX: usize = 16;
/// 대화에 남기는 답 줄의 최대 글자
const ANSWER_LINE_MAX: usize = 60;

/// `ask_user` 인자를 읽는다. 하네스 도구와 같은 규칙(질문 1–4개, 질문이 비지 않음, 선택지 2–4개, label 이 비지 않고
/// 겹치지 않음)에 맞지 않으면 None — 카드를 띄우지 않는다 (도구도 오류로 바로 돌아온다)
fn parse_ask(arguments: &str) -> Option<Vec<Ask>> {
    #[derive(serde::Deserialize)]
    struct Args {
        questions: Vec<Q>,
    }
    #[derive(serde::Deserialize)]
    struct Q {
        question: String,
        #[serde(default)]
        header: Option<String>,
        options: Vec<O>,
        #[serde(default)]
        multi_select: bool,
    }
    #[derive(serde::Deserialize)]
    struct O {
        label: String,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        recommended: bool,
    }
    let a: Args = serde_json::from_str(arguments).ok()?;
    if !(1..=4).contains(&a.questions.len()) {
        return None;
    }
    a.questions
        .into_iter()
        .map(|q| {
            let mut seen = std::collections::HashSet::new();
            let ok = !q.question.trim().is_empty()
                && (2..=4).contains(&q.options.len())
                && q.options.iter().all(|o| !o.label.trim().is_empty() && seen.insert(o.label.trim().to_string()));
            if !ok {
                return None;
            }
            let question = q.question.trim().lines().map(one_line).collect::<Vec<_>>().join("\n");
            let header = q.header.as_deref().map(one_line).filter(|h| !h.is_empty()).map(|h| {
                if h.chars().count() > HEADER_MAX {
                    format!("{}…", h.chars().take(HEADER_MAX).collect::<String>())
                } else {
                    h
                }
            });
            let rec = q.options.iter().position(|o| o.recommended).unwrap_or(0);
            let options = q
                .options
                .into_iter()
                .map(|o| (o.label.trim().to_string(), o.description.as_deref().map(one_line).filter(|d| !d.is_empty())))
                .collect();
            Some(Ask { question, header, options, rec, multi: q.multi_select })
        })
        .collect()
}

/// 목록에서 고른 답: 하나 고르기는 그 선택지, 여러 개 고르기는 켠 것 전부. 고른 것이 없으면 None (확정하지 않는다)
fn picked_answer(ask: &Ask, pick: usize, checked: &[bool]) -> Option<Answer> {
    let selected: Vec<String> = if ask.multi {
        ask.options.iter().zip(checked).filter(|(_, on)| **on).map(|((l, _), _)| l.clone()).collect()
    } else {
        ask.options.get(pick).map(|(l, _)| vec![l.clone()])?
    };
    (!selected.is_empty()).then_some(Answer { selected, text: None })
}

/// 직접 쓴 답 (고른 것은 비운다). 빈 글이면 None
fn typed_answer(text: &[char]) -> Option<Answer> {
    let own = text.iter().collect::<String>().trim().to_string();
    (!own.is_empty()).then_some(Answer { selected: vec![], text: Some(own) })
}

/// 보낸 답을 대화에 남길 한 줄: "? 질문 · 답 / 답" (질문마다 고른 것·직접 쓴 말을 " / " 로 잇고 60자까지, char 단위)
fn answer_line(answers: &[Answer]) -> String {
    let parts: Vec<String> = answers
        .iter()
        .map(|a| {
            let picked = a.selected.join(", ");
            match a.text.as_deref().map(str::trim).filter(|o| !o.is_empty()) {
                Some(own) if picked.is_empty() => own.to_string(),
                Some(own) => format!("{picked} — {own}"),
                None => picked,
            }
        })
        .collect();
    let all = one_line(&parts.join(" / "));
    let short: String = all.chars().take(ANSWER_LINE_MAX).collect();
    let short = if all.chars().count() > ANSWER_LINE_MAX { format!("{short}…") } else { short };
    tr!("? 질문 · {short}", "? question · {short}")
}

/* 질문 카드 글 복사 (새, 2026-11-25)
 * 변경 전 정책: 질문 카드는 답을 고르는 키(↑↓·↩·숫자·Space·←·Esc·Ctrl+C)만 받았다. TUI 가 마우스를 받는 동안 글 선택은
 *   대화 영역 드래그(대화 줄 번호 기준)나 터미널의 Option·Shift+드래그였고, 카드에 보이는 글을 다루는 키는 없었다.
 * 변경 후 정책: 목록에서 `c` 를 누르면 카드의 글 전부 — 질문마다 (주제 칩이 있으면 `[주제] ` +) 질문 글과 선택지 "번호. 이름 — 설명",
 *   질문 사이는 빈 줄 — 를 클립보드에 넣는다. 드래그 복사와 같은 경로(이 기계 클립보드 `pbcopy` 등 + OSC 52)로 보내고, 입력창 제목에
 *   "질문 N자 복사함" 을 잠깐 보인다. 이때 카드는 그대로 떠 있고 아무 답도 보내지 않으며 고른 줄·켠 선택지·확정한 답도 그대로다.
 *   "직접 입력" 칸이 열려 있으면 `c` 는 글자로 입력된다(복사 아님). Ctrl+C(닫기 + 턴 멈춤)는 그대로다.
 * 변경 이유: 질문 복사는 cli 에서도 가능해야 한다 (소유자 2026-11-25). 앱·웹은 드래그 선택으로 이미 된다.
 * 영향 범위: TUI 질문 카드의 목록 키 `c` 와 키 안내 한 줄. 마우스 캡처·다른 키·승인 창은 그대로다.
 */
/// 클립보드에 넣을 질문 카드의 글: 질문마다 (주제 칩이 있으면 `[주제] ` +) 질문 글과 선택지 "번호. 이름 — 설명" 줄.
/// 질문 사이는 빈 줄. "직접 입력" 줄과 ›·[x] 표시는 넣지 않는다
fn question_text(asks: &[Ask]) -> String {
    asks.iter()
        .map(|ask| {
            let mut out = String::new();
            if let Some(h) = &ask.header {
                out.push_str(&format!("[{h}] "));
            }
            out.push_str(&ask.question);
            for (i, (label, desc)) in ask.options.iter().enumerate() {
                out.push_str(&format!("\n{}. {}", i + 1, one_line(label)));
                if i == ask.rec {
                    out.push_str(" (추천)");
                }
                if let Some(d) = desc {
                    out.push_str(" — ");
                    out.push_str(d);
                }
            }
            out
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// 질문 카드에서 키 하나를 처리한 결과
#[derive(Debug, PartialEq)]
enum CardStep {
    /// 카드에 머문다
    Stay,
    /// 답하지 않고 닫는다
    Dismiss,
    /// 마지막 질문까지 확정했다 — 질문 순서대로의 답
    Send(Vec<Answer>),
    /// 카드의 글을 클립보드에 넣어 달라 (카드는 그대로, 답은 보내지 않는다)
    Copy,
}

impl QuestionCard {
    fn new(id: String, seq: u64, asks: Vec<Ask>) -> Self {
        let answers = vec![None; asks.len()];
        let checked = asks.iter().map(|a| vec![false; a.options.len()]).collect();
        Self { id, seq, asks, at: 0, pick: 0, answers, checked, typing: None }
    }

    fn ask(&self) -> Option<&Ask> {
        self.asks.get(self.at)
    }

    /// 지금 질문을 이 답으로 확정한다. 다음 질문이 있으면 넘어가고, 마지막이면 질문 순서대로의 답 전부
    fn confirm(&mut self, ans: Answer) -> CardStep {
        if let Some(slot) = self.answers.get_mut(self.at) {
            *slot = Some(ans);
        }
        self.typing = None;
        if self.at + 1 < self.asks.len() {
            self.at += 1;
            self.pick = self.resume_pick();
            return CardStep::Stay;
        }
        CardStep::Send(self.answers.iter().map(|a| a.clone().unwrap_or_default()).collect())
    }

    /// 이 질문에서 처음 고를 줄: 확정했던 답이 있으면 그 자리(직접 쓴 답이면 "직접 입력" 줄), 없으면 1번
    fn resume_pick(&self) -> usize {
        let (Some(ask), Some(Some(ans))) = (self.ask(), self.answers.get(self.at)) else { return 0 };
        if ans.text.is_some() {
            return ask.options.len();
        }
        ans.selected.first().and_then(|l| ask.options.iter().position(|(o, _)| o == l)).unwrap_or(0)
    }

    /// "직접 입력" 칸을 연다 (이 질문에 전에 쓴 답이 있으면 그 글로)
    fn open_typing(&mut self) {
        let before = self.answers.get(self.at).and_then(|a| a.as_ref()).and_then(|a| a.text.clone());
        let text: Vec<char> = before.unwrap_or_default().chars().collect();
        let cur = text.len();
        self.pick = self.ask().map_or(0, |a| a.options.len());
        self.typing = Some((text, cur));
    }

    fn toggle(&mut self, i: usize) {
        if let Some(on) = self.checked.get_mut(self.at).and_then(|c| c.get_mut(i)) {
            *on = !*on;
        }
    }

    /// 목록에서 고른 것으로 확정 (여러 개 고르기는 켠 것 전부, 하나도 없으면 머문다)
    fn choose(&mut self) -> CardStep {
        let checked = self.checked.get(self.at).cloned().unwrap_or_default();
        let ans = self.ask().and_then(|a| picked_answer(a, self.pick, &checked));
        match ans {
            Some(ans) => self.confirm(ans),
            None => CardStep::Stay,
        }
    }

    /// 목록에서 키 하나 (직접 입력 중이 아닐 때). Ctrl+C 는 부르는 쪽이 먼저 받는다.
    /// `c` 는 글을 복사한다 — 고른 줄·켠 선택지·확정한 답을 바꾸지 않는다
    fn key(&mut self, code: KeyCode) -> CardStep {
        let Some(ask) = self.ask() else { return CardStep::Dismiss };
        let k = ask.options.len();
        let multi = ask.multi;
        let rows = k + 1;
        match code {
            KeyCode::Esc => return CardStep::Dismiss,
            // 복사: 카드의 상태를 건드리지 않고 부르는 쪽에 맡긴다. 한글 자판에서는 c 가 ㅊ 로 들어온다 — 목록에서는 글자를 쓰지 않으니 같은 뜻이다
            KeyCode::Char('c' | 'ㅊ') => return CardStep::Copy,
            KeyCode::Up | KeyCode::Char('k') => self.pick = (self.pick + rows - 1) % rows,
            KeyCode::Down | KeyCode::Char('j') => self.pick = (self.pick + 1) % rows,
            KeyCode::Left if self.at > 0 => {
                self.at -= 1;
                self.pick = self.resume_pick();
            }
            KeyCode::Char(c @ '1'..='9') => {
                let i = (c as u8 - b'1') as usize;
                if i < rows {
                    self.pick = i;
                    if i == k {
                        self.open_typing();
                    } else if multi {
                        self.toggle(i);
                    } else {
                        return self.choose();
                    }
                }
            }
            KeyCode::Char(' ') if multi => {
                if self.pick == k {
                    self.open_typing();
                } else {
                    self.toggle(self.pick);
                }
            }
            KeyCode::Enter => {
                if self.pick == k {
                    self.open_typing();
                } else {
                    return self.choose();
                }
            }
            _ => {}
        }
        CardStep::Stay
    }

    /// "직접 입력" 칸의 키·붙여넣기. ↩ 는 그 글로 확정(빈 글이면 목록으로), Esc 는 목록으로
    fn type_event(&mut self, ev: Event) -> CardStep {
        let Some((text, cur)) = self.typing.as_mut() else { return CardStep::Stay };
        if let Event::Key(k) = &ev
            && k.kind == KeyEventKind::Press
        {
            match k.code {
                KeyCode::Esc => {
                    self.typing = None;
                    return CardStep::Stay;
                }
                KeyCode::Enter => {
                    let Some(ans) = typed_answer(text) else {
                        self.typing = None;
                        return CardStep::Stay;
                    };
                    return self.confirm(ans);
                }
                _ => {}
            }
        }
        edit_line(text, cur, ev);
        CardStep::Stay
    }
}

fn on_question_event(app: &mut App, ev: Event, runner: &Arc<Backend>, tx: &mpsc::UnboundedSender<UiMsg>) {
    let (press, ctrl, code) = match &ev {
        Event::Key(k) => (k.kind == KeyEventKind::Press, k.modifiers.contains(KeyModifiers::CONTROL), Some(k.code)),
        _ => (false, false, None),
    };
    // Ctrl+C: 답하지 않고 닫고 턴도 멈춘다 (승인 창과 같다)
    if press && ctrl && code == Some(KeyCode::Char('c')) {
        if let Some((Some(c), ..)) = &app.busy {
            c.cancel();
        }
        send_question(app, runner, tx, Reply::Dismissed);
        return;
    }
    let Some(card) = app.questions.front_mut() else { return };
    let step = match code {
        // 직접 입력 중: 편집키(Ctrl+A·E·U 포함)·붙여넣기는 입력칸으로
        _ if card.typing.is_some() => card.type_event(ev),
        Some(c) if press && !ctrl => card.key(c),
        _ => CardStep::Stay,
    };
    match step {
        CardStep::Stay => {}
        // 복사 안내는 입력창 제목에 잠깐 (드래그 복사와 같은 자리). 카드는 그대로 떠 있고 답은 보내지 않는다
        CardStep::Copy => {
            let msg = copy_question(&card.asks);
            app.flash = Some((msg, Instant::now()));
        }
        CardStep::Dismiss => send_question(app, runner, tx, Reply::Dismissed),
        CardStep::Send(answers) => send_question(app, runner, tx, Reply::Answers(answers)),
    }
}

/// 맨 앞 질문 카드를 닫고 답(또는 닫기)을 보낸다. 대화에 남길 줄은 답이 닿았는지 안 뒤에 남긴다 ([`UiMsg::Answered`])
fn send_question(app: &mut App, runner: &Arc<Backend>, tx: &mpsc::UnboundedSender<UiMsg>, reply: Reply) {
    let Some(QuestionCard { id, .. }) = app.questions.pop_front() else { return };
    let line = match &reply {
        Reply::Answers(a) => answer_line(a),
        Reply::Dismissed => t("? 질문 · 답하지 않음", "? question · not answered").to_string(),
    };
    let (runner, tx) = (runner.clone(), tx.clone());
    tokio::spawn(async move {
        let res = runner.answer(&id, reply).await.map_err(|e| e.to_string());
        let _ = tx.send(UiMsg::Answered(line, res));
    });
}

/// 답이 닿지 않았을 때(이미 끝난 질문) 대화에 남기는 줄
fn stale_answer_line() -> &'static str {
    t(
        "? 질문 · 이미 끝난 질문이라 답이 반영되지 않았습니다",
        "? question · it had already ended, so the answer was not used",
    )
}

/// 질문 카드: 머리(질문 i/n · 칩)·질문 글·선택지(설명은 옅게)·직접 입력·키 안내. 승인 창과 같은 자리·모양
fn draw_question(f: &mut ratatui::Frame, app: &App, over: Rect) {
    let Some(card) = app.questions.front() else { return };
    let Some(ask) = card.ask() else { return };
    let k = ask.options.len();
    let typing = card.typing.as_ref();
    let width = over.width as usize;
    // 테두리·머리·선택지(+직접 입력)·(입력칸)·안내는 늘 보이게 하고, 질문 글은 남는 자리만큼 (최대 6줄)
    let fixed = 3 + k + 1 + usize::from(typing.is_some());
    let room = (over.height as usize).saturating_sub(fixed).min(6);
    let q: Vec<char> = ask.question.chars().collect();
    let body: Vec<String> = wrap_chars(&q, width.saturating_sub(4)).into_iter().take(room).collect();
    let h = ((fixed + body.len()) as u16).min(over.height);
    if h < 3 {
        return;
    }
    let area = Rect { y: over.y + over.height - h, height: h, ..over };
    let dim = Style::default().fg(th().muted);
    let accent = Style::default().fg(th().accent);
    let edge = th().accent;
    let mut title = format!(" {}", t("질문", "Question"));
    if card.asks.len() > 1 {
        title.push_str(&format!(" {}/{}", card.at + 1, card.asks.len()));
    }
    let mut used = title.width();
    let mut head = vec![Span::styled(title, Style::default().fg(edge).add_modifier(Modifier::BOLD))];
    if let Some(chip) = &ask.header {
        let chip = format!(" {chip} ");
        used += 1 + chip.width();
        head.push(Span::raw(" "));
        head.push(Span::styled(chip, Style::default().fg(th().sel_fg).bg(th().blue)));
    }
    push_waiting(&mut head, app, area.width as usize, used);
    let mut lines = vec![Line::from(head)];
    lines.extend(body.iter().map(|l| Line::styled(format!("   {l}"), Style::default().add_modifier(Modifier::BOLD))));
    let picked = |on: bool| {
        if on {
            Style::default().fg(th().sel_fg).bg(th().accent).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        }
    };
    let checked = card.checked.get(card.at);
    for (i, (label, desc)) in ask.options.iter().enumerate() {
        let on = i == card.pick;
        let mark = match (ask.multi, checked.and_then(|c| c.get(i))) {
            (true, Some(true)) => "[x] ",
            (true, _) => "[ ] ",
            _ => "",
        };
        let mut row = vec![
            Span::styled(if on { " › " } else { "   " }, accent),
            Span::styled(format!("{}. {mark}{}", i + 1, one_line(label)), picked(on)),
        ];
        // 추천 선택지에는 배지를 붙인다 (표시가 없으면 첫 선택지 — 관례)
        if i == ask.rec {
            row.push(Span::styled("  추천", accent.add_modifier(Modifier::BOLD)));
        }
        if let Some(d) = desc {
            row.push(Span::styled(format!("  {d}"), dim));
        }
        lines.push(Line::from(row));
    }
    let on = card.pick == k;
    lines.push(Line::from(vec![
        Span::styled(if on { " › " } else { "   " }, accent),
        Span::styled(format!("{}. {}", k + 1, t("직접 입력", "Type your own answer")), picked(on)),
    ]));
    // 직접 입력칸: 커서가 보이게 앞을 잘라 낸 한 줄
    let input_w = width.saturating_sub(10).max(1);
    let cursor_x = match typing {
        Some((text, cur)) => {
            let (shown, x) = line_view(text, *cur, input_w);
            lines.push(Line::from(vec![Span::styled("      › ", accent), Span::raw(shown)]));
            x
        }
        None => 0,
    };
    lines.push(Line::styled(
        match (typing.is_some(), ask.multi) {
            (true, _) => {
                t("  직접 쓴 답을 적어 주세요 (↩ 확정 · Esc 뒤로)", "  Type your answer (↩ confirm · Esc back)")
            }
            (false, true) => t(
                "  ↑↓ 고르기 · Space 켜고 끄기 · ↩ 확정 · 숫자 · c 복사 · Esc 답하지 않기",
                "  ↑↓ choose · Space toggle · ↩ confirm · number · c copy · Esc don't answer",
            ),
            (false, false) => t(
                "  ↑↓ 고르기 · ↩ 확정 · 숫자 · c 복사 · Esc 답하지 않기",
                "  ↑↓ choose · ↩ confirm · number · c copy · Esc don't answer",
            ),
        },
        dim,
    ));
    let block = Block::default().borders(Borders::TOP).border_style(Style::default().fg(edge));
    clear(f, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
    // 한글 조합(IME)이 입력칸 자리에 뜨게 커서를 둔다
    if typing.is_some() {
        let row = area.y + 3 + (body.len() + k) as u16;
        let x = area.x + 8 + cursor_x.min(input_w) as u16;
        if row < area.y + area.height && x < area.x + area.width {
            f.set_cursor_position(Position::new(x, row));
        }
    }
}

/// 선택기가 떠 있으면 모든 키가 선택기로 간다. 글자는 거르기, Enter 는 실행, Esc 는 닫기.
fn on_picker_event(app: &mut App, ev: Event, runner: &Arc<Backend>, tx: &mpsc::UnboundedSender<UiMsg>) {
    let Some(p) = app.picker.as_mut() else { return };
    let k = match ev {
        Event::Key(k) if k.kind == KeyEventKind::Press => k,
        Event::Paste(s) => {
            p.filter.extend(s.chars().filter(|c| !c.is_control()));
            p.sel = 0;
            return;
        }
        _ => return,
    };
    let n = p.visible().len();
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    match k.code {
        KeyCode::Esc => close_modal(app),
        KeyCode::Char('c') if ctrl => close_modal(app),
        KeyCode::Up if n > 0 => p.sel = (p.sel + n - 1) % n,
        KeyCode::Down if n > 0 => p.sel = (p.sel + 1) % n,
        KeyCode::PageUp => p.sel = p.sel.saturating_sub(10),
        KeyCode::PageDown if n > 0 => p.sel = (p.sel + 10).min(n - 1),
        KeyCode::Home => p.sel = 0,
        KeyCode::End => p.sel = n.saturating_sub(1),
        KeyCode::Backspace => {
            p.filter.pop();
            p.sel = 0;
        }
        KeyCode::Char(c) if !ctrl => {
            p.filter.push(c);
            p.sel = 0;
        }
        KeyCode::Enter | KeyCode::Tab => {
            let vis = p.visible();
            let Some(&i) = vis.get(p.sel.min(vis.len().saturating_sub(1))) else { return };
            let value = p.pick.items[i].value.clone();
            let (on, command) = (p.on, p.pick.command.clone());
            app.picker = None;
            match on {
                OnPick::Command if value.is_empty() => {}
                OnPick::Command => run_command(app, runner, tx, format!("{command} {value}")),
                OnPick::Preset => start_wizard(app, &value),
                OnPick::Api => {
                    if let Some(w) = app.wizard.as_mut() {
                        w.draft.api = value;
                    }
                    advance(app, runner, tx, Some(Field::Api));
                }
                OnPick::Disconnect => {
                    app.outcome = match runner.as_ref() {
                        Backend::Setup(layers) => {
                            connect::disconnect(&app.home, layers, &value).unwrap_or_else(|e| vec![format!("! {e}")])
                        }
                        _ => vec!["! disconnect runs in setup mode only".into()],
                    };
                    app.exit = true;
                }
            }
        }
        _ => {}
    }
}

/// 선택기·입력 창을 닫는다. /connect 중이면 흐름 전체를 취소한다.
fn close_modal(app: &mut App) {
    app.picker = None;
    app.prompt = None;
    if app.wizard.take().is_some() {
        app.flash = Some((t("연결 취소", "Connect cancelled").into(), Instant::now()));
    }
    if app.oneshot {
        app.outcome = vec![t("취소 (바뀐 것 없음)", "Cancelled (nothing changed)").into()];
        app.exit = true;
    }
}

fn on_prompt_event(app: &mut App, ev: Event, runner: &Arc<Backend>, tx: &mpsc::UnboundedSender<UiMsg>) {
    let Some(p) = app.prompt.as_mut() else { return };
    let k = match ev {
        Event::Key(k) if k.kind == KeyEventKind::Press => k,
        Event::Paste(s) => {
            p.value.extend(s.chars().filter(|c| !c.is_control()));
            p.error = None;
            return;
        }
        _ => return,
    };
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    match k.code {
        KeyCode::Esc => close_modal(app),
        KeyCode::Char('c') if ctrl => close_modal(app),
        KeyCode::Char('u') if ctrl => p.value.clear(),
        KeyCode::Backspace => {
            p.value.pop();
            p.error = None;
        }
        KeyCode::Char(c) if !ctrl => {
            p.value.push(c);
            p.error = None;
        }
        KeyCode::Enter => {
            let value = p.value.trim().to_string();
            let field = p.field;
            let Some(preset) = app.wizard.as_ref().map(|w| w.preset) else {
                app.prompt = None;
                return;
            };
            let name_checked = (field == Field::Name).then(|| check_profile_name(app, preset, &value));
            let Some(w) = app.wizard.as_mut() else { return };
            let checked = match field {
                Field::Name => name_checked.unwrap_or(Ok(())).map(|()| w.draft.id = value),
                Field::Url => connect::check_url(&value).map(|u| w.draft.base_url = u),
                Field::Key => {
                    w.draft.key = (!value.is_empty()).then_some(value);
                    Ok(())
                }
                Field::Api => Ok(()),
            };
            match checked {
                Ok(()) => {
                    app.prompt = None;
                    advance(app, runner, tx, Some(field));
                }
                Err(e) => {
                    if let Some(p) = app.prompt.as_mut() {
                        p.error = Some(e);
                    }
                }
            }
        }
        _ => {}
    }
}

/*
 * 변경 전 정책: provider 를 더하려면 config.toml 을 고치고 `xita auth set` 으로 키를 따로 넣어야 했다.
 * 변경 후 정책: /connect 가 종류 → 이름 → (custom 이면 wire 형식) → 주소 → 키 순서로 묻고,
 *   마지막에 백엔드(이 프로세스 또는 xitad)에 한 번에 보낸다. 키는 입력 중 가려지고 대화·입력 기록에 남지 않는다.
 * 변경 이유: 대화 중에 provider 프로필을 추가하고 바로 쓰게.
 * 영향 범위: TUI. 검증·저장 규칙은 `xita_harness::connect::connect`.
 */
fn start_wizard(app: &mut App, preset_id: &str) {
    let Some(preset) = connect::preset(preset_id) else { return };
    let id = connect::default_name(preset, &provider_ids(app), &profile_ids(app));
    let draft = connect::Draft {
        preset: preset.id.into(),
        id,
        api: preset.api.into(),
        base_url: preset.base_url.into(),
        key: None,
    };
    app.wizard = Some(Wizard { preset, draft });
    open_field(app, Field::Name);
}

fn provider_ids(app: &App) -> Vec<String> {
    let mut ids: Vec<String> =
        app.models.iter().filter_map(|m| m.split_once('/').map(|(p, _)| p.to_string())).collect();
    ids.dedup();
    ids
}

fn profile_ids(app: &App) -> Vec<String> {
    app.profiles.iter().map(|(id, _)| id.clone()).collect()
}

/// 이름 칸 검사: 모양 + 이미 있는 프로필·provider 이름 (서버도 다시 본다)
fn check_profile_name(app: &App, preset: &connect::Preset, name: &str) -> Result<(), String> {
    connect::check_name(name)?;
    if profile_ids(app).iter().any(|p| p == name) {
        return Err(tr!(
            "{name} 프로필이 이미 있다 · 다른 이름을 쓰거나 /disconnect",
            "profile {name} already exists · pick another name or /disconnect it"
        ));
    }
    if preset.base != Some(name) && provider_ids(app).iter().any(|p| p == name) {
        return Err(tr!("{name} 은 이미 있는 provider 이름", "{name} is already a provider name"));
    }
    Ok(())
}

fn open_field(app: &mut App, field: Field) {
    let Some(w) = &app.wizard else { return };
    let name = w.preset.name;
    let prompt =
        |title: String, hint: String, value: String, secret| Prompt { title, hint, value, secret, field, error: None };
    app.prompt = match field {
        Field::Name => {
            let kind = app.profiles.iter().filter(|(_, p)| p == w.preset.id).count();
            let hint = if kind > 0 {
                tr!(
                    "새 프로필 이름 (이 종류 {kind}개 있음) · 소문자·숫자·- _ .",
                    "new profile name ({kind} of this kind already) · lowercase, digits, - _ ."
                )
            } else {
                tr!("프로필 이름 · 소문자·숫자·- _ .", "profile name · lowercase, digits, - _ .")
            };
            Some(prompt(format!("{name} · profile name"), hint, w.draft.id.clone(), false))
        }
        Field::Url => Some(prompt(
            format!("{name} · base URL"),
            "http(s)://host[:port]/v1".into(),
            w.draft.base_url.clone(),
            false,
        )),
        Field::Key => {
            let need = if w.preset.key == connect::KeyNeed::Required { "required" } else { "optional" };
            Some(prompt(
                format!("{name} · API key ({need})"),
                format!("{} · Enter keeps a saved key", w.preset.key_hint),
                String::new(),
                true,
            ))
        }
        Field::Api => {
            let items = connect::APIS
                .iter()
                .map(|(v, about)| PickItem {
                    value: (*v).into(),
                    label: (*v).into(),
                    detail: (*about).into(),
                    current: false,
                    ..Default::default()
                })
                .collect();
            app.picker = Some(Picker::with(
                Pick { title: format!("{name} · protocol"), command: String::new(), items, ..Default::default() },
                OnPick::Api,
            ));
            None
        }
    };
}

/// 다음 칸을 열거나, 다 모았으면 연결을 보낸다.
fn advance(app: &mut App, runner: &Arc<Backend>, tx: &mpsc::UnboundedSender<UiMsg>, done: Option<Field>) {
    let Some(w) = &app.wizard else { return };
    let next = match done {
        None => Some(Field::Name),
        Some(Field::Name) if w.preset.api.is_empty() => Some(Field::Api),
        // CLI 프리셋(Claude 구독·OpenCode 무료)은 이름만 받는다
        Some(Field::Name) if xita_harness::config::is_cli_api(w.preset.api) => None,
        Some(Field::Name | Field::Api) => Some(Field::Url),
        Some(Field::Url) if w.preset.key != connect::KeyNeed::None => Some(Field::Key),
        Some(Field::Url | Field::Key) => None,
    };
    if let Some(f) = next {
        open_field(app, f);
        return;
    }
    let Some(w) = app.wizard.take() else { return };
    let label = format!("/connect {} ({})", w.draft.id, w.preset.name);
    app.busy = Some((None, Instant::now(), tr!("{} 연결 확인 중", "checking {}", w.draft.id)));
    let runner = runner.clone();
    let tx = tx.clone();
    tokio::spawn(async move {
        let res = std::panic::AssertUnwindSafe(runner.connect_provider(&w.draft))
            .catch_unwind()
            .await
            .unwrap_or_else(crashed);
        let _ = tx.send(UiMsg::CommandDone(label, res));
    });
}

/// 프리셋 목록. 이미 만든 프로필이 있으면 개수를 붙인다 (같은 종류를 여러 번 추가할 수 있다).
fn connect_picker(profiles: &[(String, String)]) -> Picker {
    let items = connect::PRESETS
        .iter()
        .map(|p| {
            let n = profiles.iter().filter(|(_, preset)| preset == p.id).count();
            let url = match (p.base_url.is_empty(), xita_harness::config::is_cli_api(p.api)) {
                (_, true) => "no key · runs the local CLI",
                (true, _) => "choose protocol and URL",
                _ => p.base_url,
            };
            let detail = match n {
                0 => url.to_string(),
                1 => format!("1 profile · {url}"),
                n => format!("{n} profiles · {url}"),
            };
            PickItem { value: p.id.into(), label: p.name.into(), detail, ..Default::default() }
        })
        .collect();
    Picker::with(
        Pick {
            title: t("provider 연결", "Connect provider").into(),
            command: String::new(),
            items,
            ..Default::default()
        },
        OnPick::Preset,
    )
}

/* 팝업 키 가로채기 (변경)
 * 변경 전 정책: 수정자에서 SHIFT 만 뺀 나머지가 비어 있으면 팝업이 Enter 를 가로채서, 팝업이 뜬 상태에서 Shift+Enter 를 눌러도
 *   줄바꿈 대신 팝업 완성·전송으로 넘어갔다.
 * 변경 후 정책: Enter 에 SHIFT 가 붙어 있으면 팝업이 가로채지 않고 입력창 개행(`on_key`)으로 넘긴다.
 * 변경 이유: 작업 중·평소 입력 중 팝업이 뜬 상태에서도 Shift+Enter 개행이 일관되게 동작하게 개선.
 * 영향 범위: TUI 입력창 자동완성 팝업(`on_popup_key`). 일반 Enter·Tab·화살표 동작은 그대로. */
/// 명령 팝업이 떠 있을 때 ↑↓·Tab·Enter·Esc 를 가로챈다. 처리했으면 true.
fn on_popup_key(app: &mut App, k: KeyEvent, runner: &Arc<Backend>, tx: &mpsc::UnboundedSender<UiMsg>) -> bool {
    if !k.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
        return false;
    }
    if k.code == KeyCode::Enter && k.modifiers.contains(KeyModifiers::SHIFT) {
        return false;
    }
    let items = popup_items(app);
    if items.is_empty() {
        return false;
    }
    let n = items.len();
    match k.code {
        KeyCode::Up => app.pick = (app.pick + n - 1) % n,
        KeyCode::Down => app.pick = (app.pick + 1) % n,
        // 응답 중 Esc 는 멈춤이 먼저다
        KeyCode::Esc if app.busy.is_some() => return false,
        KeyCode::Esc => app.pick_closed = Some(app.input_text()),
        // `@` 경로 완성: Enter·Tab 모두 낱말만 채우고 보내지 않는다
        KeyCode::Tab | KeyCode::Enter if items[app.pick.min(n - 1)].complete.is_some() => {
            let it = &items[app.pick.min(n - 1)];
            app.set_input(&it.fill);
            app.cursor = it.complete.unwrap_or(app.cursor).min(app.input.len());
            app.pick = 0;
        }
        KeyCode::Tab => {
            app.set_input(&items[app.pick.min(n - 1)].tab);
            app.pick = 0;
        }
        KeyCode::Enter => {
            app.set_input(&items[app.pick.min(n - 1)].fill);
            app.pick = 0;
            submit(app, runner, tx);
        }
        _ => return false,
    }
    true
}

/// 그림을 붙이고 입력에 `[Image #n]` 을 넣는다
fn attach_image(app: &mut App, img: xita_llm::Image) {
    app.next_image += 1;
    let n = app.next_image;
    app.attachments.push((n, img));
    let token = format!("[Image #{n}] ");
    for c in token.chars() {
        insert(app, c);
    }
}

/*
 * 변경 전 정책: Finder 끌어 놓기는 그림만 붙었다. 그 밖의 파일은 경로가 글자로 입력창에 쏟아졌고,
 *   여러 줄 붙여넣기는 줄바꿈까지 그대로 입력창에 들어갔다.
 * 변경 후 정책: 그 밖의 파일은 `[File #n:이름]` 토큰으로, 여러 줄 붙여넣기는 `[Paste #n +N lines]` 토큰으로
 *   접어 붙인다. 내용은 보낼 때 메시지 끝에 붙는다 (파일은 `@경로` 와 같은 정책: binary 표시·100KB 한도).
 *   토큰을 지우면 첨부도 빠진다 (그림과 같은 규칙).
 * 변경 이유: 입력창에 무엇이 붙었는지 토큰으로 보이게 (CLI 입력 첨부 UX 작업).
 * 영향 범위: TUI 붙여넣기·전송. 세션 로그에는 붙은 내용까지 남는다.
 */
/// Finder 에서 끌어 놓은 파일을 붙이고 입력에 `[File #n:이름]` 을 넣는다
fn attach_file(app: &mut App, path: PathBuf) {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    app.next_file += 1;
    let n = app.next_file;
    app.files.push((n, path));
    let token = format!("[File #{n}:{name}] ");
    for c in token.chars() {
        insert(app, c);
    }
}

/// 한 줄 붙여넣기는 이 글자 수를 넘으면 접는다
const PASTE_FOLD_CHARS: usize = 200;

/// 붙여넣기를 접어 입력에 `[Paste #n +N lines]`(한 줄이면 `[Paste #n +N chars]`)을 넣는다
fn attach_paste(app: &mut App, text: &str) {
    app.next_paste += 1;
    let n = app.next_paste;
    let size = match text.lines().count() {
        0 | 1 => format!("{} chars", text.chars().count()),
        lines => format!("{lines} lines"),
    };
    app.pastes.push((n, text.to_string()));
    let token = format!("[Paste #{n} +{size}] ");
    for c in token.chars() {
        insert(app, c);
    }
}

fn image_mark(n: usize) -> String {
    format!("[Image #{n}]")
}

fn file_mark(n: usize) -> String {
    format!("[File #{n}:")
}

fn paste_mark(n: usize) -> String {
    format!("[Paste #{n} ")
}

/*
 * 변경 전 정책: 입력창 윗선의 첨부 개수는 붙였던 것을 모두 셌다. 표시를 지워도 숫자가 남아 아직 보낼 것처럼 보였다.
 * 변경 후 정책: 보낼 때와 같은 기준으로, 입력에 표시가 남아 있는 첨부만 센다. 하나도 없으면 개수를 보이지 않는다.
 * 변경 이유: 지운 첨부는 보내지 않으므로 화면도 그렇게 보여야 한다.
 * 영향 범위: TUI 입력창 윗선의 글자. 첨부를 보내는 규칙과 대기열은 그대로다.
 */
/// `text` 에 표시가 남아 있는 첨부 개수: (그림, 파일, 붙여넣기)
fn attached(app: &App, text: &str) -> (usize, usize, usize) {
    (
        app.attachments.iter().filter(|(n, _)| text.contains(&image_mark(*n))).count(),
        app.files.iter().filter(|(n, _)| text.contains(&file_mark(*n))).count(),
        app.pastes.iter().filter(|(n, _)| text.contains(&paste_mark(*n))).count(),
    )
}

/*
 * 변경 전 정책: 전송 시 그림만 골라 실었고, 파일·붙여넣기 원문은 입력에 보이는 글자뿐이었다.
 * 변경 후 정책: 표시가 입력에 남아 있는 첨부만 골라 파일은 `<file>` 블록, 접어 둔 붙여넣기는 `<pasted>`
 *   블록으로 메시지 끝에 붙인다. 표시를 지웠으면 버린다 (그림과 같은 규칙).
 * 변경 이유: 파일·여러 줄 붙여넣기를 첨부로 다루게 (CLI 입력 첨부 UX 작업).
 * 영향 범위: TUI 에서 메시지를 보낼 때·대기열을 소화할 때.
 */
/// 입력에 표시가 남아 있는 첨부만 골라 그림을 실고, 파일·붙여넣기 원문을 메시지 끝에 붙인 메시지를 만든다.
fn take_attachments(app: &mut App, text: &str) -> (String, Vec<xita_llm::Image>) {
    let images: Vec<xita_llm::Image> = std::mem::take(&mut app.attachments)
        .into_iter()
        .filter(|(n, _)| text.contains(&image_mark(*n)))
        .map(|(_, img)| img)
        .collect();
    let mut extra: Vec<String> = std::mem::take(&mut app.files)
        .into_iter()
        .filter(|(n, _)| text.contains(&file_mark(*n)))
        .map(|(_, path)| xita_harness::attach::file_block(&path, &path.display().to_string()))
        .collect();
    extra.extend(
        std::mem::take(&mut app.pastes)
            .into_iter()
            .filter(|(n, _)| text.contains(&paste_mark(*n)))
            .map(|(n, p)| format!("<pasted #{n}>\n{p}\n</pasted>")),
    );
    if extra.is_empty() {
        return (text.to_string(), images);
    }
    (format!("{text}\n\n{}", extra.join("\n\n")), images)
}

fn on_edit_event(app: &mut App, ev: Event, runner: &Arc<Backend>, tx: &mpsc::UnboundedSender<UiMsg>) {
    match ev {
        Event::Key(k) if k.kind == KeyEventKind::Press => on_key(app, k, runner, tx),
        // Finder 에서 그림 파일을 끌어 놓으면 경로가 붙여 넣어진다 → 그림으로 붙인다
        Event::Paste(s) if xita_harness::attach::dropped_image_path(&s).is_some() => {
            let path = xita_harness::attach::dropped_image_path(&s).expect("checked");
            match xita_harness::attach::image_from_file(&path) {
                Ok(img) => attach_image(app, img),
                Err(e) => app.flash = Some((format!("! {e}"), Instant::now())),
            }
        }
        // Finder 에서 끌어 놓은 그 밖의 파일 → `[File #n:이름]` 토큰 (내용은 보낼 때 메시지 끝에 붙는다)
        Event::Paste(s) if xita_harness::attach::dropped_file_path(&s).is_some() => {
            attach_file(app, xita_harness::attach::dropped_file_path(&s).expect("checked"));
        }
        /*
         * 변경 전 정책: 붙여넣은 글은 줄바꿈까지 그대로 입력창에 들어갔다.
         * 변경 후 정책: 한 줄이면 그대로 넣고(끝 빈 줄은 뺀다), 두 줄 이상이면 `[Paste #n +N lines]` 토큰으로
         *   접어 원문은 보낼 때 메시지 끝에 붙인다.
         * 변경 이유: 긴 붙여넣기가 한 줄 입력창을 어지럽히고 무엇이 붙었는지 안 보였다.
         * 영향 범위: TUI 입력창의 붙여넣기. 선택기·프롬프트 창의 붙여넣기는 그대로.
         */
        /* 붙여넣기 개행 처리 (변경)
         * 변경 전 정책: 끝 개행을 모두 잘라내어 단독 개행(`\n`·`\r\n`)이 붙여넣기로 들어오면 빈 글자가 되어 아무 반응도 없었다.
         * 변경 후 정책: `\r\n`·`\r` 를 `\n` 으로 맞춘 뒤, 원문이 개행만으로 이루어져 있으면 입력창에 `\n` 을 넣는다.
         *   글자가 있는 한 줄·여러 줄 붙여넣기는 기존 규칙을 유지한다.
         * 변경 이유: 터미널·원격 클라이언트가 Shift+Enter 를 개행 붙여넣기로 넘길 때 무시되지 않게 개선.
         * 영향 범위: TUI 입력창의 `Event::Paste` 처리. */
        /* 긴 한 줄도 접기
         * 변경 전 정책: 두 줄 이상만 접었다. 한 줄은 아무리 길어도 입력창에 그대로 다 들어갔다.
         * 변경 후 정책: 한 줄도 `PASTE_FOLD_CHARS` 자를 넘으면 `[Paste #n +N chars]` 로 접는다. 명령(`/`·`!`)을 쓰는
         *   중이거나 붙여넣은 글이 명령이면 한 줄은 그대로 넣는다 — 명령에는 접어 둔 원문이 붙지 않는다.
         * 변경 이유: 폭이 좁은 터미널에서 긴 한 줄이 입력창을 덮었다.
         * 영향 범위: TUI 입력창의 한 줄 붙여넣기. 두 줄 이상은 그대로다. 접힌 말은 다른 첨부처럼 응답 중에는
         *   steer 대신 대기열로 간다. */
        Event::Paste(s) => {
            let s = s.replace("\r\n", "\n").replace('\r', "\n");
            let t = s.trim_end_matches('\n');
            let command = format!("{}{t}", app.input_text()).trim_start().starts_with(['/', '!']);
            let long = !command && t.chars().count() > PASTE_FOLD_CHARS;
            if t.is_empty() && !s.is_empty() {
                insert(app, '\n');
            } else if t.contains('\n') || long {
                attach_paste(app, t);
            } else {
                for c in t.chars() {
                    insert(app, c);
                }
            }
        }
        _ => {}
    }
}

fn on_key(app: &mut App, k: KeyEvent, runner: &Arc<Backend>, tx: &mpsc::UnboundedSender<UiMsg>) {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    let shift = k.modifiers.contains(KeyModifiers::SHIFT);
    if !(ctrl && k.code == KeyCode::Char('c')) {
        app.quit_armed = false;
    }
    match k.code {
        KeyCode::Char('c') if ctrl => {
            if let Some((Some(c), ..)) = &app.busy {
                c.cancel();
            } else if !app.input.is_empty() {
                app.set_input("");
            } else if app.quit_armed {
                app.exit = true;
            } else {
                app.quit_armed = true;
                app.flash = Some((
                    t("한 번 더 누르면 종료합니다 (Ctrl+D 도 종료)", "Press again to quit (Ctrl+D also quits)").into(),
                    Instant::now(),
                ));
            }
        }
        KeyCode::Char('d') if ctrl => {
            if app.input.is_empty() && app.busy.is_none() {
                app.exit = true;
            }
        }
        KeyCode::End if ctrl => app.scroll_top = None,
        KeyCode::Char('l') if ctrl => clear_transcript(app),
        KeyCode::Char('o') if ctrl => toggle_all_folds(app),
        KeyCode::Char('v') if ctrl => {
            app.flash = Some((t("클립보드 그림 읽는 중", "reading clipboard image").into(), Instant::now()));
            let tx = tx.clone();
            tokio::task::spawn_blocking(move || {
                let img = crate::clip::image().and_then(xita_harness::attach::image_from_bytes);
                let _ = tx.send(UiMsg::Image(img));
            });
        }
        KeyCode::BackTab if app.busy.is_none() => run_command(app, runner, tx, "/mode next".into()),
        /* 개행 문자 키 처리 (변경)
         * 변경 전 정책: `Ctrl+J` 와 `Shift/Alt+Enter` 만 개행으로 처리해, `Char('\r')` 은 보이지 않는 제어 문자로 들어가고
         *   `Ctrl+Char('\n'|'\r')` 은 무시되어 아무 반응이 없었다.
         * 변경 후 정책: `KeyCode::Char('\n' | '\r')` 도 수정자와 무관하게 `\n` 개행으로 넣는다.
         * 변경 이유: 터미널·멀티플렉서별 Shift+Enter / LF·CR 전달 편차로 개행이 무시되는 현상 방지.
         * 영향 범위: TUI 입력창 `on_key` 의 개행 처리. */
        KeyCode::Char('j') if ctrl => insert(app, '\n'),
        KeyCode::Char('\n' | '\r') => insert(app, '\n'),
        KeyCode::Enter if alt || shift => insert(app, '\n'),
        KeyCode::Enter => submit(app, runner, tx),
        // 응답 중 Tab: 지금 턴에 끼우지 않고 끝나면 보낸다 (queue)
        KeyCode::Tab if app.busy.is_some() && !app.input_text().trim().is_empty() => {
            let text = app.input_text().trim().to_string();
            send_while_busy(app, runner, text, true);
        }
        KeyCode::Esc => {
            if let Some((Some(c), ..)) = &app.busy {
                c.cancel();
            } else {
                app.set_input("");
            }
        }
        KeyCode::Char('a') if ctrl => app.cursor = line_start(app),
        KeyCode::Char('e') if ctrl => app.cursor = line_end(app),
        KeyCode::Char('u') if ctrl => {
            let s = line_start(app);
            app.input.drain(s..app.cursor);
            app.cursor = s;
        }
        KeyCode::Char('k') if ctrl => {
            let e = line_end(app);
            app.input.drain(app.cursor..e);
        }
        KeyCode::Char('w') if ctrl => {
            let mut s = app.cursor;
            while s > 0 && app.input[s - 1] == ' ' {
                s -= 1;
            }
            while s > 0 && app.input[s - 1] != ' ' && app.input[s - 1] != '\n' {
                s -= 1;
            }
            app.input.drain(s..app.cursor);
            app.cursor = s;
        }
        KeyCode::Char(c) if !ctrl => insert(app, c),
        KeyCode::Backspace if app.cursor > 0 => {
            app.cursor -= 1;
            app.input.remove(app.cursor);
        }
        KeyCode::Delete if app.cursor < app.input.len() => {
            app.input.remove(app.cursor);
        }
        KeyCode::Left => app.cursor = app.cursor.saturating_sub(1),
        KeyCode::Right if app.input.is_empty() && app.suggestion.is_some() => {
            let text = app.suggestion.take().unwrap_or_default();
            app.set_input(&text);
        }
        KeyCode::Right => app.cursor = (app.cursor + 1).min(app.input.len()),
        KeyCode::Home => app.cursor = line_start(app),
        KeyCode::End => app.cursor = line_end(app),
        KeyCode::PageUp => scroll_body(app, -half_page(app)),
        KeyCode::PageDown => scroll_body(app, half_page(app)),
        KeyCode::Up => move_line(app, -1),
        KeyCode::Down => move_line(app, 1),
        _ => {}
    }
}

fn insert(app: &mut App, c: char) {
    app.input.insert(app.cursor, c);
    app.cursor += 1;
}

fn line_start(app: &App) -> usize {
    app.input[..app.cursor].iter().rposition(|&c| c == '\n').map_or(0, |i| i + 1)
}

fn line_end(app: &App) -> usize {
    app.input[app.cursor..].iter().position(|&c| c == '\n').map_or(app.input.len(), |i| app.cursor + i)
}

/* 여러 줄 입력의 ↑↓
 * 변경 전 정책: 입력에 개행이 있으면 ↑↓ 가 아무 일도 하지 않았다. 여러 줄짜리 기록을 불러오면 다음 기록으로도 못 갔다.
 * 변경 후 정책: 화면에 보이는 줄(개행·폭에 접힌 줄) 단위로 커서를 옮기고, 맨 윗줄의 ↑ 와 맨 아랫줄의 ↓ 만 입력 기록으로 간다.
 *   짧은 줄을 지나도 처음 칸을 지킨다.
 * 변경 이유: 개행이 든 글에서 커서를 윗줄로 옮길 수 없었다.
 * 영향 범위: TUI 입력창의 ↑↓. 한 줄 입력은 전처럼 바로 기록으로 간다. */
fn move_line(app: &mut App, dir: i32) {
    let (row, col) = cursor_pos(&app.input, app.cursor, app.input_width);
    let goal = app.goal_col.filter(|(at, _)| *at == app.cursor).map_or(col, |(_, goal)| goal);
    let target = if dir < 0 { row.checked_sub(1) } else { Some(row + 1) };
    match target.and_then(|row| cursor_at(&app.input, row, goal, app.input_width)) {
        Some(at) => {
            app.cursor = at;
            app.goal_col = Some((at, goal));
        }
        None => history(app, dir),
    }
}

/*
 * 변경 전 정책: ↑ 로 기록을 불러오면 쓰던 입력(글자·첨부)이 버려졌고, ↓ 로 끝까지 내려오면 빈 입력이 됐다.
 *   기록을 보지 않을 때 ↓ 를 눌러도 입력이 지워졌다.
 * 변경 후 정책: 처음 ↑ 를 누를 때 쓰던 입력·커서·첨부(그림·파일·붙여넣기)를 맡아 두고, ↓ 로 끝까지 내려오면
 *   그대로 되돌린다. 기록을 보지 않을 때 ↓ 는 아무것도 하지 않는다. 기록 항목을 보내면 맡아 둔 입력은 버린다.
 * 변경 이유: 기록을 훑어봐도 쓰던 글이 사라지지 않게.
 * 영향 범위: TUI 입력창의 ↑↓ (맨 윗줄·아랫줄일 때, 명령 팝업이 없을 때). Esc·Ctrl+C 로 비우기는 그대로.
 */
fn history(app: &mut App, dir: i32) {
    if app.history.is_empty() {
        return;
    }
    let next = match (app.hist_pos, dir) {
        (None, -1) => Some(app.history.len() - 1),
        (None, _) => return,
        (Some(0), -1) => Some(0),
        (Some(i), -1) => Some(i - 1),
        (Some(i), _) if i + 1 < app.history.len() => Some(i + 1),
        (Some(_), _) => None,
    };
    if app.hist_pos.is_none() {
        app.draft = Some(InputDraft {
            input: std::mem::take(&mut app.input),
            cursor: app.cursor,
            attachments: std::mem::take(&mut app.attachments),
            files: std::mem::take(&mut app.files),
            pastes: std::mem::take(&mut app.pastes),
        });
    }
    app.hist_pos = next;
    match next.and_then(|i| app.history.get(i).cloned()) {
        Some(text) => app.set_input(&text),
        None => restore_draft(app),
    }
}

/// 맡아 둔 쓰던 입력을 되돌린다 (없으면 빈 입력)
fn restore_draft(app: &mut App) {
    let Some(d) = app.draft.take() else {
        app.set_input("");
        return;
    };
    app.cursor = d.cursor.min(d.input.len());
    app.input = d.input;
    app.attachments = d.attachments;
    app.files = d.files;
    app.pastes = d.pastes;
}

fn submit(app: &mut App, runner: &Arc<Backend>, tx: &mpsc::UnboundedSender<UiMsg>) {
    let text = app.input_text();
    let text = text.trim().to_string();
    if text.is_empty() {
        return;
    }
    // 보낸 것과 그 답이 보이게 맨 아래로
    app.scroll_top = None;
    // 화면 전용 명령은 응답 중에도 바로 처리
    match text.as_str() {
        "/clear" => {
            app.set_input("");
            clear_transcript(app);
            return;
        }
        "/exit" | "/quit" => {
            app.exit = true;
            return;
        }
        "/reload" | "/update" => {
            let update = text == "/update";
            app.set_input("");
            if app.busy.is_some() {
                app.flash = Some((
                    tr!(
                        "응답 중입니다. Esc 로 멈춘 뒤 다시 불러오세요",
                        "Still answering. Press Esc first, then reload"
                    ),
                    Instant::now(),
                ));
                return;
            }
            app.reload = true;
            app.update = update;
            app.exit = true;
            return;
        }
        "/connect" if app.busy.is_none() => {
            app.set_input("");
            app.picker = Some(connect_picker(&app.profiles));
            return;
        }
        _ => {}
    }
    if app.busy.is_some() {
        send_while_busy(app, runner, text, false);
        return;
    }
    app.history.push(text.clone());
    app.hist_pos = None;
    app.draft = None;
    app.set_input("");
    app.suggestion = None;
    app.turn_seq += 1;

    if text.starts_with('/') || text.starts_with('!') {
        run_command(app, runner, tx, text);
        return;
    }

    // 입력에 표시가 남아 있는 첨부만 보낸다 (지운 표시는 뺀다). 파일·붙여넣기 원문은 메시지 끝에 붙는다.
    let (full, images) = take_attachments(app, &text);
    app.push(Kind::User, text.clone());
    start_turn(app, runner, tx, full, images);
}

/*
 * 변경 전 정책: 응답 중에 보낸 말은 "Esc 로 멈춘 뒤 보내 주세요" 로 거절했다.
 * 변경 후 정책: 응답 중 Enter 는 steer — 지금 턴에 끼워 넣어 다음 모델 요청에 들어간다. Tab 은 queue — 응답이 끝나면 새 턴으로 보낸다.
 *   steer 가 반영되기 전에 턴이 끝나면 queue 맨 앞으로 옮긴다. Esc 로 멈추면 queue 는 보내지 않고 입력창으로 돌려놓는다.
 *   명령(/·!)과 첨부(그림·파일·붙여넣기)가 붙은 말은 지금처럼 응답 중에 보내지 않는다 (첨부는 queue 로만).
 * 변경 이유: 대화 중 추가 메시지를 steer·queue 중에서 골라 보낼 수 있게 (사용자 요청).
 * 영향 범위: TUI 입력창 (응답 중 Enter·Tab). 데몬 세션은 `/v1/sessions/{id}/steer` 로, 로컬 세션은 Runner 의 steer 함으로 넣는다.
 */
fn send_while_busy(app: &mut App, runner: &Arc<Backend>, text: String, queue: bool) {
    // 명령이 도는 중(턴이 아님)에는 끼워 넣을 턴이 없다
    let in_turn = matches!(app.busy, Some((Some(_), ..)));
    if !in_turn || text.starts_with('/') || text.starts_with('!') {
        app.flash = Some((
            tr!(
                "응답 중입니다. 명령은 Esc 로 멈춘 뒤 보내 주세요",
                "Still answering. Press Esc before running commands"
            ),
            Instant::now(),
        ));
        return;
    }
    let has_attachment = attached(app, &text) != (0, 0, 0);
    app.history.push(text.clone());
    app.hist_pos = None;
    app.draft = None;
    app.set_input("");
    app.suggestion = None;
    // 대기열의 말은 차례가 와서 보낼 때 대화 영역에 그린다 (지금 답 위에 끼어 보이지 않게)
    if queue || has_attachment {
        app.queued.push((text, false));
        app.flash = Some((
            tr!("대기열 {}개 · 응답이 끝나면 보냅니다", "{} queued · sent when the reply ends", app.queued.len()),
            Instant::now(),
        ));
        return;
    }
    app.steering.push(text.clone());
    app.push(Kind::User, text.clone());
    app.flash = Some((t("steer · 다음 단계에 반영합니다", "steer · goes into the next step").into(), Instant::now()));
    let runner = runner.clone();
    tokio::spawn(async move { runner.steer(&text).await });
}

/// 응답이 끝난 뒤: 반영 못 한 steer 는 queue 앞으로, 멈췄으면 queue 를 입력창으로, 아니면 queue 의 다음 말로 새 턴
fn after_turn(app: &mut App, runner: &Arc<Backend>, tx: &mpsc::UnboundedSender<UiMsg>, stopped: bool) {
    let missed: Vec<(String, bool)> = app.steering.drain(..).map(|t| (t, true)).collect();
    app.queued.splice(0..0, missed);
    if app.queued.is_empty() {
        return;
    }
    if stopped {
        let texts: Vec<String> = app.queued.drain(..).map(|(t, _)| t).collect();
        let mut input = texts.join("\n");
        if !app.input.is_empty() {
            input = format!("{input}\n{}", app.input_text());
        }
        app.set_input(&input);
        app.flash = Some((
            t("멈춰서 대기열을 입력창으로 돌려놓았습니다", "stopped · queued messages are back in the input").into(),
            Instant::now(),
        ));
        return;
    }
    let (text, shown) = app.queued.remove(0);
    if !shown {
        app.push(Kind::User, text.clone());
    }
    let (full, images) = take_attachments(app, &text);
    app.turn_seq += 1;
    app.suggestion = None;
    start_turn(app, runner, tx, full, images);
}

/// 사용자 메시지 하나로 턴을 시작한다 (입력창·사용자 정의 명령·`/go`)
fn start_turn(
    app: &mut App,
    runner: &Arc<Backend>,
    tx: &mpsc::UnboundedSender<UiMsg>,
    text: String,
    images: Vec<xita_llm::Image>,
) {
    app.mark = app.entries.len();
    let cancel = Cancel::default();
    app.following = false;
    app.busy = Some((Some(cancel.clone()), Instant::now(), t("생각 중", "thinking").into()));
    app.turn = Some(metrics::Turn::start(Instant::now()));
    // 턴 시작 시각을 마지막 내 말에 적는다 (카드의 시각 메타 줄이 쓴다)
    if let Some(e) = app.entries.iter_mut().rev().find(|e| e.kind == Kind::User) {
        e.at = Some(now_ms());
        e.end = None;
    }
    let runner = runner.clone();
    let tx = tx.clone();
    let seq = app.turn_seq;
    tokio::spawn(async move {
        let events = tx.clone();
        let emit: xita_loop::SharedEmit = Arc::new(move |e: AgentEvent| {
            let _ = events.send(UiMsg::Agent(e));
        });
        // 턴 안에서 패닉해도 끝났다고 알려야 스피너가 멈춘다
        let res = std::panic::AssertUnwindSafe(runner.turn(&text, images, emit, &cancel))
            .catch_unwind()
            .await
            .map_err(|p| format!("xita bug: {}", xita_loop::panic_text(p.as_ref())))
            .and_then(|r| r.map_err(|e| e.to_string()));
        let done = res.as_ref().is_ok_and(|s| s.reason == "Completed");
        let _ = tx.send(UiMsg::TurnDone(res));
        // 끝까지 답한 턴 뒤에만 다음 말을 묻는다 (멈춤·오류 뒤에는 묻지 않는다)
        if done && let Some(text) = runner.suggest().await {
            let _ = tx.send(UiMsg::Suggestion(seq, text));
        }
    });
}

/// 데몬에 이 세션의 도는 턴이 있는지 뒤에서 확인한다 (화면을 막지 않는다). 있으면 [`UiMsg::Running`]
fn check_running(runner: &Arc<Backend>, tx: &mpsc::UnboundedSender<UiMsg>) {
    if !runner.is_remote() {
        return;
    }
    let runner = runner.clone();
    let tx = tx.clone();
    tokio::spawn(async move {
        if let Some(input) = runner.running_turn().await {
            let _ = tx.send(UiMsg::Running(input, None));
        }
    });
}

/* 붙은 턴의 사용자 말이 이미 그려졌나 (새, 2026-12-19)
 * 변경 전 정책: 대화 끝 줄이 그 사용자 말이면 그려진 것으로 봤다.
 * 변경 후 정책: 턴 도중 열면 데몬이 그 턴의 지금까지 기록(사용자 말·답·도구)을 준다. 턴 시작 시각(started, epoch ms)을 알면
 *   그 뒤 시각의 사용자 줄이 있는지로, 모르면(열 때 확인·옛 데몬) 가장 최근 사용자 줄이 그 말인지로 가린다.
 * 변경 이유: 긴 작업 도중 다시 열면 이전 대화가 안 보이던 것을 고치면서(데몬 view_now), 사용자 말이 끝에 한 번 더 붙지 않게.
 * 영향 범위: 도는 턴에 붙을 때 사용자 말 한 줄. xita 웹·데스크탑의 watch/turn 처리와 같다. */
fn turn_message_drawn(entries: &[Entry], input: &str, started: Option<u64>) -> bool {
    match started {
        Some(t) => entries.iter().any(|e| e.kind == Kind::User && e.at.is_some_and(|at| at >= t)),
        None => entries.iter().rev().find(|e| e.kind == Kind::User).is_some_and(|e| e.text == input),
    }
}

/* 데몬 대기열에 넣은 내 말은 이미 그렸다 (새, 2026-12-21)
 * 변경 전 정책: 바쁠 때 보낸 말은 409 로 거절돼 화면에서 빠졌다.
 * 변경 후 정책: 그 말은 데몬 대기열에 들어가고(202) 화면에는 보낸 때 그대로 그려져 있다. 데몬이 그 턴을 시작하면
 *   `join_running` 이 사용자 줄을 또 그리지 않게, 이 말을 이미 그린 것으로 두고 턴 시작 시각에 맞춰 카드 시계를 고친다.
 * 변경 이유: 화면이 숨어도 진행되는 데몬 대기열로 바꾸면서 같은 말이 두 번 보이지 않게 (소유자 2026-12-21).
 * 영향 범위: xita cli 가 데몬 세션에 바쁠 때 말을 보낸 경우의 사용자 줄 하나. */
fn take_daemon_queued(app: &mut App, input: &str) -> bool {
    let Some(i) = app.daemon_queued.iter().position(|q| q == input) else { return false };
    app.daemon_queued.remove(i);
    let now = now_ms();
    if let Some(e) = app.entries.iter_mut().rev().find(|e| e.kind == Kind::User && e.text == input) {
        e.at = Some(now);
        e.end = None;
    }
    true
}

/* 이미 도는 턴에 붙기 (새, 2026-12-05)
 * 변경 전 정책: 화면은 자기가 보낸 턴만 그렸다. 데몬 재시작 뒤 다시 연 화면은 도는 턴을 몰라 마지막 저장분에서 멈춘 것처럼 보였다.
 * 변경 후 정책: 쉬는 중이면 그 턴을 보낸 턴처럼 그린다 — 사용자 말(저장된 대화 끝에 없으면), 작업 중 표시, 이어지는 출력·질문 카드.
 *   Esc 는 보낸 턴처럼 그 턴을 멈춘다. 끝나면 저장된 대화로 다시 그린다. 이미 응답 중이면 무시한다.
 * 변경 이유: 사용자 2026-12-05 — 웹에서 답해 턴이 진행돼도 cli 는 /reload 해도 안 붙음.
 * 영향 범위: 데몬 세션을 연 TUI. 도는 턴이 없으면 아무 일도 없다. */
fn join_running(
    app: &mut App,
    runner: &Arc<Backend>,
    tx: &mpsc::UnboundedSender<UiMsg>,
    input: String,
    started: Option<u64>,
) {
    if app.busy.is_some() {
        return;
    }
    // 내가 데몬 대기열에 넣은 말은 보낼 때 이미 그렸다 — 다시 그리지 않는다
    if !take_daemon_queued(app, &input) && !turn_message_drawn(&app.entries, &input, started) {
        app.push(Kind::User, input.clone());
    }
    app.push(Kind::Notice, tr!("↻ 도는 중인 턴에 붙었습니다", "↻ joined the turn that is running"));
    app.mark = app.entries.len();
    let cancel = Cancel::default();
    app.following = true;
    app.busy = Some((Some(cancel.clone()), Instant::now(), t("이어 받는 중", "following").into()));
    app.turn = Some(metrics::Turn::start(Instant::now()));
    let runner = runner.clone();
    let tx = tx.clone();
    tokio::spawn(async move {
        let events = tx.clone();
        let emit: xita_loop::SharedEmit = Arc::new(move |e: AgentEvent| {
            let _ = events.send(UiMsg::Agent(e));
        });
        let res = std::panic::AssertUnwindSafe(runner.follow_turn(&input, emit, &cancel))
            .catch_unwind()
            .await
            .map_err(|p| format!("xita bug: {}", xita_loop::panic_text(p.as_ref())))
            .and_then(|r| r.map_err(|e| e.to_string()));
        let _ = tx.send(UiMsg::TurnDone(res));
    });
}

/// 화면 루프에서 백엔드 상태를 기다리는 최대 시간
const VIEW_WAIT: Duration = Duration::from_secs(3);

/*
 * 변경 전 정책: 턴·명령이 끝나면 화면 루프가 백엔드 상태(view)를 끝없이 기다렸다.
 * 변경 후 정책: 3초까지만 기다린다. 못 받으면 상태 갱신을 건너뛰고 잠깐 알린다 (다음 턴·명령 때 다시 받는다).
 * 변경 이유: 데몬 쪽 턴이 아직 세션을 잡고 있으면(스트림이 끊기거나 오래 걸리는 도구 중) 그동안 화면 전체가 멈췄다 (사용자 지적: 실행 중 프리징).
 * 영향 범위: 턴·명령이 끝난 뒤의 상태 줄·모델 목록 갱신. 3초 안에 오면 그대로다.
 */
async fn view_briefly(app: &mut App, runner: &Backend) -> Option<View> {
    match tokio::time::timeout(VIEW_WAIT, runner.view()).await {
        Ok(v) => v.ok(),
        Err(_) => {
            app.flash = Some((
                t(
                    "상태를 아직 못 받아 왔다 · 다음 응답 때 갱신",
                    "status not ready yet; it refreshes on the next reply",
                )
                .into(),
                Instant::now(),
            ));
            None
        }
    }
}

/// 명령이 패닉했을 때의 결과 (끝났다고 알려야 바쁨 표시가 풀린다)
fn crashed(p: Box<dyn std::any::Any + Send>) -> CommandResult {
    CommandResult { lines: vec![format!("! xita bug: {}", xita_loop::panic_text(p.as_ref()))], ..Default::default() }
}

/// 슬래시 명령을 백엔드에서 돌린다. 화면에는 결과가 나올 때 명령과 함께 찍는다 (선택기만 띄우면 찍지 않는다).
fn run_command(app: &mut App, runner: &Arc<Backend>, tx: &mpsc::UnboundedSender<UiMsg>, line: String) {
    app.busy = Some((None, Instant::now(), line.clone()));
    let runner = runner.clone();
    let tx = tx.clone();
    tokio::spawn(async move {
        let res = std::panic::AssertUnwindSafe(runner.command(&line)).catch_unwind().await.unwrap_or_else(crashed);
        let _ = tx.send(UiMsg::CommandDone(line, res));
    });
}

async fn on_ui_msg(app: &mut App, msg: UiMsg, runner: &Arc<Backend>, tx: &mpsc::UnboundedSender<UiMsg>) {
    match msg {
        UiMsg::Image(Ok(img)) => {
            app.flash = None;
            attach_image(app, img);
        }
        UiMsg::Image(Err(e)) => app.flash = Some((format!("! {e}"), Instant::now())),
        UiMsg::Agent(e) => {
            let now = Instant::now();
            if let Some(t) = app.turn.as_mut() {
                t.on_event(&e, now);
            }
            // 추론이 아닌 이벤트가 오면 이어 받던 추론의 걸린 시간을 적는다
            if !matches!(e, AgentEvent::Reasoning(_)) {
                finish_reasoning(app, now);
            }
            match e {
                AgentEvent::Text(t) => {
                    app.retry_until = None;
                    app.stream(Kind::Assistant, &t);
                    set_phase(app, xita_harness::i18n::t("답하는 중", "answering"));
                }
                AgentEvent::Reasoning(t) => {
                    app.retry_until = None;
                    app.stream(Kind::Reasoning, &t);
                    let at = app.entries.len().saturating_sub(1);
                    if app.reasoning_since.is_none_or(|(i, _)| i != at) {
                        finish_reasoning(app, now);
                        app.reasoning_since = Some((at, now));
                    }
                    set_phase(app, xita_harness::i18n::t("추론 중", "reasoning"));
                }
                AgentEvent::ToolCall(c) => {
                    // 질문(`ask_user`): 읽을 수 있는 인자면 질문 카드를 띄운다 (같은 id 가 다시 오면 하나만)
                    let asks = (c.name == xita_harness::questions::TOOL && !app.questions.iter().any(|q| q.id == c.id))
                        .then(|| parse_ask(&c.arguments))
                        .flatten();
                    let (args, path) = call_view(&c.arguments);
                    let args: String = args.chars().take(160).collect();
                    app.push_tool_call(format!("→ {} {args}", c.name), path);
                    app.running.push(c.name);
                    set_phase(app, t("실행 중", "running"));
                    if let Some(asks) = asks {
                        notify(app, t("질문에 답을 기다립니다", "waiting for your answer to a question"));
                        app.arrivals += 1;
                        app.questions.push_back(QuestionCard::new(c.id, app.arrivals, asks));
                        set_phase(app, t("질문 대기", "waiting for an answer"));
                    }
                }
                AgentEvent::ToolResult { call_id, name, outcome, content } => {
                    if let Some(i) = app.running.iter().position(|n| *n == name) {
                        app.running.remove(i);
                    }
                    // 이 호출의 질문 카드는 결과가 오면 닫는다 (다른 화면에서 답했거나 도구가 끝났다)
                    app.questions.retain(|q| q.id != call_id);
                    // agent 결과 꼬리의 "session <id>]" 로 그 자식 하위 줄을 끝낸다 (백그라운드 시작 안내문은 끝나지 않았으니 남긴다)
                    if name == "agent" {
                        app.subs.retain(|s| !content.contains(&format!("session {}]", s.session)));
                    }
                    match (name.as_str(), outcome) {
                        ("edit_file" | "write_file", Outcome::Ok) => app.push_tool(Kind::Diff, format!("← {content}")),
                        // 할 일 목록은 진행을 보라고 펼쳐 둔다 (push_tool 이 묶음을 펼친다)
                        ("todo_write", Outcome::Ok) => app.push_tool(Kind::Tool, format!("← {content}")),
                        _ => {
                            let kind = if outcome == Outcome::Ok { Kind::Tool } else { Kind::Error };
                            app.push_tool(kind, tool_result_text(&name, outcome, &content));
                        }
                    }
                    /* 자동 백업 안내 (새)
                     * 변경 전 정책: 도구 결과는 접힌 묶음 안에만 보였다.
                     * 변경 후 정책: auto 모드가 git 명령 전에 자동 백업을 했으면(결과가 백업 안내로 시작) 그 안내를 대화에 한 번 더 보인다.
                     * 변경 이유: 무엇을 어디에 남겼고 어떻게 되돌리는지 펼치지 않아도 보이게 (소유자 2026-11-13).
                     * 영향 범위: 백업 안내가 붙은 도구 결과만. 도구 묶음은 거기서 끊긴다. */
                    if content.starts_with(xita_harness::git_backup::MARK) {
                        app.push(Kind::Notice, content.split("\n\n").next().unwrap_or_default().to_string());
                    }
                }
                /* 서브에이전트 진행 (변경)
                 * 변경 전 정책: subagent/start·subagent/progress 줄이 기본 접힘 도구 묶음 안에 들어가, 직접 펼치지 않으면
                 *   갱신이 보이지 않았고 도구 이름만 표시됐다.
                 * 변경 후 정책: subagent/start 가 오면 도구 묶음을 자동으로 펼쳐(todo_write 와 같은 방식) 진행 줄이 바로
                 *   보이게 하고, subagent/progress 의 작업 대상 요약(detail)까지 함께 갱신한다.
                 * 변경 이유: 서브에이전트가 무엇을 하는지 클릭 없이 실시간으로 보이게.
                 * 영향 범위: TUI 도구 묶음 펼침과 서브에이전트 진행 줄 표시. 묶음 머리 줄 집계는 그대로. */
                AgentEvent::SubagentStart { session, kind, description } => {
                    let label = if description.is_empty() { kind.clone() } else { description };
                    app.push_tool(Kind::Tool, tr!("▸ {label} · 시작", "▸ {label} · started"));
                    let group = app.entries.len().saturating_sub(1);
                    if let Some(g) = app.entries.get_mut(group).filter(|g| g.is_tool_group()) {
                        g.open = true;
                        g.cache = None;
                        let child = g.children.len().saturating_sub(1);
                        app.subs.push(SubLine { session, label, group, child });
                    }
                    set_phase(app, t("하위 작업 진행 중", "subtasks running"));
                }
                AgentEvent::SubagentProgress { session, steps, tool_calls, last_tool, detail } => {
                    if let Some(sub) = app.subs.iter_mut().find(|s| s.session == session)
                        && let Some(g) = app.entries.get_mut(sub.group)
                        && let Some(c) = g.children.get_mut(sub.child)
                    {
                        let tool = if last_tool.is_empty() {
                            String::new()
                        } else if detail.is_empty() {
                            last_tool
                        } else {
                            format!("{last_tool} {detail}")
                        };
                        c.text = if tool.is_empty() {
                            tr!("▸ {} · {}단계 · {}도구", "▸ {} · {} steps · {} tools", &sub.label, steps, tool_calls)
                        } else {
                            tr!(
                                "▸ {} · {}단계 · {}도구 · {}",
                                "▸ {} · {} steps · {} tools · {}",
                                &sub.label,
                                steps,
                                tool_calls,
                                &tool
                            )
                        };
                        c.cache = None;
                        g.cache = None;
                    }
                }
                AgentEvent::RequestError { attempt, code, message } => {
                    let m: String = message.chars().take(160).collect();
                    app.push(Kind::Notice, tr!("! 시도 {attempt} {code:?}: {m}", "! attempt {attempt} {code:?}: {m}"));
                }
                AgentEvent::Notice { text } => {
                    app.push(Kind::Notice, &text);
                }
                AgentEvent::Retry { attempt, delay_ms } => {
                    // 실패한 시도에서 흘린 글을 걷어 낸다: 다시 보내면 처음부터 다시 온다
                    let notices: Vec<Entry> = app
                        .entries
                        .drain(app.mark.min(app.entries.len())..)
                        .filter(|e| e.kind == Kind::Notice)
                        .collect();
                    app.entries.extend(notices);
                    app.streaming = None;
                    app.mark = app.entries.len();
                    app.retry_until = Some(Instant::now() + Duration::from_millis(delay_ms));
                    set_phase(app, &tr!("재시도 {}", "retry {}", attempt + 1));
                }
                AgentEvent::Fallback { from, to, reason } => {
                    let r: String = reason.chars().take(120).collect();
                    app.push(
                        Kind::Notice,
                        tr!("↪ {from} 실패 ({r}) · {to} 로 이어서", "↪ {from} failed ({r}) · continuing with {to}"),
                    );
                    app.streaming = None;
                    app.mark = app.entries.len();
                    if let Some((p, m)) = to.split_once('/') {
                        show_answering_model(&mut app.status, p, m);
                    }
                    set_phase(app, &tr!("{to} 로 전환", "switched to {to}"));
                }
                AgentEvent::ApprovalRequest { id, name, summary, scope } => {
                    notify(app, &tr!("{name} 실행 승인을 기다립니다", "waiting for approval: {name}"));
                    app.arrivals += 1;
                    app.approvals.push_back(PendingApproval { id, name, summary, scope, seq: app.arrivals });
                    if app.approvals.len() == 1 {
                        app.approval_pick = first_pick(app);
                    }
                    set_phase(app, t("승인 대기", "waiting for approval"));
                }
                /* 답이 와서 닫힌 카드 (새, 2026-11-16)
                 * 변경 전 정책: 다른 화면(웹·데스크탑)이 먼저 답해도 이 승인·질문 카드는 도구 결과(승인은 도구가 끝날 때)까지 남았다.
                 * 변경 후 정책: 데몬의 `card/closed` 를 받으면 그 id 의 카드를 닫는다. 맨 앞 승인이었으면 고르던 번호·메모를 처음으로.
                 * 변경 이유: 남은 리스크 정리 — 답이 끝난 카드가 남지 않게 (소유자 2026-11-16).
                 * 영향 범위: 데몬에 붙은(Remote) xita cli 의 카드. 이 화면이 먼저 답했으면 이미 빠져 있어 아무 일도 없다. */
                AgentEvent::CardClosed { id, .. } => {
                    let front = app.approvals.front().is_some_and(|a| a.id == id);
                    app.approvals.retain(|a| a.id != id);
                    if front {
                        app.approval_pick = first_pick(app);
                        app.approval_note = None;
                    }
                    app.questions.retain(|q| q.id != id);
                }
                AgentEvent::Steered { text } => {
                    if let Some(i) = app.steering.iter().position(|t| *t == text) {
                        app.steering.remove(i);
                    }
                    set_phase(app, t("steer 반영", "steer applied"));
                }
                AgentEvent::StopBlocked { reason } => {
                    let first = reason.lines().next().unwrap_or_default().chars().take(160).collect::<String>();
                    app.push(Kind::Notice, tr!("↺ 종료 전 점검: {first}", "↺ check before finishing: {first}"));
                    set_phase(app, t("점검 중", "checking"));
                }
                AgentEvent::StepStart { .. } => {
                    app.streaming = None;
                    app.mark = app.entries.len();
                    set_phase(app, t("생각 중", "thinking"));
                }
                AgentEvent::StepEnd { usage, .. } => {
                    if usage.input_tokens > 0 {
                        app.status.ctx_used = usage.input_tokens;
                        app.status.ctx_estimated = false;
                        app.status.cache_read = usage.cache_read_tokens;
                    }
                }
                AgentEvent::SessionHandoff { from, to } => {
                    // 자동 handoff (새, 2026-11-20): 컨텍스트 한도로 새 세션에서 이어간다 — 화면의 세션 id 를 바꾼다
                    app.status.session = to.clone();
                    app.push(
                        Kind::Notice,
                        tr!(
                            "컨텍스트 한도 — 새 세션에서 이어갑니다 ({from} → {to})",
                            "context limit — continuing in a new session ({from} → {to})"
                        ),
                    );
                }
                AgentEvent::TurnStart { .. } | AgentEvent::TurnEnd { .. } => {}
            }
        }
        UiMsg::Suggestion(seq, text) => {
            if seq == app.turn_seq && app.busy.is_none() {
                app.suggestion = Some(text);
            }
        }
        UiMsg::TurnDone(res) => {
            finish_reasoning(app, Instant::now());
            settle_tool_groups(app);
            // 턴 끝 시각을 마지막 내 말에 적는다 (카드의 시작–끝·소요 메타 줄)
            if let Some(e) = app.entries.iter_mut().rev().find(|e| e.kind == Kind::User) {
                e.end = Some(now_ms());
            }
            app.busy = None;
            app.running.clear();
            // 데몬 대기열에 넣은 내 말(202)은 이미 화면에 있다 — 데몬이 그 턴을 시작할 때 다시 그리지 않게 기억한다 (2026-12-21)
            if runner.take_queued()
                && let Some(text) = app.entries.iter().rev().find(|e| e.kind == Kind::User).map(|e| e.text.clone())
            {
                app.daemon_queued.push(text);
            }
            app.subs.clear();
            app.approvals.clear();
            app.approval_pick = 1;
            app.approval_note = None;
            // 턴이 끝나면 남은 질문 카드도 닫는다 (도구가 이미 돌아왔다)
            app.questions.clear();
            app.retry_until = None;
            if let Some(t) = app.turn.as_mut() {
                t.finish(Instant::now(), res.as_ref().ok().map(|s| &s.usage));
            }
            /*
             * 변경 전 정책: 턴이 끝나면 화면에 쌓인 실시간 출력을 그대로 두었다.
             * 변경 후 정책: 턴 도중 데몬이 다시 시작돼 다시 붙은 턴이면(take_resync) 저장된 대화로 화면을 다시 그린다.
             * 변경 이유: 끊겼다 다시 붙는 몇 초 사이의 출력이 화면에서 빠진다 — 저장된 대화가 정본이다 (사용자 2026-12-04).
             * 영향 범위: 데몬 재시작을 건너 이어진 턴의 끝에서만. 보통 턴은 그대로.
             */
            if runner.take_resync()
                && let Some(v) = view_briefly(app, runner).await
            {
                app.entries.clear();
                app.reasoning_since = None;
                app.scroll_top = None;
                load_transcript(app, &v.transcript);
            }
            match &res {
                Ok(s) => {
                    let show_effort = s.effort_downgrade != app.effort_noted;
                    if show_effort {
                        app.effort_noted = s.effort_downgrade.clone();
                    }
                    if let Some(note) = turn_note(s, show_effort) {
                        app.push(Kind::Notice, note);
                    }
                    if app.status.mode == "plan" && s.reason == "Completed" {
                        app.push(
                            Kind::Notice,
                            tr!(
                                "계획대로 진행하려면 /go (ask 로 하려면 /go ask)",
                                "to carry out the plan: /go (or /go ask)"
                            ),
                        );
                    }
                }
                /* 409 를 받으면 도는 턴에 붙는다 (새, 2026-12-05)
                 * 변경 전 정책: 409(이 세션에 다른 턴이 돈다)를 오류 줄로만 보였다. 보낸 말은 사라졌고 도는 턴은 보이지 않았다.
                 * 변경 후 정책: 보낸 말을 입력창에 돌려놓고(비어 있을 때) 도는 턴을 확인해 붙는다.
                 * 변경 이유: 사용자 2026-12-05 — 재시작 뒤 cli 를 다시 열어도 409 로 진행이 안 됨.
                 * 영향 범위: 데몬 세션의 턴 시작이 409 일 때만. */
                Err(e) if e.starts_with("409") => {
                    app.push(
                        Kind::Notice,
                        tr!(
                            "이 대화에 이미 도는 턴이 있어 보내지 못했습니다. 그 턴에 붙고, 보낸 말은 입력창에 돌려놓았습니다",
                            "another turn is already running in this conversation. Joining it; your message is back in the input"
                        ),
                    );
                    if app.input.is_empty()
                        && let Some(last) = app.history.last().cloned()
                    {
                        app.set_input(&last);
                    }
                    check_running(runner, tx);
                }
                // 따라가던 남의 턴은 붙기 전에 끝났거나 이어 받지 못해도 오류가 아니다 — 저장된 대화로 다시 그렸다
                Err(_) if app.following => app.push(
                    Kind::Notice,
                    tr!(
                        "↻ 따라가던 턴이 끝났습니다 (저장된 대화로 다시 그림)",
                        "↻ the followed turn ended (redrawn from the saved conversation)"
                    ),
                ),
                Err(e) => app.push(Kind::Error, format!("! {e}")),
            }
            app.following = false;
            notify(app, &tr!("응답이 끝났습니다", "the reply is done"));
            if let Some(v) = view_briefly(app, runner).await {
                set_view(app, v);
            }
            let stopped = !matches!(&res, Ok(s) if s.reason != "Cancelled");
            after_turn(app, runner, tx, stopped);
        }
        UiMsg::Running(input, started) => join_running(app, runner, tx, input, started),
        UiMsg::Answered(line, res) => match res {
            Ok(true) => app.push(Kind::Notice, line),
            Ok(false) => app.push(Kind::Notice, stale_answer_line()),
            Err(e) => app.push(Kind::Error, format!("! {e}")),
        },
        UiMsg::CommandDone(_, res) if app.oneshot => {
            app.busy = None;
            app.outcome = res.lines;
            app.exit = true;
        }
        UiMsg::CommandDone(line, res) => {
            app.busy = None;
            let said = !res.lines.is_empty();
            let view: View = view_briefly(app, runner).await.unwrap_or_default();
            if res.clear_screen {
                clear_transcript(app);
            }
            // /fork 는 같은 대화를 복사한 것이라 다시 그리지 않는다
            if res.session_changed && !line.starts_with("/fork") {
                // 이어가는 세션의 기록으로 대화 영역을 바꾼다
                app.entries.clear();
                app.reasoning_since = None;
                app.scroll_top = None;
                app.turn = None;
                load_transcript(app, &view.transcript);
            }
            match res.pick {
                // Shift+Tab 모드 전환은 대화 기록에 남기지 않고 잠깐 띄운다
                _ if line == "/mode next" => {
                    app.flash = res.lines.first().map(|l| (l.clone(), Instant::now()));
                }
                Some(p) if !p.items.is_empty() => app.picker = Some(Picker::new(p)),
                _ if !res.lines.is_empty() => {
                    app.push(Kind::User, line.clone());
                    for l in res.lines {
                        let kind = if l.starts_with('!') { Kind::Error } else { Kind::Notice };
                        app.push(kind, l);
                    }
                }
                _ => {}
            }
            app.exit |= res.exit;
            set_view(app, view);
            if let Some(fill) = res.fill {
                app.set_input(&fill);
            }
            // 사용자 정의 명령·`/go`: 친 명령을 남기고 펼친 글을 보낸다
            if let Some(text) = res.submit {
                if !said {
                    app.push(Kind::User, line);
                }
                app.turn_seq += 1;
                start_turn(app, runner, tx, text, vec![]);
            }
        }
    }
}

/// 도구 결과: 머리 한 줄 + 내용 (화면에서는 접혀 있다가 클릭하면 상자로 펼친다)
fn tool_result_text(name: &str, outcome: Outcome, content: &str) -> String {
    /// 펼쳐 볼 수 있는 줄 수 (아주 긴 출력은 끝을 자른다)
    const KEEP: usize = 2_000;
    let lines: Vec<&str> = content.lines().collect();
    let mut out = tr!(
        "← {name} {outcome:?} · {}줄 {}자",
        "← {name} {outcome:?} · {} lines {} chars",
        commas(content.lines().count() as u64),
        commas(content.chars().count() as u64)
    );
    for l in lines.iter().take(KEEP) {
        let cut: String = l.chars().take(400).collect();
        out.push_str(&format!("\n{cut}{}", if l.chars().count() > 400 { "…" } else { "" }));
    }
    if lines.len() > KEEP {
        out.push_str(&tr!("\n… +{}줄", "\n… +{} lines", commas((lines.len() - KEEP) as u64)));
    }
    out
}

/* 도구 묶음 머리 줄 (변경)
 * 변경 전 정책: 머리 줄에 쓴 도구 이름을 최대 4종까지 나열했다("도구 5개 · read_file×3 · shell×2").
 * 변경 후 정책: 머리 줄은 개수(와 실패 수)만 보인다("도구 5개 · 1개 실패"). 이름은 펼쳐서 본다.
 * 변경 이유: 나열이 지저분하다 — 펼치면 상세가 있으니 (소유자 2026-11-10).
 * 영향 범위: TUI 도구 묶음 머리 줄 표시만. */
/* 도구 묶음 머리 줄 — 종류별 (변경)
 * 변경 전 정책: "도구 5개 · 1개 실패" 처럼 모든 도구를 한 개수로 셌다.
 * 변경 후 정책: 도구 이름으로 종류를 나눠 센다 (종류는 [`tool_class`]).
 *   탐색 "{n}건 탐색 중"/"{n}건 탐색함" · 실행 "명령 {n}개 실행 중"/"명령 {n}개 실행함" ·
 *   수정 "파일 {n}개 수정 중"/"파일 {n}개 수정함" (n = 인자 path 의 서로 다른 값 수, path 를 못 읽은 호출은 하나씩) ·
 *   위임 "하위 작업 {n}개 진행 중"/"하위 작업 {n}개 마침" · 기타 "도구 {n}개 쓰는 중"/"도구 {n}개 씀".
 *   개수는 호출 수, 호출 없이 결과만 있으면(이어가기) 결과 수. 결과 없는 호출이 있으면 진행형, 아니면 완료형.
 *   0개 종류는 빼고 탐색·실행·수정·위임·기타 순서로 " · " 로 잇는다. 실패가 있으면 " · {m}개 실패".
 *   아무 것도 못 세면 "도구 1개 씀". `settled` 면(턴이 끝남) 결과를 못 받은 호출이 있어도 완료형으로 쓴다.
 *   xita 웹(app.js)·xita 데스크탑(ChatModels.swift)이 같은 규칙·같은 문구로 옮겨 쓴다 — 바꾸면 셋을 같이 바꾼다.
 * 변경 이유: 접힌 머리만 보고도 무엇을 했는지 알게.
 * 영향 범위: TUI 도구 묶음 머리 줄 표시만. 묶음 펼침·결과·세션 기록은 그대로. */
/// 도구 묶음 머리 줄: "3건 탐색함 · 명령 1개 실행함 · 1개 실패"
fn tool_group_header(children: &[Entry], settled: bool) -> String {
    let calls: Vec<&Entry> = children.iter().filter(|c| c.text.starts_with("→ ")).collect();
    let results: Vec<&Entry> = children.iter().filter(|c| c.text.starts_with("← ")).collect();
    let failed = children.iter().filter(|c| c.kind == Kind::Error).count();
    let running = !settled && calls.len() > results.len();
    // (종류, 개수) — 호출이 있으면 호출로, 없으면 결과로 센다
    let mut counts = [0usize; 5];
    let mut paths: Vec<&str> = Vec::new();
    let counted = if calls.is_empty() { &results } else { &calls };
    for c in counted {
        let class = tool_class(c);
        if class == ToolClass::Edit
            && let Some(p) = c.path.as_deref()
        {
            if !paths.contains(&p) {
                paths.push(p);
                counts[class as usize] += 1;
            }
            continue;
        }
        counts[class as usize] += 1;
    }
    let n = |i: usize| commas(counts[i] as u64);
    let mut parts = Vec::new();
    for class in [ToolClass::Explore, ToolClass::Run, ToolClass::Edit, ToolClass::Delegate, ToolClass::Other] {
        let i = class as usize;
        if counts[i] == 0 {
            continue;
        }
        parts.push(match (class, running) {
            (ToolClass::Explore, true) => tr!("{}건 탐색 중", "exploring {}", n(i)),
            (ToolClass::Explore, false) => tr!("{}건 탐색함", "explored {}", n(i)),
            (ToolClass::Run, true) => tr!("명령 {}개 실행 중", "running {} command(s)", n(i)),
            (ToolClass::Run, false) => tr!("명령 {}개 실행함", "ran {} command(s)", n(i)),
            (ToolClass::Edit, true) => tr!("파일 {}개 수정 중", "editing {} file(s)", n(i)),
            (ToolClass::Edit, false) => tr!("파일 {}개 수정함", "edited {} file(s)", n(i)),
            (ToolClass::Delegate, true) => tr!("하위 작업 {}개 진행 중", "{} subtask(s) running", n(i)),
            (ToolClass::Delegate, false) => tr!("하위 작업 {}개 마침", "{} subtask(s) done", n(i)),
            (ToolClass::Other, true) => tr!("도구 {}개 쓰는 중", "using {} tool(s)", n(i)),
            (ToolClass::Other, false) => tr!("도구 {}개 씀", "used {} tool(s)", n(i)),
        });
    }
    let mut out = if parts.is_empty() { tr!("도구 1개 씀", "used 1 tool") } else { parts.join(" · ") };
    if failed > 0 {
        out.push_str(&tr!(" · {}개 실패", " · {} failed", commas(failed as u64)));
    }
    out
}

/// 도구 묶음 머리 줄의 종류 (배열 번호 = 머리 줄 순서)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ToolClass {
    Explore = 0,
    Run = 1,
    Edit = 2,
    Delegate = 3,
    Other = 4,
}

/// 탐색으로 세는 도구 (xita 웹·xita 데스크탑과 같은 목록)
const EXPLORE_TOOLS: &[&str] = &[
    "read_file",
    "grep",
    "glob",
    "web_search",
    "web_fetch",
    "context_recall",
    "memory_read",
    "skill",
    "clock",
    "job_output",
    "xita_work",
    "xita_records",
    "xita_projects",
    "xita_store_listing",
    "xita_marketing",
];

/// 묶음 안 항목(`→ 이름 …` · `← 이름 …`)의 종류. 성공한 수정 결과(diff)는 첫 낱말이 도구 이름이 아니라 수정이다.
fn tool_class(c: &Entry) -> ToolClass {
    if c.kind == Kind::Diff {
        return ToolClass::Edit;
    }
    let rest = c.text.strip_prefix("→ ").or_else(|| c.text.strip_prefix("← ")).unwrap_or(&c.text);
    let name = rest.split_whitespace().next().unwrap_or_default();
    match name {
        n if EXPLORE_TOOLS.contains(&n) => ToolClass::Explore,
        "shell" | "job_kill" => ToolClass::Run,
        "edit_file" | "write_file" => ToolClass::Edit,
        "agent" => ToolClass::Delegate,
        _ => ToolClass::Other,
    }
}

/// 턴이 끝나면 결과를 못 받은 호출이 남은 묶음(예: 묶음이 중간에 끊긴 경우)도 완료형 머리 줄로 바꾼다
fn settle_tool_groups(app: &mut App) {
    for e in app.entries.iter_mut().filter(|e| e.is_tool_group()) {
        e.text = tool_group_header(&e.children, true);
    }
}

/// 이어 받던 추론 항목에 걸린 시간을 적는다 (다시 그리게 캐시를 비운다)
fn finish_reasoning(app: &mut App, now: Instant) {
    let Some((i, since)) = app.reasoning_since.take() else { return };
    if let Some(e) = app.entries.get_mut(i).filter(|e| e.kind == Kind::Reasoning) {
        e.took = Some(now.saturating_duration_since(since));
        e.cache = None;
    }
}

/// 바로 앞 항목이 같은 글의 오류인가 (같은 오류를 연달아 쌓지 않는다)
fn repeats_error(prev: Option<&Entry>, kind: Kind, text: &str) -> bool {
    kind == Kind::Error && prev.is_some_and(|p| p.kind == Kind::Error && p.text == text)
}

/* 도구 호출 인자 표시 (변경)
 * 변경 전 정책: 도구 호출 인자를 받은 글 그대로 앞 160자까지 보였다 (키·비밀번호·긴 파일 내용도 그대로).
 * 변경 후 정책: 인자가 JSON 이면 키를 소문자로 바꾸고 `-` 를 `_` 로 바꾼 뒤 token|secret|password|passwd|api_key|apikey|
 *   authorization|cookie 와 같거나 `_` + 그 이름으로 끝나면(`github_token`·`x_api_key`, `max_tokens` 는 아님) 값을
 *   "[redacted]", 키가 content|old_string|new_string 이고 글이 80자를 넘으면 "[N자]" 로
 *   바꿔 보인다 (안쪽 객체·배열까지). JSON 이 아니면 그대로. 인자 `path` 는 묶음 머리 줄 수정 파일 세기에 돌려준다.
 * 변경 이유: 화면에 비밀값·긴 본문이 쏟아지지 않게 (xita 웹·xita 데스크탑과 같은 규칙).
 * 영향 범위: TUI 도구 호출 줄 표시만. 모델에 보내는 인자·세션 기록은 그대로다.
 */
fn call_view(arguments: &str) -> (String, Option<String>) {
    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return (arguments.to_string(), None);
    };
    let path = v.get("path").and_then(|p| p.as_str()).map(str::to_string);
    mask_args(&mut v);
    (v.to_string(), path)
}

/// 가릴 비밀 키 이름 (소문자). 키가 이 이름이거나 `_` + 이 이름으로 끝나면 가린다
const SECRET_KEYS: [&str; 8] =
    ["token", "secret", "password", "passwd", "api_key", "apikey", "authorization", "cookie"];

/// 비밀 키인가: 소문자·`-`→`_` 로 맞춘 키가 이름과 같거나 `_이름` 으로 끝난다 (`max_tokens` 처럼 이름이 낱말 안에 든 것은 아니다)
fn secret_key(k: &str) -> bool {
    let key = k.to_lowercase().replace('-', "_");
    SECRET_KEYS.iter().any(|s| key == *s || key.ends_with(&format!("_{s}")))
}

fn mask_args(v: &mut serde_json::Value) {
    use serde_json::Value;
    match v {
        Value::Object(map) => {
            for (k, val) in map.iter_mut() {
                let key = k.to_lowercase();
                if secret_key(k) {
                    *val = Value::String("[redacted]".into());
                } else if matches!(key.as_str(), "content" | "old_string" | "new_string")
                    && let Some(n) = val.as_str().map(|s| s.chars().count()).filter(|n| *n > 80)
                {
                    *val = Value::String(tr!("[{}자]", "[{} chars]", commas(n as u64)));
                } else {
                    mask_args(val);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(mask_args),
        _ => {}
    }
}

/// 턴이 평소와 다르게 끝났을 때만 대화 영역에 남길 한 줄 (평소 수치는 메트릭 줄에 있다).
/// `effort_note` 는 이번 턴에 다운그레이드 안내를 처음(또는 바뀌어) 알릴 때만 true — 매 턴 반복은 시끄럽다
fn turn_note(s: &Summary, effort_note: bool) -> Option<String> {
    let mut notes = Vec::new();
    match s.reason.as_str() {
        "Completed" => {}
        "Cancelled" => notes.push(t("멈춤", "stopped").to_string()),
        "MaxSteps" => notes.push(tr!(
            "step 한도({})에 걸려 멈춤 · \"계속\" 이라고 보내면 이어서 한다",
            "stopped at the step limit ({}) · send \"continue\" to go on",
            s.steps
        )),
        "Repeating" => notes.push(
            t(
                "같은 호출을 같은 결과로 반복해서 멈춤 · \"계속\" 이라고 보내면 이어서 한다",
                "stopped: the same call kept returning the same result · send \"continue\" to go on",
            )
            .to_string(),
        ),
        other => notes.push(other.to_string()),
    }
    if effort_note && let Some((want, sent)) = &s.effort_downgrade {
        notes.push(tr!("effort {want} 미지원 → {sent}", "effort {want} unsupported → {sent}"));
    }
    if let Some((n, before, after)) = s.compacted {
        notes.push(tr!(
            "압축됨({n}개 요약, ~{} → ~{} 토큰)",
            "compacted ({n} summarized, ~{} → ~{} tokens)",
            metrics::tokens(before),
            metrics::tokens(after)
        ));
    }
    (!notes.is_empty()).then(|| notes.join(" · "))
}

/*
 * 변경 전 정책: 상태 줄의 provider·모델은 세션 선택(view)만 보였다. 사용량 한도 등으로 폴백 카드에서 다른 모델을 골라
 *   이어가도 그 턴 내내 막힌 모델이 보였다.
 * 변경 후 정책: `request/fallback` 을 받으면 바로 넘어간 모델로 바꾼다. 폴백은 그 턴만이라(다음 턴은 원래 모델부터)
 *   턴이 끝나면 전처럼 view 의 세션 선택으로 돌아간다. provider 가 바뀌면 그 provider 의 api 는 이 화면이 모르므로
 *   비워서 숨긴다 (턴 끝 view 가 다시 채운다).
 * 변경 이유: 폴백 모델로 작업이 도는데 터미널 상태 줄은 이전 모델 그대로 보였다 (사용자 2026-12-18).
 * 영향 범위: 폴백 턴 동안의 TUI 상태 줄 provider·model·api 표시만. 세션 선택·다음 턴 모델·요청은 그대로.
 */
fn show_answering_model(status: &mut Status, provider: &str, model: &str) {
    if status.provider != provider {
        status.api.clear();
    }
    status.provider = provider.to_string();
    status.model = model.to_string();
}

fn set_view(app: &mut App, v: View) {
    app.status = v.status;
    app.models = v.models;
    app.sessions = v.sessions;
    app.profiles = v.profiles;
    app.commands = v.commands;
    app.title = v.title;
    // 화면 언어는 명령을 돈 쪽(이 프로세스 또는 데몬)의 설정을 따른다
    if let Some(lang) = xita_harness::i18n::Lang::parse(&v.language)
        && lang != xita_harness::i18n::current()
    {
        xita_harness::i18n::set(lang);
        for e in &mut app.entries {
            e.cache = None;
            // 도구 묶음 안 항목 캐시도 언어가 바뀌면 다시 그린다
            for c in &mut e.children {
                c.cache = None;
            }
        }
    }
}

fn set_phase(app: &mut App, phase: &str) {
    if let Some((_, _, p)) = &mut app.busy {
        *p = phase.to_string();
    }
}

/// 명령 팝업 한 줄
#[derive(Debug, Clone, PartialEq)]
struct Item {
    /// Enter: 이 내용으로 바로 실행
    fill: String,
    /// Tab: 입력창에 채우기만 (인자를 이어 칠 수 있게)
    tab: String,
    label: String,
    about: String,
    /// `@` 경로 완성: Enter·Tab 모두 `fill` 로 채우기만 하고(보내지 않는다) 커서를 이 자리(글자 번호)에 둔다
    complete: Option<usize>,
}

fn popup_items(app: &App) -> Vec<Item> {
    let text = app.input_text();
    if app.pick_closed.as_deref() == Some(text.as_str()) {
        return vec![];
    }
    let items = suggest(&text, &app.models, &app.sessions, &app.commands);
    if !items.is_empty() {
        return items;
    }
    at_items(app)
}

/*
 * 변경 전 정책: 파일 경로는 `@경로` 를 끝까지 손으로 쳐야 했다 (자동완성은 `/` 명령에만 있었다).
 * 변경 후 정책: 커서 앞 낱말이 `@` 로 시작하면 작업 폴더(상태 줄의 cwd) 기준 그 폴더의 항목 중 이름 앞부분이 맞는 것
 *   최대 20개를 `/` 명령 팝업과 같은 목록으로 띄운다. 숨김(`.` 으로 시작, .git·.build 포함)·node_modules·target 은 뺀다.
 *   폴더는 이름 뒤에 `/` 를 붙인다. Enter·Tab 은 그 낱말만 바꿔 채우고 보내지 않는다 (폴더면 이어서 그 안을 고른다).
 *   폴더는 한 단계만 읽고(재귀 없음) 폴더가 바뀔 때만 다시 읽는다. 읽기 오류는 조용히 빈 목록이다.
 * 변경 이유: 파일을 골라 붙이게.
 * 영향 범위: TUI 입력창 팝업 (`@` 낱말이 있을 때만). 보내는 글·첨부 규칙은 그대로다.
 */
/// `@` 완성 후보 수
const AT_MAX: usize = 20;

/// 커서 앞 낱말이 `@` 로 시작하면 (낱말 시작 글자 번호, `@` 뒤 글)
fn at_word(input: &[char], cursor: usize) -> Option<(usize, String)> {
    let cursor = cursor.min(input.len());
    let start = input.iter().take(cursor).rposition(|c| c.is_whitespace()).map_or(0, |i| i + 1);
    let word: String = input.iter().skip(start).take(cursor - start).collect();
    word.strip_prefix('@').map(|q| (start, q.to_string()))
}

/// `@` 뒤 글을 (폴더 부분 — 끝 `/` 포함, 이름 앞부분) 으로
fn at_split(q: &str) -> (String, String) {
    match q.rsplit_once('/') {
        Some((dir, name)) => (format!("{dir}/"), name.to_string()),
        None => (String::new(), q.to_string()),
    }
}

/// 읽을 폴더: 작업 폴더 기준 (절대 경로면 그대로)
fn at_dir_path(cwd: &str, dir: &str) -> PathBuf {
    let base = if cwd.is_empty() { std::env::current_dir().unwrap_or_default() } else { PathBuf::from(cwd) };
    base.join(dir)
}

/// 폴더 한 단계의 항목 (이름, 폴더인가), 이름순. 읽지 못하면 빈 목록
fn read_dir_entries(dir: &std::path::Path) -> Vec<(String, bool)> {
    let Ok(rd) = std::fs::read_dir(dir) else { return vec![] };
    let mut out: Vec<(String, bool)> = rd
        .flatten()
        .map(|e| {
            let is_dir = match e.file_type() {
                Ok(t) if t.is_symlink() => e.path().is_dir(),
                Ok(t) => t.is_dir(),
                Err(_) => false,
            };
            (e.file_name().to_string_lossy().into_owned(), is_dir)
        })
        .collect();
    out.sort();
    out
}

/// 후보 거르기: 숨김·node_modules·target 빼고, 이름 앞부분이 맞는 것(대소문자 무시) 최대 20개
fn at_candidates(entries: &[(String, bool)], prefix: &str) -> Vec<(String, bool)> {
    let q = prefix.to_lowercase();
    entries
        .iter()
        .filter(|(name, _)| !name.starts_with('.') && !matches!(name.as_str(), "node_modules" | "target"))
        .filter(|(name, _)| name.to_lowercase().starts_with(&q))
        .take(AT_MAX)
        .cloned()
        .collect()
}

/// 그리기 전에: `@` 낱말의 폴더가 바뀌었으면 다시 읽고, `@` 낱말이 없으면 비운다 (다음에 다시 읽게)
fn refresh_at_dir(app: &mut App) {
    let Some((_, q)) = at_word(&app.input, app.cursor) else {
        app.at_dir = None;
        return;
    };
    let dir = at_dir_path(&app.status.cwd, &at_split(&q).0);
    if app.at_dir.as_ref().is_none_or(|(d, _)| *d != dir) {
        let entries = read_dir_entries(&dir);
        app.at_dir = Some((dir, entries));
    }
}

/// `@` 완성 팝업 줄 (읽어 둔 폴더가 지금 낱말의 폴더일 때만)
fn at_items(app: &App) -> Vec<Item> {
    let Some((start, q)) = at_word(&app.input, app.cursor) else { return vec![] };
    let (dir, prefix) = at_split(&q);
    let Some((read, entries)) = &app.at_dir else { return vec![] };
    if *read != at_dir_path(&app.status.cwd, &dir) {
        return vec![];
    }
    let before: String = app.input.iter().take(start).collect();
    let after: String = app.input.iter().skip(app.cursor).collect();
    at_candidates(entries, &prefix)
        .into_iter()
        .map(|(name, is_dir)| {
            let word = if is_dir { format!("@{dir}{name}/") } else { format!("@{dir}{name} ") };
            let at = before.chars().count() + word.chars().count();
            Item {
                fill: format!("{before}{word}{after}"),
                tab: format!("{before}{word}{after}"),
                label: if is_dir { format!("{name}/") } else { name },
                about: t(if is_dir { "폴더" } else { "파일" }, if is_dir { "folder" } else { "file" }).to_string(),
                complete: Some(at),
            }
        })
        .collect()
}

/*
 * 변경 전 정책: 슬래시 명령은 끝까지 쳐야 했고, 목록은 /help(한국어 설명)로만 봤다. 인자 없는 명령은 안내 문장만 찍었다.
 * 변경 후 정책: `/` 로 시작하는 한 줄 입력이면 명령 후보(이름·영어 설명)를 띄운다. Enter 는 바로 실행하고,
 *   인자를 고르는 명령(/models·/provider·/effort·/resume·/sessions)은 실행 결과로 선택기를 띄운다.
 *   명령 뒤에 공백을 직접 치면 그 명령의 인자 후보를 같은 팝업에 띄운다. 앞부분 일치가 먼저, 포함 일치가 뒤.
 *   인자 모양은 팝업에 넣지 않고 /help 출력에만 둔다.
 * 변경 이유: 일부만 입력해도 후보를 골라 쓸 수 있게. 고르는 일은 TUI, 대화 영역은 정보 출력만.
 * 영향 범위: TUI 입력창 (팝업이 떠 있을 때 ↑↓·Tab·Enter·Esc). 줄 단위 모드와 데몬은 그대로다.
 */
fn suggest(text: &str, models: &[String], sessions: &[String], user: &[(String, String)]) -> Vec<Item> {
    if !text.starts_with('/') || text.contains('\n') {
        return vec![];
    }
    let Some((cmd, arg)) = text.split_once(' ') else {
        let q = text.to_lowercase();
        let mut hits: Vec<(u8, &xita_harness::commands::Spec)> = COMMANDS
            .iter()
            .filter_map(|c| {
                if c.name.starts_with(&q) {
                    Some((0, c))
                } else if q.len() > 1 && c.name.contains(&q[1..]) {
                    Some((1, c))
                } else {
                    None
                }
            })
            .collect();
        hits.sort_by_key(|(rank, _)| *rank);
        let mut items: Vec<Item> = hits
            .into_iter()
            .map(|(_, c)| Item {
                fill: c.name.to_string(),
                tab: if c.args.is_empty() { c.name.to_string() } else { format!("{} ", c.name) },
                label: c.name.to_string(),
                about: c.describe().to_string(),
                complete: None,
            })
            .collect();
        items.extend(
            user.iter().filter(|(name, _)| name.starts_with(&q) || (q.len() > 1 && name.contains(&q[1..]))).map(
                |(name, about)| Item {
                    fill: name.clone(),
                    tab: format!("{name} "),
                    label: name.clone(),
                    about: about.clone(),
                    complete: None,
                },
            ),
        );
        return items;
    };
    // 두 번째 인자부터는 후보를 내지 않는다
    if arg.contains(' ') {
        return vec![];
    }
    let (pool, about): (Vec<&str>, &str) = match cmd {
        "/models" => (models.iter().map(String::as_str).chain(["refresh"]).collect(), t("모델", "model")),
        "/language" => (vec!["ko", "en"], t("언어", "language")),
        "/mode" => (vec!["auto", "ask", "plan"], t("모드", "mode")),
        "/rewind" => (vec![], t("턴", "turn")),
        "/context-window" => (vec!["128k", "200k", "256k", "400k", "1m", "default"], t("토큰", "tokens")),
        "/effort" => (EFFORT_ARGS.to_vec(), t("추론 강도", "effort")),
        "/resume" => (sessions.iter().map(String::as_str).collect(), t("세션", "session")),
        "/sessions" => (vec!["all"], t("모든 폴더", "every folder")),
        _ => return vec![],
    };
    let q = arg.to_lowercase();
    let mut hits: Vec<(u8, &str)> = pool
        .into_iter()
        .filter_map(|v| {
            let l = v.to_lowercase();
            if l.starts_with(&q) || l.split_once('/').is_some_and(|(_, m)| m.starts_with(&q)) {
                Some((0, v))
            } else if l.contains(&q) {
                Some((1, v))
            } else {
                None
            }
        })
        .collect();
    hits.sort_by_key(|(rank, _)| *rank);
    hits.into_iter()
        .map(|(_, v)| Item {
            fill: format!("{cmd} {v}"),
            tab: format!("{cmd} {v}"),
            label: v.to_string(),
            about: about.to_string(),
            complete: None,
        })
        .collect()
}

/// 입력창 바로 위: 왼쪽은 진행 상태·턴 메트릭(캐시 적중 포함), 오른쪽은 컨텍스트·현재 시각.
/// 한 줄에 다 들어가면 오른쪽을 끝에 붙인 한 줄, 넘치면 왼쪽을 너비에 맞춰 나누고 오른쪽은 다음 줄로
fn metrics_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let dim = Style::default().fg(th().muted);
    let mut left: Vec<Span> = Vec::new();
    match &app.busy {
        Some((cancel, started, phase)) => {
            let spin = SPIN[app.spinner % SPIN.len()];
            let phase = match app.retry_until.map(|t| t.saturating_duration_since(Instant::now())) {
                Some(left) if !left.is_zero() => {
                    tr!("{phase} · {:.0}s 후", "{phase} · in {:.0}s", left.as_secs_f64().ceil())
                }
                /* 입력창 위 진행 상태는 도구 이름 없이 (변경, 2026-12-09)
                 * 변경 전 정책: 도구를 부르는 동안 "도구 실행 중: shell ×2, read_file" 처럼 도는 도구 이름을 붙였다.
                 * 변경 후 정책: "실행 중" 한 마디만 보인다. 도구 이름·인자는 대화 영역의 도구 묶음에서 본다.
                 * 변경 이유: 입력창 위 표시는 간단하게 (사용자 2026-12-09).
                 * 영향 범위: TUI 상태 줄 문구만. 실행·취소 동작은 그대로. */
                _ => phase.clone(),
            };
            left.push(Span::styled(format!("{}{spin} {phase}", " ".repeat(SIDE)), Style::default().fg(th().yellow)));
            let mut parts = vec![metrics::ticking(started.elapsed())];
            if cancel.is_some() {
                if let Some(t) = &app.turn {
                    if let Some(ttft) = t.ttft() {
                        parts.push(format!("TTFT {}", metrics::duration(ttft)));
                    }
                    if t.tools > 0 {
                        parts.push(format!("tools {}", commas(t.tools as u64)));
                    }
                }
                parts.push("Esc stop".into());
            }
            for p in parts {
                left.push(Span::styled(" · ", dim));
                left.extend(metric_spans(&p));
            }
        }
        None => {
            if let Some(t) = &app.turn {
                left.push(Span::raw(" ".repeat(SIDE)));
                for (i, p) in t.compact(Instant::now()).iter().enumerate() {
                    if i > 0 {
                        left.push(Span::styled(" · ", dim));
                    }
                    left.extend(metric_spans(p));
                }
            }
        }
    }

    let s = &app.status;
    let pct = s.ctx_used * 100 / s.ctx_window.max(1);
    let ctx_color = if pct >= 80 {
        th().red
    } else if pct >= 60 {
        th().yellow
    } else {
        th().muted
    };
    let right = vec![
        Span::styled("ctx ", dim),
        Span::styled(
            format!("{}{pct}%", if s.ctx_estimated { "~" } else { "" }),
            Style::default().fg(if pct >= 60 { ctx_color } else { th().fg }),
        ),
        Span::styled(format!("  {} / {}", metrics::tokens(s.ctx_used), metrics::tokens(s.ctx_window)), dim),
        Span::styled(format!("  ·  {}{}", clock(app.utc_offset), " ".repeat(SIDE)), dim),
    ];
    let used: usize = left.iter().chain(right.iter()).map(|s| s.content.width()).sum();
    if used < width {
        let mut spans = left;
        spans.push(Span::raw(" ".repeat(width - used)));
        spans.extend(right);
        return vec![Line::from(spans)];
    }
    // 좁은 화면: 왼쪽(진행·메트릭)을 나누고, 컨텍스트·시각은 아래 줄로 (끝의 여백은 뺀다)
    let mut out =
        if left.iter().any(|s| !s.content.trim().is_empty()) { wrap_spans(Line::from(left), width) } else { vec![] };
    let mut r = vec![Span::raw(" ".repeat(SIDE))];
    r.extend(right);
    if let Some(last) = r.last_mut() {
        *last = Span::styled(last.content.trim_end().to_string(), last.style);
    }
    out.extend(wrap_spans(Line::from(r), width));
    out
}

/// 메트릭 한 조각을 라벨(흐리게)과 값(또렷하게)으로: `in 17,612` → `in` + `17,612`
fn metric_spans(part: &str) -> Vec<Span<'static>> {
    let dim = Style::default().fg(th().muted);
    let labels = ["TPS", "TTFT", "in", "out", "cache", "write", "tools", "파일", "files", "stall"];
    let (label, value) = match part.split_once(' ') {
        Some((l, v)) if labels.contains(&l) => (Some(l), v),
        _ => (None, part),
    };
    let color = match label {
        Some("TPS") | Some("cache") => th().green,
        Some("TTFT") => th().cyan,
        Some("write") => th().yellow,
        Some("stall") => th().red,
        _ if value.starts_with('$') => th().yellow,
        _ if value == "Esc stop" => th().muted,
        _ => th().fg,
    };
    let mut out = Vec::new();
    if let Some(l) = label {
        out.push(Span::styled(format!("{l} "), dim));
    }
    out.push(Span::styled(value.to_string(), Style::default().fg(color)));
    out
}

/// 이어가는 세션의 기록을 화면에 다시 그린다.
fn load_transcript(app: &mut App, lines: &[ViewLine]) {
    app.subs.clear();
    for l in lines {
        let kind = match l.kind.as_str() {
            "user" => Kind::User,
            "assistant" => Kind::Assistant,
            "reasoning" => Kind::Reasoning,
            "tool" => {
                // 이어가기 화면의 도구 줄도 묶어 보인다 (결과만 있어 호출 수는 헤더가 결과 수로 센다)
                app.push_tool(Kind::Tool, l.text.clone());
                if let Some(e) = app.entries.last_mut() {
                    e.at = e.at.or(l.at);
                }
                continue;
            }
            _ => Kind::Notice,
        };
        app.push(kind, l.text.clone());
        if let Some(e) = app.entries.last_mut() {
            e.at = l.at;
        }
    }
    // 기록 턴의 끝 시각: 다음 내 말 전까지 멤버 줄 시각의 최댓값 (시각 없는 옛 기록은 None 유지)
    let users: Vec<usize> =
        app.entries.iter().enumerate().filter(|(_, e)| e.kind == Kind::User).map(|(i, _)| i).collect();
    for (n, u) in users.iter().enumerate() {
        let end = users.get(n + 1).copied().unwrap_or(app.entries.len());
        let m = app.entries[u + 1..end].iter().filter_map(|e| e.at).max();
        app.entries[*u].end = m;
    }
}

/// 대화 영역·입력창·상태 줄의 좌우 여백 (칸)
const SIDE: usize = 2;

const SPIN: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];

/// 떠 있는 창 자리를 비우고 테마 배경을 다시 칠한다
fn clear(f: &mut ratatui::Frame, area: Rect) {
    f.render_widget(Clear, area);
    paint(f, area);
}

fn paint(f: &mut ratatui::Frame, area: Rect) {
    let t = th();
    if let Some(bg) = t.bg {
        f.render_widget(Block::default().style(Style::default().bg(bg).fg(t.fg)), area);
    }
}

fn draw(f: &mut ratatui::Frame, app: &mut App) {
    let area = f.area();
    paint(f, area);
    let [body, gap, meter, input, status] = layout(area, app);
    // 대기열 목록: 빈 줄 아래, 메트릭 줄 위 (반영 전 steer·대기열이 있을 때만 자리가 있다)
    if gap.height > 1 {
        let rows = queue_rows(&app.steering, &app.queued, gap.width as usize);
        let style = Style::default().fg(th().muted);
        let lines: Vec<Line> = rows.into_iter().map(|r| Line::styled(r, style)).collect();
        f.render_widget(Paragraph::new(lines), Rect { y: gap.y + 1, height: gap.height - 1, ..gap });
    }

    // 대화 전체 중 보이는 부분. 맨 아래를 따라가다가 위로 올리면(휠·PageUp) 그 자리에 멈춘다
    let lines = entries_lines(app, 0..app.entries.len(), body.width as usize);
    let h = body.height as usize;
    let max_top = lines.len().saturating_sub(h);
    let top = match app.scroll_top {
        Some(t) if t < max_top => t,
        _ => {
            app.scroll_top = None;
            max_top
        }
    };
    app.view_total = lines.len();
    app.view_height = h;
    app.body_rect = body;
    app.view_top = top;
    if app.copy_sel {
        app.copy_sel = false;
        if let Some(s) = app.sel {
            let msg = copy_selection(&selected_text(&lines, &s));
            app.flash = Some((msg, Instant::now()));
        }
    }
    let below = lines.len().saturating_sub(top + h);
    let visible: Vec<Line> = lines.into_iter().skip(top).take(h).collect();
    f.render_widget(Paragraph::new(visible), body);
    // 고른 칸을 반전해 보여 준다
    if let Some(s) = app.sel {
        let ((l0, c0), (l1, c1)) = s.ordered();
        let buf = f.buffer_mut();
        for r in 0..body.height {
            let li = top + r as usize;
            if li < l0 || li > l1 {
                continue;
            }
            let from = if li == l0 { c0 } else { 0 };
            let to = if li == l1 { (c1 + 1).min(body.width) } else { body.width };
            for c in from..to {
                buf[(body.x + c, body.y + r)].modifier.insert(Modifier::REVERSED);
            }
        }
    }
    /* 최신으로 단추
     * 변경 전 정책: 위로 올려 보면 오른쪽 아래에 "↓ 아래 N줄 · PageDown" 글만 떴다. 누를 수 없었고 PageDown 이 없는 키보드(폰)에선 내려갈 길이 휠뿐이었다.
     * 변경 후 정책: 대화 영역 아래 가운데에 "↓ 최신으로 · N줄 (Ctrl+End)" 단추를 띄운다. 누르거나(마우스·터치) Ctrl+End 를 치면 맨 아래로 가 다시 따라간다.
     * 변경 이유: 최신 메시지로 바로 가는 단추 제공 (2026-11-04).
     * 영향 범위: 위로 올려 본 동안의 대화 영역 맨 아래 한 줄. 맨 아래면 없다. */
    app.jump_rect = None;
    if app.scroll_top.is_some() && below > 0 {
        let note = tr!(" ↓ 최신으로 · {below}줄 (Ctrl+End) ", " ↓ Jump to latest · {below} lines (Ctrl+End) ");
        let w = note.width() as u16;
        if body.width > w + 2 && body.height > 0 {
            let at = Rect { x: body.x + (body.width - w) / 2, y: body.y + body.height - 1, width: w, height: 1 };
            f.render_widget(
                Paragraph::new(Span::styled(
                    note,
                    Style::default().fg(th().accent).add_modifier(Modifier::REVERSED | Modifier::BOLD),
                )),
                at,
            );
            app.jump_rect = Some(at);
        }
    }

    // 메트릭 (입력창 바로 위)
    // 줄 수가 높이를 넘으면(상한) 진행 상태가 보이게 위부터
    f.render_widget(Paragraph::new(metrics_lines(app, meter.width as usize)), meter);

    // 입력
    let flash = app.flash.as_ref().filter(|(_, at)| at.elapsed() < Duration::from_secs(4));
    let title = match flash {
        Some((m, _)) => format!(" {m} "),
        None if app.busy.is_some() && !app.input.is_empty() => {
            tr!(" xita · ↩ steer(지금 반영) · Tab queue(끝나면) ", " xita · ↩ steer (now) · Tab queue (after) ")
        }
        None if !app.queued.is_empty() => tr!(" xita · 대기열 {}개 ", " xita · {} queued ", app.queued.len()),
        None => match attached(app, &app.input_text()) {
            (0, 0, 0) => " xita ".into(),
            (images, files, pastes) => tr!(
                " xita · 그림 {}장 · 파일 {}개 · 붙여넣기 {}개 ",
                " xita · {} image(s) · {} file(s) · {} paste(s) ",
                images,
                files,
                pastes
            ),
        },
    };
    /* 변경 전 정책: 제목 앞을 공백으로 채워 윗선이 제목 왼쪽에서 끊겨 보였다.
     * 변경 후 정책: 제목 앞도 같은 선(─)으로 이어 그린다 (제목 글자는 입력 줄 `›` 와 같은 칸에서 시작).
     * 변경 이유: 왼쪽 빈칸이 불필요한 여백처럼 보였다 (사용자 지적).
     * 영향 범위: TUI 입력창 윗선. */
    let border = Style::default().fg(if app.busy.is_some() { th().yellow } else { th().muted });
    let block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_style(border)
        .title(Line::from(vec![Span::styled("─".repeat(SIDE.saturating_sub(1)), border), Span::raw(title)]));
    let inner = block.inner(input);
    let inner = Rect { x: inner.x + SIDE as u16, width: inner.width.saturating_sub(SIDE as u16 * 2), ..inner };
    /* 변경 전 정책: 입력이 창보다 길면 늘 끝 줄들만 보였다. 커서가 위로 가면 화면 밖이라 보이지 않았다.
     * 변경 후 정책: 커서가 있는 줄이 늘 보이게 따라간다. 끝에서 쓰는 동안은 전처럼 끝 줄들이 보인다.
     * 변경 이유: ↑↓ 로 긴 입력의 윗줄을 고칠 수 있게.
     * 영향 범위: TUI 입력창에서 창 높이(8줄)를 넘는 입력. */
    app.input_width = inner.width.saturating_sub(2) as usize;
    let rows = wrap_chars(&app.input, app.input_width);
    let (cr, cc) = cursor_pos(&app.input, app.cursor, app.input_width);
    app.input_top = input_top(app.input_top, cr, rows.len(), inner.height as usize);
    let first = app.input_top;
    let suggestion = app.suggestion.as_ref().filter(|_| app.input.is_empty() && app.busy.is_none());
    let input_view: Vec<Line> = if let Some(sug) = suggestion {
        vec![Line::from(vec![
            Span::styled("› ", Style::default().fg(th().accent)),
            Span::styled(sug.clone(), Style::default().fg(th().muted).add_modifier(Modifier::ITALIC)),
            Span::styled(
                tr!("   → 채우기", "   → to use"),
                Style::default().fg(th().muted).add_modifier(Modifier::DIM),
            ),
        ])]
    } else if app.input.is_empty() {
        vec![Line::from(vec![
            Span::styled("› ", Style::default().fg(th().accent)),
            Span::styled(
                if app.oneshot {
                    t("provider 설정 · Esc 취소", "provider setup · Esc cancel")
                } else {
                    t("메시지 입력 · / 명령", "message · / for commands")
                },
                Style::default().fg(th().muted),
            ),
        ])]
    } else {
        rows.iter()
            .enumerate()
            .skip(first)
            .map(|(i, r)| {
                Line::from(vec![
                    Span::styled(if i == 0 { "› " } else { "  " }, Style::default().fg(th().accent)),
                    Span::raw(r.clone()),
                ])
            })
            .collect()
    };
    f.render_widget(block, input);
    f.render_widget(Paragraph::new(input_view), inner);
    if app.picker.is_none() && app.prompt.is_none() && cr >= first {
        f.set_cursor_position(Position::new(inner.x + 2 + cc as u16, inner.y + (cr - first) as u16));
    }

    // 상태: 지금 무엇으로 어디서 돌고 있나 (좁으면 여러 줄)
    f.render_widget(Paragraph::new(wrap_spans(status_line(app), status.width as usize)), status);

    // 떠 있는 목록은 대화 영역 아래쪽(메트릭 줄 포함)을 덮는다
    let over = Rect { height: body.height + meter.height, ..body };
    if question_first(app) {
        draw_question(f, app, over);
    } else if !app.approvals.is_empty() {
        draw_approval(f, app, over);
    } else if let Some(p) = &app.prompt {
        draw_prompt(f, p, over);
    } else if let Some(p) = &app.picker {
        draw_picker(f, p, over);
    } else {
        draw_popup(f, app, over);
    }
}

/// 입력창 아래 상태 줄 (화면 나누기와 그리기가 같이 쓴다)
fn status_line(app: &App) -> Line<'static> {
    let s = &app.status;
    if app.oneshot {
        return Line::from(Span::styled(
            tr!(
                " provider 는 providers.toml, 키는 auth.toml 에 저장",
                " providers go to providers.toml, keys to auth.toml"
            ),
            Style::default().fg(th().muted),
        ));
    }
    let cwd = std::path::Path::new(&s.cwd).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    status_spans(s, &cwd)
}

/*
 * 변경 전 정책: 맨 아래 상태 줄은 `provider/model · api · effort … ` 를 한 색(청록·회색)으로 그렸다.
 * 변경 후 정책: provider 와 모델을 나눠 그린다 (provider 는 테마 파랑, 모델은 강조색 굵게).
 *   effort 는 단계별 색(낮음 초록 → 높음 주황·빨강, ultra 자홍)으로 칠하고 흐린 회색은 쓰지 않는다.
 * 변경 이유: 지금 어느 provider 의 어떤 모델·강도로 도는지 한눈에 (사용자 요청).
 * 영향 범위: TUI 상태 줄 그리기만.
 */
fn status_spans(s: &Status, cwd: &str) -> Line<'static> {
    let t = th();
    let dim = Style::default().fg(t.muted);
    if s.provider.is_empty() {
        return Line::from(vec![
            Span::styled(
                format!("{}{}", " ".repeat(SIDE), tr!("선택된 모델 없음", "no model selected")),
                Style::default().fg(t.yellow),
            ),
            Span::styled(format!(" · {} · {cwd}", s.session), dim),
        ]);
    }
    /*
     * 변경 전 정책: ask·plan 모드는 배경색을 칠한 배지(` ask `)로 보였다.
     * 변경 후 정책: 배경 없이 모드 이름 글자색(ask 노랑·plan 자홍)과 굵기로만 보인다.
     * 변경 이유: 배경 칠이 아래 끝까지 붙어 길쭉하게 보였다 (사용자 지적).
     * 영향 범위: TUI 맨 아래 상태 줄의 모드 표시.
     */
    /*
     * 변경 전 정책: 기본 모드 auto 는 아무것도 보이지 않았다.
     * 변경 후 정책: auto 도 글자색(초록)으로 보인다. 모드 값이 비어 있을 때(옛 데몬 응답)만 숨긴다.
     * 변경 이유: 지금 모드가 무엇인지 늘 보이게 (사용자 요청).
     * 영향 범위: TUI 맨 아래 상태 줄의 모드 표시.
     */
    let mode = match s.mode.as_str() {
        "auto" => Some(("auto", t.green)),
        "ask" => Some(("ask", t.yellow)),
        "plan" => Some(("plan", t.magenta)),
        _ => None,
    };
    let mut spans: Vec<Span<'static>> = vec![Span::raw(" ".repeat(SIDE))];
    if let Some((m, c)) = mode {
        spans.push(Span::styled(m, Style::default().fg(c).add_modifier(Modifier::BOLD)));
        spans.push(Span::styled(" · ", dim));
    }
    spans.extend(vec![
        Span::styled(format!("{} ", s.provider), Style::default().fg(t.blue)),
        Span::styled("› ", dim),
        Span::styled(s.model.clone(), Style::default().fg(t.accent).add_modifier(Modifier::BOLD)),
        // api 를 모르면(폴백으로 provider 가 바뀐 직후) 빼고 그린다
        Span::styled(if s.api.is_empty() { "  effort ".to_string() } else { format!("  {} · effort ", s.api) }, dim),
        Span::styled(
            s.effort.clone(),
            Style::default().fg(theme::effort_color(&t, &s.effort)).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" · {} · {cwd}", s.session), dim),
    ]);
    Line::from(spans)
}

/// /connect 의 한 줄 입력 창. 키는 •로 가린다.
fn draw_prompt(f: &mut ratatui::Frame, p: &Prompt, over: Rect) {
    if over.height < 5 {
        return;
    }
    let area = Rect { y: over.y + over.height - 5, height: 5, ..over };
    let dim = Style::default().fg(th().muted);
    let shown = if p.secret { "•".repeat(p.value.chars().count()) } else { p.value.clone() };
    let note = match &p.error {
        Some(e) => Line::styled(format!("  ! {e}"), Style::default().fg(th().red)),
        None => Line::styled(format!("  {}", p.hint), dim),
    };
    let lines = vec![
        Line::styled(format!(" {}", p.title), Style::default().fg(th().accent).add_modifier(Modifier::BOLD)),
        Line::from(vec![Span::styled(" › ", Style::default().fg(th().accent)), Span::raw(shown.clone())]),
        note,
        Line::styled("  Enter next · Esc cancel", dim),
    ];
    let block = Block::default().borders(Borders::TOP).border_style(dim);
    clear(f, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
    let x = area.x + 3 + shown.width().min(area.width.saturating_sub(4) as usize) as u16;
    f.set_cursor_position(Position::new(x, area.y + 2));
}

/// 명령 팝업 (이름·설명만)
fn draw_popup(f: &mut ratatui::Frame, app: &App, over: Rect) {
    let items = popup_items(app);
    if items.is_empty() || over.height < 3 {
        return;
    }
    let rows = items.len().min(10).min(over.height as usize - 1);
    let pick = app.pick.min(items.len() - 1);
    let first = pick.saturating_sub(rows - 1);
    let area = Rect { y: over.y + over.height - rows as u16 - 1, height: rows as u16 + 1, ..over };
    let name_w = items.iter().map(|i| i.label.width()).max().unwrap_or(0).min(48);
    let dim = Style::default().fg(th().muted);
    let mut lines: Vec<Line> = items
        .iter()
        .enumerate()
        .skip(first)
        .take(rows)
        .map(|(i, it)| {
            let on = i == pick;
            let name_style = if on {
                Style::default().fg(th().sel_fg).bg(th().accent).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(th().accent)
            };
            Line::from(vec![
                Span::styled(if on { "› " } else { "  " }, Style::default().fg(th().accent)),
                Span::styled(pad(&it.label, name_w), name_style),
                Span::styled(format!("  {}", it.about), if on { Style::default() } else { dim }),
            ])
        })
        .collect();
    let more = if items.len() > rows { format!(" · {}/{}", pick + 1, items.len()) } else { String::new() };
    lines.push(Line::styled(
        if items[0].complete.is_some() {
            tr!("  ↑↓ 고르기 · Enter·Tab 채우기 · Esc 닫기{more}", "  ↑↓ select · Enter/Tab complete · Esc close{more}")
        } else {
            tr!(
                "  ↑↓ 고르기 · Enter 실행 · Tab 채우기 · Esc 닫기{more}",
                "  ↑↓ select · Enter run · Tab complete · Esc close{more}"
            )
        },
        dim,
    ));
    clear(f, area);
    f.render_widget(Paragraph::new(lines), area);
}

/// 명령이 돌려준 선택기 (거르기 입력 + 목록)
/*
 * 변경 전 정책: 선택기는 항목 한 줄에 이름과 설명을 나란히 그렸다.
 * 변경 후 정책: 묶음(`Pick.groups`)이 있으면 묶음 머리줄 아래에 이름을 두고 설명은 이름 아래 줄에 흐리게 그린다.
 *   창을 넘기면 맨 위에 지금 보이는 항목의 묶음 머리줄을 붙여 어느 provider 인지 놓치지 않게 한다.
 * 변경 이유: /models 를 provider 별로 보고 메타정보를 한 줄에 우겨넣지 않게.
 * 영향 범위: TUI 선택기 그리기. 묶음 없는 선택기(/provider·/effort·/resume …)는 그대로.
 */
fn draw_picker(f: &mut ratatui::Frame, p: &Picker, over: Rect) {
    if over.height < 5 {
        return;
    }
    let vis = p.visible();
    let sel = p.sel.min(vis.len().saturating_sub(1));
    let grouped = !p.pick.groups.is_empty();
    let dim = Style::default().fg(th().muted);
    let label_w = vis.iter().map(|&i| p.pick.items[i].label.width()).max().unwrap_or(0).min(56);
    let header = |id: &str| -> Line<'static> {
        let detail = p.pick.groups.iter().find(|g| g.id == id).map(|g| g.detail.clone()).unwrap_or_default();
        Line::from(vec![
            Span::styled(format!(" {id}"), Style::default().fg(th().accent).add_modifier(Modifier::BOLD)),
            Span::styled(format!("  {detail}"), dim),
        ])
    };
    // 그릴 줄과 그 줄이 속한 항목(보이는 순서). 머리줄은 None.
    let mut body: Vec<(Line<'static>, Option<usize>)> = Vec::new();
    let mut group: Option<&str> = None;
    for (row, &i) in vis.iter().enumerate() {
        let it = &p.pick.items[i];
        let on = row == sel;
        let label_style = if on {
            Style::default().fg(th().sel_fg).bg(th().accent).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        let lead = vec![
            Span::styled(if on { "› " } else { "  " }, Style::default().fg(th().accent)),
            Span::styled(if it.current { "● " } else { "  " }, Style::default().fg(th().green)),
        ];
        if !grouped {
            let mut spans = lead;
            spans.push(Span::styled(pad(&it.label, label_w), label_style));
            spans.push(Span::styled(format!("  {}", it.detail), dim));
            body.push((Line::from(spans), Some(row)));
            continue;
        }
        if group != Some(it.group.as_str()) {
            group = Some(it.group.as_str());
            body.push((header(&it.group), None));
        }
        let mut spans = lead;
        spans.push(Span::styled(it.label.clone(), label_style));
        body.push((Line::from(spans), Some(row)));
        if !it.detail.is_empty() {
            body.push((Line::from(Span::styled(format!("      {}", it.detail), dim)), Some(row)));
        }
    }
    let cap = if grouped { 22 } else { 12 };
    let h = body.len().clamp(1, cap).min(over.height as usize - 3);
    // 고른 항목(설명 줄 포함)이 보이게, 되도록 그 묶음 머리줄까지
    let first = body.iter().position(|(_, r)| *r == Some(sel)).unwrap_or(0);
    let last = body.iter().rposition(|(_, r)| *r == Some(sel)).unwrap_or(0);
    let mut start = (last + 1).saturating_sub(h);
    if first > 0 && body[first - 1].1.is_none() && last + 1 - (first - 1) <= h {
        start = start.min(first - 1);
    }
    let take = |from: usize, n: usize| body.iter().skip(from).take(n).map(|(l, _)| l.clone());
    // 묶음 중간부터 보이면 맨 위 한 줄을 그 묶음 머리줄로 쓴다
    let shown: Vec<Line<'static>> = match body.get(start) {
        Some((_, Some(_))) if grouped => {
            let from = start.max((last + 2).saturating_sub(h));
            match body.get(from) {
                Some((_, Some(row))) => {
                    std::iter::once(header(&p.pick.items[vis[*row]].group)).chain(take(from, h - 1)).collect()
                }
                _ => take(from, h).collect(),
            }
        }
        _ => take(start, h).collect(),
    };
    let area = Rect { y: over.y + over.height - h as u16 - 3, height: h as u16 + 3, ..over };
    let mut lines = vec![Line::from(vec![
        Span::styled(format!(" {} ", p.pick.title), Style::default().fg(th().accent).add_modifier(Modifier::BOLD)),
        Span::styled("› ", Style::default().fg(th().accent)),
        Span::raw(p.filter.clone()),
        Span::styled(if p.filter.is_empty() { "type to filter" } else { "" }, dim),
    ])];
    if vis.is_empty() {
        lines.push(Line::styled("  (no match)", dim));
    }
    lines.extend(shown);
    let count = if body.len() > h { format!(" · {}/{}", sel + 1, vis.len()) } else { String::new() };
    lines.push(Line::styled(
        tr!("  ↑↓ 고르기 · Enter 선택 · Esc 취소{count}", "  ↑↓ select · Enter choose · Esc cancel{count}"),
        dim,
    ));
    let block = Block::default().borders(Borders::TOP).border_style(dim);
    clear(f, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
}

/// 표시 폭 기준 오른쪽 채우기 (넘치면 자른다)
fn pad(s: &str, width: usize) -> String {
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw > width {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push_str(&" ".repeat(width - w));
    out
}

/// `range` 항목을 화면 줄로. 사용자 입력 앞에는 빈 줄을 둔다 (바로 앞 항목이 있을 때).
fn entries_lines(app: &mut App, range: std::ops::Range<usize>, width: usize) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut prev = range.start.checked_sub(1).and_then(|i| app.entries.get(i)).map(|e| e.kind);
    if range.start == 0 && !range.is_empty() {
        out.push(Line::raw(""));
    }
    let whole = range.start == 0 && range.end == app.entries.len();
    let first = range.start;
    // 루프에서 항목을 가변으로 빌리므로 먼저 떠 둔다
    let streaming = app.streaming;
    let last = app.entries.len().saturating_sub(1);
    let mut spans = Vec::new();
    for (i, e) in app.entries[range].iter_mut().enumerate() {
        if prev.is_some_and(|p| group(p) != group(e.kind)) {
            out.push(Line::raw(""));
        }
        prev = Some(e.kind);
        let start = out.len();
        // 도구 묶음: 머리 줄(클릭하면 펼침) + 펼쳤을 때 안의 항목들. 항목마다 줄 범위를 따로 적는다.
        if e.is_tool_group() {
            out.extend(group_head_lines(e, width));
            spans.push((start, out.len(), first + i, None));
            if e.open {
                for (ci, c) in e.children.iter_mut().enumerate() {
                    let cs = out.len();
                    let key = (width, c.text.len(), c.open, c.scroll, false, c.at.is_some(), c.end.is_some());
                    match &c.cache {
                        Some((k, lines)) if *k == key => out.extend(lines.iter().cloned()),
                        _ => {
                            let lines = entry_lines(c, width, false);
                            out.extend(lines.iter().cloned());
                            c.cache = Some((key, lines));
                        }
                    }
                    spans.push((cs, out.len(), first + i, Some(ci)));
                }
            }
            continue;
        }
        /* 스트리밍 중인 마지막 답 (새, 2026-11-18)
         * 변경 전 정책: 모든 항목을 같은 방식으로 그렸다. 표가 스트리밍 내내 다시 배치돼 화면이 출렁였다.
         * 변경 후 정책: 지금 답이 오고 있는 마지막 항목만 live 로 그려, 자라는 중인 표의 레이아웃을 확정하지 않는다.
         * 변경 이유: 표 깜빡임 제거 (소유자 지적 2026-11-18).
         * 영향 범위: 캐시 열쇠에 live 가 하나 더 들어간다 — 답이 끝나면 한 번 다시 그려 표가 확정된다. */
        let live = streaming == Some(e.kind) && first + i == last;
        let key = (width, e.text.len(), e.open, e.scroll, live, e.at.is_some(), e.end.is_some());
        match &e.cache {
            Some((k, lines)) if *k == key => out.extend(lines.iter().cloned()),
            _ => {
                let lines = entry_lines(e, width, live);
                out.extend(lines.iter().cloned());
                e.cache = Some((key, lines));
            }
        }
        spans.push((start, out.len(), first + i, None));
    }
    if whole {
        app.entry_spans = spans;
    }
    out
}

/// 빈 줄로 나누는 묶음: 사용자 · 답 · 작업(도구·추론·오류·안내)
fn group(k: Kind) -> u8 {
    match k {
        Kind::User => 0,
        Kind::Assistant => 1,
        Kind::Tool | Kind::Diff | Kind::Reasoning | Kind::Error | Kind::Notice => 2,
        Kind::Banner => 3,
    }
}

/// 화면을 지우고 대화 기록도 비운다 (/clear·Ctrl+L)
fn clear_transcript(app: &mut App) {
    app.entries.clear();
    app.reasoning_since = None;
    app.mark = 0;
    app.streaming = None;
    app.clear_screen = true;
}

/// 항목 하나를 화면 줄로. 답은 가벼운 마크다운, 나머지는 단어 단위 줄바꿈만.
/*
 * 변경 전 정책: 추론은 "추론 N자 (/think 로 보기)" 한 줄로 접고, /think 로 펼쳤다.
 * 변경 후 정책: /think 를 없애고 늘 한 줄로 접는다 (진행 중에는 메트릭 줄에 "추론 중" 이 뜬다).
 * 변경 이유: /think 가 기대대로 동작하지 않았고 쓸 일이 없었다 (사용자 판단).
 * 영향 범위: TUI 대화 영역의 추론 항목. 세션 기록·데몬 이벤트는 그대로.
 */
fn entry_lines(e: &Entry, width: usize, live: bool) -> Vec<Line<'static>> {
    if e.is_tool_group() {
        // 묶음은 entries_lines 가 머리 줄과 항목들을 따로 그린다. 여기로 오면 머리 줄만.
        return group_head_lines(e, width);
    }
    if foldable(e) {
        return fold_lines(e, width);
    }
    let t = th();
    let dim = Style::default().fg(t.muted);
    let inner = width.saturating_sub(SIDE * 2).max(10);
    let text = e.text.trim_end();
    // (논리 줄, 이어지는 줄 들여쓰기)
    let logical: Vec<(render::Cells, usize)> = match e.kind {
        /* 추론 줄의 걸린 시간 (변경)
         * 변경 전 정책: "◦ 추론 N자" 만 보였다.
         * 변경 후 정책: 걸린 시간을 알면(첫 추론 조각 → 추론이 아닌 다음 이벤트) "◦ 추론 N자 · {dur}" 로 붙인다
         *   ([`metrics::dur`]). 이어가기 화면처럼 시간을 모르면 전처럼 "◦ 추론 N자".
         * 변경 이유: 얼마나 생각했는지 보이게. 펼치기(/think)는 되살리지 않는다.
         * 영향 범위: TUI 대화 영역의 추론 항목 한 줄. 세션 기록·데몬 이벤트는 그대로. */
        Kind::Reasoning => {
            let n = commas(e.text.chars().count() as u64);
            let label = match e.took {
                Some(d) => {
                    let d = metrics::dur(u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                    tr!("추론 {n}자 · {d}", "reasoning {n} chars · {d}")
                }
                None => tr!("추론 {n}자", "reasoning {n} chars"),
            };
            let mut c = render::cells("◦ ", Style::default().fg(t.magenta));
            c.extend(render::cells(&label, dim.add_modifier(Modifier::ITALIC)));
            vec![(c, 2)]
        }
        Kind::User => {
            let now = now_ms();
            let meta = e.at.map(|s| match e.end {
                Some(en) => tr!(
                    "{} – {} · {} 작업함",
                    "{} – {} · {} worked",
                    when_at(s, now),
                    when_at(en, now),
                    metrics::dur(en.saturating_sub(s))
                ),
                None => tr!("{} 시작", "{} started", when_at(s, now)),
            });
            return user_card(text, width, meta.as_deref());
        }
        Kind::Assistant => {
            // 표는 앞의 "● "/"  " 두 칸을 뺀 자리에서 레이아웃한다 (단어 줄바꿈은 아래에서 그대로 탄다)
            let mut rows = render::markdown(text, Style::default().fg(t.fg), inner.saturating_sub(2), live);
            for (i, (cells, hang)) in rows.iter_mut().enumerate() {
                let lead = if i == 0 { "● " } else { "  " };
                let mut c = render::cells(lead, Style::default().fg(t.green).add_modifier(Modifier::BOLD));
                c.append(cells);
                *cells = c;
                *hang += 2;
            }
            rows
        }
        Kind::Tool | Kind::Diff => tool_cells(e.kind, text),
        Kind::Banner => banner_lines(inner)
            .into_iter()
            .map(|l| {
                if l.starts_with('·') {
                    (render::cells(&l, Style::default().fg(t.muted).add_modifier(Modifier::ITALIC)), 2)
                } else {
                    (render::cells(&l, Style::default().fg(t.accent).add_modifier(Modifier::BOLD)), 0)
                }
            })
            .collect(),
        Kind::Notice => {
            let style = if text.starts_with('!') { Style::default().fg(t.yellow) } else { dim };
            text.split('\n').map(|l| (render::cells(l, style), 2)).collect()
        }
        Kind::Error => text
            .split('\n')
            .enumerate()
            .map(|(i, l)| {
                let l = l.strip_prefix("! ").unwrap_or(l);
                let mut c = render::cells(
                    if i == 0 { "✗ " } else { "  " },
                    Style::default().fg(t.red).add_modifier(Modifier::BOLD),
                );
                c.extend(render::cells(l, Style::default().fg(t.red)));
                (c, 2)
            })
            .collect(),
    };
    let margin = " ".repeat(SIDE);
    let mut out = Vec::new();
    for (cells, hang) in logical {
        for row in render::wrap(&cells, inner, hang) {
            out.push(render::to_line(Span::raw(margin.clone()), row));
        }
    }
    out
}

/*
 * 변경 전 정책: 사용자 메시지는 `› ` 로 시작해 줄 끝까지 배경을 칠했고, 위아래·좌우에 여백이 없었다.
 * 변경 후 정책: 좌우 여백 안쪽에 배경 카드를 그리고, 카드 안에도 위아래 한 줄·좌우 한 칸 여백을 둔다.
 * 변경 이유: 글이 상하좌우에 딱 붙어 있으면 읽기 힘들다 (사용자 지적).
 * 영향 범위: TUI 대화 기록의 사용자 메시지 (지금 화면·스크롤백 모두).
 */
fn user_card(text: &str, width: usize, meta: Option<&str>) -> Vec<Line<'static>> {
    let t = th();
    let bg = t.user_bg;
    let card = width.saturating_sub(SIDE * 2).max(10);
    let body = card.saturating_sub(4).max(6);
    let style = Style::default().fg(t.fg).bg(bg);
    let margin = || Span::raw(" ".repeat(SIDE));
    let blank = || Line::from(vec![margin(), Span::styled(" ".repeat(card), Style::default().bg(bg))]);
    let mut out = vec![blank()];
    for (i, l) in text.split('\n').enumerate() {
        for (j, row) in render::wrap(&render::cells(l, style), body, 0).into_iter().enumerate() {
            let lead = if i == 0 && j == 0 { "› " } else { "  " };
            let used: usize = row.iter().map(|(c, _)| c.width().unwrap_or(0)).sum();
            let mut line = render::to_line(margin(), Vec::new());
            line.spans.push(Span::styled(" ", style));
            line.spans.push(Span::styled(lead, Style::default().fg(t.accent).bg(bg).add_modifier(Modifier::BOLD)));
            line.spans.extend(render::to_line(Span::raw(""), row).spans.into_iter().filter(|s| !s.content.is_empty()));
            line.spans.push(Span::styled(" ".repeat(card.saturating_sub(3 + used)), style));
            out.push(line);
        }
    }
    /* 턴 시각 메타 줄 (새)
     * 변경 전 정책: 사용자 카드는 말 본문만 그렸다. 언제 작업한 턴인지 나중에 알 수 없었다.
     * 변경 후 정책: 시작–끝을 알면 카드 안에 "{시작} – {끝} · {소요} 작업함", 시작만 알면 "{시작} 시작"을 옅게 넣는다.
     *   시각은 풀포맷(YYYY-MM-DD HH:mm) — 웹 과정 상자 머리·데스크탑 턴 머리와 같은 규칙. 좁은 카드는 줄바꿈.
     * 변경 이유: 나중에 응답을 확인하면 언제 작업한 건지 헷갈림 (소유자 요청).
     * 영향 범위: 사용자 카드 안 메타 줄. 말 본문·배경 규칙은 그대로. */
    if let Some(m) = meta {
        let mstyle = Style::default().fg(t.fg).bg(bg).add_modifier(Modifier::DIM);
        for row in render::wrap(&render::cells(m, mstyle), body, 0) {
            let used: usize = row.iter().map(|(c, _)| c.width().unwrap_or(0)).sum();
            let mut line = render::to_line(margin(), Vec::new());
            line.spans.push(Span::styled(" ", style));
            line.spans.push(Span::styled("  ", style));
            line.spans.extend(render::to_line(Span::raw(""), row).spans.into_iter().filter(|s| !s.content.is_empty()));
            line.spans.push(Span::styled(" ".repeat(card.saturating_sub(3 + used)), style));
            out.push(line);
        }
    }
    out.push(blank());
    out
}

/// 도구 호출(`→ 이름 인자`)과 결과(`← 이름 Ok · …` + 미리보기 줄)를 색으로 나눠 그린다
fn tool_cells(kind: Kind, text: &str) -> Vec<(render::Cells, usize)> {
    let t = th();
    let dim = Style::default().fg(t.muted);
    let mut out = Vec::new();
    for (i, l) in text.split('\n').enumerate() {
        // 탭은 폭이 0 으로 그려져 줄번호와 내용이 붙는다
        let l = &l.replace('\t', "  ");
        if i == 0 {
            if let Some(rest) = l.strip_prefix("→ ") {
                let (name, args) = rest.split_once(' ').unwrap_or((rest, ""));
                let mut c = render::cells("▸ ", dim);
                c.extend(render::cells(name, dim));
                c.extend(render::cells(&format!("  {args}"), dim));
                out.push((c, 4));
                continue;
            }
            // 편집 결과(diff)의 첫 줄은 `← 경로 요약` 이다 (성공한 것만 diff 로 온다)
            if let Some(rest) = l.strip_prefix("← ").filter(|_| kind == Kind::Diff) {
                let mut c = render::cells("  ⎿ ", dim);
                c.extend(render::cells("✓ ", dim));
                c.extend(render::cells(rest, dim));
                out.push((c, 6));
                continue;
            }
            if let Some(rest) = l.strip_prefix("← ") {
                let mut words = rest.splitn(3, ' ');
                let name = words.next().unwrap_or("");
                let outcome = words.next().unwrap_or("");
                let meta = words.next().unwrap_or("");
                let ok = outcome == "Ok";
                let mut c = render::cells("  ⎿ ", dim);
                c.extend(render::cells(
                    if ok { "✓ " } else { "✗ " },
                    if ok { dim } else { Style::default().fg(t.red) },
                ));
                c.extend(render::cells(name, dim));
                if !ok {
                    c.extend(render::cells(&format!(" {outcome}"), Style::default().fg(t.red)));
                }
                c.extend(render::cells(&format!(" {meta}"), dim));
                out.push((c, 6));
                continue;
            }
        }
        let style = if kind == Kind::Diff { diff_style(l, dim) } else { dim };
        out.push((render::cells(&format!("      {}", l.trim_start()), style), 6));
    }
    out
}

/*
 * 변경 전 정책: 도구 결과는 머리 줄 + 앞 4줄 미리보기, 파일 수정 결과는 diff 전체를 대화 영역에 그대로 늘어놓았다.
 * 변경 후 정책: 도구 결과(diff 포함)는 머리 한 줄로 접어 둔다. 클릭하면 FOLD_BOX 줄 높이 상자로 펼치고, 상자 위에서 휠을 굴리면
 *   상자 안만 스크롤한다. 다시 클릭하면 접는다. 실패한 결과는 이유를 보라고 접힌 채로 앞 FAILED_PREVIEW 줄을 보여 주고,
 *   할 일 목록(todo_write)은 처음부터 펼쳐 둔다.
 * 변경 이유: 도구 출력이 길게 쏟아져 대화가 밀렸다. 끝난 도구는 필요할 때만 열어 보면 된다 (사용자 요청).
 * 영향 범위: TUI 대화 영역의 도구 결과·diff 항목, 끝날 때 터미널에 남기는 기록(접힌 모양 그대로). 세션 기록·데몬 이벤트는 그대로.
 */
/// 펼친 도구 결과 상자의 높이 (줄)
const FOLD_BOX: usize = 12;
/// 실패한 도구 결과를 접어 둘 때 보여 줄 앞 줄 수
const FAILED_PREVIEW: usize = 2;

/// 접었다 펼 수 있는 항목: 내용이 있는 도구 결과
fn foldable(e: &Entry) -> bool {
    matches!(e.kind, Kind::Tool | Kind::Diff | Kind::Error)
        && e.text.starts_with("← ")
        && e.text.trim_end().contains('\n')
}

/// 접었다 펼 수 있는 대상 전부: 도구 묶음과 내용이 있는 도구 결과
fn foldish(e: &Entry) -> bool {
    e.is_tool_group() || foldable(e)
}

/// 도구 결과 내용을 상자 폭에 맞춰 감싼 줄들
fn fold_rows(e: &Entry, width: usize) -> Vec<render::Cells> {
    let t = th();
    let dim = Style::default().fg(t.muted);
    let inner = width.saturating_sub(SIDE * 2 + 6).max(10);
    let body = e.text.trim_end().split_once('\n').map(|(_, b)| b).unwrap_or("");
    body.split('\n')
        .flat_map(|l| {
            // 탭은 폭이 0 으로 그려져 줄번호와 내용이 붙는다
            let l = l.replace('\t', "  ");
            let style = match e.kind {
                Kind::Diff => diff_style(&l, dim),
                Kind::Error => Style::default().fg(t.red),
                _ => dim,
            };
            render::wrap(&render::cells(&l, style), inner, 0)
        })
        .collect()
}

/// 상자 안 스크롤의 끝
fn fold_max_scroll(e: &Entry, width: usize) -> usize {
    fold_rows(e, width).len().saturating_sub(FOLD_BOX)
}

/* 도구 표시 색 (변경)
 * 변경 전 정책: 묶음 머리 줄을 강조색(▸ cyan 굵게 + 기본 글자색), 호출 머리(▸ 이름)를 cyan 으로 그렸다 — 대화 본문과 같은 무게로 눈에 들어왔다.
 * 변경 후 정책: 묶음 머리·도구 호출·성공 마커(✓)를 옅은색(muted)으로 그린다. 실패(✗·빨강)는 그대로 눈에 띈다.
 * 변경 이유: 도구 실행 부분은 대화보다 옅게 (소유자 2026-11-10).
 * 영향 범위: TUI 대화 영역의 도구 표시 색만. */
/// 도구 묶음의 머리 줄: "▸ 도구 5개   ▸ 클릭해서 보기" — 클릭하면 항목들이 펼쳐진다
fn group_head_lines(e: &Entry, width: usize) -> Vec<Line<'static>> {
    let t = th();
    let dim = Style::default().fg(t.muted);
    let inner = width.saturating_sub(SIDE * 2).max(10);
    let mut cells = render::cells(if e.open { "▾ " } else { "▸ " }, dim);
    cells.extend(render::cells(&e.text, dim));
    let hint = if e.open {
        xita_harness::i18n::t("  ▾ 접기", "  ▾ collapse")
    } else {
        xita_harness::i18n::t("  ▸ 클릭해서 보기", "  ▸ click to view")
    };
    cells.extend(render::cells(hint, dim));
    render::wrap(&cells, inner, 2).into_iter().map(|row| render::to_line(Span::raw(" ".repeat(SIDE)), row)).collect()
}

fn fold_lines(e: &Entry, width: usize) -> Vec<Line<'static>> {
    let t = th();
    let dim = Style::default().fg(t.muted);
    let inner = width.saturating_sub(SIDE * 2).max(10);
    let margin = || Span::raw(" ".repeat(SIDE));
    let text = e.text.trim_end();
    let head = text.split_once('\n').map(|(h, _)| h).unwrap_or(text);
    let rows = fold_rows(e, width);
    let mut out = Vec::new();
    for (mut cells, hang) in tool_cells(e.kind, head) {
        let hint = if e.open {
            xita_harness::i18n::t("  ▾ 접기", "  ▾ collapse")
        } else {
            xita_harness::i18n::t("  ▸ 클릭해서 보기", "  ▸ click to view")
        };
        cells.extend(render::cells(hint, dim));
        for row in render::wrap(&cells, inner, hang) {
            out.push(render::to_line(margin(), row));
        }
    }
    let gutter = |s: &str| Span::styled(format!("{}{s}", " ".repeat(SIDE + 4)), dim);
    if !e.open {
        if e.kind == Kind::Error {
            for row in rows.iter().take(FAILED_PREVIEW) {
                out.push(render::to_line(gutter("  "), row.clone()));
            }
            if rows.len() > FAILED_PREVIEW {
                out.push(Line::from(gutter(&tr!(
                    "  … +{}줄",
                    "  … +{} lines",
                    commas((rows.len() - FAILED_PREVIEW) as u64)
                ))));
            }
        }
        return out;
    }
    let top = e.scroll.min(rows.len().saturating_sub(FOLD_BOX));
    for row in rows.iter().skip(top).take(FOLD_BOX) {
        out.push(render::to_line(gutter("│ "), row.clone()));
    }
    if rows.len() > FOLD_BOX {
        let end = (top + FOLD_BOX).min(rows.len());
        out.push(Line::from(gutter(&tr!(
            "╰ {}–{} / {}줄 · 상자 위에서 휠로 스크롤",
            "╰ {}–{} of {} lines · wheel over the box to scroll",
            commas(top as u64 + 1),
            commas(end as u64),
            commas(rows.len() as u64)
        ))));
    } else {
        out.push(Line::from(gutter("╰")));
    }
    out
}

/// Ctrl+O: 접힌 도구 묶음·결과가 하나라도 있으면 전부 펴고, 다 펴져 있으면 전부 접는다
fn toggle_all_folds(app: &mut App) {
    let open = app.entries.iter().any(|e| foldish(e) && !e.open);
    let mut n = 0;
    for e in app.entries.iter_mut() {
        if e.is_tool_group() {
            e.open = open;
            e.scroll = 0;
            for c in e.children.iter_mut().filter(|c| foldable(c)) {
                c.open = open;
                c.scroll = 0;
            }
            n += 1;
        } else if foldable(e) {
            e.open = open;
            e.scroll = 0;
            n += 1;
        }
    }
    let msg = match (n, open) {
        (0, _) => t("접어 둔 도구 결과가 없습니다", "no tool output to expand").to_string(),
        (n, true) => tr!("도구 묶음 {n}개 펼침 · Ctrl+O 로 접기", "expanded {n} tool groups · Ctrl+O to collapse"),
        (n, false) => tr!("도구 묶음 {n}개 접음", "collapsed {n} tool groups"),
    };
    app.flash = Some((msg, Instant::now()));
}

/// 대화 줄 번호에 그려진 항목: (항목 번호, 묶음 안 항목 번호). 머리 줄이면 None.
fn entry_at_line(app: &App, line: usize) -> Option<(usize, Option<usize>)> {
    app.entry_spans.iter().find(|(s, e, _, _)| (*s..*e).contains(&line)).map(|(_, _, i, c)| (*i, *c))
}

/// 클릭한 줄의 도구 결과를 접거나 편다. 묶음 머리면 묶음을, 묶음 안 항목이면 그 항목(결과 상자)을 편다.
/// 펼친 내용이 아래로 열리도록 지금 보이는 자리에 멈춘다
fn toggle_fold(app: &mut App, line: usize) -> bool {
    let Some((i, child)) = entry_at_line(app, line) else { return false };
    let Some(e) = app.entries.get_mut(i) else { return false };
    let target = match child {
        Some(ci) => e.children.get_mut(ci).filter(|c| foldable(c)),
        None => e.is_tool_group().then_some(e),
    };
    let Some(t) = target else { return false };
    t.open = !t.open;
    t.scroll = 0;
    app.scroll_top = Some(app.view_top);
    true
}

/// 펼친 상자 위에서 굴린 휠은 상자 안만 움직인다. 상자 끝에 닿았거나 상자 밖이면 false (대화 영역을 스크롤한다)
fn scroll_fold(app: &mut App, col: u16, row: u16, delta: isize) -> bool {
    if !app.body_rect.contains(Position::new(col, row)) {
        return false;
    }
    let (line, _) = body_point(app, col, row);
    let width = app.body_rect.width as usize;
    // 묶음 안에서 펼쳐진 결과 상자만 스크롤한다 (묶음 머리 줄은 상자가 아니다)
    let Some((i, Some(ci))) = entry_at_line(app, line) else { return false };
    let Some(e) = app.entries.get_mut(i) else { return false };
    let Some(c) = e.children.get_mut(ci).filter(|c| c.open && foldable(c)) else { return false };
    let max = fold_max_scroll(c, width);
    let next = (c.scroll.min(max) as isize + delta).clamp(0, max as isize) as usize;
    if next == c.scroll.min(max) {
        return false;
    }
    c.scroll = next;
    true
}

/// diff 한 줄의 색: 추가 초록, 삭제 빨강, 구역 머리 파랑, 나머지(머리줄·문맥)는 흐리게
fn diff_style(line: &str, base: Style) -> Style {
    if line.starts_with("+++") || line.starts_with("---") {
        base
    } else if line.starts_with('+') {
        Style::default().fg(th().green)
    } else if line.starts_with('-') {
        Style::default().fg(th().red)
    } else if line.starts_with("@@") {
        Style::default().fg(th().blue)
    } else {
        base
    }
}

/// 표시 폭 기준 줄바꿈 (한글 2칸). 줄바꿈 문자는 그대로 줄을 나눈다.
fn wrap_chars(chars: &[char], width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = vec![String::new()];
    let mut w = 0;
    for &c in chars {
        if c == '\n' {
            rows.push(String::new());
            w = 0;
            continue;
        }
        let cw = c.width().unwrap_or(0);
        if w + cw > width {
            rows.push(String::new());
            w = 0;
        }
        rows.last_mut().expect("row").push(c);
        w += cw;
    }
    rows
}

fn cursor_pos(chars: &[char], cursor: usize, width: usize) -> (usize, usize) {
    let width = width.max(1);
    let (mut row, mut col) = (0, 0);
    for &c in &chars[..cursor] {
        if c == '\n' {
            row += 1;
            col = 0;
            continue;
        }
        let cw = c.width().unwrap_or(0);
        if col + cw > width {
            row += 1;
            col = 0;
        }
        col += cw;
    }
    if col >= width { (row + 1, 0) } else { (row, col) }
}

/// [`cursor_pos`] 의 반대: 그 줄에서 `col` 을 넘지 않는 가장 오른쪽 자리. 그 줄이 없으면 None
fn cursor_at(chars: &[char], row: usize, col: usize, width: usize) -> Option<usize> {
    let width = width.max(1);
    let (mut r, mut c, mut found) = (0, 0, None);
    for i in 0..=chars.len() {
        let at = if c >= width { (r + 1, 0) } else { (r, c) };
        if at.0 > row {
            break;
        }
        if at.0 == row && at.1 <= col {
            found = Some(i);
        }
        match chars.get(i) {
            Some('\n') => (r, c) = (r + 1, 0),
            Some(ch) => {
                let cw = ch.width().unwrap_or(0);
                if c + cw > width {
                    (r, c) = (r + 1, 0);
                }
                c += cw;
            }
            None => {}
        }
    }
    found
}

/// 입력창에 보일 첫 줄: 보던 자리를 지키다가 커서가 벗어날 때만 따라간다
fn input_top(top: usize, cursor_row: usize, rows: usize, height: usize) -> usize {
    top.min(cursor_row).max((cursor_row + 1).saturating_sub(height)).min(rows.saturating_sub(height))
}

#[cfg(test)]
mod tests {
    use xita_harness::commands::PickItem;

    use super::*;

    #[test]
    fn notify_url_carries_title_message_and_escapes() {
        let u = notify_url("✳ 로그인 & 수정", "응답이 끝났습니다").unwrap();
        assert!(u.starts_with("xita://notify?title="), "{u}");
        let parsed = reqwest::Url::parse(&u).unwrap();
        let q: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(q["title"], "✳ 로그인 & 수정");
        assert_eq!(q["message"], "응답이 끝났습니다");
        assert!(q.contains_key("run") && q.contains_key("app") && q.contains_key("tty"));
    }

    #[test]
    fn selection_copies_by_display_columns() {
        let lines =
            vec![Line::from("한글 abc"), Line::from(vec![Span::raw("두 "), Span::raw("번째   ")]), Line::from("셋째")];
        // 첫 줄 3칸(글 의 두 번째 칸)부터 둘째 줄 끝까지: 2칸 글자는 걸치면 넣는다
        let s = Sel { anchor: (1, 20), head: (0, 3), dragging: false };
        assert_eq!(selected_text(&lines, &s), "글 abc\n두 번째");
        assert_eq!(cols_slice("한글 abc", 5, 7), "ab");
        let one = Sel { anchor: (2, 0), head: (2, 1), dragging: false };
        assert_eq!(selected_text(&lines, &one), "셋");
    }

    #[test]
    fn copy_message_says_where_the_text_went() {
        let here = copy_message(7, true, true);
        assert_eq!(here, copy_message(7, true, false), "이 기계에 들어갔으면 OSC 52 여부와 상관없이 같다");
        let sent = copy_message(7, false, true);
        let failed = copy_message(7, false, false);
        assert!(here.contains('7') && sent.contains('7'), "{here} / {sent}");
        assert!(here != sent && sent != failed && here != failed, "세 경우는 서로 다른 안내");
        assert!(!failed.contains('7'));
    }

    #[test]
    fn file_and_paste_tokens_carry_their_content() {
        let mut app = App::new(std::env::temp_dir());
        let f = std::env::temp_dir().join(format!("xita-tui-attach-{}.txt", std::process::id()));
        std::fs::write(&f, "file body\nsecond line").unwrap();
        attach_file(&mut app, f.clone());
        attach_paste(&mut app, "pasted\nbody");
        attach_paste(&mut app, "gone\nsoon\nnow");
        let text = app.input_text();
        assert!(text.contains(&format!("[File #1:{}]", f.file_name().unwrap().to_string_lossy())), "{text}");
        assert!(text.contains("[Paste #1 +2 lines]"), "{text}");
        assert_eq!(attached(&app, &text), (0, 1, 2));
        // 토큰을 지운 붙여넣기는 빠지고, 남은 토큰의 원문·파일 내용은 메시지 끝에 붙는다
        let shown = text.replace("[Paste #2 +3 lines] ", "");
        assert_eq!(attached(&app, &shown), (0, 1, 1), "화면의 개수도 보낼 것만 센다");
        assert_eq!(attached(&app, ""), (0, 0, 0));
        let (full, images) = take_attachments(&mut app, &shown);
        assert!(images.is_empty());
        assert!(full.starts_with(&shown), "{full}");
        assert!(full.contains("file body"), "{full}");
        assert!(full.contains("<pasted #1>\npasted\nbody\n</pasted>"), "{full}");
        assert!(!full.contains("<pasted #2>"), "{full}");
        assert!(app.files.is_empty() && app.pastes.is_empty());
        let _ = std::fs::remove_file(&f);
    }

    /// 그림 표시를 지우면 입력창 윗선의 개수도 사라진다
    #[test]
    fn the_attachment_count_goes_with_its_mark() {
        let mut app = App::new(std::env::temp_dir());
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        let mut counted = |app: &mut App| {
            t.draw(|f| draw(f, app)).unwrap();
            let screen: String = t.backend().buffer().content.iter().map(|c| c.symbol()).collect();
            // 넓은 글자의 둘째 칸에는 아래에 있던 윗선(─)이 남는다
            let screen = screen.replace([' ', '─'], "");
            screen.contains("그림1장") || screen.contains("1image(s)")
        };
        assert!(!counted(&mut app));
        attach_image(&mut app, xita_llm::Image { media_type: "image/png".into(), data: String::new() });
        assert!(counted(&mut app));
        app.set_input("글만 남김");
        assert!(!counted(&mut app));
    }

    /// 한 줄 붙여넣기: 200자까지는 그대로, 넘으면 접고 원문은 보낼 때 붙는다. 명령을 쓰는 중에는 접지 않는다.
    #[test]
    fn a_long_single_line_paste_folds_except_in_commands() {
        let tmp = std::env::temp_dir().join(format!("xita-tui-long-paste-{}", std::process::id()));
        let runner = Arc::new(Backend::Setup(xita_harness::config::Layers {
            home: tmp.clone(),
            profile: None,
            patches: vec![],
        }));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = App::new(tmp.clone());
        let short = "가".repeat(PASTE_FOLD_CHARS);
        on_terminal_event(&mut app, Event::Paste(short.clone()), &runner, &tx);
        assert_eq!(app.input_text(), short);

        app.set_input("봐 줘 ");
        let long = "가".repeat(PASTE_FOLD_CHARS + 1);
        on_terminal_event(&mut app, Event::Paste(format!("{long}\n")), &runner, &tx);
        let shown = app.input_text();
        assert_eq!(shown, "봐 줘 [Paste #1 +201 chars] ");
        let (full, _) = take_attachments(&mut app, &shown);
        assert!(full.ends_with(&format!("<pasted #1>\n{long}\n</pasted>")), "{full}");

        for (before, pasted) in [("/goal ", long.clone()), ("", format!("!echo {long}"))] {
            app.set_input(before);
            on_terminal_event(&mut app, Event::Paste(pasted.clone()), &runner, &tx);
            assert_eq!(app.input_text(), format!("{before}{pasted}"));
        }
        assert!(app.pastes.is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn user_entry_is_a_padded_card() {
        let e = Entry::new(Kind::User, "한글 요청 메시지가 줄을 넘어가도 배경이 끝까지 찬다".into());
        let lines = entry_lines(&e, 30, false);
        assert!(lines.len() > 3, "위아래 여백 줄 + 두 줄 이상");
        let card = 30 - SIDE * 2;
        for l in &lines {
            assert_eq!(l.width(), SIDE + card, "좌우 여백 안쪽을 카드가 채운다");
            assert!(l.spans[0].style.bg.is_none(), "왼쪽 여백은 칠하지 않는다");
            assert!(l.spans[1..].iter().all(|s| s.style.bg == Some(th().user_bg)));
        }
        assert!(lines[0].spans[1..].iter().all(|s| s.content.trim().is_empty()), "위 여백 줄");
        assert!(lines[lines.len() - 1].spans[1..].iter().all(|s| s.content.trim().is_empty()), "아래 여백 줄");
        let a = Entry::new(Kind::Assistant, "답".into());
        let al = entry_lines(&a, 30, false);
        assert!(al[0].spans.iter().all(|s| s.style.bg.is_none()), "답은 배경 없음");
        assert!(al[0].to_string().starts_with("  ● 답"), "{}", al[0]);
    }

    /// 표는 화면 폭 안에서 읽힌다 — 넓은 터미널은 격자, 모바일 폭은 세로 배치 (소유자 2026-11-18)
    #[test]
    fn a_markdown_table_fits_the_screen() {
        let md = "| 파일 | 하는 일 | 상태 |\n|---|---|---|\n| a.rs | 실행 기록을 남긴다 | 완료 |\n| b.rs | 보고함 숫자를 센다 | 진행 |";
        let e = Entry::new(Kind::Assistant, md.into());
        let wide = entry_lines(&e, 80, false);
        assert!(wide.iter().any(|l| l.to_string().contains('┌')), "넓은 화면은 격자 표");
        assert!(!wide.iter().any(|l| l.to_string().contains("| a.rs")), "원문 파이프는 남지 않는다");
        let narrow = entry_lines(&e, 32, false);
        assert!(narrow.iter().any(|l| l.to_string().contains("파일: a.rs")), "좁은 화면은 세로 배치");
        for w in [20usize, 32, 44, 60, 80, 120] {
            for l in entry_lines(&e, w, false) {
                assert!(l.width() <= w, "폭 {w} 를 넘는다: {l}");
            }
        }
    }

    /// 시각 포맷: 늘 풀포맷 YYYY-MM-DD HH:mm (상대 표기 없음 — 스크롤 버퍼가 날이 바뀌어도 틀리지 않게)
    #[test]
    fn turn_stamps_read_with_date_boundaries() {
        // 1970-01-11 12:00 UTC (day 10) 기준, offset 0
        let now = 86_400_000u64 * 10 + 12 * 3_600_000;
        assert_eq!(when_at_off(now - 3_600_000, now, 0), "1970-01-11 11:00");
        assert_eq!(when_at_off(now - 86_400_000, now, 0), "1970-01-10 12:00");
        assert_eq!(when_at_off(now - 3 * 86_400_000, now, 0), "1970-01-08 12:00");
        // 현지 차이가 붙어도 같은 규칙 (현지 일·시각 기준)
        assert_eq!(when_at_off(now - 86_400_000, now, 9 * 3600), "1970-01-10 21:00");
    }

    /// 사용자 카드에 턴 시각 메타 줄: 시작만 알면 "… 시작", 끝도 알면 "시작 – 끝 · 소요 작업함"
    #[test]
    fn user_card_shows_turn_time_meta() {
        let mut e = Entry::new(Kind::User, "가자".into());
        let plain = entry_lines(&e, 40, false);
        assert!(!plain.iter().any(|l| l.to_string().contains("작업함")), "시각을 모르면 메타 줄 없음");
        e.at = Some(now_ms() - 65_000);
        let started = entry_lines(&e, 40, false);
        assert!(started.iter().any(|l| l.to_string().contains("시작")), "시작만 알면 시작 줄");
        e.end = Some(now_ms());
        let timed = entry_lines(&e, 40, false);
        assert!(
            timed.iter().any(|l| l.to_string().contains("작업함") && l.to_string().contains("1분 5초")),
            "끝도 알면 시작–끝·소요: {:?}",
            timed.iter().map(|l| l.to_string()).collect::<Vec<_>>()
        );
        for l in &timed {
            assert_eq!(l.width(), SIDE + (40 - SIDE * 2), "메타 줄도 카드 폭을 지킨다");
        }
        for l in entry_lines(&e, 24, false) {
            assert_eq!(l.width(), SIDE + (24 - SIDE * 2), "좁은 카드는 메타 줄을 줄바꿈해도 폭을 지킨다");
        }
    }

    /// 이어가기 기록 턴의 끝 시각은 멤버 줄 로그 시각으로 낸다 (업데이트 전 세션도 리로드하면 보인다)
    #[test]
    fn replay_turns_get_end_from_member_lines() {
        let mut app = App::new(std::env::temp_dir());
        let mk = |kind: &str, text: &str, at: u64| xita_harness::commands::Line {
            kind: kind.into(),
            text: text.into(),
            at: Some(at),
        };
        load_transcript(
            &mut app,
            &[mk("user", "질문", 1_000), mk("assistant", "답", 61_000), mk("user", "다음", 120_000)],
        );
        assert_eq!(app.entries[0].end, Some(61_000), "첫 턴 끝 = 그 턴 마지막 줄 시각");
        assert_eq!(app.entries[2].end, None, "멤버 없는 턴은 끝 모름");
        let lines = entry_lines(&app.entries[0], 60, false);
        assert!(
            lines.iter().any(|l| l.to_string().contains("1분 작업함")),
            "기록 턴 소요: {:?}",
            lines.iter().map(|l| l.to_string()).collect::<Vec<_>>()
        );
    }

    /// 다운그레이드 안내는 처음·바뀔 때만 — 같은 쌍으로 매 턴 반복하지 않는다
    #[test]
    fn effort_downgrade_note_only_when_new() {
        let s = xita_harness::commands::Summary {
            session: "s".into(),
            provider: "p".into(),
            model: "m".into(),
            api: "a".into(),
            effort: Some("high".into()),
            effort_downgrade: Some(("high".into(), "low".into())),
            reason: "Completed".into(),
            steps: 1,
            usage: Default::default(),
            context_used: 0,
            context_window: 0,
            compacted: None,
        };
        assert!(turn_note(&s, true).unwrap().contains("미지원"));
        assert!(turn_note(&s, false).is_none(), "이미 알린 쌍은 안내 없음");
    }

    #[test]
    fn tool_lines_and_counts_read_well() {
        let call = Entry::new(Kind::Tool, "→ shell {\"command\":\"ls\"}".into());
        assert_eq!(entry_lines(&call, 60, false)[0].to_string(), "  ▸ shell  {\"command\":\"ls\"}");
        let mut res = Entry::new(Kind::Tool, tool_result_text("read_file", Outcome::Ok, &"가\n".repeat(1_234)));
        let closed = entry_lines(&res, 80, false);
        assert_eq!(closed.len(), 1, "끝난 도구는 머리 한 줄로 접는다");
        let first = closed[0].to_string();
        assert!(first.starts_with("    ⎿ ✓ read_file"), "{first}");
        assert!(first.contains("1,234"), "천 단위 콤마: {first}");
        res.open = true;
        let open = entry_lines(&res, 80, false);
        assert_eq!(open.len(), 1 + FOLD_BOX + 1, "펼치면 머리 + 상자 높이 + 아래 줄");
        assert!(open[1].to_string().contains("│ 가"), "{}", open[1]);
        assert!(open.last().unwrap().to_string().contains("1–12"), "{}", open.last().unwrap());
        res.scroll = 10_000;
        assert!(
            entry_lines(&res, 80, false).last().unwrap().to_string().contains("1,223–1,234"),
            "스크롤은 끝에서 멈춘다"
        );
        let mut err = Entry::new(Kind::Error, tool_result_text("shell", Outcome::Error, "a\nb\nc"));
        let e = entry_lines(&err, 80, false);
        assert_eq!(e.len(), 1 + FAILED_PREVIEW + 1, "실패는 접혀도 앞 줄을 보인다");
        err.open = true;
        assert_eq!(entry_lines(&err, 80, false).len(), 1 + 3 + 1);
        let r = Entry::new(Kind::Reasoning, "x".repeat(12_345));
        assert!(entry_lines(&r, 60, false)[0].to_string().contains("12,345"));
    }

    #[test]
    fn tool_runs_collapse_into_one_group() {
        let mut app = App::new(std::env::temp_dir());
        app.push(Kind::User, "가자");
        app.push_tool(Kind::Tool, "→ read_file {\"path\":\"a\"}".to_string());
        app.push_tool(Kind::Tool, tool_result_text("read_file", Outcome::Ok, &"가\n".repeat(50)));
        app.push_tool(Kind::Tool, "→ shell ls".to_string());
        app.push_tool(Kind::Error, tool_result_text("shell", Outcome::Error, "boom"));
        // 답이 오면 묶음이 끊긴다
        app.stream(Kind::Assistant, "완료");
        assert_eq!(app.entries.len(), 3, "사용자 + 도구 묶음 + 답");
        let g = &app.entries[1];
        assert!(g.is_tool_group());
        assert_eq!(g.children.len(), 4);
        assert_eq!(g.text, "1건 탐색함 · 명령 1개 실행함 · 1개 실패", "종류별 호출 수 + 실패");
        assert!(!g.text.contains("read_file"), "머리 줄에는 이름을 나열하지 않는다: {}", g.text);

        // 접힌 묶음은 머리 한 줄
        app.view_top = 0;
        let n = app.entries.len();
        let closed = entries_lines(&mut app, 0..n, 80);
        let head = closed.iter().map(|l| l.to_string()).find(|l| l.contains("1건 탐색함")).expect("머리 줄");
        assert!(head.contains("클릭해서 보기"), "{head}");
        assert!(!closed.iter().any(|l| l.to_string().contains("read_file Ok")), "접힌 묶음은 항목을 숨긴다");

        // 머리 줄을 클릭하면 펼쳐 항목이 보이고, 항목을 클릭하면 결과 상자가 열린다
        let head_line = app
            .entry_spans
            .iter()
            .find(|(s, e, i, c)| c.is_none() && app.entries[*i].is_tool_group() && *s < *e)
            .map(|(s, ..)| *s)
            .expect("머리 줄 범위");
        assert!(toggle_fold(&mut app, head_line), "머리 줄 클릭");
        assert!(app.entries[1].open, "묶음이 펼쳐진다");
        let n = app.entries.len();
        let open = entries_lines(&mut app, 0..n, 80);
        assert!(open.iter().any(|l| l.to_string().contains("read_file")), "펼치면 호출이 보인다");
        assert!(
            open.iter().any(|l| l.to_string().contains("Error")),
            "실패도 보인다: {:?}",
            open.iter().map(|l| l.to_string()).collect::<Vec<_>>()
        );
        let child_line = app
            .entry_spans
            .iter()
            .find(|(_, _, i, c)| {
                *i == 1
                    && c.is_some()
                    && app.entries[1].children[c.unwrap()].kind == Kind::Tool
                    && app.entries[1].children[c.unwrap()].text.starts_with("← read_file")
            })
            .map(|(s, ..)| *s)
            .expect("read_file 결과 줄");
        assert!(toggle_fold(&mut app, child_line), "항목 클릭");
        assert!(app.entries[1].children[1].open, "결과 상자가 열린다");
        let n = app.entries.len();
        let box_open = entries_lines(&mut app, 0..n, 80);
        assert!(box_open.iter().any(|l| l.to_string().contains("│ 가")), "상자 내용이 보인다");

        // todo_write 가 들어오면 묶음이 펼쳐진다
        app.stream(Kind::Assistant, "끝");
        app.push_tool(Kind::Tool, "← todo_write Ok · 3건".to_string());
        assert!(
            !app.entries.last().unwrap().is_tool_group() || app.entries.last().unwrap().open,
            "todo_write 묶음은 펼쳐 둔다"
        );
    }

    #[test]
    fn transcript_tool_lines_form_groups() {
        let mut app = App::new(std::env::temp_dir());
        let mk = |text: &str| xita_harness::commands::Line { kind: "tool".into(), text: text.into(), at: None };
        load_transcript(&mut app, &[mk("← read_file Ok · 10자"), mk("← shell Ok · 5자")]);
        assert_eq!(app.entries.len(), 1, "결과 줄들이 한 묶음으로");
        assert_eq!(app.entries[0].text, "1건 탐색함 · 명령 1개 실행함", "결과만 있으면 결과 수로 센다");
    }

    #[test]
    fn running_turn_message_is_not_drawn_twice() {
        let at = |kind: Kind, text: &str, at: u64| {
            let mut e = Entry::new(kind, text.to_string());
            e.at = Some(at);
            e
        };
        // 턴 도중 열어 그 턴 기록(사용자 말 뒤 답·도구)을 받은 화면
        let log = vec![
            at(Kind::User, "계속", 100),
            at(Kind::Assistant, "답", 150),
            at(Kind::User, "계속", 300),
            at(Kind::Tool, "← shell Ok", 320),
        ];
        assert!(turn_message_drawn(&log, "계속", Some(290)), "턴 시작 뒤 시각의 사용자 줄이 있으면 그려진 것");
        assert!(turn_message_drawn(&log, "계속", None), "시각을 모르면 가장 최근 사용자 줄로 본다");
        // 쉬는 중 다른 화면이 같은 말로 새 턴을 시작 — 기록에는 아직 없다
        assert!(!turn_message_drawn(&log, "계속", Some(400)), "지난 턴의 같은 말은 이 턴 것이 아니다");
        assert!(!turn_message_drawn(&log, "다른 말", None));
    }

    /* 데몬 대기열에 넣은 내 말은 턴이 시작돼도 두 번 그려지지 않는다 (2026-12-21) */
    #[test]
    fn a_message_queued_on_the_daemon_is_not_drawn_twice() {
        let mut app = App::new(std::env::temp_dir());
        app.push(Kind::User, "둘째");
        app.push(Kind::Notice, "다른 턴이 진행 중이라 데몬 대기열에 넣었습니다");
        assert!(!take_daemon_queued(&mut app, "둘째"), "기억하지 못한 말은 그린 것으로 보지 않는다");
        app.daemon_queued.push("둘째".into());
        let before = now_ms();
        assert!(take_daemon_queued(&mut app, "둘째"), "대기열에 넣은 말은 이미 그려진 것");
        let user = app.entries.iter().filter(|e| e.kind == Kind::User && e.text == "둘째").collect::<Vec<_>>();
        assert_eq!(user.len(), 1, "사용자 줄은 하나다");
        assert!(user[0].at.is_some_and(|at| at >= before), "카드 시계는 턴이 시작된 때로 맞춰진다");
        assert!(!take_daemon_queued(&mut app, "둘째"), "한 번 쓰면 지운다");
    }

    fn kids(items: &[(&str, Kind, Option<&str>)]) -> Vec<Entry> {
        items
            .iter()
            .map(|(text, kind, path)| {
                let mut e = Entry::new(*kind, (*text).to_string());
                e.path = path.map(str::to_string);
                e
            })
            .collect()
    }

    #[test]
    fn group_header_counts_by_kind() {
        let call = |name: &str| format!("→ {name} {{}}");
        let (read, grep, shell, agent) = (call("read_file"), call("grep"), call("shell"), call("agent"));
        let (edit, write, todo) = (call("edit_file"), call("write_file"), call("todo_write"));
        // 진행 중: 결과 없는 호출이 있다
        let c = kids(&[
            (&read, Kind::Tool, None),
            (&grep, Kind::Tool, None),
            (&shell, Kind::Tool, None),
            (&edit, Kind::Tool, Some("a.rs")),
            (&edit, Kind::Tool, Some("a.rs")),
            (&write, Kind::Tool, Some("b.rs")),
            (&agent, Kind::Tool, None),
            (&todo, Kind::Tool, None),
            ("← read_file Ok · 1줄 2자", Kind::Tool, None),
        ]);
        assert_eq!(
            tool_group_header(&c, false),
            "2건 탐색 중 · 명령 1개 실행 중 · 파일 2개 수정 중 · 하위 작업 1개 진행 중 · 도구 1개 쓰는 중"
        );
        // 턴이 끝났으면 완료형
        assert_eq!(
            tool_group_header(&c, true),
            "2건 탐색함 · 명령 1개 실행함 · 파일 2개 수정함 · 하위 작업 1개 마침 · 도구 1개 씀"
        );
        // 다 끝남 + 실패, path 를 못 읽은 수정 호출은 하나씩 센다, 0개 종류는 뺀다
        let c = kids(&[
            (&edit, Kind::Tool, None),
            (&edit, Kind::Tool, None),
            ("← edited a.rs (+1 -1)", Kind::Diff, None),
            ("← edit_file Error · 1줄 3자", Kind::Error, None),
        ]);
        assert_eq!(tool_group_header(&c, false), "파일 2개 수정함 · 1개 실패");
        // 결과만 있으면 결과 수 (성공한 수정 결과는 수정)
        let c = kids(&[("← edited a.rs (+1 -1)", Kind::Diff, None), ("← job_kill Ok · 1자", Kind::Tool, None)]);
        assert_eq!(tool_group_header(&c, false), "명령 1개 실행함 · 파일 1개 수정함");
        assert_eq!(tool_group_header(&[], false), "도구 1개 씀", "못 세면");
    }

    /// 좁은 화면: 메타 줄이 잘리지 않고 너비 안에서 여러 줄로 나뉜다 (2026-12-09)
    #[test]
    fn meta_lines_wrap_to_the_width_instead_of_being_cut() {
        let line = Line::from(vec![
            Span::raw("  "),
            Span::raw("auto"),
            Span::raw(" · "),
            Span::raw("claude-sub "),
            Span::raw("› "),
            Span::raw("claude-opus-5-5"),
            Span::raw("  claude-cli · effort "),
            Span::raw("high"),
            Span::raw(" · 세션 1a255f12929-392500 · xita-app"),
        ]);
        let text = |ls: &[Line]| ls.iter().map(|l| l.to_string()).collect::<String>();
        // 넓으면 그대로 한 줄
        assert_eq!(wrap_spans(line.clone(), 200), vec![line.clone()]);
        for w in [24, 32, 40] {
            let rows = wrap_spans(line.clone(), w);
            assert!(rows.len() > 1, "{w}칸이면 나뉜다");
            assert!(
                rows.iter().all(|r| r.width() <= w),
                "{w}칸 안: {:?}",
                rows.iter().map(|r| r.to_string()).collect::<Vec<_>>()
            );
            // 구분자·공백 말고 글자는 하나도 빠지지 않는다
            let keep = |s: &str| s.chars().filter(|c| !c.is_whitespace() && *c != '·').collect::<String>();
            assert_eq!(keep(&text(&rows)), keep(&line.to_string()), "{w}칸");
        }
        // 한 span 이 한 줄보다 길어도 글자로 나눠 담는다
        let long = Line::from(vec![Span::raw("  "), Span::raw("a".repeat(50))]);
        let rows = wrap_spans(long, 20);
        assert!(rows.iter().all(|r| r.width() <= 20));
        assert_eq!(text(&rows).matches('a').count(), 50);
        // 새 줄은 구분자로 시작하지 않는다
        for w in [18, 22, 24] {
            for r in wrap_spans(line.clone(), w).iter().skip(1) {
                assert!(!r.to_string().trim_start().starts_with('·'), "{w}칸: {r}");
            }
        }
    }

    #[test]
    fn tool_call_arguments_hide_secrets_and_long_text() {
        let long = "가".repeat(81);
        let args = serde_json::json!({
            "path": "src/a.rs",
            "old_string": long,
            "new_string": "짧은 글",
            "headers": {"Authorization": "Bearer abc", "X-Api-Key": "k", "accept": "json"},
            "GITHUB_TOKEN": 1,
            "max_tokens": 64,
            "items": [{"password": "p"}],
        })
        .to_string();
        let (shown, path) = call_view(&args);
        assert_eq!(path.as_deref(), Some("src/a.rs"));
        let v: serde_json::Value = serde_json::from_str(&shown).unwrap();
        assert_eq!(v["old_string"], tr!("[81자]", "[81 chars]"));
        assert_eq!(v["new_string"], "짧은 글", "80자 이하는 그대로");
        assert_eq!(v["headers"]["Authorization"], "[redacted]");
        assert_eq!(v["headers"]["accept"], "json");
        assert_eq!(v["GITHUB_TOKEN"], "[redacted]", "대소문자 무시·`_token` 으로 끝남");
        assert_eq!(v["items"][0]["password"], "[redacted]", "안쪽 배열까지");
        assert!(!shown.contains("Bearer"));
        assert_eq!(v["headers"]["X-Api-Key"], "[redacted]", "`-` 는 `_` 로 맞춰 본다");
        assert_eq!(v["max_tokens"], 64, "이름이 낱말 안에 든 것은 가리지 않는다");
        assert_eq!(call_view("not json token=1"), ("not json token=1".to_string(), None), "JSON 이 아니면 그대로");
    }

    #[test]
    fn same_error_in_a_row_is_shown_once() {
        let mut app = App::new(std::env::temp_dir());
        app.push(Kind::Error, "! boom");
        app.push(Kind::Error, "! boom");
        assert_eq!(app.entries.len(), 1, "바로 앞이 같은 오류면 넣지 않는다");
        app.push(Kind::Error, "! other");
        app.push(Kind::Notice, "note");
        app.push(Kind::Error, "! other");
        app.push(Kind::Notice, "note");
        app.push(Kind::Notice, "note");
        assert_eq!(app.entries.len(), 6, "사이에 다른 항목이 있으면 다시 넣고, 오류가 아니면 그대로");
        let e = Entry::new(Kind::Error, "x".into());
        assert!(repeats_error(Some(&e), Kind::Error, "x"));
        assert!(!repeats_error(Some(&e), Kind::Notice, "x"));
        assert!(!repeats_error(None, Kind::Error, "x"));
    }

    #[test]
    fn queue_rows_show_first_three_and_the_rest() {
        let steer = vec!["지금 반영할 말".to_string()];
        let queued: Vec<(String, bool)> =
            ["첫째\n둘째 줄", "b", "c", "d"].iter().map(|s| (s.to_string(), false)).collect();
        let rows = queue_rows(&steer, &queued, 40);
        assert_eq!(rows.len(), 4, "3개 + 더 있음 한 줄");
        assert!(rows[0].contains("steer") && rows[0].contains("지금 반영할 말"), "{rows:?}");
        assert!(rows[1].contains("첫째 둘째 줄"), "여러 줄은 한 줄로: {rows:?}");
        assert!(rows[3].contains(&tr!("+{}개 더", "+{} more", 2)), "{rows:?}");
        assert_eq!(queue_height(5), 4);
        assert_eq!((queue_height(0), queue_height(3)), (0, 3));
        // 좁으면 폭에 맞게 자르고, 2칸 글자를 반으로 자르지 않는다
        let long = vec![("가나다라마바사아자차".to_string(), false)];
        for w in 12..30 {
            let r = queue_rows(&[], &long, w);
            assert!(r[0].width() <= w, "{w}: {:?} ({})", r[0], r[0].width());
        }
        assert_eq!(clip_width("가나다", 5), "가나…");
        assert_eq!(clip_width("가나다", 6), "가나다");
        assert_eq!(clip_width("abc", 0), "");
    }

    #[test]
    fn queue_list_takes_rows_above_the_meter() {
        let mut app = App::new(std::env::temp_dir().join("xita-queue-test"));
        let area = Rect::new(0, 0, 80, 24);
        let [body0, ..] = layout(area, &app);
        app.queued.push(("나중에 보낼 말".into(), false));
        app.steering.push("지금 말".into());
        let [body, gap, meter, ..] = layout(area, &app);
        assert_eq!(body.height + 2, body0.height, "목록 두 줄만큼 대화 영역이 준다");
        assert_eq!(gap.y + gap.height, meter.y);
        let before = overlay_key(&app);
        app.queued[0].0 = "다른 말".into();
        assert_ne!(overlay_key(&app), before, "글이 바뀌면 전체를 다시 쓴다");
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        t.draw(|f| draw(f, &mut app)).unwrap();
        let buf = t.backend().buffer().clone();
        let row = |y: u16| (0..80).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>();
        assert!(row(gap.y + 1).contains("steer"), "{}", row(gap.y + 1));
        assert!(row(gap.y + 2).replace(' ', "").contains("다른말"), "{}", row(gap.y + 2));
    }

    #[test]
    fn history_keeps_the_draft_with_attachments() {
        let mut app = App::new(std::env::temp_dir());
        app.history = vec!["첫 말".into(), "둘째 말".into()];
        // 기록을 보지 않을 때 ↓ 는 입력을 건드리지 않는다
        app.set_input("쓰던 글");
        history(&mut app, 1);
        assert_eq!(app.input_text(), "쓰던 글");
        attach_paste(&mut app, "붙여\n넣기");
        app.cursor = 2;
        history(&mut app, -1);
        assert_eq!(app.input_text(), "둘째 말");
        assert!(app.pastes.is_empty(), "기록을 보는 동안 첨부는 맡아 둔다");
        history(&mut app, -1);
        assert_eq!(app.input_text(), "첫 말");
        history(&mut app, 1);
        history(&mut app, 1);
        assert!(app.input_text().starts_with("쓰던 글[Paste #1 +2 lines]"), "{}", app.input_text());
        assert_eq!(app.cursor, 2, "커서도 되돌린다");
        assert_eq!(app.pastes.len(), 1, "첨부도 되돌린다");
        assert!(app.hist_pos.is_none() && app.draft.is_none());
    }

    #[test]
    fn reasoning_line_shows_how_long_it_took() {
        let mut e = Entry::new(Kind::Reasoning, "x".repeat(1_200));
        let plain = entry_lines(&e, 60, false)[0].to_string();
        assert!(plain.contains("1,200") && !plain.contains('·'), "시간을 모르면 전처럼: {plain}");
        e.took = Some(Duration::from_millis(65_000));
        let timed = entry_lines(&e, 60, false)[0].to_string();
        assert!(timed.ends_with(&format!(" · {}", metrics::dur(65_000))), "{timed}");

        // 첫 추론 조각부터 추론이 아닌 다음 이벤트까지
        let mut app = App::new(std::env::temp_dir());
        let t0 = Instant::now();
        app.stream(Kind::Reasoning, "생각");
        app.reasoning_since = Some((0, t0));
        finish_reasoning(&mut app, t0 + Duration::from_millis(3_200));
        assert_eq!(app.entries[0].took, Some(Duration::from_millis(3_200)));
        assert!(app.reasoning_since.is_none());
        // 그 자리가 추론이 아니면 아무것도 적지 않는다
        app.push(Kind::Notice, "안내");
        app.reasoning_since = Some((1, t0));
        finish_reasoning(&mut app, t0);
        assert!(app.entries[1].took.is_none());
    }

    #[test]
    fn at_completion_lists_one_folder_level() {
        let chars = |s: &str| s.chars().collect::<Vec<_>>();
        assert_eq!(at_word(&chars("이거 봐 @src/ma"), 12), Some((5, "src/ma".into())));
        assert_eq!(at_word(&chars("이거 봐 @src/ma"), 99), Some((5, "src/ma".into())), "커서가 넘쳐도 자르지 않는다");
        assert_eq!(at_word(&chars("이거 봐 @src/ma"), 4), None, "커서 앞 낱말만 본다");
        assert_eq!(at_word(&chars("mail@x"), 6), None, "낱말이 @ 로 시작할 때만");
        assert_eq!(at_split("src/ma"), ("src/".into(), "ma".into()));
        assert_eq!(at_split("Ca"), (String::new(), "Ca".into()));
        let entries: Vec<(String, bool)> = [
            (".git", true),
            (".build", true),
            (".env", false),
            ("Cargo.toml", false),
            ("crates", true),
            ("node_modules", true),
            ("target", true),
        ]
        .iter()
        .map(|(n, d)| (n.to_string(), *d))
        .collect();
        assert_eq!(
            at_candidates(&entries, "c"),
            vec![("Cargo.toml".to_string(), false), ("crates".to_string(), true)],
            "숨김·node_modules·target 제외, 대소문자 무시 앞부분"
        );
        let many: Vec<(String, bool)> = (0..30).map(|i| (format!("f{i:02}"), false)).collect();
        assert_eq!(at_candidates(&many, "").len(), AT_MAX);

        // 실제 폴더 한 단계: 폴더는 / 를 붙이고, 고르면 낱말만 바꾼다
        let dir = std::env::temp_dir().join(format!("xita-at-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src/deep")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "").unwrap();
        let mut app = App::new(std::env::temp_dir());
        app.status.cwd = dir.display().to_string();
        app.set_input("봐 @s 끝");
        app.cursor = 4;
        refresh_at_dir(&mut app);
        let items = popup_items(&app);
        assert_eq!(items.iter().map(|i| i.label.as_str()).collect::<Vec<_>>(), ["src/"]);
        assert_eq!(items[0].fill, "봐 @src/ 끝");
        assert_eq!(items[0].complete, Some(7), "커서는 채운 낱말 바로 뒤");
        app.set_input(&items[0].fill);
        app.cursor = 7;
        refresh_at_dir(&mut app);
        let labels: Vec<String> = popup_items(&app).into_iter().map(|i| i.label).collect();
        assert_eq!(labels, ["deep/", "main.rs"], "한 단계만");
        app.set_input("@없는폴더/");
        refresh_at_dir(&mut app);
        assert!(popup_items(&app).is_empty(), "읽기 오류는 빈 목록");
        app.set_input("그냥 글");
        refresh_at_dir(&mut app);
        assert!(app.at_dir.is_none(), "@ 낱말이 없으면 비운다");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn suggests_commands_then_arguments() {
        let models = vec!["lite/qwen".to_string(), "zai/glm-5.3".to_string(), "zai/glm-5.2".to_string()];
        let names = |v: Vec<Item>| v.into_iter().map(|i| i.label).collect::<Vec<_>>();

        assert_eq!(
            names(suggest("/mo", &models, &[], &[])),
            ["/models", "/mode", "/memory"],
            "/model 은 없다, 앞부분 일치가 먼저"
        );
        assert_eq!(names(suggest("/mode p", &models, &[], &[])), ["plan"]);
        assert_eq!(names(suggest("/ses", &models, &[], &[])), ["/sessions"]);
        assert_eq!(names(suggest("/arn", &models, &[], &[])), ["/harness"], "포함 일치");
        let resume = &suggest("/res", &models, &[], &[])[0];
        assert_eq!(
            (resume.fill.as_str(), resume.tab.as_str()),
            ("/resume", "/resume "),
            "Enter 는 실행(선택기), Tab 은 인자 입력"
        );
        assert_eq!(suggest("/new", &models, &[], &[])[0].tab, "/new");

        assert_eq!(names(suggest("/models glm", &models, &[], &[])), ["zai/glm-5.3", "zai/glm-5.2"]);
        assert_eq!(names(suggest("/models ", &models, &[], &[])).len(), 4, "모델 3 + refresh");
        assert_eq!(suggest("/models 5.2", &models, &[], &[])[0].fill, "/models zai/glm-5.2");
        assert_eq!(names(suggest("/models ref", &models, &[], &[])), ["refresh"]);
        assert_eq!(names(suggest("/language e", &models, &[], &[])), ["en"]);
        assert!(suggest("/provider", &models, &[], &[]).is_empty(), "/provider 는 없다");
        assert!(suggest("/think", &models, &[], &[]).is_empty(), "/think 는 없다");
        assert_eq!(names(suggest("/effort hi", &models, &[], &[])), ["high", "xhigh"], "앞부분 일치가 먼저");
        assert!(suggest("hello /mo", &models, &[], &[]).is_empty());
        assert!(suggest("/models zai g", &models, &[], &[]).is_empty());
    }

    #[test]
    fn picker_starts_on_current_and_filters() {
        let item = |v: &str, d: &str, current| PickItem {
            value: v.into(),
            label: v.into(),
            detail: d.into(),
            current,
            ..Default::default()
        };
        let mut p = Picker::new(Pick {
            title: "Model".into(),
            command: "/models".into(),
            items: vec![item("lite/qwen", "128k", false), item("zai/glm-5.3", "200k · no key", true)],
            ..Default::default()
        });
        assert_eq!(p.sel, 1, "지금 쓰는 값에서 시작");
        p.filter = "no key".into();
        assert_eq!(p.visible(), vec![1], "설명으로도 거른다");
        p.filter = "QW".into();
        assert_eq!(p.visible(), vec![0]);
    }

    #[test]
    fn grouped_picker_puts_meta_under_names() {
        use xita_harness::commands::PickGroup;
        let item = |g: &str, m: &str, d: &str, current| PickItem {
            value: format!("{g}/{m}"),
            label: m.into(),
            detail: d.into(),
            current,
            group: g.into(),
        };
        let group = |id: &str, d: &str| PickGroup { id: id.into(), detail: d.into() };
        let mut p = Picker::new(Pick {
            title: "Models".into(),
            command: "/models".into(),
            items: vec![
                item("lite", "qwen", "ctx 262K", false),
                item("zai", "glm-5.3", "ctx 200K · in use", true),
                item("zai", "glm-5.2", "ctx 128K", false),
            ],
            groups: vec![group("lite", "openai-chat · lite:4000/v1"), group("zai", "openai-chat · api.z.ai")],
        });
        let render = |p: &Picker, h: u16| {
            let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, h)).unwrap();
            t.draw(|f| draw_picker(f, p, f.area())).unwrap();
            let buf = t.backend().buffer().clone();
            (0..h)
                .map(|y| (0..60).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string())
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
        };
        let rows = render(&p, 20);
        let at =
            |needle: &str| rows.iter().position(|l| l.contains(needle)).unwrap_or_else(|| panic!("{needle}: {rows:?}"));
        assert!(at(" lite  openai-chat") < at("qwen"), "묶음 머리줄이 먼저");
        assert_eq!(at("ctx 262K"), at("qwen") + 1, "메타는 이름 아래 줄");
        assert!(at(" zai  openai-chat") < at("glm-5.3"));
        assert!(rows[at("glm-5.3")].contains("● glm-5.3"), "사용 중 표시");

        // 좁은 창에서 아래 항목을 고르면 맨 위에 그 묶음 머리줄이 붙는다
        p.sel = 2;
        let rows = render(&p, 8);
        assert!(rows.iter().any(|l| l.contains(" zai  openai-chat")), "{rows:?}");
        assert!(rows.iter().any(|l| l.contains("› ") && l.contains("glm-5.2")), "{rows:?}");
        assert!(rows.iter().any(|l| l.contains("ctx 128K")), "{rows:?}");
    }

    #[test]
    fn scrolled_up_shows_a_jump_to_latest_button() {
        let mut app = App::new(std::env::temp_dir().join("xita-jump-test"));
        for i in 0..80 {
            app.push(Kind::Notice, format!("line {i}"));
        }
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        let text = |t: &ratatui::Terminal<ratatui::backend::TestBackend>| {
            let buf = t.backend().buffer().clone();
            (0..24).map(|y| (0..80).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>()).collect::<Vec<_>>()
        };
        t.draw(|f| draw(f, &mut app)).unwrap();
        assert!(app.jump_rect.is_none(), "following the bottom: no button");
        app.scroll_top = Some(0);
        t.draw(|f| draw(f, &mut app)).unwrap();
        let r = app.jump_rect.expect("button while scrolled up");
        let rows = text(&t);
        let row = rows[r.y as usize].replace(' ', "");
        assert!(row.contains("최신으로") || row.contains("Jumptolatest"), "{rows:?}");
        // 가운데 아래 줄
        assert!(r.x > 0 && r.x + r.width < 80 && r.y == app.body_rect.y + app.body_rect.height - 1);
    }

    fn approval(id: &str, summary: &str, scope: Option<&str>, seq: u64) -> PendingApproval {
        PendingApproval {
            id: id.into(),
            name: "shell".into(),
            summary: summary.into(),
            scope: scope.map(str::to_string),
            seq,
        }
    }

    #[tokio::test]
    async fn approval_list_takes_arrows_numbers_and_a_note() {
        let home = std::env::temp_dir().join("xita-approval-test");
        let runner = Arc::new(Backend::Setup(xita_harness::config::Layers {
            home: home.clone(),
            profile: None,
            patches: vec![],
        }));
        let mut app = App::new(home);
        let key = |c: KeyCode| Event::Key(KeyEvent::new(c, KeyModifiers::NONE));
        let severe = "⚠ 다시 확인: git 강제 push\n왜: rebase\n$ git push -f";
        app.approvals.push_back(approval("c1", "$ cargo test", Some("`cargo` 로 시작하는 명령"), 1));
        app.approvals.push_back(approval("c2", severe, None, 2));
        app.approvals.push_back(approval("c3", "$ rm x", None, 3));
        let screen = |app: &mut App| {
            let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 30)).unwrap();
            t.draw(|f| draw(f, app)).unwrap();
            let buf = t.backend().buffer().clone();
            (0..30).map(|y| (0..90).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>()).collect::<Vec<_>>()
        };
        // 보통 작업: 1–5 가 다 보이고, 대기 수가 제목 줄에
        let rows = screen(&mut app);
        assert!(["1.", "2.", "3.", "4.", "5."].iter().all(|n| rows.iter().any(|r| r.contains(n))), "{rows:?}");
        assert!(rows.iter().any(|r| r.contains("+2")), "{rows:?}");
        // 범위가 2·3번 뒤에 " · …" 로 붙고 백틱은 빠진다 (1번에는 없다)
        let squeezed: Vec<String> = rows.iter().map(|r| r.replace(' ', "")).collect();
        let with_scope = |n: &str| squeezed.iter().any(|r| r.contains(n) && r.contains("·cargo로시작하는명령"));
        assert!(with_scope("2.") && with_scope("3.") && !with_scope("1."), "{rows:?}");
        assert!(!rows.iter().any(|r| r.contains('`')), "{rows:?}");
        // ↓↓ ↩ = 3번 (항상 허용)
        on_approval_event(&mut app, key(KeyCode::Down), &runner);
        on_approval_event(&mut app, key(KeyCode::Char('j')), &runner);
        assert_eq!(app.approval_pick, 3);
        on_approval_event(&mut app, key(KeyCode::Enter), &runner);
        assert_eq!(app.approvals.len(), 2);
        assert_eq!(app.approval_pick, 1, "다음 요청은 1번부터");
        // 처음 보는 주소: 다섯 가지를 다 고를 수 있고, 한 번 허용하면 다시 묻지 않게 3번부터
        let host = "⚠ 처음 보는 주소: a.example — 토큰으로 외부 주소 호출\n감지: 변수 $T → 요청 헤더\n$ curl a.example";
        assert_eq!(approval_choices(host).len(), 5);
        assert!(approval_warns(host) && approval_warns(severe) && !approval_warns("$ ls"));
        assert!(app.entries.last().is_some_and(|e| e.text.starts_with("? shell · ")));
        // 심각한 작업: 3번이 없고 3 키는 무시, ↓ 는 2 → 4 로 건너뛴다
        let rows = screen(&mut app);
        assert!(!rows.iter().any(|r| r.contains("3.")), "{rows:?}");
        on_approval_event(&mut app, key(KeyCode::Char('3')), &runner);
        on_approval_event(&mut app, key(KeyCode::Char('r')), &runner);
        assert_eq!(app.approvals.len(), 2, "숨긴 번호는 받지 않는다");
        on_approval_event(&mut app, key(KeyCode::Down), &runner);
        on_approval_event(&mut app, key(KeyCode::Down), &runner);
        assert_eq!(app.approval_pick, 4);
        on_approval_event(&mut app, key(KeyCode::Up), &runner);
        assert_eq!(app.approval_pick, 2);
        // 5번: 입력칸 (한글·붙여넣기는 한 줄), Esc 는 목록으로
        on_approval_event(&mut app, key(KeyCode::Char('5')), &runner);
        assert!(app.approval_note.is_some());
        for c in "다르게".chars() {
            on_approval_event(&mut app, key(KeyCode::Char(c)), &runner);
        }
        on_approval_event(&mut app, Event::Paste(" 해\n봐".into()), &runner);
        assert_eq!(app.approval_note.as_ref().map(|(t, _)| t.iter().collect::<String>()), Some("다르게 해 봐".into()));
        let rows = screen(&mut app);
        assert!(rows.iter().any(|r| r.replace(' ', "").contains("다르게해봐")), "{rows:?}");
        on_approval_event(&mut app, key(KeyCode::Esc), &runner);
        assert!(app.approval_note.is_none() && app.approvals.len() == 2 && app.approval_pick == 5);
        on_approval_event(&mut app, key(KeyCode::Enter), &runner);
        for c in "force-with-lease 로".chars() {
            on_approval_event(&mut app, key(KeyCode::Char(c)), &runner);
        }
        on_approval_event(&mut app, key(KeyCode::Enter), &runner);
        assert_eq!(app.approvals.len(), 1);
        assert!(app.entries.last().is_some_and(|e| e.text.contains("force-with-lease 로")), "메모가 보인다");
        // 빈 메모로 ↩ 는 그냥 거절, Esc 는 4번(거절)
        on_approval_event(&mut app, key(KeyCode::Char('5')), &runner);
        on_approval_event(&mut app, key(KeyCode::Enter), &runner);
        assert!(app.approvals.is_empty());
        assert!(app.entries.last().is_some_and(|e| e.text.ends_with("거절") || e.text.ends_with("declined")));
    }

    fn ask_args() -> String {
        serde_json::json!({"questions": [
            {"question": "어느 방식으로 할까요?", "header": "방식", "options": [
                {"label": "A", "description": "빠름"}, {"label": "B"}]},
            {"question": "범위는?", "options": [{"label": "웹만"}, {"label": "전부"}, {"label": "데스크탑"}], "multi_select": true}
        ]})
        .to_string()
    }

    #[test]
    fn ask_arguments_are_read_like_the_tool_checks_them() {
        use serde_json::json;
        let asks = parse_ask(&ask_args()).expect("valid");
        assert_eq!(asks.len(), 2);
        assert_eq!(asks[0].header.as_deref(), Some("방식"));
        assert_eq!(asks[0].options, vec![("A".to_string(), Some("빠름".to_string())), ("B".to_string(), None)]);
        assert!(!asks[0].multi && asks[1].multi);
        // 못 읽으면 띄우지 않는다
        let read = |v: serde_json::Value| parse_ask(&v.to_string());
        assert!(parse_ask("not json").is_none());
        assert!(read(json!({"questions": []})).is_none(), "질문 0개");
        let q = json!({"question": "q", "options": [{"label": "a"}, {"label": "b"}]});
        assert!(
            read(json!({"questions": [q.clone(), q.clone(), q.clone(), q.clone(), q.clone()]})).is_none(),
            "질문 5개"
        );
        assert!(read(json!({"questions": [{"question": "q", "options": [{"label": "a"}]}]})).is_none(), "선택지 1개");
        let five = json!([{"label": "a"}, {"label": "b"}, {"label": "c"}, {"label": "d"}, {"label": "e"}]);
        assert!(read(json!({"questions": [{"question": "q", "options": five}]})).is_none(), "선택지 5개");
        let twice = json!([{"label": "a"}, {"label": " a "}]);
        assert!(read(json!({"questions": [{"question": "q", "options": twice}]})).is_none(), "겹치는 label");
        let blank = json!({"question": " ", "options": [{"label": "a"}, {"label": "b"}]});
        assert!(read(json!({"questions": [blank]})).is_none(), "빈 질문");
        assert!(read(json!({"questions": [q, {"question": "q2"}]})).is_none(), "하나라도 못 읽으면 띄우지 않는다");
        // 화면용 정리: 칩은 16자까지, 질문·설명의 제어 문자는 빼고, label 은 앞뒤 공백만 떼어 그대로 보낸다
        let tidy = read(json!({"questions": [{
            "question": "첫 줄\n\t둘째 줄",
            "header": "아주아주아주아주아주긴주제이름입니다",
            "options": [{"label": " 그대로 ", "description": "  "}, {"label": "b", "description": "옅은\n설명"}]
        }]}))
        .unwrap();
        assert_eq!(tidy[0].question, "첫 줄\n둘째 줄");
        assert_eq!(tidy[0].header.as_deref().map(|h| h.chars().count()), Some(HEADER_MAX + 1), "16자 + …");
        assert_eq!(tidy[0].options[0], ("그대로".to_string(), None));
        assert_eq!(tidy[0].options[1].1.as_deref(), Some("옅은 설명"));
    }

    #[test]
    fn answers_and_the_line_left_in_the_conversation() {
        let asks = parse_ask(&ask_args()).unwrap();
        // 하나 고르기: 고른 줄 / 여러 개 고르기: 켠 것 전부, 없으면 확정 안 함
        assert_eq!(picked_answer(&asks[0], 1, &[]), Some(Answer { selected: vec!["B".into()], text: None }));
        assert_eq!(picked_answer(&asks[0], 9, &[]), None);
        assert_eq!(picked_answer(&asks[1], 0, &[false, false, false]), None, "하나도 없으면 확정 안 함");
        assert_eq!(
            picked_answer(&asks[1], 0, &[true, false, true]).map(|a| a.selected),
            Some(vec!["웹만".to_string(), "데스크탑".to_string()])
        );
        // 직접 쓴 답: 앞뒤 공백을 떼고 고른 것은 비운다. 빈 글이면 None
        let own: Vec<char> = " 다음에 ".chars().collect();
        assert_eq!(typed_answer(&own), Some(Answer { selected: vec![], text: Some("다음에".into()) }));
        assert_eq!(typed_answer(&[' ', ' ']), None);
        // 대화 줄: 질문마다 ' / ' 로 잇고 60자(char)까지
        let a = vec![
            Answer { selected: vec!["A".into()], text: None },
            Answer { selected: vec!["웹만".into(), "전부".into()], text: None },
        ];
        assert_eq!(answer_line(&a), xita_harness::tr!("? 질문 · A / 웹만, 전부", "? question · A / 웹만, 전부"));
        let long = vec![Answer { selected: vec![], text: Some("가".repeat(70)) }];
        let line = answer_line(&long);
        assert!(line.ends_with(&format!("{}…", "가".repeat(ANSWER_LINE_MAX))), "{line}");
        assert!(!line.contains(&"가".repeat(ANSWER_LINE_MAX + 1)), "{line}");
    }

    #[test]
    fn approval_choices_carry_the_scope_on_2_and_3() {
        let scope = Some("`cargo` 로 시작하는 명령");
        assert_eq!(
            approval_choice_text(2, scope),
            xita_harness::tr!(
                "예, 이 세션 동안 같은 종류는 묻지 않기 · `cargo` 로 시작하는 명령",
                "Yes, and don't ask again for this kind in this session · `cargo` 로 시작하는 명령"
            )
        );
        assert!(approval_choice_text(3, scope).ends_with(" · `cargo` 로 시작하는 명령"));
        for n in [1, 4, 5] {
            assert!(!approval_choice_text(n, scope).contains("cargo"), "{n}번에는 범위가 없다");
        }
        assert_eq!(approval_choice_text(2, None), approval_choice_text(2, Some("  ")), "없으면 지금 그대로");
        assert_eq!(approval_choice_text(9, scope), "");
        // 백틱 부분은 백틱을 빼고 강조색
        let (base, code) = (Style::default(), Style::default().fg(th().accent));
        let spans = code_spans("2. 예 · `cargo` 로", base, code);
        assert_eq!(spans.iter().map(|s| s.content.as_ref()).collect::<String>(), "2. 예 · cargo 로");
        assert_eq!(spans.iter().filter(|s| s.style == code).map(|s| s.content.as_ref()).collect::<Vec<_>>(), ["cargo"]);
    }

    #[test]
    fn question_card_walks_questions_and_sends_in_order() {
        let mut card = QuestionCard::new("q1".into(), 1, parse_ask(&ask_args()).unwrap());
        // 1번 질문(하나 고르기): ↓ 로 B, ↩ 확정 → 2번 질문
        assert_eq!(card.key(KeyCode::Down), CardStep::Stay);
        assert_eq!(card.key(KeyCode::Enter), CardStep::Stay);
        assert_eq!((card.at, card.pick), (1, 0));
        // 2번(여러 개): 아무것도 안 켜고 ↩ 는 확정 안 함, 숫자·Space 로 켜고 끈다
        assert_eq!(card.key(KeyCode::Enter), CardStep::Stay);
        assert_eq!(card.at, 1);
        card.key(KeyCode::Char('3'));
        card.key(KeyCode::Char('1'));
        card.key(KeyCode::Char(' '));
        card.key(KeyCode::Char(' '));
        assert_eq!(card.checked[1], vec![true, false, true]);
        // ← 이전 질문: 확정했던 B 자리에서 시작한다
        card.key(KeyCode::Left);
        assert_eq!((card.at, card.pick), (0, 1));
        // 하나 고르기의 숫자는 바로 확정 → 다시 2번, 켠 것은 그대로
        assert_eq!(card.key(KeyCode::Char('1')), CardStep::Stay);
        assert_eq!(card.at, 1);
        assert_eq!(card.checked[1], vec![true, false, true]);
        assert_eq!(
            card.key(KeyCode::Enter),
            CardStep::Send(vec![
                Answer { selected: vec!["A".into()], text: None },
                Answer { selected: vec!["웹만".into(), "데스크탑".into()], text: None },
            ])
        );
    }

    #[test]
    fn question_card_takes_an_own_answer_and_esc_dismisses() {
        let key = |c: KeyCode| Event::Key(KeyEvent::new(c, KeyModifiers::NONE));
        let one =
            serde_json::json!({"questions": [{"question": "어떻게?", "options": [{"label": "a"}, {"label": "b"}]}]});
        let one = one.to_string();
        let mut card = QuestionCard::new("q2".into(), 1, parse_ask(&one).unwrap());
        // 3 = 직접 입력: 입력칸이 열리고, 빈 ↩ 와 Esc 는 목록으로
        card.key(KeyCode::Char('3'));
        assert!(card.typing.is_some());
        assert_eq!(card.type_event(key(KeyCode::Enter)), CardStep::Stay);
        assert!(card.typing.is_none() && card.pick == 2);
        card.key(KeyCode::Enter);
        assert_eq!(card.type_event(key(KeyCode::Esc)), CardStep::Stay);
        assert!(card.typing.is_none());
        // 다시 열어 한글·붙여넣기(한 줄로) → ↩ 확정 = 마지막 질문이라 보낸다 (고른 것은 빈 배열)
        card.key(KeyCode::Enter);
        for c in "다음".chars() {
            card.type_event(key(KeyCode::Char(c)));
        }
        card.type_event(Event::Paste(" 주\n에".into()));
        assert_eq!(
            card.type_event(key(KeyCode::Enter)),
            CardStep::Send(vec![Answer { selected: vec![], text: Some("다음 주 에".into()) }])
        );
        // 목록에서 Esc 는 닫기, 없는 번호는 무시
        let mut card = QuestionCard::new("q3".into(), 1, parse_ask(&one).unwrap());
        assert_eq!(card.key(KeyCode::Char('9')), CardStep::Stay);
        assert_eq!(card.pick, 0);
        assert_eq!(card.key(KeyCode::Esc), CardStep::Dismiss);
    }

    #[test]
    fn question_text_lists_every_question_and_its_options() {
        // 질문마다 (주제 칩이 있으면 `[주제] ` +) 질문 글과 선택지 "번호. 이름 — 설명", 질문 사이는 빈 줄.
        // "직접 입력" 줄과 ›·[x] 표시는 넣지 않는다
        assert_eq!(
            question_text(&parse_ask(&ask_args()).unwrap()),
            "[방식] 어느 방식으로 할까요?\n1. A (추천) — 빠름\n2. B\n\n범위는?\n1. 웹만 (추천)\n2. 전부\n3. 데스크탑"
        );
        // 주제 칩이 없으면 질문 글로 시작한다. 여러 줄 질문은 그대로 두고, 이름의 줄바꿈·탭은 한 칸 공백으로 모은다 (화면과 같은 규칙)
        let plain = serde_json::json!({"questions": [{
            "question": "첫 줄\n둘째 줄",
            "options": [{"label": "이\n름", "description": "설\t명"}, {"label": "b"}]
        }]});
        assert_eq!(
            question_text(&parse_ask(&plain.to_string()).unwrap()),
            "첫 줄\n둘째 줄\n1. 이 름 (추천) — 설 명\n2. b"
        );
    }

    /// 추천 표시가 있으면 그 선택지, 없으면 첫 선택지(관례)에 배지
    #[test]
    fn recommended_option_is_badged() {
        let marked = serde_json::json!({"questions": [{"question": "q", "options": [
            {"label": "a"}, {"label": "b", "recommended": true}]}]});
        let asks = parse_ask(&marked.to_string()).unwrap();
        assert_eq!(asks[0].rec, 1);
        assert!(question_text(&asks).contains("2. b (추천)"));
        let plain = parse_ask(&ask_args()).unwrap();
        assert_eq!(plain[0].rec, 0, "표시가 없으면 첫 선택지");
    }

    #[test]
    fn question_copy_message_names_the_question_and_where_it_went() {
        let here = question_copy_message(41, true, false);
        let sent = question_copy_message(41, false, true);
        let failed = question_copy_message(41, false, false);
        let word = t("질문", "question");
        for m in [&here, &sent, &failed] {
            assert!(m.contains(word), "{m}");
        }
        assert!(here.contains("41") && sent.contains("41") && !failed.contains("41"), "{here} / {sent} / {failed}");
        assert_ne!(here, sent);
        assert_ne!(sent, failed);
        // 드래그 복사의 안내와는 다른 글 (무엇을 복사했는지가 적힌다)
        assert_ne!(here, copy_message(41, true, false));
        assert_eq!(here, xita_harness::tr!("질문 41자 복사함", "question · copied 41 chars"));
        assert_eq!(
            sent,
            xita_harness::tr!(
                "질문 41자를 터미널 클립보드로 보냄",
                "question · sent 41 chars to the terminal clipboard"
            )
        );
        assert_eq!(failed, t("질문을 복사하지 못함", "could not copy the question"));
    }

    #[tokio::test]
    async fn question_card_copy_key_keeps_the_card_and_sends_no_answer() {
        let home = std::env::temp_dir().join("xita-question-copy-test");
        let runner = Arc::new(Backend::Setup(xita_harness::config::Layers {
            home: home.clone(),
            profile: None,
            patches: vec![],
        }));
        let (tx, mut rx) = mpsc::unbounded_channel::<UiMsg>();
        let mut app = App::new(home);
        let key = |c: KeyCode, m: KeyModifiers| Event::Key(KeyEvent::new(c, m));
        app.arrivals = 1;
        app.questions.push_back(QuestionCard::new("q1".into(), 1, parse_ask(&ask_args()).unwrap()));
        // 목록의 c: 복사만 요청한다 (답을 보내는 Send 가 아니다). 고른 줄·확정한 답을 바꾸지 않는다
        {
            let card = app.questions.front_mut().unwrap();
            card.key(KeyCode::Down);
            assert_eq!(card.key(KeyCode::Char('c')), CardStep::Copy);
            // 한글 자판(2벌식)에서 c 는 ㅊ 로 들어온다
            assert_eq!(card.key(KeyCode::Char('ㅊ')), CardStep::Copy);
            assert_eq!((card.at, card.pick), (0, 1));
            assert!(card.answers.iter().all(Option::is_none) && card.typing.is_none());
            // B 를 확정해 2번(여러 개 고르기)으로: 켠 선택지도 건드리지 않는다
            assert_eq!(card.key(KeyCode::Enter), CardStep::Stay);
            assert_eq!((card.at, card.pick), (1, 0));
            card.key(KeyCode::Char('1'));
            assert_eq!(card.checked[1], vec![true, false, false]);
            assert_eq!(card.key(KeyCode::Char('c')), CardStep::Copy);
            assert_eq!(card.checked[1], vec![true, false, false]);
            // c 뒤에 다른 키는 그대로: j 는 아래로, 없는 번호는 무시
            assert_eq!(card.key(KeyCode::Char('j')), CardStep::Stay);
            assert_eq!(card.pick, 1);
            assert_eq!(card.key(KeyCode::Char('9')), CardStep::Stay);
            assert_eq!(card.pick, 1);
        }
        // 직접 입력 중의 c 는 글자다 (복사하지 않는다) — 클립보드를 쓰지 않는 경로라 통합으로 확인한다
        app.questions.front_mut().unwrap().pick = 3;
        on_terminal_event(&mut app, key(KeyCode::Enter, KeyModifiers::NONE), &runner, &tx);
        assert!(app.questions.front().unwrap().typing.is_some());
        for c in "cli".chars() {
            on_terminal_event(&mut app, key(KeyCode::Char(c), KeyModifiers::NONE), &runner, &tx);
        }
        let typed: String = app.questions.front().unwrap().typing.as_ref().unwrap().0.iter().collect();
        assert_eq!(typed, "cli");
        assert!(app.flash.is_none(), "글자 입력은 복사 안내를 띄우지 않는다");
        assert!(rx.try_recv().is_err(), "답을 보내지 않는다");
        // Ctrl+C 는 그대로 답하지 않고 닫는다
        on_terminal_event(&mut app, key(KeyCode::Char('c'), KeyModifiers::CONTROL), &runner, &tx);
        assert!(app.questions.is_empty());
        let Some(UiMsg::Answered(line, _)) = rx.recv().await else { panic!("answered 가 와야 한다") };
        assert_eq!(line, t("? 질문 · 답하지 않음", "? question · not answered"));
    }

    #[tokio::test]
    async fn question_card_draws_in_arrival_order_and_reports_the_answer() {
        let home = std::env::temp_dir().join("xita-question-test");
        let runner = Arc::new(Backend::Setup(xita_harness::config::Layers {
            home: home.clone(),
            profile: None,
            patches: vec![],
        }));
        let (tx, mut rx) = mpsc::unbounded_channel::<UiMsg>();
        let mut app = App::new(home);
        let key = |c: KeyCode| Event::Key(KeyEvent::new(c, KeyModifiers::NONE));
        let screen = |app: &mut App| {
            let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 30)).unwrap();
            t.draw(|f| draw(f, app)).unwrap();
            let buf = t.backend().buffer().clone();
            (0..30)
                .map(|y| (0..90).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>().replace(' ', ""))
                .collect::<Vec<_>>()
        };
        let has = |rows: &[String], s: &str| rows.iter().any(|r| r.contains(&s.replace(' ', "")));
        let call = |id: &str| {
            UiMsg::Agent(AgentEvent::ToolCall(xita_llm::ToolCall {
                id: id.into(),
                name: xita_harness::questions::TOOL.into(),
                arguments: ask_args(),
            }))
        };
        // 승인이 먼저 오고 질문이 뒤에 오면 승인부터 (대기 수에 질문도 센다)
        app.arrivals = 1;
        app.approvals.push_back(approval("a1", "$ cargo test", None, 1));
        on_ui_msg(&mut app, call("q1"), &runner, &tx).await;
        on_ui_msg(&mut app, call("q1"), &runner, &tx).await;
        assert_eq!(app.questions.len(), 1, "같은 id 는 하나만");
        assert!(!question_first(&app));
        let rows = screen(&mut app);
        assert!(has(&rows, "shell") && has(&rows, "+1"), "{rows:?}");
        // 승인에 답하면 질문 카드: 머리 "질문 1/2" + 칩, 선택지(설명), 직접 입력, 안내
        on_terminal_event(&mut app, key(KeyCode::Char('1')), &runner, &tx);
        assert!(app.approvals.is_empty() && question_first(&app));
        let rows = screen(&mut app);
        assert!(has(&rows, &format!("{} 1/2", t("질문", "Question"))) && has(&rows, "방식"), "{rows:?}");
        assert!(has(&rows, "1. A") && has(&rows, "빠름") && has(&rows, "2. B"), "{rows:?}");
        assert!(has(&rows, &format!("3. {}", t("직접 입력", "Type your own answer"))), "{rows:?}");
        assert!(
            has(
                &rows,
                t(
                    "↑↓ 고르기 · ↩ 확정 · 숫자 · c 복사 · Esc 답하지 않기",
                    "↑↓ choose · ↩ confirm · number · c copy · Esc don't answer"
                )
            ),
            "{rows:?}"
        );
        // 1번 확정 → 2번(여러 개 고르기): 체크 칸과 Space·c 복사 안내
        on_terminal_event(&mut app, key(KeyCode::Char('1')), &runner, &tx);
        let rows = screen(&mut app);
        assert!(has(&rows, "2/2") && has(&rows, "1. [ ] 웹만"), "{rows:?}");
        assert!(
            has(
                &rows,
                t(
                    "↑↓ 고르기 · Space 켜고 끄기 · ↩ 확정 · 숫자 · c 복사 · Esc 답하지 않기",
                    "↑↓ choose · Space toggle · ↩ confirm · number · c copy · Esc don't answer"
                )
            ),
            "{rows:?}"
        );
        // c 복사의 결과 안내는 카드가 덮지 않는 입력창 제목에 잠깐 보인다 (드래그 복사와 같은 자리). 카드는 그대로다
        app.flash = Some((question_copy_message(41, true, false), Instant::now()));
        let rows = screen(&mut app);
        assert!(has(&rows, &question_copy_message(41, true, false)), "{rows:?}");
        assert!(has(&rows, "2/2") && has(&rows, "1. [ ] 웹만"), "안내가 떠도 카드는 그대로: {rows:?}");
        app.flash = None;
        // 4 = 직접 입력: 한글 입력칸이 보이고 ↩ 로 마지막 확정 → 보낸다
        on_terminal_event(&mut app, key(KeyCode::Char('4')), &runner, &tx);
        for c in "데스크탑은 다음에".chars() {
            on_terminal_event(&mut app, key(KeyCode::Char(c)), &runner, &tx);
        }
        let rows = screen(&mut app);
        assert!(has(&rows, "› 데스크탑은 다음에"), "{rows:?}");
        on_terminal_event(&mut app, key(KeyCode::Enter), &runner, &tx);
        assert!(app.questions.is_empty(), "마지막 확정이면 카드를 닫고 보낸다");
        // 세션 없는 백엔드는 답할 곳이 없어 answered=false → 반영되지 않았다는 줄
        let msg = rx.recv().await.unwrap();
        let UiMsg::Answered(line, res) = &msg else { panic!("answered 가 와야 한다") };
        assert_eq!(line, &xita_harness::tr!("? 질문 · A / 데스크탑은 다음에", "? question · A / 데스크탑은 다음에"));
        assert_eq!(res, &Ok(false));
        on_ui_msg(&mut app, msg, &runner, &tx).await;
        assert_eq!(app.entries.last().map(|e| e.text.as_str()), Some(stale_answer_line()));
        // 닿았으면 답 줄, 못 보냈으면 오류 줄
        on_ui_msg(&mut app, UiMsg::Answered("? x".into(), Ok(true)), &runner, &tx).await;
        assert_eq!(app.entries.last().map(|e| e.text.as_str()), Some("? x"));
        on_ui_msg(&mut app, UiMsg::Answered("? y".into(), Err("502 down".into())), &runner, &tx).await;
        assert!(app.entries.last().is_some_and(|e| e.kind == Kind::Error && e.text == "! 502 down"));
        // 같은 id 의 도구 결과가 오면 카드를 닫는다
        on_ui_msg(&mut app, call("q2"), &runner, &tx).await;
        assert_eq!(app.questions.len(), 1);
        let done = AgentEvent::ToolResult {
            call_id: "q2".into(),
            name: xita_harness::questions::TOOL.into(),
            outcome: Outcome::Ok,
            content: "The owner answered:".into(),
        };
        on_ui_msg(&mut app, UiMsg::Agent(done), &runner, &tx).await;
        assert!(app.questions.is_empty());
        // 다른 화면이 먼저 답하면(card/closed) 질문·승인 카드를 닫고, 맨 앞 승인에서 고르던 번호를 처음으로
        on_ui_msg(&mut app, call("q4"), &runner, &tx).await;
        let ask =
            AgentEvent::ApprovalRequest { id: "c9".into(), name: "shell".into(), summary: "$ ls".into(), scope: None };
        on_ui_msg(&mut app, UiMsg::Agent(ask), &runner, &tx).await;
        app.approval_pick = 3;
        for id in ["q4", "c9"] {
            let closed = AgentEvent::CardClosed { id: id.into(), kind: String::new() };
            on_ui_msg(&mut app, UiMsg::Agent(closed), &runner, &tx).await;
        }
        assert!(app.questions.is_empty() && app.approvals.is_empty(), "다른 화면이 답한 카드는 닫힌다");
        assert_eq!(app.approval_pick, 1);
        // Esc 는 답하지 않고 닫는다
        on_ui_msg(&mut app, call("q3"), &runner, &tx).await;
        on_terminal_event(&mut app, key(KeyCode::Esc), &runner, &tx);
        assert!(app.questions.is_empty());
        let Some(UiMsg::Answered(line, _)) = rx.recv().await else { panic!("answered 가 와야 한다") };
        assert_eq!(line, t("? 질문 · 답하지 않음", "? question · not answered"));
        // 못 읽는 인자는 띄우지 않는다
        let bad = UiMsg::Agent(AgentEvent::ToolCall(xita_llm::ToolCall {
            id: "q4".into(),
            name: xita_harness::questions::TOOL.into(),
            arguments: "{\"questions\": []}".into(),
        }));
        on_ui_msg(&mut app, bad, &runner, &tx).await;
        assert!(app.questions.is_empty());
    }

    #[test]
    fn pads_by_display_width() {
        assert_eq!(pad("가나", 6), "가나  ");
        assert_eq!(pad("abcdef", 3), "abc");
    }

    #[test]
    fn wraps_by_display_width() {
        let chars: Vec<char> = "가나다라마".chars().collect();
        assert_eq!(wrap_chars(&chars, 4), vec!["가나", "다라", "마"]);
        let mixed: Vec<char> = "ab\ncd".chars().collect();
        assert_eq!(wrap_chars(&mixed, 10), vec!["ab", "cd"]);
    }

    #[test]
    fn cursor_follows_wrap_and_newlines() {
        let chars: Vec<char> = "가나다\nx".chars().collect();
        assert_eq!(cursor_pos(&chars, 2, 4), (1, 0), "폭 4 에서 '가나' 뒤는 다음 줄 처음");
        assert_eq!(cursor_pos(&chars, 5, 4), (2, 1));
    }

    #[test]
    fn cursor_at_is_the_inverse_of_cursor_pos() {
        let chars: Vec<char> = "가나다라\n\nabc".chars().collect();
        for (row, col, want) in [(0, 9, 1), (0, 2, 1), (0, 3, 1), (1, 0, 2), (1, 2, 3), (2, 5, 5), (3, 1, 7), (3, 9, 9)]
        {
            let at = cursor_at(&chars, row, col, 4).unwrap();
            assert_eq!(at, want, "줄 {row} 칸 {col}");
            assert_eq!(cursor_pos(&chars, at, 4).0, row, "고른 자리는 늘 그 줄에 있다");
        }
        assert_eq!(cursor_at(&chars, 4, 0, 4), None, "없는 줄");
    }

    #[test]
    fn arrows_move_between_input_lines_then_reach_history() {
        let home = std::env::temp_dir();
        let mut app = App::new(home.clone());
        let runner = Arc::new(Backend::Setup(xita_harness::config::Layers { home, profile: None, patches: vec![] }));
        let (tx, _rx) = mpsc::unbounded_channel();
        let press = |app: &mut App, c: KeyCode| {
            on_terminal_event(app, Event::Key(KeyEvent::new(c, KeyModifiers::NONE)), &runner, &tx);
        };
        app.history = vec!["옛 말\n둘째 줄".into(), "한 줄".into()];

        // 짧은 줄을 지나도 처음 칸을 지킨다
        app.set_input("abcdef\nx\nabcdef");
        press(&mut app, KeyCode::Up);
        assert_eq!(app.cursor, 8, "짧은 줄은 끝으로");
        press(&mut app, KeyCode::Up);
        assert_eq!(app.cursor, 6, "긴 줄에서는 처음 칸으로");
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.cursor, 15);
        assert_eq!(app.input_text(), "abcdef\nx\nabcdef", "줄을 옮기는 동안 글은 그대로");
        // 좌우로 움직이면 그 칸이 새 기준이다
        press(&mut app, KeyCode::Home);
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.cursor, 0);

        // 맨 윗줄에서 ↑ 는 기록, 여러 줄짜리 기록도 지나갈 수 있고 ↓ 로 쓰던 글이 돌아온다
        press(&mut app, KeyCode::Up);
        assert_eq!(app.input_text(), "한 줄");
        press(&mut app, KeyCode::Up);
        assert_eq!(app.input_text(), "옛 말\n둘째 줄");
        press(&mut app, KeyCode::Down);
        assert_eq!(app.input_text(), "한 줄");
        press(&mut app, KeyCode::Down);
        assert_eq!((app.input_text().as_str(), app.cursor), ("abcdef\nx\nabcdef", 0));

        // 폭에 접힌 줄도 한 줄로 친다
        app.set_input("가나다라마");
        app.input_width = 4;
        press(&mut app, KeyCode::Up);
        assert_eq!(app.cursor, 3);
        assert!(app.hist_pos.is_none(), "접힌 줄이 남았으면 기록으로 가지 않는다");
    }

    #[test]
    fn long_input_scrolls_with_the_cursor() {
        let mut app = App::new(std::env::temp_dir());
        app.set_input(&(1..=12).map(|i| format!("line{i:02}")).collect::<Vec<_>>().join("\n"));
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 24)).unwrap();
        let mut screen = |app: &mut App| {
            t.draw(|f| draw(f, app)).unwrap();
            let row = t.get_cursor_position().unwrap().y;
            let buf = t.backend().buffer().clone();
            let line = |y: u16| (0..60).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>();
            ((0..24).map(line).collect::<Vec<_>>().join("\n"), line(row))
        };
        let (all, at) = screen(&mut app);
        assert!(all.contains("line05") && !all.contains("line04") && at.contains("line12"), "{all}");
        for want in (1..12).rev() {
            move_line(&mut app, -1);
            let (all, at) = screen(&mut app);
            assert!(at.contains(&format!("line{want:02}")), "커서 줄이 보여야 한다: {at}\n{all}");
        }
        // 윗부분이 보이는 채로 한 줄 내려가면 화면은 그대로다
        move_line(&mut app, 1);
        let (all, at) = screen(&mut app);
        assert!(all.contains("line01") && at.contains("line02"), "{all}");
        // 짧은 글로 바뀌면 처음부터 보인다
        app.set_input("짧은 글");
        assert_eq!(screen(&mut app).1.matches('›').count(), 1);
    }

    #[test]
    fn shift_enter_and_newline_variants_work_while_busy_and_with_popup() {
        let tmp = std::env::temp_dir().join(format!("xita-tui-nl-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let _ = std::fs::write(tmp.join("hello.txt"), "hi");
        let mut app = App::new(tmp.clone());
        app.status.cwd = tmp.display().to_string();
        app.busy = Some((Some(Cancel::default()), Instant::now(), "생각 중".into()));
        let runner = Arc::new(Backend::Setup(xita_harness::config::Layers {
            home: tmp.clone(),
            profile: None,
            patches: vec![],
        }));
        let (tx, _rx) = mpsc::unbounded_channel();
        let key = |c: KeyCode, m: KeyModifiers| Event::Key(KeyEvent::new(c, m));

        // 작업 중 일반 입력에서 Shift+Enter 는 전송하지 않고 개행한다
        app.set_input("첫째 줄");
        on_terminal_event(&mut app, key(KeyCode::Enter, KeyModifiers::SHIFT), &runner, &tx);
        assert_eq!(app.input_text(), "첫째 줄\n");
        assert!(app.steering.is_empty(), "Shift+Enter 로 steer 전송되면 안 된다");

        // `@` 자동완성 팝업이 열린 상태에서도 Shift+Enter 는 팝업이 가로채지 않고 개행한다
        app.set_input("@hel");
        refresh_at_dir(&mut app);
        assert!(!popup_items(&app).is_empty(), "@hel 팝업이 열려 있어야 한다");
        on_terminal_event(&mut app, key(KeyCode::Enter, KeyModifiers::SHIFT), &runner, &tx);
        assert_eq!(app.input_text(), "@hel\n");

        // Char('\r')·Ctrl+Char('\n')·단독 개행 붙여넣기도 모두 개행으로 들어간다
        app.set_input("a");
        on_terminal_event(&mut app, key(KeyCode::Char('\r'), KeyModifiers::NONE), &runner, &tx);
        on_terminal_event(&mut app, key(KeyCode::Char('\n'), KeyModifiers::CONTROL), &runner, &tx);
        on_terminal_event(&mut app, Event::Paste("\r\n".into()), &runner, &tx);
        assert_eq!(app.input_text(), "a\n\n\n");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn welcome_logo_is_shown_once_per_home() {
        let home = std::env::temp_dir().join(format!("xita-welcome-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        assert!(!welcome_seen(&home), "처음에는 안내를 보여 준다");
        mark_welcome_seen(&home);
        assert!(welcome_seen(&home), "한 번 보여 준 뒤에는 다시 보여 주지 않는다");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn welcome_art_fits_the_width() {
        for inner in [76, 30, 20, 14, 10] {
            let lines = banner_lines(inner);
            for line in &lines[..lines.len() - 1] {
                assert!(unicode_width::UnicodeWidthStr::width(line.as_str()) <= inner, "{inner}: {line:?}");
            }
        }
    }
}
