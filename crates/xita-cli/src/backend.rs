//! 턴·명령을 어디서 돌리는가: 이 프로세스(`Local`) 또는 xitad(`Remote`).
//!
//! 데몬이 떠 있으면 Remote 가 기본이다. 그러면 모델 호출·파일·셸·훅이 모두 데몬(Xita 앱) 이름으로 돌아
//! macOS 권한을 한 번만 받는다. `--local`(또는 `XITA_LOCAL=1`)이거나 데몬이 없거나 토큰이 맞지 않으면
//! (다른 `XITA_HOME`) 지금 프로세스에서 돈다. 화면은 두 경우 모두 같은 [`View`]·[`Summary`] 를 받는다.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use xita_harness::commands::{self, CommandResult, Line, Status, Summary};
use xita_harness::config::Layers;
use xita_harness::permissions::{Approvals, Decision};
use xita_harness::questions::{self, Reply};
use xita_harness::{Error, Runner};
use xita_loop::{AgentEvent, Cancel};

use crate::Opts;

/// 데몬 기본 주소 (`XITA_DAEMON` 으로 바꾼다)
const DAEMON: &str = "http://127.0.0.1:4317";

/// 턴 스트림에서 이만큼 아무것도 오지 않으면 데몬이 멈춘 것으로 본다 (데몬은 15초마다 keep-alive 를 보낸다)
const STREAM_IDLE: Duration = Duration::from_secs(60);

/// 턴 스트림이 끊긴 뒤 데몬에 다시 붙기를 시도하는 최대 시간 (업데이트·재시작은 보통 수 초)
const REATTACH_WITHIN: Duration = Duration::from_secs(120);

/// 데몬이 다시 뜬 뒤 살아 있는 턴 워커에 재연결할 여유 (데몬 복구는 뜬 뒤 0.5초에 시작한다)
const RECOVERY_GRACE: Duration = Duration::from_millis(1500);

/// 다시 붙은 지켜보기에서 도는 턴 표시(`watch/turn`)를 기다리는 시간 — 턴이 돌면 맨 앞에 곧바로 온다
const TURN_HEAD_WAIT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Default, Deserialize)]
pub struct View {
    pub status: Status,
    pub transcript: Vec<Line>,
    pub status_line: String,
    /// 자동완성 후보: `provider/model`, 최근 세션 id
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub sessions: Vec<String>,
    /// 화면 언어 (`ko`·`en`)
    #[serde(default)]
    pub language: String,
    /// 연결로 만든 프로필 (id, 프리셋)
    #[serde(default)]
    pub profiles: Vec<(String, String)>,
    /// 사용자 정의 슬래시 명령 (`/이름`, 설명)
    #[serde(default)]
    pub commands: Vec<(String, String)>,
    /// `/rename` 으로 붙인 세션 이름
    #[serde(default)]
    pub title: String,
}

pub enum Backend {
    /// 승인 답은 턴이 Runner 를 잡고 있는 동안에도 넣어야 해서 따로 들고 있다
    Local(Arc<Mutex<Runner>>, Arc<Approvals>, Arc<xita_loop::Steer>),
    Remote(Remote),
    /// 세션 없이 provider 연결·해제만 (`xita connect`·`xita disconnect` 인자 없이). 대화·명령은 하지 않는다.
    Setup(Layers),
}

pub struct Remote {
    base: String,
    token: String,
    http: reqwest::Client,
    session: StdMutex<String>,
    /// 승인 요청에 답할 화면(TUI)이 있다. 없으면(`xita run`) 데몬이 묻는 즉시 거절해 보낸다.
    attended: AtomicBool,
    /// 지난 턴 도중 스트림이 끊겨 다시 붙었다 — 화면이 놓친 출력이 있을 수 있어 대화를 다시 읽어야 한다
    resynced: AtomicBool,
    /// 방금 보낸 턴이 데몬 대기열에 들어갔다(202) — 화면이 그 사용자 줄을 이미 그렸으므로 데몬이 그 턴을 시작할 때 다시 그리지 않게 한다
    queued: AtomicBool,
}

impl Backend {
    /// 데몬에 붙거나(가능하면) 이 프로세스에서 Runner 를 연다.
    pub async fn connect(opts: &Opts, layers: &Layers, local: bool) -> Result<Self, Error> {
        let cwd = std::env::current_dir()?;
        if !local
            && std::env::var("XITA_LOCAL").map_or(true, |v| v.is_empty() || v == "0")
            && let Some(r) = Remote::connect(opts, layers, &cwd).await?
        {
            return Ok(Self::Remote(r));
        }
        let cfg = xita_harness::config::load(layers)?;
        let sel = xita_harness::select(&cfg, opts.provider.as_deref(), opts.model.as_deref(), opts.effort)?;
        let mut runner = Runner::open(cfg, layers.home.clone(), sel, opts.session.as_deref(), cwd)?;
        if opts.session.is_some() {
            runner.restore_selection(opts.provider.as_deref(), opts.model.as_deref(), opts.effort)?;
        }
        runner.layers = layers.clone();
        if let Some(m) = opts.mode.as_deref().and_then(xita_harness::permissions::Mode::parse) {
            runner.set_mode(m);
        }
        let approvals = runner.approvals.clone();
        let steer = runner.steer.clone();
        Ok(Self::Local(Arc::new(Mutex::new(runner)), approvals, steer))
    }

    /*
     * 변경 전 정책: `xita`·`xita chat`·`xita run` 은 시작할 때 OpenCode 무료 카탈로그가 10분 넘게 지났으면
     *   네트워크에서 다시 받고 끝날 때까지 기다린 뒤 화면을 띄웠다 (느린 네트워크면 최대 30초 가까이 빈 화면).
     *   HTTP provider 목록은 `/models refresh` 를 쳐야만 받았다.
     * 변경 후 정책: 시작 경로에서는 받지 않는다. 대화(`chat`)를 열면 이 프로세스가 Runner 를 가진 경우(Local)에만
     *   뒤에서 오래된 목록(무료 카탈로그 10분, HTTP provider 1시간)을 받고 Runner 에 붙인다. 데몬(Remote)은
     *   데몬이 같은 일을 주기적으로 한다. `xita run` 은 받아 둔 캐시만 쓴다.
     * 변경 이유: TUI 가 네트워크를 기다리지 않고 바로 뜨게, 그리고 provider 쪽 모델 추가가 저절로 목록에 들어오게.
     * 영향 범위: Local 대화의 모델 목록·자동완성·창 크기 (다음 화면 갱신부터 반영). 실패는 조용히 무시한다.
     */
    pub fn refresh_model_lists_in_background(&self) {
        let Self::Local(r, ..) = self else { return };
        let r = r.clone();
        tokio::spawn(async move {
            let (cfg, home) = {
                let g = r.lock().await;
                (g.cfg.clone(), g.home.clone())
            };
            // 네트워크를 기다리는 동안 Runner 를 잡고 있지 않는다
            xita_harness::refresh_model_lists(&cfg, &home).await;
            r.lock().await.apply_model_lists();
        });
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, Self::Remote(_))
    }

    /// 지난 턴이 데몬 재시작 등으로 끊겼다가 다시 붙었으면 true (한 번 읽으면 지운다).
    /// 화면은 이때 대화를 다시 읽어 끊긴 사이 놓친 출력을 채운다.
    pub fn take_resync(&self) -> bool {
        match self {
            Self::Remote(r) => r.resynced.swap(false, Ordering::SeqCst),
            _ => false,
        }
    }

    /// 방금 보낸 턴이 데몬 대기열에 들어갔다(202) (한 번 읽으면 지운다). 화면은 이때 마지막 사용자 줄을 '이미 그린 말'로
    /// 기억해 뒀다가 데몬이 그 턴을 시작할 때 다시 그리지 않는다 (2026-12-21)
    pub fn take_queued(&self) -> bool {
        match self {
            Self::Remote(r) => r.queued.swap(false, Ordering::SeqCst),
            _ => false,
        }
    }

    /// 다음 말 제안 (턴이 끝난 뒤, 빈 입력창용). 실패·없음은 None
    pub async fn suggest(&self) -> Option<String> {
        match self {
            Self::Local(r, ..) => {
                let (p, model, msgs) = r.lock().await.suggest_parts()?;
                xita_harness::suggest::next_message(&*p, &model, &msgs).await
            }
            Self::Remote(r) => {
                let v = r.post(&format!("/v1/sessions/{}/suggest", r.id()), &json!({})).await.ok()?;
                v["suggestion"].as_str().map(str::to_string)
            }
            Self::Setup(_) => None,
        }
    }

    pub async fn view(&self) -> Result<View, Error> {
        match self {
            Self::Local(r, ..) => Ok(serde_json::from_value(commands::view(&*r.lock().await))?),
            Self::Remote(r) => Ok(serde_json::from_value(r.get(&format!("/v1/sessions/{}/view", r.id())).await?)?),
            Self::Setup(layers) => {
                let cfg = xita_harness::config::load(layers)?;
                Ok(View {
                    models: commands::model_choices(&cfg),
                    profiles: xita_harness::connect::profiles(&layers.home),
                    language: xita_harness::i18n::current().code().into(),
                    ..Default::default()
                })
            }
        }
    }

    pub async fn command(&self, line: &str) -> CommandResult {
        match self {
            Self::Local(r, ..) => commands::run_command(&mut *r.lock().await, line).await,
            Self::Remote(r) => {
                let path = format!("/v1/sessions/{}/command", r.id());
                match r.post(&path, &json!({"line": line})).await {
                    Ok(v) => {
                        let res: CommandResult = serde_json::from_value(v["result"].clone()).unwrap_or_default();
                        if let Some(id) = &res.session {
                            *r.session.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = id.clone();
                        }
                        res
                    }
                    // 도는 턴이 세션을 쥐고 있다 — 날것의 409 대신 무엇을 하면 되는지 (감사 C2)
                    Err(e) if e.to_string().starts_with("409") => CommandResult {
                        lines: vec![xita_harness::i18n::t(
                            "! 이 대화에 도는 턴이 있어 명령을 지금 실행할 수 없다. 턴이 끝난 뒤 다시 하거나 Esc 로 멈춘 뒤 실행한다",
                            "! a turn is running in this conversation. Run the command after it ends, or stop it with Esc first",
                        )
                        .to_string()],
                        ..Default::default()
                    },
                    Err(e) => CommandResult { lines: vec![format!("! {e}")], ..Default::default() },
                }
            }
            Self::Setup(_) => CommandResult { lines: vec!["! no session in setup mode".into()], ..Default::default() },
        }
    }

    /// provider 연결. 키가 들어 있어 명령 줄이 아니라 구조체로 보낸다.
    pub async fn connect_provider(&self, draft: &xita_harness::connect::Draft) -> CommandResult {
        match self {
            Self::Local(r, ..) => commands::apply_connect(&mut *r.lock().await, draft).await,
            Self::Remote(r) => {
                let path = format!("/v1/sessions/{}/connect", r.id());
                match r.post(&path, &serde_json::to_value(draft).unwrap_or_default()).await {
                    Ok(v) => serde_json::from_value(v["result"].clone()).unwrap_or_default(),
                    Err(e) => CommandResult { lines: vec![format!("! {e}")], ..Default::default() },
                }
            }
            // 세션이 없으니 저장만 하고 바꿔 쓰는 방법을 알려 준다
            Self::Setup(layers) => {
                let res = match xita_harness::config::load(layers) {
                    Ok(cfg) => xita_harness::connect::connect(&layers.home, &cfg, draft).await,
                    Err(e) => Err(e.to_string()),
                };
                let lines = match res {
                    Ok(mut done) => {
                        done.lines.push(format!(
                            "use it: xita -p {} -m {}  (TUI: /models {}/{})",
                            done.id, done.model, done.id, done.model
                        ));
                        done.lines
                    }
                    Err(e) => vec![format!("! {e}")],
                };
                CommandResult { lines, ..Default::default() }
            }
        }
    }

    /// 화면을 닫는다: 이 세션이 띄운 백그라운드 job 을 끝낸다 (데몬이면 세션 close 로 데몬이 끝낸다)
    pub async fn shutdown(&self) {
        match self {
            // 턴이 Runner 를 잡고 있으면(응답 중 종료) 기다리지 않는다: 프로세스가 끝나며 그 턴도 끝난다
            Self::Local(r, ..) => {
                if let Ok(g) = r.try_lock() {
                    g.bench.jobs.kill_all();
                }
            }
            Self::Remote(r) => {
                let _ = r.post(&format!("/v1/sessions/{}/close", r.id()), &json!({})).await;
            }
            Self::Setup(_) => {}
        }
    }

    /// 화면이 승인 요청에 답할 수 있다고 알린다 (TUI). 줄 단위 실행은 부르지 않는다.
    pub fn set_attended(&self) {
        match self {
            Self::Local(_, a, _) => a.set_attended(true),
            Self::Remote(r) => r.attended.store(true, Ordering::SeqCst),
            Self::Setup(_) => {}
        }
    }

    /// 턴 워커: 데몬이 넘긴, 턴을 보낸 터미널의 식별 변수를 훅 환경에 쓰게 한다 (Local 만. 원격은 턴 요청에 실어 보낸다)
    pub fn set_client_env(&self, env: xita_harness::kit::TerminalEnv) {
        if let Self::Local(_, a, _) = self {
            a.set_client_env(env);
        }
    }

    /* 승인 요청에 답한다
     * 변경 전 정책: 결정(allow·always·remember·deny)만 보냈다.
     * 변경 후 정책: 거절에 메모(어떻게 다르게 할지)를 붙일 수 있다. Local 은 `Approvals::answer_with_note` 로 바로,
     *   Remote 는 데몬 `approve` 본문의 `note` 로 보낸다 (메모가 없으면 본문은 전과 같다).
     * 변경 이유: TUI 승인 목록의 '아니요, 다르게 하라고 말하기' (소유자 2026-11-13).
     * 영향 범위: TUI 의 승인 답. 메모는 거절일 때만 하네스가 쓴다.
     */
    pub async fn approve(&self, id: &str, d: Decision, note: Option<&str>) {
        match self {
            Self::Local(_, a, _) => {
                a.answer_with_note(id, d, note);
            }
            Self::Remote(r) => r.approve(id, d, note).await,
            Self::Setup(_) => {}
        }
    }

    /* 질문에 답한다 (새)
     * 변경 전 정책: 에이전트가 소유자에게 묻는 도구(`ask_user`)의 답을 넣을 길이 없었다.
     * 변경 후 정책: 질문 카드의 답(질문마다 고른 label·직접 쓴 말) 또는 닫기를 넣는다. Local 은 `Questions::answer` 로 바로,
     *   Remote 는 데몬 `POST /v1/sessions/{id}/answer` 로 보낸다. 그 질문이 아직 기다리는 중이면 Ok(true),
     *   이미 끝난 질문이면 Ok(false), 데몬에 못 보냈으면 Err.
     * 변경 이유: 대화형 객관식 질문 카드 지원 (2026-11-14).
     * 영향 범위: TUI 질문 카드의 답, `xita run`(Remote)의 질문 자동 닫기. 승인 답(approve)은 그대로.
     */
    pub async fn answer(&self, id: &str, reply: Reply) -> Result<bool, Error> {
        match self {
            Self::Local(_, a, _) => Ok(a.questions.answer(id, reply)),
            Self::Remote(r) => r.answer(id, &reply).await,
            Self::Setup(_) => Ok(false),
        }
    }

    /// 도는 중인 턴에 사용자 말을 끼워 넣는다 (다음 모델 요청 전에 들어가면 `steered` 이벤트가 온다)
    pub async fn steer(&self, text: &str) {
        match self {
            Self::Local(_, _, s) => s.push(text),
            Self::Remote(r) => r.steer(text).await,
            Self::Setup(_) => {}
        }
    }

    pub async fn turn(
        &self,
        input: &str,
        images: Vec<xita_llm::Image>,
        emit: xita_loop::SharedEmit,
        cancel: &Cancel,
    ) -> Result<Summary, Error> {
        match self {
            Self::Local(r, ..) => {
                let mut r = r.lock().await;
                let out = r.turn(input, images, emit, cancel).await?;
                Ok(commands::summary(&out, &r))
            }
            Self::Remote(r) => r.turn(input, images, emit, cancel).await,
            Self::Setup(_) => Err("no session in setup mode".into()),
        }
    }

    /* 이미 도는 턴 잇기 (새, 2026-12-05)
     * 변경 전 정책: xita cli 는 자기가 보낸 턴 안에서만 지켜보기(`/events`)에 다시 붙었다. 데몬 재시작 뒤 화면을 새로 열거나
     *   /reload·resume 하면 이미 도는 턴(다른 화면이 보냈거나 끊긴 화면의 턴)이 보이지 않았다. 답을 기다리는 질문 카드도
     *   안 떴고, 말을 보내면 턴 잠금 때문에 409 만 났다.
     * 변경 후 정책: `running_turn` 으로 도는 턴이 있는지(그 사용자 말) 알고, `follow_turn` 으로 그 턴을 끝까지 따라간다.
     *   카드 replay·다시 붙기·취소는 보낸 턴과 같은 경로다. 로컬 세션은 도는 턴이 없다.
     * 변경 이유: 사용자 2026-12-05 — 웹에서 답해 턴이 진행돼도 cli 는 /reload 해도 안 붙고 마지막 턴에 멈춘 것만 보임.
     * 영향 범위: xita cli 가 데몬 세션을 열 때·/reload 뒤·409 를 받았을 때. 도는 턴이 없으면 아무 일도 없다. */
    pub async fn running_turn(&self) -> Option<String> {
        match self {
            Self::Remote(r) => r.running_turn().await,
            _ => None,
        }
    }

    pub async fn follow_turn(
        &self,
        input: &str,
        emit: xita_loop::SharedEmit,
        cancel: &Cancel,
    ) -> Result<Summary, Error> {
        match self {
            Self::Remote(r) => r.follow_turn(input, emit, cancel).await,
            _ => Err("no running turn".into()),
        }
    }

    /* 쉬는 동안에도 지켜보기 (새, 2026-12-05)
     * 변경 전 정책: 화면은 자기가 보낸 턴의 스트림만 받았다. 쉬는 중에 다른 화면(웹·데스크탑·다른 터미널)이 턴을 시작하거나,
     *   데몬이 다시 떠 끊긴 턴이 살아 있어도 이 화면은 몰랐다. 저장된 마지막 턴에서 멈춘 것처럼 보였고 보내면 409 였다.
     * 변경 후 정책: 화면이 떠 있는 동안 세션 지켜보기(`/events`)에 붙어 있다. 턴 시작(`watch/turn`, 붙는 순간 도는 턴 포함)마다
     *   `on_turn(사용자 말)` 을 부른다 — 화면은 쉬는 중일 때만 그 턴에 붙는다. 연결이 끊기면(데몬 재시작) 다시 붙는다.
     *   handoff 를 받으면 이후 요청을 새 세션 id 로 보낸다. 로컬 세션은 할 일이 없다.
     * 변경 이유: 사용자 2026-12-05 — 전체적으로 근본 점검 (감사 C1·C3).
     * 영향 범위: 데몬 세션을 연 TUI. 지켜보기 연결 하나가 늘 열려 있다(데몬 keep-alive 15초).
     * 2026-12-19: `on_turn` 에 턴 시작 서버 시각 t(epoch ms, 옛 데몬은 None)도 넘긴다 — 화면이 이 턴의 사용자 말을 이미 기록에서
     *   그렸는지 가린다 (턴 도중 열면 데몬이 그 턴의 지금까지 기록을 준다). */
    pub async fn watch_turns(&self, on_turn: impl Fn(String, Option<u64>)) {
        if let Self::Remote(r) = self {
            r.watch_turns(on_turn).await;
        }
    }
}

impl Remote {
    fn id(&self) -> String {
        self.session.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// 데몬이 없거나 토큰이 다르면 None (로컬로 돈다). 데몬이 세션 열기를 거절하면 그 오류.
    async fn connect(opts: &Opts, layers: &Layers, cwd: &Path) -> Result<Option<Self>, Error> {
        let Ok(token) = std::fs::read_to_string(layers.home.join("daemon.token")) else { return Ok(None) };
        let base = std::env::var("XITA_DAEMON").unwrap_or_else(|_| DAEMON.into());
        let http = reqwest::Client::builder().connect_timeout(Duration::from_millis(300)).build()?;
        let alive = http.get(format!("{base}/health")).timeout(Duration::from_millis(500)).send().await;
        if !alive.is_ok_and(|r| r.status().is_success()) {
            return Ok(None);
        }
        let patches: Vec<String> = opts
            .patch
            .iter()
            .map(|p| if p.is_absolute() { p.clone() } else { cwd.join(p) }.display().to_string())
            .collect();
        let body = json!({
            "provider": opts.provider,
            "model": opts.model,
            "effort": opts.effort.map(xita_llm::Effort::as_str),
            "mode": opts.mode,
            "id": opts.session,
            "cwd": cwd,
            "attended": true,
            "profile": opts.profile,
            "patches": patches,
        });
        let r = Self {
            base,
            token: token.trim().to_string(),
            http,
            session: StdMutex::new(String::new()),
            attended: AtomicBool::new(false),
            resynced: AtomicBool::new(false),
            queued: AtomicBool::new(false),
        };
        match r.post("/v1/sessions", &body).await {
            Ok(v) => {
                *r.session.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                    v["id"].as_str().unwrap_or_default().to_string();
                Ok(Some(r))
            }
            // 다른 XITA_HOME 의 데몬: 토큰이 맞지 않으면 로컬로
            Err(e) if e.to_string().starts_with("401") => Ok(None),
            Err(e) => Err(format!("xitad: {e}").into()),
        }
    }

    fn req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http.request(method, format!("{}{path}", self.base)).bearer_auth(&self.token)
    }

    async fn get(&self, path: &str) -> Result<Value, Error> {
        Self::json(self.req(reqwest::Method::GET, path).send().await?).await
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value, Error> {
        Self::json(self.req(reqwest::Method::POST, path).json(body).send().await?).await
    }

    async fn json(res: reqwest::Response) -> Result<Value, Error> {
        let status = res.status();
        let v: Value = res.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            Ok(v)
        } else {
            Err(format!("{} {}", status.as_u16(), v["error"].as_str().unwrap_or("request failed")).into())
        }
    }

    async fn steer(&self, text: &str) {
        let path = format!("/v1/sessions/{}/steer", self.id());
        let _ = self.post(&path, &json!({"text": text})).await;
    }

    async fn approve(&self, id: &str, d: Decision, note: Option<&str>) {
        let path = format!("/v1/sessions/{}/approve", self.id());
        let mut body = json!({"id": id, "decision": d});
        if let Some(n) = note.map(str::trim).filter(|n| !n.is_empty()) {
            body["note"] = json!(n);
        }
        let _ = self.post(&path, &body).await;
    }

    async fn answer(&self, id: &str, reply: &Reply) -> Result<bool, Error> {
        let path = format!("/v1/sessions/{}/answer", self.id());
        let v = self.post(&path, &answer_body(id, reply)).await?;
        Ok(v["answered"].as_bool().unwrap_or(false))
    }

    /// SSE 로 이벤트를 받아 그대로 흘린다. 취소하면 데몬에 cancel 을 보내고 마지막 summary 까지 읽는다.
    async fn turn(
        &self,
        input: &str,
        images: Vec<xita_llm::Image>,
        emit: xita_loop::SharedEmit,
        cancel: &Cancel,
    ) -> Result<Summary, Error> {
        let id = self.id();
        // 이 터미널의 식별 변수를 함께 보낸다 — 데몬·턴 워커가 훅 환경에 넣어 알림 앱이 이 터미널로 돌아오게 (kit.rs 주석)
        let res = self
            .req(reqwest::Method::POST, &format!("/v1/sessions/{id}/turn"))
            .json(&json!({"input": input, "images": images, "terminal": xita_harness::kit::terminal_env_here()}))
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(Self::json(res).await.err().unwrap_or_else(|| "turn failed".into()));
        }
        /* 데몬 대기열 (202) (새, 2026-12-21)
         * 변경 전 정책: 다른 화면의 턴이 도는 중이면 409 만 왔다.
         * 변경 후 정책: 데몬이 이 말을 대기열에 넣고 `202 {queued, position}` 으로 답한다 — 스트림이 아니다. 안내 한 줄로 이 턴을 끝낸다.
         *   앞 턴이 끝나면 데몬이 순서대로 돌리고, 쉬는 동안 지켜보기(`watch_turns`)가 그 턴을 받아 그린다.
         * 변경 이유: 화면이 숨어도 대기열이 실행되게 (소유자 2026-12-21).
         * 영향 범위: xita cli 가 데몬 세션에 턴을 보낼 때 다른 턴이 도는 경우만. */
        if res.status() == reqwest::StatusCode::ACCEPTED {
            self.queued.store(true, Ordering::SeqCst);
            return Err(xita_harness::i18n::t(
                "다른 턴이 진행 중이라 데몬 대기열에 넣었습니다 · 앞 턴이 끝나면 이어서 돕니다",
                "queued on xitad behind the running turn · it runs when that turn ends",
            )
            .to_string()
            .into());
        }
        /*
         * 변경 전 정책: 턴 스트림이 끊기면(데몬 재시작·업데이트) 바로 "xitad 와 연결이 끊겼다" 오류로 턴을 끝냈다.
         *   턴 워커는 데몬 밖에서 살아 계속 돌았지만 xita cli 화면은 그 턴을 다시 볼 길이 없었다 (데스크탑·웹은 /events 로 다시 붙는다).
         * 변경 후 정책: 끊기면 데몬이 다시 뜰 때까지(최대 REATTACH_WITHIN) 기다렸다가 `/v1/sessions/{id}/events` 에 다시 붙어
         *   같은 턴의 이벤트를 이어 받고 그 턴의 summary 로 끝낸다. 맨 앞 `watch/turn` 의 input 이 이 턴과 같을 때만 잇는다.
         *   다시 보내 주는 카드(replay)는 이미 띄운 것이면 거른다. 다시 붙었으면 resynced 를 켜 화면이 대화를 다시 읽게 한다.
         *   도는 턴이 없으면(끊긴 사이 끝났거나 데몬 안에서 돌던 턴이라 같이 멈춤) 그렇다고 알리고, 끝내 못 붙으면 전과 같은 오류.
         * 변경 이유: 데몬을 재시작해도 화면이 끊기지 않아야 한다 (사용자 2026-12-04 — 재시작마다 xita cli 대화가 끊김).
         * 영향 범위: xita cli 가 데몬에 맡긴 턴(TUI·xita run)의 스트림이 끊길 때. 끊기지 않으면 전과 같다.
         */
        let mut cancel_sent = false;
        let mut seen = HashSet::new();
        let end = self.read_stream(&id, input, res, false, &emit, cancel, &mut cancel_sent, &mut seen).await;
        self.follow(input, end, &emit, cancel, &mut cancel_sent, &mut seen).await
    }

    /* 스트림 결말 처리·다시 붙기 (함수로 뺌, 2026-12-05)
     * 변경 전 정책: 다시 붙기 기한(REATTACH_WITHIN)을 턴을 보낸 순간부터 셌다. 2분 넘게 돈 턴은 데몬이 재시작되면
     *   기한이 이미 지나 한 번도 다시 붙어 보지 않고 "연결이 끊겼다" 로 끝났다.
     * 변경 후 정책: 끊긴 순간부터 REATTACH_WITHIN 동안 다시 붙어 본다. 이 루프를 `turn` 과 이미 도는 턴 잇기(`follow_turn`)가 같이 쓴다.
     * 변경 이유: 최신 버전인데도 배포(데몬 재시작)마다 cli 가 끊김. 장시간 턴은 시작 143초 뒤 재시작돼 포기했다 (2026-12-05).
     * 영향 범위: 데몬에 맡긴 턴의 스트림이 끊길 때 다시 붙는 시간 창. 끊기지 않는 턴은 그대로. */
    #[allow(clippy::too_many_arguments)]
    async fn follow(
        &self,
        input: &str,
        mut end: StreamEnd,
        emit: &xita_loop::SharedEmit,
        cancel: &Cancel,
        cancel_sent: &mut bool,
        seen: &mut HashSet<String>,
    ) -> Result<Summary, Error> {
        /* 머리가 늦으면 턴이 도는지 확인하고 다시 붙는다 (변경, 2026-12-10)
         * 변경 전 정책: 다시 붙은 지켜보기의 맨 앞에 이 턴의 `watch/turn` 이 3초(TURN_HEAD_WAIT) 안에 오지 않으면 곧바로
         *   "재시작되는 사이 이 턴이 끝났거나 멈췄다" 로 끝냈다. 새 데몬이 살아 있는 워커에 조금만 늦게 붙어도 화면이 손을 놓았고,
         *   턴은 워커에서 끝까지 돌았지만 그 뒤 출력·답을 화면이 받지 못했다.
         * 변경 후 정책: 머리가 없으면(NoHead) 세션이 아직 바쁜지(워커가 턴 잠금을 쥐고 있는지) 묻는다. 바쁘면 1초 쉬고 처음 끊긴
         *   때부터 REATTACH_WITHIN 안에서 다시 붙는다. 바쁘지 않을 때만 "끝났거나 멈췄다" 로 끝낸다. 머리가 다른 턴이면(NoTurn)
         *   전처럼 바로 끝낸다 — 이 턴은 끝났고 다른 턴이 돌고 있다.
         * 변경 이유: 업데이트(데몬 재시작) 때마다 xita cli 의 응답이 끊김 (사용자 2026-12-10, 매트릭스 15 로 재현).
         * 영향 범위: 데몬에 맡긴 턴(TUI·xita run)이 재시작으로 끊겨 다시 붙는 경로. 끊기지 않는 턴은 그대로. */
        let mut deadline: Option<Instant> = None;
        loop {
            match end {
                StreamEnd::Done(r) => return *r,
                StreamEnd::Idle => {
                    return Err(format!(
                        "xitad sent nothing for {}s; the turn may still be running (xita --local to bypass)",
                        STREAM_IDLE.as_secs()
                    )
                    .into());
                }
                StreamEnd::NoHead
                    if deadline.is_none_or(|d| Instant::now() < d)
                        && !cancel.is_cancelled()
                        && self.session_busy().await =>
                {
                    let until = *deadline.get_or_insert_with(|| Instant::now() + REATTACH_WITHIN);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let now_id = self.id();
                    let Some(res) = self.reattach(&now_id, until, cancel).await else {
                        return Err(Self::lost_error());
                    };
                    self.resynced.store(true, Ordering::SeqCst);
                    end = self.read_stream(&now_id, input, res, true, emit, cancel, cancel_sent, seen).await;
                }
                StreamEnd::NoTurn | StreamEnd::NoHead => {
                    return Err(xita_harness::i18n::t(
                        "xitad 가 다시 시작되는 사이 이 턴이 끝났거나 멈췄다. 대화는 저장된 데까지 다시 읽었다",
                        "this turn ended or stopped while xitad restarted. The conversation was reloaded up to what was saved",
                    )
                    .to_string()
                    .into());
                }
                StreamEnd::Lost => {
                    let until = Instant::now() + REATTACH_WITHIN;
                    deadline = Some(until);
                    // 도중에 handoff 를 받았으면 새 세션 id 로 다시 붙는다 (감사 C3)
                    let now_id = self.id();
                    let id = now_id.as_str();
                    let Some(res) = self.reattach(id, until, cancel).await else {
                        return Err(Self::lost_error());
                    };
                    self.resynced.store(true, Ordering::SeqCst);
                    end = self.read_stream(id, input, res, true, emit, cancel, cancel_sent, seen).await;
                }
            }
        }
    }

    /// 다시 붙지 못하고 끝낼 때의 오류
    fn lost_error() -> Error {
        xita_harness::i18n::t(
            "xitad 와 연결이 끊겼다 (데몬이 다시 시작됐을 수 있다). 대화는 마지막 단계까지 저장돼 있으니 이어서 말하면 된다",
            "lost the connection to xitad (it may have restarted). The conversation is saved up to the last step; continue by sending a message",
        )
        .to_string()
        .into()
    }

    /// 이 세션에 턴이 아직 도는가 — 데몬이 붙든 안 붙든 워커가 턴 잠금을 쥐고 있으면 바쁘다 (`GET /v1/sessions/{id}` 의 busy)
    async fn session_busy(&self) -> bool {
        let path = format!("/v1/sessions/{}", self.id());
        let Ok(res) = self.req(reqwest::Method::GET, &path).timeout(Duration::from_secs(5)).send().await else {
            return false;
        };
        if !res.status().is_success() {
            return false;
        }
        res.json::<Value>().await.ok().and_then(|v| v["busy"].as_bool()).unwrap_or(false)
    }

    /// 데몬에서 이 세션에 도는 턴이 있으면 그 사용자 말. 지켜보기(`/events`) 맨 앞의 `watch/turn` 으로 안다.
    async fn running_turn(&self) -> Option<String> {
        let path = format!("/v1/sessions/{}/events", self.id());
        let res = self.req(reqwest::Method::GET, &path).send().await.ok()?;
        if !res.status().is_success() {
            return None;
        }
        let mut stream = res.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        let deadline = tokio::time::Instant::now() + TURN_HEAD_WAIT;
        loop {
            let chunk = tokio::time::timeout_at(deadline, stream.next()).await.ok()??.ok()?;
            buf.extend_from_slice(&chunk);
            while let Some(end) = find_event_end(&buf) {
                let raw: Vec<u8> = buf.drain(..end).collect();
                let (event, data) = parse_event(&String::from_utf8_lossy(&raw));
                match event.as_str() {
                    "message" if data.is_empty() => continue,
                    "watch/turn" => {
                        let v: Value = serde_json::from_str(&data).ok()?;
                        return v["input"].as_str().map(str::to_string);
                    }
                    _ => return None,
                }
            }
        }
    }

    /// handoff 이벤트면 이후 요청을 새 세션 id 로 보낸다 (감사 C3 — 화면 id 만 바뀌고 요청은 옛 id 로 가던 결함)
    fn note_handoff(&self, event: &str, data: &str) {
        if event != "session/handoff" {
            return;
        }
        if let Some(to) = serde_json::from_str::<Value>(data).ok().and_then(|v| v["to"].as_str().map(str::to_string)) {
            *self.session.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = to;
        }
    }

    /// 쉬는 동안에도 세션 지켜보기에 붙어 턴 시작마다 `on_turn` (끊기면 다시 붙는다). [`Backend::watch_turns`]
    async fn watch_turns(&self, on_turn: impl Fn(String, Option<u64>)) {
        let mut wait = Duration::from_millis(500);
        loop {
            let path = format!("/v1/sessions/{}/events", self.id());
            if let Ok(res) = self.req(reqwest::Method::GET, &path).send().await
                && res.status().is_success()
            {
                wait = Duration::from_millis(500);
                let mut stream = res.bytes_stream();
                let mut buf: Vec<u8> = Vec::new();
                // 데몬은 15초마다 keep-alive 를 보낸다 — 그보다 길게 조용하면 끊긴 것으로 보고 다시 붙는다
                while let Ok(Some(Ok(chunk))) = tokio::time::timeout(STREAM_IDLE, stream.next()).await {
                    buf.extend_from_slice(&chunk);
                    while let Some(end) = find_event_end(&buf) {
                        let raw: Vec<u8> = buf.drain(..end).collect();
                        let (event, data) = parse_event(&String::from_utf8_lossy(&raw));
                        self.note_handoff(&event, &data);
                        if event == "watch/turn"
                            && let Ok(v) = serde_json::from_str::<Value>(&data)
                            && let Some(input) = v["input"].as_str()
                        {
                            on_turn(input.to_string(), v["t"].as_u64());
                        }
                    }
                }
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(Duration::from_secs(3));
        }
    }

    /// 이미 도는 턴(`input`)의 지켜보기에 붙어 끝까지 따라간다. 답을 기다리는 카드는 replay 로 받아 띄운다.
    async fn follow_turn(&self, input: &str, emit: xita_loop::SharedEmit, cancel: &Cancel) -> Result<Summary, Error> {
        let id = self.id();
        // 턴 중간부터 받으므로 끝나면 저장된 대화로 다시 그린다
        self.resynced.store(true, Ordering::SeqCst);
        let res = self.req(reqwest::Method::GET, &format!("/v1/sessions/{id}/events")).send().await?;
        if !res.status().is_success() {
            return Err(Self::json(res).await.err().unwrap_or_else(|| "watch failed".into()));
        }
        let mut cancel_sent = false;
        let mut seen = HashSet::new();
        let end = self.read_stream(&id, input, res, true, &emit, cancel, &mut cancel_sent, &mut seen).await;
        self.follow(input, end, &emit, cancel, &mut cancel_sent, &mut seen).await
    }

    /// 데몬이 다시 응답할 때까지 기다렸다가 세션 지켜보기(`/events`)를 연다. 기한을 넘기거나 취소하면 None.
    async fn reattach(&self, id: &str, deadline: Instant, cancel: &Cancel) -> Option<reqwest::Response> {
        let mut wait = Duration::from_millis(300);
        while Instant::now() < deadline && !cancel.is_cancelled() {
            let alive = self.http.get(format!("{}/health", self.base)).timeout(Duration::from_millis(500)).send().await;
            if alive.is_ok_and(|r| r.status().is_success()) {
                // 새 데몬이 살아 있는 워커에 재연결(복구)할 시간을 준다 — 너무 빨리 붙으면 턴이 없는 것으로 보인다
                tokio::time::sleep(RECOVERY_GRACE).await;
                if let Ok(res) = self.req(reqwest::Method::GET, &format!("/v1/sessions/{id}/events")).send().await
                    && res.status().is_success()
                {
                    return Some(res);
                }
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(Duration::from_secs(3));
        }
        None
    }

    /// 턴 스트림(또는 다시 붙은 지켜보기)을 읽어 이벤트를 흘린다. `expect_turn` 이면 맨 앞이 이 턴의 `watch/turn` 이어야 한다.
    #[allow(clippy::too_many_arguments)]
    async fn read_stream(
        &self,
        id: &str,
        input: &str,
        res: reqwest::Response,
        expect_turn: bool,
        emit: &xita_loop::SharedEmit,
        cancel: &Cancel,
        cancel_sent: &mut bool,
        seen: &mut HashSet<String>,
    ) -> StreamEnd {
        let mut stream = res.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        let mut waiting_head = expect_turn;
        loop {
            let wait = if waiting_head { TURN_HEAD_WAIT } else { STREAM_IDLE };
            let chunk = tokio::select! {
                c = tokio::time::timeout(wait, stream.next()) => match c {
                    Ok(c) => c,
                    Err(_) if waiting_head => return StreamEnd::NoHead,
                    Err(_) => return StreamEnd::Idle,
                },
                () = cancel.cancelled(), if !*cancel_sent => {
                    *cancel_sent = true;
                    let _ = self.post(&format!("/v1/sessions/{id}/cancel"), &json!({})).await;
                    continue;
                }
            };
            let Some(Ok(chunk)) = chunk else { return StreamEnd::Lost };
            buf.extend_from_slice(&chunk);
            while let Some(end) = find_event_end(&buf) {
                let raw: Vec<u8> = buf.drain(..end).collect();
                let (event, data) = parse_event(&String::from_utf8_lossy(&raw));
                self.note_handoff(&event, &data);
                if waiting_head {
                    match event.as_str() {
                        // keep-alive 주석 줄
                        "message" if data.is_empty() => continue,
                        // 데몬 대기열 상태(2026-12-21) — 턴 이벤트가 아닌 상태 알림이다. 머리를 기다리는 동안에는 keep-alive 처럼 건너뛴다
                        //   (워커 붙기가 늦어 watch/turn 이 아직 없을 때 이것이 첫 이벤트로 와서 '다른 턴' 으로 보면 늦게 붙기를 포기한다)
                        "queue" => continue,
                        "watch/turn" => {
                            let v: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
                            if v["input"].as_str() != Some(input) {
                                return StreamEnd::NoTurn;
                            }
                            waiting_head = false;
                            continue;
                        }
                        _ => return StreamEnd::NoTurn,
                    }
                }
                match event.as_str() {
                    "summary" => return StreamEnd::Done(Box::new(serde_json::from_str(&data).map_err(Into::into))),
                    "error" => {
                        let v: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
                        return StreamEnd::Done(Box::new(Err(v["error"]
                            .as_str()
                            .unwrap_or("turn failed")
                            .to_string()
                            .into())));
                    }
                    _ => {
                        let Ok(v) = serde_json::from_str::<Value>(&data) else { continue };
                        // 다시 붙으면 데몬이 답을 기다리는 카드를 replay 로 다시 보낸다 — 이미 띄운 카드는 거른다
                        if let Some(cid) = v["id"].as_str() {
                            let fresh = seen.insert(format!("{}:{cid}", v["type"].as_str().unwrap_or_default()));
                            if !fresh && v["replay"].as_bool() == Some(true) {
                                continue;
                            }
                        }
                        let Some(e) = AgentEvent::from_json(&v) else { continue };
                        // 답할 화면이 없으면 바로 거절한다 (데몬 턴이 멈춰 기다리지 않게)
                        if let AgentEvent::ApprovalRequest { id, .. } = &e
                            && !self.attended.load(Ordering::SeqCst)
                        {
                            self.approve(id, Decision::Deny, None).await;
                        }
                        /* 답할 화면이 없을 때의 질문 (새)
                         * 변경 전 정책: 질문 도구가 없었다.
                         * 변경 후 정책: 데몬 세션은 늘 attended 로 열리므로(`xita run`·파이프 입력도) 질문(`ask_user` 호출)이 오면
                         *   데몬 턴이 기다리지 않게 바로 닫기(dismiss)로 보낸다. 승인 요청을 바로 거절하는 규칙과 같은 자리다.
                         * 변경 이유: 대화형 질문 카드 지원 (2026-11-14) — 답할 화면 없는 실행이 멈추지 않게.
                         * 영향 범위: Remote 줄 단위 실행의 `ask_user`. TUI(attended)와 Local(도구가 attended 아님을 보고 바로 돌아온다)은 그대로.
                         */
                        if let AgentEvent::ToolCall(c) = &e
                            && c.name == questions::TOOL
                            && !self.attended.load(Ordering::SeqCst)
                        {
                            let _ = self.answer(&c.id, &Reply::Dismissed).await;
                        }
                        emit(e);
                    }
                }
            }
        }
    }
}

/// 턴 스트림 하나를 읽은 결말
enum StreamEnd {
    /// 턴이 끝났다 (summary 또는 error)
    Done(Box<Result<Summary, Error>>),
    /// 연결이 끊겼다 — 다시 붙어 볼 수 있다
    Lost,
    /// 연결은 살아 있는데 STREAM_IDLE 동안 아무것도 오지 않았다
    Idle,
    /// 다시 붙었지만 이 턴이 돌고 있지 않다 (머리가 다른 턴이다)
    NoTurn,
    /// 다시 붙었지만 머리(`watch/turn`)가 TURN_HEAD_WAIT 안에 오지 않았다 — 새 데몬이 아직 워커에 붙지 않았을 수 있다
    NoHead,
}

/// 데몬 `answer` 본문: 답이면 `{id, answers:[{selected, text}]}`, 닫기면 `{id, dismiss: true}`
fn answer_body(id: &str, reply: &Reply) -> Value {
    match reply {
        Reply::Answers(a) => json!({"id": id, "answers": a}),
        Reply::Dismissed => json!({"id": id, "dismiss": true}),
    }
}

/// 빈 줄로 끝나는 SSE 이벤트 하나의 끝 위치 (구분자 포함)
fn find_event_end(buf: &[u8]) -> Option<usize> {
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|i| i + 2);
    let crlf = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn parse_event(raw: &str) -> (String, String) {
    let mut event = String::from("message");
    let mut data: Vec<&str> = Vec::new();
    for line in raw.lines() {
        if let Some(v) = line.strip_prefix("event:") {
            event = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("data:") {
            data.push(v.strip_prefix(' ').unwrap_or(v));
        }
    }
    (event, data.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_events_split_and_parse() {
        let buf = b"event: text\ndata: {\"type\":\"text\",\"text\":\"hi\"}\n\nevent: summary\ndata: {}\n\npartial";
        let end = find_event_end(buf).unwrap();
        let (e, d) = parse_event(std::str::from_utf8(&buf[..end]).unwrap());
        assert_eq!((e.as_str(), d.as_str()), ("text", "{\"type\":\"text\",\"text\":\"hi\"}"));
        let rest = &buf[end..];
        let end2 = find_event_end(rest).unwrap();
        assert_eq!(parse_event(std::str::from_utf8(&rest[..end2]).unwrap()).0, "summary");
        assert!(find_event_end(&rest[end2..]).is_none(), "끝나지 않은 이벤트는 기다린다");
    }

    #[test]
    fn answer_body_matches_the_daemon_contract() {
        use xita_harness::questions::Answer;
        let a = vec![
            Answer { selected: vec!["웹만".into(), "전부".into()], text: None },
            Answer { selected: vec![], text: Some("직접 쓴 답".into()) },
        ];
        assert_eq!(
            answer_body("c1", &Reply::Answers(a)),
            json!({"id": "c1", "answers": [
                {"selected": ["웹만", "전부"], "text": null},
                {"selected": [], "text": "직접 쓴 답"}
            ]})
        );
        assert_eq!(answer_body("c2", &Reply::Dismissed), json!({"id": "c2", "dismiss": true}));
    }

    /// 가짜 데몬: `/turn` 은 질문 카드 하나를 보내고 연결을 끊는다(데몬 재시작 흉내). `/events` 는 `watch_input` 턴의
    /// `watch/turn` → 같은 카드 replay → 이어진 글 → summary 를 보낸다.
    async fn fake_daemon(watch_input: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                tokio::spawn(async move {
                    let mut req = vec![0u8; 16384];
                    let n = s.read(&mut req).await.unwrap_or(0);
                    let line = String::from_utf8_lossy(&req[..n]).lines().next().unwrap_or_default().to_string();
                    let sse = |evs: Vec<(&str, Value)>| -> String {
                        evs.into_iter().map(|(name, d)| format!("event: {name}\ndata: {d}\n\n")).collect()
                    };
                    let call = json!({"type": "tool/call", "id": "q1", "name": "ask_user", "arguments": "{}"});
                    let mut replay = call.clone();
                    replay["replay"] = json!(true);
                    let summary = serde_json::to_value(Summary {
                        session: "s1".into(),
                        provider: "p".into(),
                        model: "m".into(),
                        api: "openai-chat".into(),
                        effort: None,
                        effort_downgrade: None,
                        reason: "Completed".into(),
                        steps: 2,
                        usage: Default::default(),
                        context_used: 0,
                        context_window: 0,
                        compacted: None,
                    })
                    .unwrap();
                    let resp = if line.starts_with("GET /health") {
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}"
                            .to_string()
                    } else {
                        let body = if line.starts_with("POST /v1/sessions/s1/turn") {
                            sse(vec![("tool/call", call)])
                        } else if line.starts_with("GET /v1/sessions/s1/events") {
                            sse(vec![
                                ("watch/turn", json!({"origin": null, "input": watch_input, "images": 0, "t": 0})),
                                ("tool/call", replay),
                                ("text", json!({"type": "text", "text": "이어서"})),
                                ("summary", summary),
                            ])
                        } else {
                            String::new()
                        };
                        format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
                    };
                    let _ = s.write_all(resp.as_bytes()).await;
                    let _ = s.shutdown().await;
                });
            }
        });
        base
    }

    fn remote(base: String) -> Remote {
        Remote {
            base,
            token: "tok".into(),
            http: reqwest::Client::new(),
            session: StdMutex::new("s1".into()),
            attended: AtomicBool::new(true),
            resynced: AtomicBool::new(false),
            queued: AtomicBool::new(false),
        }
    }

    fn collector() -> (xita_loop::SharedEmit, Arc<StdMutex<Vec<AgentEvent>>>) {
        let got: Arc<StdMutex<Vec<AgentEvent>>> = Arc::default();
        let g = got.clone();
        (Arc::new(move |e| g.lock().unwrap().push(e)), got)
    }

    #[tokio::test]
    async fn turn_reattaches_through_events_after_the_stream_drops() {
        let r = remote(fake_daemon("hi").await);
        let (emit, got) = collector();
        let s = r.turn("hi", vec![], emit, &Cancel::default()).await.expect("끊겨도 다시 붙어 summary 로 끝난다");
        assert_eq!(s.reason, "Completed");
        let got = got.lock().unwrap();
        let calls = got.iter().filter(|e| matches!(e, AgentEvent::ToolCall(_))).count();
        assert_eq!(calls, 1, "다시 붙어 replay 로 온 같은 카드는 다시 띄우지 않는다: {got:?}");
        assert!(got.iter().any(|e| matches!(e, AgentEvent::Text(t) if t == "이어서")), "다시 붙은 뒤 출력을 받는다");
        assert!(r.resynced.load(Ordering::SeqCst), "화면이 대화를 다시 읽게 표시한다");
    }

    #[tokio::test]
    async fn reattach_does_not_adopt_a_different_turn() {
        let r = remote(fake_daemon("다른 화면의 말").await);
        let (emit, _) = collector();
        let e = r.turn("hi", vec![], emit, &Cancel::default()).await.expect_err("다른 턴은 잇지 않는다");
        assert!(e.to_string().contains("끝났거나 멈췄다") || e.to_string().contains("ended or stopped"), "{e}");
    }

    #[tokio::test]
    async fn opening_a_session_finds_and_follows_the_running_turn() {
        let r = remote(fake_daemon("좋아요, 진행해 주세요").await);
        assert_eq!(r.running_turn().await.as_deref(), Some("좋아요, 진행해 주세요"), "맨 앞 watch/turn 의 말을 안다");
        let (emit, got) = collector();
        let s = r
            .follow_turn("좋아요, 진행해 주세요", emit, &Cancel::default())
            .await
            .expect("도는 턴을 끝까지 따라가 summary 로 끝난다");
        assert_eq!(s.reason, "Completed");
        let got = got.lock().unwrap();
        let calls = got.iter().filter(|e| matches!(e, AgentEvent::ToolCall(_))).count();
        assert_eq!(calls, 1, "답을 기다리는 질문 카드를 처음 붙은 화면에 띄운다: {got:?}");
        assert!(got.iter().any(|e| matches!(e, AgentEvent::Text(t) if t == "이어서")), "이어지는 출력을 받는다");
        assert!(r.resynced.load(Ordering::SeqCst), "끝나면 저장된 대화로 다시 그리게 표시한다");
    }

    #[tokio::test]
    async fn no_running_turn_means_nothing_to_join() {
        let r = remote(fake_daemon("x").await);
        // 가짜 데몬은 s1 이 아닌 세션의 지켜보기에 아무것도 보내지 않고 닫는다 (도는 턴 없음)
        *r.session.lock().unwrap() = "s2".into();
        assert_eq!(r.running_turn().await, None);
        let local = Backend::Setup(Layers { home: std::env::temp_dir(), profile: None, patches: vec![] });
        assert_eq!(local.running_turn().await, None, "데몬이 아닌 화면은 붙을 턴이 없다");
    }

    #[tokio::test]
    async fn setup_backend_has_no_question_to_answer() {
        let setup = Backend::Setup(Layers { home: std::env::temp_dir(), profile: None, patches: vec![] });
        assert!(!setup.answer("x", Reply::Dismissed).await.unwrap(), "세션 없는 화면은 답할 곳이 없다");
    }
}
