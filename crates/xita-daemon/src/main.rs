//! `xitad` — XITA 게이트웨이 데몬. xita cli·xita 데스크탑·xita 모바일앱이 같은 세션·하네스·workspace 를 쓰게 한다.
//!
//! - 기본 `127.0.0.1:4317`. `/health` 말고는 모두 `Authorization: Bearer <$XITA_HOME/daemon.token>` 이 있어야 한다
//!   (같은 맥이어도: 브라우저 페이지가 localhost 로 요청을 보내는 공격을 막는다).
//! - `xita` CLI 는 데몬이 떠 있으면 턴을 여기에 맡긴다. 그래서 모델 호출·파일·셸·훅 작업이 모두 데몬(Xita) 이름으로 돈다.
//! - 대화 한 턴은 SSE 로 흘려보낸다 (이벤트 이름 = `AgentEvent` 의 `type`).
//! - 세션은 로그 파일이 진실이다. 데몬은 열린 세션을 메모리에 들고 있을 뿐이다.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::{ConnectInfo, Path as UrlPath, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::{Parser, Subcommand};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use xita_domain::Workspace;
use xita_harness::config::{self, Layers};
use xita_harness::tr;
use xita_harness::{Runner, Selection};
use xita_llm::Effort;
use xita_loop::{AgentEvent, Cancel};
use xita_session::Event as SessionEvent;

mod approvals;
mod desk;
mod devtools;
mod memory;
mod planning;
mod portfolio;
mod providers;
mod queue;
mod runs;
mod update_channel;
mod usage;
mod web;
mod worker;
mod worktree;
mod ws;

#[derive(Parser)]
#[command(name = "xitad", version = release_version(), about = "XITA gateway daemon")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// 데몬 실행
    Serve {
        /// 듣는 주소. 폰에서 붙으려면 Tailscale 주소나 0.0.0.0 (토큰 필요)
        #[arg(long, default_value = "127.0.0.1:4317")]
        listen: SocketAddr,
    },
    /// 맥 로그인 시 자동 실행용 LaunchAgent plist 를 출력 (설치는 하지 않는다)
    Plist,
    /// LaunchAgent 로 등록하고 띄운다 (다시 실행하면 지금 xitad 경로로 갱신·재시작).
    /// Xita.app 안의 xitad 는 plist 를 쓰지 않고 앱을 연다 (앱이 번들 plist 로 등록한다)
    Install,
    /// LaunchAgent 를 내리고 plist 를 지운다 (바이너리·$XITA_HOME 은 그대로). 앱이 등록한 데몬은 끄는 법만 알린다
    Uninstall,
    /// 원격 접속 토큰 파일 위치를 출력 (없으면 만든다)
    Token,
}

struct Live {
    runner: Arc<Mutex<Runner>>,
    cancel: std::sync::Mutex<Option<Cancel>>,
    /// 승인 답을 넣는 곳 (턴이 Runner 를 잡고 있어도 넣을 수 있게 따로)
    approvals: Arc<xita_harness::permissions::Approvals>,
    /// 턴 도중에 끼워 넣을 사용자 말 (steer)
    steer: Arc<xita_loop::Steer>,
    /// `POST /v1/sessions` 로 이 세션을 연 화면 수. close 가 0 으로 만들 때만 세션을 거둔다
    holders: std::sync::atomic::AtomicUsize,
    /// 이 세션 턴의 이벤트를 지켜보는 화면들 (`GET /v1/sessions/{id}/events`). `(이름, JSON)`
    watch: tokio::sync::broadcast::Sender<(String, String)>,
    /// 도는 턴의 시작 이벤트 (`watch/turn`). 중간에 붙은 화면이 사용자 말을 그리게
    current: std::sync::Mutex<Option<String>>,
    /// 턴이 시작될 때의 화면 (`commands::view`)과 그 세션 폴더. 턴이 Runner 를 잡고 있는 동안 열기·보기 요청에
    /// 이 화면에 폴더 로그의 지금까지 대화를 얹어 준다 (`view_now`)
    snapshot: std::sync::Mutex<Option<(Value, PathBuf)>>,
    /// 도는 턴에서 답을 기다리는 카드 (질문·승인). 중간에 붙은 화면에 다시 보낸다
    cards: OpenCards,
    /// 도는 턴을 보낸 화면의 스트림과 그 화면 id (`card/closed` 를 그 화면에도 보낸다)
    stream: std::sync::Mutex<Option<(mpsc::UnboundedSender<Event>, Option<String>)>>,
    /// 워커 모드([turn] worker)에서 도는 별도 턴 프로세스의 손잡이. 없으면 in-daemon 턴.
    worker: std::sync::Mutex<Option<worker::WorkerHandle>>,
    /// 도는 턴이 있을 때 보낸 말을 가진 세션 대기열 (`queue`)
    queue: std::sync::Mutex<queue::QueueState>,
}

/* 열린 카드 다시 보내기 (새, 2026-11-16)
 * 변경 전 정책: 질문(`ask_user` 의 tool/call)·승인 요청(approval/request)은 그 순간 지켜보던 화면에만 갔다. 나중에 붙거나
 *   다시 연 화면(새로고침·다른 기기)은 턴 시작(`watch/turn`)만 받아, 답을 기다리는 턴이 "작업 중"으로만 보였다.
 * 변경 후 정책: 턴 동안 답을 기다리는 카드를 들고 있다가, 화면이 지켜보기에 붙으면 `watch/turn` 바로 뒤에 같은 이벤트를
 *   `replay: true` 를 달아 다시 보낸다. 답이 오거나(answer·approve) 같은 id 의 도구 결과가 오거나 턴이 시작·끝나면 지운다.
 * 변경 이유: 질문 카드가 보이지 않아 배포 턴이 8시간 넘게 멈춘 채 "작업 중"으로만 보였다 (소유자 2026-11-16).
 * 영향 범위: `GET /v1/sessions/{id}/events` 의 첫 이벤트들. 화면은 같은 id 를 한 번만 받고, replay 면 대화에 도구 줄을 다시 쓰지 않는다.
 */
#[derive(Default)]
pub(crate) struct OpenCards(std::sync::Mutex<Vec<(String, String, String)>>);

impl OpenCards {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(String, String, String)>> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 지켜보기로 보낼 턴 이벤트(JSON)를 보고 카드를 열고 닫는다. 지켜보기로 보내기 전에 부른다
    fn note(&self, name: &str, v: &Value) {
        let Some(id) = v["id"].as_str().filter(|s| !s.is_empty()) else { return };
        let opens = name == "approval/request"
            || (name == "tool/call" && v["name"].as_str() == Some(xita_harness::questions::TOOL));
        let mut open = self.lock();
        if name == "tool/result" {
            open.retain(|(i, _, _)| i != id);
        } else if opens {
            open.retain(|(i, n, _)| !(i == id && n == name));
            open.push((id.to_string(), name.to_string(), v.to_string()));
        }
    }

    /// 답이 받아진 카드를 닫는다
    fn close(&self, id: &str, name: &str) {
        self.lock().retain(|(i, n, _)| !(i == id && n == name));
    }

    fn clear(&self) {
        self.lock().clear();
    }

    /* 대기 카드를 목록·집계에 쓴다 (새, 2026-11-19, C8+D2)
     * 변경 전 정책: 열린 카드는 지켜보기에 붙은 화면에만 replay 로 갔다. 세션 목록과 보고함 숫자는 이 사실을 몰랐다.
     * 변경 후 정책: 열린 카드 수와 첫 카드 종류(question·approval)를 알려 준다. 목록 행과 needs_you 가 이 값을 쓴다.
     * 변경 이유: 어떤 대화가 질문을 기다리는지 목록에서 알 수 없고, 보고함 숫자에도 잡히지 않았다 (분석 C8·D2).
     * 영향 범위: 읽기 전용 조회 하나. 카드 저장·replay 동작은 그대로. */
    /// (열린 카드 수, 첫 카드 종류) — 없으면 (0, None)
    fn waiting(&self) -> (usize, Option<&'static str>) {
        let open = self.lock();
        let first = open.first().map(|(_, name, _)| if name == "approval/request" { "approval" } else { "question" });
        (open.len(), first)
    }

    /// 다시 보낼 이벤트 (이름, `replay: true` 를 단 JSON). 열린 차례대로
    fn replay(&self) -> Vec<(String, String)> {
        self.lock()
            .iter()
            .map(|(_, name, data)| {
                let mut v: Value = serde_json::from_str(data).unwrap_or_else(|_| json!({}));
                v["replay"] = json!(true);
                (name.clone(), v.to_string())
            })
            .collect()
    }
}

impl Live {
    /* 답을 받은 카드 닫기 (새, 2026-11-16)
     * 변경 전 정책: 한 화면이 질문·승인에 답해도, 같은 카드를 띄운 다른 화면은 도구 결과가 올 때까지(승인은 도구가 끝날 때까지)
     *   카드를 두었다. 거기서 늦게 답하면 "이미 끝난 요청" 이 됐다.
     * 변경 후 정책: 답이 받아지면 다시 보낼 카드에서 빼고, `card/closed {id, kind}` 를 지켜보는 화면(턴의 origin 을 달아)과
     *   턴을 보낸 화면의 스트림에 보낸다. 화면은 그 카드를 닫는다 (이미 닫았으면 아무 일도 없다).
     * 변경 이유: 남은 리스크 정리 — 답이 끝난 카드가 다른 화면에 남지 않게 (소유자 2026-11-16).
     * 영향 범위: answer·approve 가 받아진 뒤. xita 웹·데스크탑·cli 가 같이 처리한다. */
    fn close_card(&self, id: &str, name: &str, kind: &str) {
        self.cards.close(id, name);
        // 워커 턴이면 답한 사실을 파일에도 남긴다 — 데몬이 다시 떠도 이 카드를 다시 열지 않게 (감사 D2)
        if let Some(wh) = self.worker.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
            worker::note_answered(wh, id);
        }
        let mut v = AgentEvent::CardClosed { id: id.to_string(), kind: kind.to_string() }.to_json();
        let stream = self.stream.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if let Some((tx, _)) = &stream {
            let _ = tx.send(Event::default().event("card/closed").data(v.to_string()));
        }
        v["origin"] = json!(stream.and_then(|(_, origin)| origin));
        let _ = self.watch.send(("card/closed".into(), v.to_string()));
    }
}

/* 턴 중에 대화 열기 (변경)
 * 변경 전 정책: 대화 열기(`POST /v1/sessions`)·보기(`GET /v1/sessions/{id}/view`)는 Runner 잠금을 기다렸다.
 *   턴이 도는 동안 턴이 잠금을 쥐고 있어, 긴 턴(몇 분)이 끝날 때까지 응답하지 않았다.
 * 변경 후 정책: 잠금을 바로 얻지 못하면 턴이 시작될 때 찍어 둔 화면(snapshot)을 곧바로 준다. 도는 턴은 화면이 지켜보기
 *   (`/events`, 시작 이벤트 포함)로 이어 그린다. 찍어 둔 것이 없을 때만 전처럼 기다린다.
 * 변경 이유: 다른 화면(xita 데스크탑 등)에서 턴이 도는 대화를 xita 웹에서 열면 채팅이 비어 보였다 (소유자 2026-11-04).
 * 영향 범위: 턴이 도는 세션을 여는 화면 전부 (xita 웹·데스크탑·cli). 턴이 없으면 전과 같다. */
/* 턴 도중 화면의 대화는 로그에서 (변경, 2026-12-19)
 * 변경 전 정책: 턴 도중에는 찍어 둔 화면을 그대로 줬다. 그 안의 대화(transcript)는 턴 시작 직전까지라, 지금 도는 턴의
 *   사용자 말·답·도구 결과가 빠졌다. 지켜보기는 붙은 뒤의 출력만 보내므로 긴 턴 도중 새로고침하면 그 턴 내역이 통째로 안 보였다.
 * 변경 후 정책: 찍어 둔 화면의 transcript 를 그 세션 폴더 로그로 다시 만든 것으로 바꿔 준다(밑단 스레드에서 읽음).
 *   로그를 읽지 못하면 전처럼 찍어 둔 화면 그대로다.
 * 변경 이유: 전역 채팅에서 작업이 도는 중에 새로고침·다시 열면 이전 메시지가 안 보였다 (소유자 2026-12-19).
 * 영향 범위: 턴 도중의 POST /v1/sessions·GET /view 응답의 transcript. 턴이 없으면 그대로. 화면은 받은 대화 뒤에
 *   지켜보기 출력을 잇는다 (사용자 말 중복은 화면 쪽 watch/turn 처리에서 거른다). */
async fn view_now(live: &Live) -> Value {
    if let Ok(r) = live.runner.try_lock() {
        return xita_harness::commands::view(&r);
    }
    let snap = live.snapshot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    match snap {
        Some((mut v, dir)) => {
            let lines = tokio::task::spawn_blocking(move || xita_harness::commands::transcript_from_log(&dir))
                .await
                .ok()
                .flatten();
            if let Some(lines) = lines {
                v["transcript"] = json!(lines);
            }
            v
        }
        None => xita_harness::commands::view(&*live.runner.lock().await),
    }
}

/// 턴을 잡은 Runner 로 지금 화면과 세션 폴더를 찍어 둔다 (`view_now`)
fn take_snapshot(live: &Live, r: &Runner) {
    *live.snapshot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some((xita_harness::commands::view(r), r.session.dir().to_path_buf()));
}

/// 지켜보는 화면이 늦게 읽어도 버틸 이벤트 수 (넘치면 그 화면은 턴이 끝난 뒤 다시 읽는다)
const WATCH_BUFFER: usize = 1024;

struct AppState {
    home: PathBuf,
    token: String,
    ws: Workspace,
    /// 열린 세션. Arc 인 것은 워커에 붙는 작업(`attach_worker`)이 데몬 상태 전체 없이 이 목록만 들고 다니게 하려는 것이다
    live: LiveMap,
    /// 앱 현황 수집·분석 (`docs/PORTFOLIO.md`)
    portfolio: portfolio::Portfolio,
}

type LiveMap = Arc<std::sync::Mutex<HashMap<String, Arc<Live>>>>;
type Shared = Arc<AppState>;
type ApiResult<T> = Result<T, (StatusCode, Json<Value>)>;

impl AppState {
    /// 로그인한 사용자의 홈 ($XITA_HOME 이 아니라 — macOS 권한은 사용자 폴더 기준이다). 못 얻으면 None
    fn user_home(&self) -> Option<PathBuf> {
        std::env::var_os("HOME").map(PathBuf::from).filter(|h| !h.as_os_str().is_empty())
    }
}

/*
 * 전체 디스크 접근 권한 보고 (새, 2026-11-26)
 * 변경 전 정책: /health 는 ok·version·release 만 알려 주었다. 데몬에 macOS 전체 디스크 접근 권한이 있는지는 알 길이 없었다.
 * 변경 후 정책: full_disk_access 도 알려 준다 — 데몬 프로세스가 사용자 홈의 Library/Mail (없으면 Library/Safari) 을 열 수 있는지로 판정한다.
 *   권한이 없으면 조용히 false (확인 창을 띄우지 않는다). 둘 다 없어도 false.
 * 변경 이유: Xita.app 이 데몬을 등록한 뒤 권한이 실제로 붙었는지 확인하게 (소유자 2026-11-26).
 * 영향 범위: GET /health 응답에 필드 하나. 인증 없음·다른 필드는 그대로. 읽기만 한다.
 */
fn full_disk_access(user_home: &Path) -> bool {
    [user_home.join("Library/Mail"), user_home.join("Library/Safari")].iter().any(|dir| std::fs::read_dir(dir).is_ok())
}

fn err(code: StatusCode, msg: impl ToString) -> (StatusCode, Json<Value>) {
    (code, Json(json!({"error": msg.to_string()})))
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let home = config::home();
    xita_harness::i18n::load(&home);
    let code = match cli.cmd.unwrap_or(Cmd::Serve { listen: "127.0.0.1:4317".parse().expect("addr") }) {
        Cmd::Serve { listen } => {
            bundled_agent_setup(&home);
            ensure_common_path();
            match serve(home, listen).await {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("xitad: {e}");
                    1
                }
            }
        }
        Cmd::Plist => {
            print!("{}", plist(&home));
            0
        }
        Cmd::Install => report(install(&home)),
        Cmd::Uninstall => report(uninstall()),
        Cmd::Token => match ensure_token(&home) {
            Ok(_) => {
                println!("{}", home.join("daemon.token").display());
                0
            }
            Err(e) => {
                eprintln!("xitad: {e}");
                1
            }
        },
    };
    std::process::exit(code);
}

fn layers(home: &Path) -> Layers {
    Layers { home: home.to_path_buf(), profile: None, patches: vec![] }
}

async fn serve(home: PathBuf, listen: SocketAddr) -> Result<(), xita_harness::Error> {
    // 설정이 틀렸으면 띄우지 않는다
    config::load(&layers(&home))?;
    let token = ensure_token(&home)?;
    let _ = std::fs::write(home.join("daemon.url"), format!("http://{listen}\n"));
    // 파일 도구의 작업 폴더 = XITA workspace (launchd 는 / 에서 띄운다)
    let ws_root = Workspace::default_root();
    std::fs::create_dir_all(&ws_root)?;
    std::env::set_current_dir(&ws_root)?;
    let state: Shared = Arc::new(AppState {
        home,
        token,
        ws: Workspace::open(Workspace::default_root()),
        live: LiveMap::default(),
        portfolio: portfolio::Portfolio::default(),
    });
    portfolio::spawn_loop(state.clone());
    approvals::spawn_loop(state.clone());
    runs::spawn_loop(state.clone());
    spawn_recovery(state.clone());
    /*
     * 변경 전 정책: 시작할 때와 10분마다 OpenCode 무료 카탈로그만 (오래됐으면) 다시 받았다. 열려 있는 세션의
     *   Runner 에는 붙이지 않아 새 세션부터 반영됐다.
     * 변경 후 정책: 같은 주기로 HTTP provider `/models` 목록도 (1시간 지났거나 없으면) 받고, 쉬고 있는 세션의
     *   Runner 에 바로 붙인다. 턴을 돌고 있는 세션은 다음 주기에 붙인다.
     * 변경 이유: CLI 가 시작할 때 목록을 받지 않게 바꾸면서, 데몬 쪽 대화가 최신 목록을 갖게.
     * 영향 범위: 데몬 세션의 모델 목록·자동완성·창 크기. 실패는 조용히 무시하고 마지막 캐시를 쓴다.
     */
    let refresher = state.clone();
    tokio::spawn(async move {
        loop {
            if let Ok(cfg) = config::load(&layers(&refresher.home)) {
                xita_harness::refresh_model_lists(&cfg, &refresher.home).await;
                let live: Vec<Arc<Live>> = refresher
                    .live
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .values()
                    .cloned()
                    .collect();
                for l in live {
                    if let Ok(mut r) = l.runner.try_lock() {
                        r.apply_model_lists();
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
        }
    });
    let app = router(state.clone());
    let listener = tokio::net::TcpListener::bind(listen).await?;
    eprintln!("xitad · http://{listen} · workspace {}", state.ws.root().display());
    if listen.ip().is_loopback() {
        spawn_tailscale(app.clone(), state.home.clone(), listen.port());
    }
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}

/*
 * 변경 전 정책: 데몬은 127.0.0.1:4317 에만 붙어 xita 웹은 이 맥 안에서만 열렸다 (다른 기기는 `--listen` 을 직접 줘야 했다).
 * 변경 후 정책: 이 맥에 Tailscale 주소(100.64.0.0/10)가 있으면 그 주소의 같은 포트에도 붙는다. 1분마다 다시 보고, 나중에 켜진
 *   Tailscale 도 붙는다. 같은 와이파이·인터넷에는 열지 않는다. 다른 기기는 토큰이 있어야 하고, 밖에서 온 대화 세션은 무인 실행 규칙을 따른다.
 *   settings.toml `tailscale = false` 면 붙지 않는다.
 * 변경 이유: 앱이 떠 있는 동안 xita 웹을 내 다른 기기에서도 늘 열고, 에이전트 터미널을 보고 일을 시키게 (소유자 결정 2026-11-03: Tailscale 만).
 * 영향 범위: 데몬이 듣는 주소 (loopback 으로 띄웠을 때만). `--listen` 으로 다른 주소를 준 경우는 그대로.
 */
fn spawn_tailscale(app: axum::Router, home: PathBuf, port: u16) {
    tokio::spawn(async move {
        let mut bound: Option<std::net::Ipv4Addr> = None;
        loop {
            let on = xita_harness::settings::load(&home).tailscale != Some(false);
            if let Some(ip) = tailscale_ip().filter(|ip| on && bound != Some(*ip)) {
                let addr = SocketAddr::from((ip, port));
                match tokio::net::TcpListener::bind(addr).await {
                    Ok(l) => {
                        eprintln!("xitad · http://{addr} (Tailscale)");
                        bound = Some(ip);
                        let svc = app.clone().into_make_service_with_connect_info::<SocketAddr>();
                        tokio::spawn(async move {
                            let _ = axum::serve(l, svc).await;
                        });
                    }
                    Err(e) => eprintln!("xitad: could not listen on Tailscale {addr}: {e}"),
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
    });
}

/// 이 맥의 Tailscale IPv4 (CGNAT 100.64.0.0/10)
pub(crate) fn tailscale_ip() -> Option<std::net::Ipv4Addr> {
    let mut found = None;
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs 가 만든 목록을 읽기만 하고 freeifaddrs 로 돌려준다
    unsafe {
        if libc::getifaddrs(&mut ifap) != 0 {
            return None;
        }
        let mut cur = ifap;
        while !cur.is_null() {
            let a = (*cur).ifa_addr;
            if !a.is_null() && i32::from((*a).sa_family) == libc::AF_INET {
                let sin = &*(a as *const libc::sockaddr_in);
                let ip = std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if is_tailscale(ip) {
                    found = Some(ip);
                    break;
                }
            }
            cur = (*cur).ifa_next;
        }
        libc::freeifaddrs(ifap);
    }
    found
}

pub(crate) fn is_tailscale(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (64..128).contains(&o[1])
}

fn router(state: Shared) -> Router {
    Router::new()
        .route(
            "/health",
            // release: 릴리스 빌드의 버전 (Xita.app 이 띄운 데몬이 앱에 든 것과 같은지 본다). 소스 빌드는 null
            // full_disk_access: 이 데몬 프로세스에 macOS 전체 디스크 접근 권한이 있는지 (앱이 등록한 뒤 붙었는지 확인한다)
            get(|State(st): State<Shared>| async move {
                Json(json!({"ok": true, "version": env!("CARGO_PKG_VERSION"), "release": option_env!("XITA_RELEASE"), "full_disk_access": st.user_home().is_some_and(|h| full_disk_access(&h))}))
            }),
        )
        .route("/v1/status", get(status))
        .route("/v1/sessions", get(list_sessions).post(new_session))
        .route("/v1/sessions/{id}", get(get_session))
        .route("/v1/sessions/{id}/view", get(view))
        .route("/v1/sessions/{id}/command", post(command))
        .route("/v1/sessions/{id}/connect", post(connect))
        .route("/v1/sessions/{id}/turn", post(turn).layer(axum::extract::DefaultBodyLimit::max(ATTACH_MAX * 2)))
        .route("/v1/sessions/{id}/attach", post(attach).layer(axum::extract::DefaultBodyLimit::max(ATTACH_MAX * 2)))
        .route("/v1/sessions/{id}/events", get(watch_events))
        .route("/v1/sessions/{id}/cancel", post(cancel))
        .route("/v1/sessions/{id}/approve", post(approve))
        .route("/v1/sessions/{id}/answer", post(answer))
        .route("/v1/sessions/{id}/steer", post(steer))
        .route("/v1/sessions/{id}/queue", post(queue::queue_req))
        .route("/v1/sessions/{id}/close", post(close))
        .route("/v1/sessions/{id}/suggest", post(suggest))
        .route("/v1/sessions/{id}/agents", get(list_subagents))
        .route("/v1/sessions/{id}/agents/{child}", get(subagent_detail))
        .route("/v1/projects", get(projects))
        .route("/v1/projects/{id}/work", get(project_work))
        .route("/v1/events", get(events))
        .route("/v1/undo", post(undo))
        .merge(ws::routes())
        .merge(approvals::routes())
        .merge(desk::routes())
        .merge(planning::routes())
        .merge(memory::routes())
        .merge(portfolio::routes())
        .merge(portfolio::integrations::routes())
        .merge(providers::routes())
        .merge(runs::routes())
        .merge(worktree::routes())
        .merge(devtools::routes())
        .merge(web::routes())
        .merge(update_channel::routes())
        .merge(usage::routes())
        .layer(middleware::from_fn(web::gzip_json))
        .layer(middleware::from_fn_with_state(state.clone(), auth))
        .with_state(state)
}

/*
 * 변경 전 정책: 같은 맥(loopback)에서 오는 요청은 토큰 없이 통과했다.
 * 변경 후 정책: `/health` 말고는 출처와 상관없이 Bearer 토큰이 있어야 한다.
 * 변경 이유: CLI 가 턴(파일·셸 도구 포함)을 데몬에 맡기게 되어, 브라우저 페이지가 localhost 로 보내는 요청
 *   (DNS rebinding 등)으로 도구가 실행될 수 있었다. 토큰 파일은 0600 이라 같은 사용자 프로세스만 읽는다.
 * 영향 범위: 모든 API 호출자. CLI·xita 데스크탑은 `$XITA_HOME/daemon.token` 을 읽어 보낸다.
 */
/*
 * 변경 전 정책: 토큰 없이 받는 경로는 `/health` 하나였다.
 * 변경 후 정책: xita 웹 정적 파일(`/app/…`)과 AdMob 동의 콜백(`/v1/portfolio/admob/callback`)도 토큰 없이 받는다.
 *   정적 파일에는 데이터가 없고(데이터 API 는 그대로 토큰 필요), 콜백은 데몬이 만든 일회용 `state` 로 확인한다.
 * 변경 이유: 브라우저가 페이지를 열고 Google 동의 화면이 되돌아올 때는 Bearer 헤더를 붙일 수 없다.
 * 영향 범위: `web::is_public` 의 경로만.
 */
async fn auth(State(st): State<Shared>, req: Request, next: Next) -> Response {
    // xita 웹을 꺼 두면 웹 화면·사이드바 API 는 토큰과 상관없이 막는다 (`web::gated`)
    if web::gated(req.uri().path()) && !web::enabled(&st.home) {
        return web::off(req.uri().path());
    }
    if web::is_public(req.uri().path()) {
        return next.run(req).await;
    }
    let ok = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| constant_eq(t.trim(), &st.token));
    if ok { next.run(req).await } else { err(StatusCode::UNAUTHORIZED, "missing or wrong token").into_response() }
}

/// `--version`: 릴리스 빌드면 `0.1.0-beta.N`, 소스 빌드면 Cargo 버전
const fn release_version() -> &'static str {
    match option_env!("XITA_RELEASE") {
        Some(v) => v,
        None => env!("CARGO_PKG_VERSION"),
    }
}

fn constant_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[derive(Deserialize, Default, Clone)]
struct Choice {
    provider: Option<String>,
    model: Option<String>,
    effort: Option<String>,
}

/// 세션 열기. 같은 맥에서만 `cwd`·`attended`·`profile`·`patches` 를 받는다.
#[derive(Deserialize, Default)]
struct Open {
    #[serde(flatten)]
    choice: Choice,
    /// 이어갈 세션 id
    id: Option<String>,
    /// 작업 폴더 (절대 경로). 없으면 workspace.
    cwd: Option<PathBuf>,
    /// 사람이 터미널에서 지켜보는 세션 (CLI). 이때만 `[tools] shell` 을 따르고, 아니면 `daemon_shell`.
    #[serde(default)]
    attended: bool,
    profile: Option<String>,
    #[serde(default)]
    patches: Vec<PathBuf>,
    /// 도구 권한 모드 (auto·ask·plan). 없으면 설정값
    mode: Option<String>,
}

fn choose(home: &Path, c: &Choice) -> ApiResult<(config::Config, Selection)> {
    choose_in(&layers(home), c)
}

fn choose_in(layers: &Layers, c: &Choice) -> ApiResult<(config::Config, Selection)> {
    let cfg = config::load(layers).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let effort = match &c.effort {
        Some(e) => Some(Effort::parse(e).ok_or_else(|| err(StatusCode::BAD_REQUEST, format!("unknown effort: {e}")))?),
        None => None,
    };
    let sel = xita_harness::select(&cfg, c.provider.as_deref(), c.model.as_deref(), effort)
        .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    Ok((cfg, sel))
}

impl AppState {
    /// 열린 세션을 찾거나 로그에서 연다 (기록된 작업 폴더). `local` 은 요청이 같은 맥에서 왔는지
    fn live(self: &Shared, id: Option<&str>, c: &Choice, local: bool) -> ApiResult<(String, Arc<Live>)> {
        let open = Open {
            choice: Choice { provider: c.provider.clone(), model: c.model.clone(), effort: c.effort.clone() },
            id: id.map(str::to_string),
            ..Default::default()
        };
        self.open(&open, local)
    }

    /*
     * 답·승인·취소·steer 가 찾는 세션 (새, 2026-12-05)
     * 변경 전 정책: 네 핸들러가 열린 목록을 직접 봤다. 목록에 없으면(데몬 재시작 뒤 아직 아무도 안 연 세션 등) 워커가 살아 있어도
     *   404 "session not open" 이었고, 목록에 있어도 워커에 붙었는지 보지 않았다 — `AppState::open` 을 거치지 않는 빠진 길이었다.
     * 변경 후 정책: 목록에 있으면 그 세션의 살아 있는 워커에 붙인 뒤 준다. 목록에 없어도 그 세션의 워커 레지스트리가 있으면
     *   `open` 으로 열어 붙인다. 둘 다 아니면 None (전과 같이 404·answered false).
     * 변경 이유: 데몬 재시작 뒤 질문 답·취소가 워커에 닿지 않을 수 있었다 (사용자 2026-12-05 "남은 것 모두 처리" 중 발견).
     * 영향 범위: POST answer·approve·cancel·steer 의 세션 찾기. 워커가 없는 세션은 전과 같다.
     */
    fn find(self: &Shared, id: &str, local: bool) -> Option<Arc<Live>> {
        let got = self.live.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(id).cloned();
        if let Some(l) = got {
            adopt_session_worker(self, id, &l);
            return Some(l);
        }
        if worker::registry_path(&self.home, id).is_file() {
            return self.live(Some(id), &Choice::default(), local).ok().map(|(_, l)| l);
        }
        None
    }

    /// 원격 요청이 작업 폴더로 지정할 수 있는 제품 폴더인지 — 등록된 제품의 저장소 또는 모노레포 맨 위(`repo::components` 루트).
    /// 임의 경로는 허용하지 않는다(밖에서 온 요청이 데몬을 아무 폴더에서 일하게 하지 못하게). 심볼릭 링크는 풀어 비교한다.
    fn is_product_folder(&self, p: &Path) -> bool {
        let Ok(canon) = p.canonicalize() else { return false };
        let Ok(products) = self.ws.list("product") else { return false };
        for d in products {
            let Some(rp) = d.get_str("repo_path") else { continue };
            let dir = portfolio::repo::expand(rp);
            if !dir.is_dir() {
                continue;
            }
            if dir.canonicalize().is_ok_and(|c| c == canon) {
                return true;
            }
            let (root, _) = portfolio::repo::components(&dir);
            if root.canonicalize().is_ok_and(|c| c == canon) {
                return true;
            }
        }
        false
    }

    /*
     * 변경 전 정책: 데몬 세션은 모두 무인 실행으로 보고 `daemon_shell` 만 따랐고, 작업 폴더는 데몬 프로세스 폴더였다.
     * 변경 후 정책: 같은 맥에서 `attended: true` 로 연 세션(CLI)은 `[tools] shell` 을 따르고 요청한 `cwd` 에서 일한다.
     *   밖에서 온 요청·이어 열기는 무인 실행(`daemon_shell`), 작업 폴더는 세션에 기록된 폴더 또는 workspace.
     * 변경 이유: CLI 가 턴을 데몬에 맡겨도 지금처럼 그 폴더에서 파일·셸 도구를 쓸 수 있어야 한다.
     * 영향 범위: 데몬 세션의 도구 목록(shell)과 파일 도구 기준 폴더.
     */
    fn open(self: &Shared, o: &Open, local: bool) -> ApiResult<(String, Arc<Live>)> {
        // 이미 열린 세션이어도, 새로 열어도 그 세션의 살아 있는 워커에 붙는다 (`adopt_session_worker` 정책 주석)
        let existing =
            o.id.as_ref()
                .and_then(|id| self.live.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(id).cloned());
        if let (Some(id), Some(l)) = (&o.id, existing) {
            adopt_session_worker(self, id, &l);
            return Ok((id.clone(), l));
        }
        if let Some(id) = &o.id
            && !self.home.join("sessions").join(id).is_dir()
        {
            return Err(err(StatusCode::NOT_FOUND, format!("session not found: {id}")));
        }
        let mut layers = layers(&self.home);
        if local {
            layers.profile = o.profile.clone();
            layers.patches = o.patches.clone();
        }
        let (mut cfg, sel) = choose_in(&layers, &o.choice)?;
        /*
         * 변경 전 정책: 사람이 지켜보는 세션(CLI, attended)인지는 세션을 여는 요청에만 있었다. 데몬이 재시작된 뒤 같은 세션에
         *   턴·화면 요청이 오면 무인 실행으로 다시 열려 셸이 꺼졌다.
         * 변경 후 정책: attended 로 연 세션은 세션 폴더에 `attended` 표시를 남긴다. 같은 맥에서 온 요청으로 다시 열 때 표시가
         *   있으면 attended 로 연다. 밖(Tailscale 등)에서 온 요청은 전처럼 무인 실행이다.
         * 변경 이유: `xita update` 로 데몬이 재시작되면 열려 있던 xita cli 가 "셸 도구가 꺼져 있다" 고 답했다 (사용자 지적).
         * 영향 범위: 데몬 재시작 뒤 같은 맥에서 이어지는 CLI 세션의 shell 도구. 데스크탑·웹·밖의 요청으로 연 세션은 그대로.
         */
        let marker = o.id.as_ref().map(|id| self.home.join("sessions").join(id).join("attended"));
        let attended = local && (o.attended || marker.as_ref().is_some_and(|m| m.is_file()));
        if !attended {
            cfg.tools.shell = cfg.tools.daemon_shell;
        }
        let cwd = match (&o.cwd, local) {
            (Some(p), true) if p.is_absolute() && p.is_dir() => p.clone(),
            (Some(p), true) => return Err(err(StatusCode::BAD_REQUEST, format!("not a folder: {}", p.display()))),
            /* 원격 제품 채팅 폴더 (변경, 2026-12-03)
             * 변경 전 정책: 같은 맥(loopback) 요청만 cwd 를 받았고, 밖(Tailscale 등)에서 온 요청은 cwd 를 무시해 무조건 workspace 루트에서
             *   세션을 열었다. 그래서 원격 웹의 제품 채팅이 폴더 없는 전역 세션으로 잡혔다.
             * 변경 후 정책: 원격이라도 cwd 가 워크스페이스에 등록된 제품 폴더(저장소 또는 모노레포 맨 위)면 그 폴더에서 연다.
             *   등록되지 않은 임의 경로는 전처럼 workspace 루트 — 밖에서 데몬을 아무 폴더에서 일하게 하지 못하게 한다.
             * 변경 이유: 제품 내 채팅이 전역 채팅으로 잡힘 (소유자 2026-12-03). 웹 제품 채팅은 cwd 로 제품 루트를 보낸다.
             * 영향 범위: 원격 요청의 새 세션 작업 폴더만. 같은 맥 요청·전역/보고함 채팅(cwd 없음)은 그대로. */
            (Some(p), false) if p.is_absolute() && p.is_dir() && self.is_product_folder(p) => p.clone(),
            _ => self.ws.root().to_path_buf(),
        };
        let mut runner = Runner::open(cfg, self.home.clone(), sel, o.id.as_deref(), cwd)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        if o.id.is_some() {
            let effort = o.choice.effort.as_deref().and_then(Effort::parse);
            runner
                .restore_selection(o.choice.provider.as_deref(), o.choice.model.as_deref(), effort)
                .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
        }
        runner.layers = layers;
        if attended {
            let _ = std::fs::write(runner.session.dir().join("attended"), "");
        }
        if let Some(m) = o.mode.as_deref().and_then(xita_harness::permissions::Mode::parse) {
            runner.set_mode(m);
        }
        // 데몬 세션은 화면(TUI·앱)이 승인에 답한다. 답할 수 없는 클라이언트(`xita run`)는 받는 즉시 거절해 보낸다.
        runner.approvals.set_attended(true);
        let sid = runner.session.id.clone();
        let approvals = runner.approvals.clone();
        let steer = runner.steer.clone();
        let live = Arc::new(Live {
            runner: Arc::new(Mutex::new(runner)),
            cancel: std::sync::Mutex::new(None),
            approvals,
            steer,
            holders: std::sync::atomic::AtomicUsize::new(0),
            watch: tokio::sync::broadcast::channel(WATCH_BUFFER).0,
            current: std::sync::Mutex::new(None),
            snapshot: std::sync::Mutex::new(None),
            cards: OpenCards::default(),
            stream: std::sync::Mutex::new(None),
            worker: std::sync::Mutex::new(None),
            queue: std::sync::Mutex::new(queue::load(&self.home, &sid)),
        });
        self.live.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(sid.clone(), live.clone());
        adopt_session_worker(self, &sid, &live);
        // 세션 폴더에 남은 대기열이 있으면(데몬 재시작 뒤) 멈춰 있지 않은 것을 이어서 돈다 (`queue` 모듈 주석)
        queue::resume(self.clone(), live.clone());
        Ok((sid, live))
    }
}

async fn status(State(st): State<Shared>) -> ApiResult<Json<Value>> {
    let (cfg, sel) = choose(&st.home, &Choice::default())?;
    let kit =
        xita_harness::kit::load(&st.home, &cfg.harness_dirs).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(json!({
        "provider": sel.provider,
        "model": sel.model,
        "effort": sel.effort.map(Effort::as_str),
        "workspace": st.ws.root(),
        "harness": {"rules": kit.rules.len(), "skills": kit.skills.len(), "hooks": kit.hooks.len()},
        "live_sessions": unique_lives(&st.live).len(),
        // 턴이 도는 세션 수
        "busy_turns": turn_counts(&st).0,
        // 그중 데몬이 다시 뜨면 같이 끊기는 턴 수 (`xita update`·앱은 이것이 0 일 때 데몬을 다시 띄운다)
        "fragile_turns": turn_counts(&st).1,
    })))
}

/*
 * 재시작에 같이 끊기는 턴 따로 세기 (새, 2026-12-04)
 * 변경 전 정책: `/v1/status` 는 도는 턴 수(busy_turns)만 알렸고, `xita update`·앱은 그것이 1 이상이면 데몬 재시작을 미뤘다.
 * 변경 후 정책: 도는 턴 중 워커 손잡이가 없는(데몬 안에서 도는) 턴을 fragile_turns 로 따로 알린다. 워커 턴은 데몬 밖 프로세스라
 *   재시작을 건너 살고(spawn_recovery 가 다시 붙음) 화면도 다시 붙으므로, 재시작을 미룰 이유는 fragile_turns 뿐이다.
 * 변경 이유: 앱 번들을 바꾼 뒤 워커 턴 때문에 데몬 재시작을 미루면 옛 번들로 도는 데몬이 macOS 전체 디스크 접근을
 *   잃는다 (사용자 2026-12-04, beta.82 설치 뒤 full_disk_access=false).
 * 영향 범위: `/v1/status` 응답에 필드 하나 추가. busy_turns 는 그대로.
 */
/// (도는 턴 수, 그중 데몬 안에서 도는 턴 수)
fn turn_counts(st: &AppState) -> (usize, usize) {
    let all = unique_lives(&st.live);
    let busy: Vec<_> =
        all.iter().filter(|l| l.cancel.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some()).collect();
    let fragile =
        busy.iter().filter(|l| l.worker.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_none()).count();
    (busy.len(), fragile)
}

/// 다음 말 제안. 턴이 도는 중이면(Runner 를 못 잡으면) 없음
async fn suggest(State(st): State<Shared>, UrlPath(id): UrlPath<String>) -> Json<Value> {
    let live = st.live.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&id).cloned();
    let parts = match live {
        Some(l) => l.runner.try_lock().ok().and_then(|r| r.suggest_parts()),
        None => None,
    };
    let text = match parts {
        Some((p, model, msgs)) => xita_harness::suggest::next_message(&*p, &model, &msgs).await,
        None => None,
    };
    Json(json!({"suggestion": text}))
}

#[derive(Deserialize, Default)]
struct SessionsQuery {
    /// 이 폴더(또는 그 아래)에서 시작한 세션만 (xita 데스크탑 제품 화면)
    #[serde(default)]
    dir: Option<String>,
}

/*
 * 변경 전 정책: 세션 목록은 최근 50개를 폴더와 상관없이 id·제목만 돌려줬다.
 * 변경 후 정책: 각 행에 `cwd`·`updated_at`(로그 수정 시각, 초)·`empty` 를 더하고, `?dir=` 를 주면 그 폴더 안에서 시작한
 *   세션만 돌려준다 (빈 세션 제외). xita 데스크탑 제품 화면이 `repo_path` 로 부른다.
 * 변경 이유: 제품별로 그 제품을 다룬 에이전트 세션을 보여 주려고 (사용자 요청).
 * 영향 범위: `GET /v1/sessions` 응답 (키 추가만, 기존 키 그대로).
 *
 * 변경 전 정책: 행만 보고는 그 세션에서 턴이 도는 중인지 알 수 없었다.
 * 변경 후 정책: 각 행에 `busy`(이 데몬에서 그 세션 턴이 도는 중)를 더한다.
 * 변경 이유: xita 웹 대화 목록에 "작업 중" 상태를 표시 (2026-11-14).
 * 영향 범위: `GET /v1/sessions` 응답 키 추가만. 열려 있지 않은 세션은 false.
 */
async fn list_sessions(State(st): State<Shared>, Query(q): Query<SessionsQuery>) -> Json<Value> {
    let root = st.home.join("sessions");
    let busy: std::collections::HashSet<String> = st
        .live
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|(_, l)| l.cancel.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some())
        .map(|(id, _)| id.clone())
        .collect();
    /* 목록 행에 대기 카드를 실는다 (새, 2026-11-19, C8)
     * 변경 전 정책: 행에는 busy 뿐이라, 어떤 대화가 질문·승인을 기다리는지 목록에서 알 수 없었다. 화면은 그 대화의
     *   지켜보기에 붙어야 카드를 받았다.
     * 변경 후 정책: 행에 waiting(열린 카드 수)과 waiting_kind(question·approval)를 더한다.
     * 변경 이유: 목록만 보고도 사람이 답해야 하는 대화를 찾게 (분석 C8, 소유자 지시 2026-11-19).
     * 영향 범위: GET /v1/sessions 행에 키 2개 추가(추가만이라 옛 화면 무영향). 카드가 없으면 0·null. */
    let waiting: std::collections::HashMap<String, (usize, Option<&'static str>)> = st
        .live
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .map(|(id, l)| (id.clone(), l.cards.waiting()))
        .filter(|(_, (n, _))| *n > 0)
        .collect();
    let ids: Vec<String> = std::fs::read_dir(&root)
        .map(|it| it.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    let dir = q.dir.as_deref().map(|d| {
        let p = std::path::PathBuf::from(d);
        p.canonicalize().unwrap_or(p)
    });
    /* 목록 만들기를 밑단으로 (변경, 2026-11-19)
     * 변경 전 정책: async 핸들러 안에서 세션마다 로그 파일 전체를 읽었다(첫 user 메시지 한 줄을 찾으려고).
     *   화면은 이 목록을 5초마다 부르고, 로그가 커지면 tokio 워커가 읽기에 묶여 /v1/runs 같은 가벼운 요청까지
     *   15초 안에 응답을 못 줬다 — 앱에 "작업 터미널 목록을 읽지 못했습니다 (The request timed out.)" 가 떴다.
     * 변경 후 정책: 파일 읽기는 spawn_blocking 에서 하고, 첫 user 메시지는 세션별로 한 번만 읽어 기억한다
     *   (제목은 바뀌지 않는다. 아직 없으면 파일이 자랐을 때만 다시 읽는다).
     * 변경 이유: 만드는 중 터미널 목록 읽기 실패·간헐 프리징 (사용자 처리메모 6·7, 2026-11-19).
     * 영향 범위: GET /v1/sessions 의 응답 모양은 그대로. 읽기 횟수·스레드만 바뀐다. */
    let rows: Vec<Value> = tokio::task::spawn_blocking(move || {
        /*
         * 변경 전 정책: 세션 id 내림차순(생성 최신순)으로 정렬해 최근 50개를 보였다. 오래 전에 만들었지만 최근까지 쓴 대화가 아래로 갔다.
         * 변경 후 정책: 마지막 사용 시각(로그 수정 시각) 내림차순, 같으면 id 내림차순으로 정렬해 최근 50개를 보인다.
         * 변경 이유: 채팅 목록을 최신순(최근 사용순)으로 보이게 (소유자 지시 2026-12-04). 앱·웹 채팅 목록 모두 이 순서를 그대로 쓴다.
         * 영향 범위: GET /v1/sessions 행 순서만. 행 모양·개수(50)·필터는 그대로. 정렬은 stat 만으로 먼저 하고 내용 읽기는 그대로 50개 제한.
         */
        let mut with_updated: Vec<(String, Option<u64>)> = ids
            .into_iter()
            .map(|id| {
                let updated = std::fs::metadata(root.join(&id).join("session.v1.jsonl"))
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs());
                (id, updated)
            })
            .collect();
        with_updated.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        with_updated
            .into_iter()
            .filter_map(|(id, updated)| {
                let cwd = std::fs::read_to_string(root.join(&id).join("cwd"))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                if let Some(d) = &dir
                    && !std::path::Path::new(&cwd).starts_with(d)
                {
                    return None;
                }
                let log = root.join(&id).join("session.v1.jsonl");
                // `/rename` 으로 붙인 이름이 첫 메시지보다 먼저다
                let named = std::fs::read_to_string(root.join(&id).join("title")).ok().map(|t| t.trim().to_string());
                let first = session_first_message(&log, &id);
                if dir.is_some() && first.is_none() {
                    return None;
                }
                let empty = first.is_none();
                let title = named.filter(|t| !t.is_empty()).or(first).unwrap_or_default();
                let busy = busy.contains(&id);
                let (waiting_n, waiting_kind) = waiting.get(&id).copied().unwrap_or((0, None));
                Some(json!({"id": id, "title": title, "cwd": cwd, "updated_at": updated, "empty": empty, "busy": busy,
                            "waiting": waiting_n, "waiting_kind": waiting_kind}))
            })
            .take(50)
            .collect()
    })
    .await
    .unwrap_or_default();
    Json(json!({"sessions": rows}))
}

/// 세션 첫 user 메시지 캐시 — 세션 id → (로그 길이, 제목). 제목은 한 번 정해지면 바뀌지 않는다
type FirstMessages = std::sync::Mutex<std::collections::HashMap<String, (u64, Option<String>)>>;
static SESSION_FIRST: std::sync::OnceLock<FirstMessages> = std::sync::OnceLock::new();

/* 목록 제목도 첫 줄에서 멈춰 읽는다 (변경, 2026-11-30)
 * 변경 전 정책: 캐시를 미스하면 로그를 read_to_string 으로 통째로 읽었다. 아직 첫 말이 없는(이제 막 시작한) 세션은
 *   5초 폴링마다 파일이 자랄 때마다 전체를 다시 읽었다.
 * 변경 후 정책: 줄 단위로 읽다가 첫 user/message 를 만나면 멈춘다(commands::first_user_message). 캐시 규칙은 그대로.
 * 변경 이유: 앱·웹 채팅 목록 로딩이 느림 (소유자 2026-11-30).
 * 영향 범위: GET /v1/sessions 의 제목 값은 같다(앞 80자). 읽기량만 줄어든다. */
fn session_first_message(log: &std::path::Path, id: &str) -> Option<String> {
    let len = std::fs::metadata(log).map(|m| m.len()).unwrap_or(0);
    let cache = SESSION_FIRST.get_or_init(Default::default);
    if let Some((cached_len, title)) = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(id)
        && (title.is_some() || *cached_len == len)
    {
        return title.clone();
    }
    let found = xita_harness::commands::first_user_message(log).map(|t| t.chars().take(80).collect::<String>());
    cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(id.to_string(), (len, found.clone()));
    found
}

async fn new_session(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    body: Option<Json<Open>>,
) -> ApiResult<Json<Value>> {
    let o = body.map(|b| b.0).unwrap_or_default();
    let (id, live) = st.open(&o, addr.ip().is_loopback())?;
    live.holders.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Ok(Json(json!({"id": id, "view": view_now(&live).await})))
}

/* 서브에이전트 세션 조회 (새, 2026-11-16)
 * 변경 전 정책: 세션 API 는 sessions/ 직속 세션만 다뤘다. 서브에이전트 자식 세션(sessions/<부모>/agents/<자식>)은
 *   목록에도 나오지 않고 열 방법이 없어 최종 보고의 `session <id>` 글자만 남았다.
 * 변경 후 정책: 부모 id 로 자식 목록(`/v1/sessions/{id}/agents`)과 자식 기록(`/v1/sessions/{id}/agents/{child}`)을
 *   읽기 전용으로 돌려준다. 파일만 읽는다 — 자식 턴은 부모 세션을 통해서만 돈다.
 * 변경 이유: 서브에이전트가 뭘 했는지 CLI·웹·앱에서 들여다보게 (소유자 요청 2026-11-16).
 * 영향 범위: 읽기 엔드포인트 2개 추가. 기존 세션 API·자식 실행 규칙은 그대로. */
/* 자식 조회는 밑단 스레드에서, 상세는 그 자식만 (변경, 2026-11-30)
 * 변경 전 정책: 자식 목록·상세 핸들러가 async 워커에서 파일을 직접 읽었다. 상세는 자식 하나의 행을 얻으려고
 *   목록 전체(자식마다 로그 전량)를 다시 만든 뒤 그 id 를 찾았다.
 * 변경 후 정책: 파일 읽기는 spawn_blocking 에서 하고, 상세는 그 자식 행만 만든다(agent_child_json).
 * 변경 이유: 앱·웹 채팅 내역 로딩이 느림 — 읽기가 tokio 워커를 묶어 다른 요청까지 늦어졌다 (소유자 2026-11-30).
 * 영향 범위: 두 엔드포인트의 응답 모양·값은 그대로. 스레드와 읽기 횟수만 바뀐다. */
async fn list_subagents(State(st): State<Shared>, UrlPath(id): UrlPath<String>) -> ApiResult<Json<Value>> {
    let parent = st.home.join("sessions").join(&id);
    if !parent.join("session.v1.jsonl").exists() {
        return Err(err(StatusCode::NOT_FOUND, format!("no such session: {id}")));
    }
    let agents = tokio::task::spawn_blocking(move || xita_harness::commands::agent_children_json(&parent))
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(json!({"agents": agents})))
}

async fn subagent_detail(
    State(st): State<Shared>,
    UrlPath((id, child)): UrlPath<(String, String)>,
) -> ApiResult<Json<Value>> {
    let parent = st.home.join("sessions").join(&id);
    let dir = parent.join("agents").join(&child);
    if !dir.join("session.v1.jsonl").exists() {
        return Err(err(StatusCode::NOT_FOUND, format!("no such subagent session: {child}")));
    }
    let v = tokio::task::spawn_blocking(move || {
        let mut v = xita_harness::commands::agent_child_json(&dir, &child);
        v["transcript"] = json!(xita_harness::commands::agent_transcript(&dir).unwrap_or_default());
        v
    })
    .await
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(v))
}

async fn view(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<Json<Value>> {
    let (_, live) = st.live(Some(&id), &Choice::default(), addr.ip().is_loopback())?;
    Ok(Json(view_now(&live).await))
}

#[derive(Deserialize)]
struct CommandReq {
    line: String,
}

/// 슬래시 명령 (`/models`, `/effort`, `/compact`, `/new`, `/resume` …). 세션이 바뀌면 새 id 로도 찾게 한다.
async fn command(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<CommandReq>,
) -> ApiResult<Json<Value>> {
    let (_, live) = st.live(Some(&id), &Choice::default(), addr.ip().is_loopback())?;
    let Ok(mut r) = live.runner.clone().try_lock_owned() else {
        return Err(err(StatusCode::CONFLICT, "a turn is already running in this session"));
    };
    let res = xita_harness::commands::run_command(&mut r, &body.line).await;
    let view = xita_harness::commands::view(&r);
    if let Some(new_id) = res.session.as_ref().filter(|n| **n != id) {
        st.live.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(new_id.clone(), live.clone());
    }
    Ok(Json(json!({"result": res, "view": view})))
}

/*
 * 변경 전 정책: provider 추가는 설정 파일을 손으로 고쳐야 했다.
 * 변경 후 정책: 이 세션에서 provider 를 연결한다(검증·providers.toml·auth.toml 저장 후 전환). 같은 기기(loopback)에서 온 요청만 받는다.
 * 변경 이유: TUI 가 데몬에 붙어 있어도 `/connect` 가 되게. 키가 들어 있어 명령 줄(`/command`)로 보내지 않는다.
 * 영향 범위: 데몬 홈의 providers.toml·auth.toml. 이미 열린 다른 세션은 다시 열 때 새 provider 를 본다.
 */
async fn connect(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
    Json(draft): Json<xita_harness::connect::Draft>,
) -> ApiResult<Json<Value>> {
    if !addr.ip().is_loopback() {
        return Err(err(StatusCode::FORBIDDEN, "connect is only allowed from this machine"));
    }
    let (_, live) = st.live(Some(&id), &Choice::default(), true)?;
    let Ok(mut r) = live.runner.clone().try_lock_owned() else {
        return Err(err(StatusCode::CONFLICT, "a turn is already running in this session"));
    };
    let res = xita_harness::commands::apply_connect(&mut r, &draft).await;
    Ok(Json(json!({"result": res, "view": xita_harness::commands::view(&r)})))
}

async fn get_session(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<Json<Value>> {
    let (_, live) = st.live(Some(&id), &Choice::default(), addr.ip().is_loopback())?;
    // 턴이 도는 중이면 기다리지 않고 바쁘다고만 알린다 — 대기열도 함께 (화면은 쌓인 말을 보여 준다)
    let Ok(r) = live.runner.try_lock() else {
        let q = queue::snapshot(&live);
        return Ok(Json(json!({"id": id, "busy": true, "queue": q["queue"], "held": q["held"]})));
    };
    let mut items = Vec::new();
    for rec in r.session.records() {
        let v = match &rec.event {
            SessionEvent::User { text, images } => json!({"role": "user", "text": text, "images": images.len()}),
            SessionEvent::Assistant { text, tool_calls, effort, .. } => {
                json!({"role": "assistant", "text": text, "tool_calls": tool_calls.iter().map(|c| &c.name).collect::<Vec<_>>(), "effort": effort})
            }
            SessionEvent::ToolResult { name, outcome, .. } => json!({"role": "tool", "name": name, "outcome": outcome}),
            SessionEvent::Compaction { .. } => json!({"role": "notice", "text": "earlier messages were summarized"}),
            SessionEvent::Prune { replacements, .. } => {
                json!({"role": "notice", "text": format!("pruned {} old tool result(s)", replacements.len())})
            }
            _ => continue,
        };
        items.push(v);
    }
    let ctx = r.context();
    Ok(Json(json!({
        "id": id,
        "provider": r.sel.provider,
        "model": r.sel.model,
        "effort": r.sel.effort.map(Effort::as_str),
        "context": {"used": ctx.used, "window": ctx.window, "estimated": ctx.estimated},
        // 메모리 표시가 없어도 세션 잠금(flock)이 잡혀 있으면 턴이 도는 것이다 — 화면은 보내지 말고 기다린다 (409 대신)
        "busy": live.cancel.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some()
            || worker::turn_lock_held(&st.home.join("sessions").join(&id)),
        "queue": queue::snapshot(&live)["queue"],
        "held": queue::snapshot(&live)["held"],
        "items": items,
    })))
}

#[derive(Deserialize)]
struct TurnReq {
    input: String,
    /// 붙인 그림 (base64). 화면이 클립보드·파일에서 읽어 보낸다.
    #[serde(default)]
    images: Vec<xita_llm::Image>,
    #[serde(flatten)]
    choice: Choice,
    /// 턴을 보낸 화면의 id. 지켜보는 이벤트에 그대로 실어, 그 화면이 자기 턴을 두 번 그리지 않게 한다
    #[serde(default)]
    origin: Option<String>,
    /// 턴을 보낸 터미널의 식별 변수 (xita cli 만 보낸다). 훅 환경에 넣는다 — 목록 밖 이름은 버린다 (`kit::TERMINAL_ENV`)
    #[serde(default)]
    terminal: xita_harness::kit::TerminalEnv,
}

/* 턴 하나 (SSE)
 * 변경 전 정책: 턴 이벤트는 턴을 보낸 화면의 응답 스트림으로만 나갔다. 같은 세션을 연 다른 화면(xita cli·xita 데스크탑·xita 웹)은
 *   턴이 끝나고 다시 열어야 대화가 보였다.
 * 변경 후 정책: 같은 이벤트를 세션의 지켜보기 채널에도 보낸다. 데이터에 `origin`(보낸 화면 id, 없으면 null)을 붙이고,
 *   시작할 때 `watch/turn` {origin, input, images} 를 먼저 보낸다. 지켜보는 화면은 `GET /v1/sessions/{id}/events` 로 받는다.
 * 변경 이유: xita cli·웹에서 돌리는 대화가 xita 데스크탑 채팅에 실시간으로 보이지 않았다 (소유자 요청 2026-11-03).
 * 영향 범위: 턴을 보낸 화면의 응답은 그대로. 지켜보는 화면이 없으면 보내는 일만 버려진다.
 *
 * 도는 턴이 있을 때 (변경, 2026-12-21 — `queue` 모듈 주석): 데몬이 아는 도는 턴이면 거절하지 않고 대기열에 넣고
 *   `202 {ok, queued, id, position}` 로 답한다(SSE 가 아닌 JSON). 턴이 정상 종료하면 데몬이 순서대로 띄운다.
 *   이 요청의 모델 선택(provider·model·effort)·터미널 환경은 그 말이 돌 때 적용된다(보통 턴과 같다).
 *   멈춘 워커가 세션 flock 을 쥐고 있는 상태(데몬이 아는 도는 턴이 없음)는 전처럼 409 로 거절한다.
 */
async fn turn(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<TurnReq>,
) -> ApiResult<Response> {
    if body.input.trim().is_empty() && body.images.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "input is empty"));
    }
    let (_, live) = st.live(Some(&id), &Choice::default(), addr.ip().is_loopback())?;
    // 진행 중인 턴이 있으면 — 데몬이 아는 턴이면 대기열에, 아니면(멈춘 워커의 flock) 거절 (세션은 한 번에 한 턴)
    let mut guard = match live.runner.clone().try_lock_owned() {
        Ok(g) => g,
        Err(_) => {
            if !queue::turn_tracked(&live) {
                return Err(err(StatusCode::CONFLICT, "a turn is already running in this session"));
            }
            let pick = queue::Pick {
                provider: body.choice.provider.clone(),
                model: body.choice.model.clone(),
                effort: body.choice.effort.clone(),
                terminal: body.terminal.clone(),
            };
            return match queue::push(&live, body.input, body.images, Some(pick)) {
                Ok((qid, position)) => {
                    let held = live.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner).held;
                    Ok((
                        StatusCode::ACCEPTED,
                        Json(json!({"ok": true, "queued": true, "id": qid, "position": position, "held": held })),
                    )
                        .into_response())
                }
                Err(e) => Err(err(StatusCode::TOO_MANY_REQUESTS, e)),
            };
        }
    };
    /*
     * 변경 전 정책: 데몬이 추적하는 턴(러너 잠금)만 확인했다. 재시작 뒤 추적 못 하는 멈춘 워커가 세션 flock을 쥐고 있으면
     *   새 워커가 그 잠금 앞에서 조용히 멈춰, 응답도 409도 없이 세션이 멈췄다.
     * 변경 후 정책: 러너 잠금이 비어 있어도 세션 flock이 잡혀 있으면(멈춘/외부 워커) 409 로 거절한다. 취소로 풀 수 있다.
     * 변경 이유: 멈춘 opus 워커가 flock을 쥐어 새 턴이 이벤트 0 으로 멈춤 (소유자 2026-12-04).
     * 영향 범위: 워커 모드에서 데몬 재시작 뒤 남아 있는 멈춘 워커가 있는 세션의 새 턴. 정상 턴은 무영향.
     */
    if worker::turn_lock_held(&st.home.join("sessions").join(&id)) {
        return Err(err(StatusCode::CONFLICT, "a turn is already running in this session"));
    }
    // 요청에 모델 선택이 있으면 이 세션의 모델을 바꾼다 (세션은 그대로 이어진다)
    if body.choice.provider.is_some() || body.choice.model.is_some() || body.choice.effort.is_some() {
        let c = Choice {
            provider: body.choice.provider.clone().or_else(|| Some(guard.sel.provider.clone())),
            model: body
                .choice
                .model
                .clone()
                .or_else(|| body.choice.provider.is_none().then(|| guard.sel.model.clone())),
            effort: body.choice.effort.clone().or_else(|| guard.sel.effort.map(|e| e.as_str().to_string())),
        };
        let (_, sel) = choose(&st.home, &c)?;
        guard.switch(sel).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    }
    // 턴마다 덮어쓴다: 터미널 없는 화면(웹·데스크탑)의 턴은 빈 값이라 지난 xita cli 턴의 터미널이 남지 않는다 (kit.rs 주석)
    guard.approvals.set_client_env(body.terminal);
    let (rx, _) = start_turn_auto(st.clone(), live, guard, body.input, body.images, body.origin, None);
    let stream =
        futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|e| (Ok::<Event, Infallible>(e), rx)) });
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()).into_response())
}

/// 뒤에서 돈 턴의 끝 (보고함 즉시 처리가 보고를 만든다)
pub(crate) struct TurnEnd {
    /// 턴이 정상으로 끝났다 (`completed`)
    pub ok: bool,
    /// 이번 턴의 마지막 어시스턴트 답 전문. 턴이 실패했으면 오류 문구
    pub text: String,
    /// 이번 턴 입력 뒤의 어시스턴트 답 전부 (오래된 것부터). 확인 게이트가 말을 덧붙여도 그 앞의 보고가 남는다
    pub answers: Vec<String>,
}

/// 이 입력으로 시작한 턴의 답 전부. 입력을 기록에서 찾지 못하면 비운다 (다른 턴의 답을 섞지 않는다)
fn turn_answers(input: &str, records: &[xita_session::Record]) -> Vec<String> {
    let input = input.trim();
    let at = records
        .iter()
        .rposition(|r| matches!(&r.event, SessionEvent::User { text, .. } if text.trim_start().starts_with(input)));
    let Some(at) = at else { return Vec::new() };
    records[at..]
        .iter()
        .filter_map(|r| match &r.event {
            SessionEvent::Assistant { text, .. } if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// 이번 턴의 마지막 어시스턴트 답. 루프가 준 답이 비면 이번 턴(마지막 사용자 말 뒤) 기록에서 찾는다
fn last_answer(text: &str, records: &[xita_session::Record]) -> String {
    if !text.trim().is_empty() {
        return text.to_string();
    }
    for rec in records.iter().rev() {
        match &rec.event {
            SessionEvent::Assistant { text, .. } if !text.trim().is_empty() => return text.clone(),
            SessionEvent::User { .. } => break,
            _ => {}
        }
    }
    String::new()
}

/* handoff 뒤 옛 id 도 같은 대화로 (변경, 2026-12-05)
 * 변경 전 정책: handoff 이벤트 때 열린 목록에서 옛 id 를 지우고 새 id 로 옮겼다. 옛 id 를 들고 있던 화면이 다시 요청하면
 *   (/events·/view·/turn) 옛 세션 로그로 도는 워커와 무관한 새 대화가 열려, 끝을 영영 못 받거나 잠금 없이 턴이 통과했다.
 * 변경 후 정책: 새 id 를 넣되 옛 id 도 같은 대화를 가리키게 남긴다(별칭). 같은 대화를 두 번 세지 않게 집계는 [`unique_lives`] 로 한다.
 * 변경 이유: 사용자 2026-12-05 근본 점검 (감사 D4).
 * 영향 범위: 자동 handoff 를 겪은 세션의 옛 id 요청. 데몬이 다시 뜨면 별칭은 없어지고 화면이 새 id 를 쓴다(handoff 이벤트로 받았다). */
fn rekey_handoff(map: &LiveMap, live: &Arc<Live>, name: &str, v: &Value) {
    if name == "session/handoff"
        && let Some(to) = v["to"].as_str()
    {
        map.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(to.to_string(), live.clone());
        // 대기열 파일도 새 세션 폴더로 옮긴다 (`queue::rekey`)
        queue::rekey(live, to);
        // 이후 기록은 새 세션 폴더에 쌓인다 — 턴 도중 열기·보기가 그 로그를 읽게 (`view_now`)
        if let Some((_, dir)) = live.snapshot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_mut()
            && let Some(next) = dir.parent().map(|p| p.join(to))
            && next.is_dir()
        {
            *dir = next;
        }
    }
}

/// 열린 대화들 — handoff 별칭으로 같은 대화가 두 키에 있어도 한 번씩
fn unique_lives(map: &LiveMap) -> Vec<Arc<Live>> {
    let map = map.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut out: Vec<Arc<Live>> = Vec::new();
    for l in map.values() {
        if !out.iter().any(|o| Arc::ptr_eq(o, l)) {
            out.push(l.clone());
        }
    }
    out
}

/// 이벤트 하나를 요청자 SSE + 지켜보기 broadcast로 중계한다(handoff rekey·카드 기록 포함).
/// in-daemon 턴(`start_turn`)과 워커 턴(이벤트 파일 tail)이 같이 쓴다 (turn-cli-worker 작업 3).
fn relay_event(
    map: &LiveMap,
    live: &Arc<Live>,
    tx: &mpsc::UnboundedSender<Event>,
    origin: &Option<String>,
    name: &str,
    mut v: Value,
) {
    rekey_handoff(map, live, name, &v);
    let _ = tx.send(Event::default().event(name).data(v.to_string()));
    v["origin"] = json!(origin);
    // 지켜보기로 보내기 전에 적는다 (그 사이에 붙은 화면이 둘 다 놓치지 않게)
    live.cards.note(name, &v);
    let _ = live.watch.send((name.to_string(), v.to_string()));
}

/* 턴 띄우기 (함수로 뺌)
 * 변경 전 정책: 턴을 띄우는 일(화면 찍어 두기·취소 손잡이·`watch/turn`·뒤에서 돌리기·끝 알림)이 `turn` 핸들러 안에만 있었다.
 * 변경 후 정책: 그 부분을 `start_turn` 으로 빼서 HTTP 턴과 보고함(desk)의 백그라운드 턴이 같이 쓴다. HTTP 턴은 전과 똑같이
 *   돈다. 보고함은 돌려받은 `TurnEnd`(정상 종료 여부·마지막 답)로 보고를 만들고, `on_end` 로 턴 잠금을 놓기 직전에
 *   무인 처리 표시를 되돌린다 (잠금을 놓은 뒤 되돌리면 다음 사람 턴이 무인 처리로 시작될 수 있다).
 * 변경 이유: 보고함에서 고른 제안의 논의·처리 턴도 다른 화면이 그 세션을 열면 지켜보기·찍어 둔 화면·취소·`busy_turns` 가
 *   그대로 되게 (소유자 2026-11-13).
 * 영향 범위: `POST /v1/sessions/{id}/turn` (동작 같음)과 보고함 백그라운드 턴. `on_end` 는 보고함만 쓴다.
 */
pub(crate) fn start_turn(
    st: Shared,
    live: Arc<Live>,
    mut guard: tokio::sync::OwnedMutexGuard<Runner>,
    input: String,
    images: Vec<xita_llm::Image>,
    origin: Option<String>,
    on_end: Option<Box<dyn FnOnce() + Send>>,
) -> (mpsc::UnboundedReceiver<Event>, tokio::task::JoinHandle<TurnEnd>) {
    take_snapshot(&live, &guard);
    let cancel = Cancel::default();
    *live.cancel.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cancel.clone());
    queue::persist(&live);
    let (tx, rx) = mpsc::unbounded_channel::<Event>();
    *live.stream.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((tx.clone(), origin.clone()));
    /* 턴 시작 이벤트에 서버 시작 시각 t(epoch ms) (변경, 2026-11-16)
     * 변경 전 정책: watch/turn 은 origin·input·images 만 실었다. 다시 붙은 화면(새로고침·다른 기기·재실행)은 받은 지금부터
     *   "작업 중" 경과를 세, 턴을 시작한 화면(데스크톱 등)과 표시가 어긋났다.
     * 변경 후 정책: 턴을 시작한 서버 시각 t 를 함께 보낸다. 화면은 이 시각부터 경과를 그린다(옛 데몬은 t 가 없으니 종전대로 지금부터).
     * 변경 이유: 작업 중 새로고침하면 웹과 데스크톱의 작업 중 시간이 다르게 보여 중복 요청이 의심됐다 — 요청은 중복이 없고 표시 기준 문제였다 (소유자 2026-11-16).
     * 영향 범위: watch/turn 이벤트와 live.current 에 필드 하나 추가. 요청·턴 동작은 그대로. */
    let t_ms =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let start = json!({"origin": origin, "input": input, "images": images.len(), "t": t_ms}).to_string();
    *live.current.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(start.clone());
    live.cards.clear();
    let _ = live.watch.send(("watch/turn".into(), start));
    let handle = tokio::spawn(async move {
        let events = tx.clone();
        let open = live.clone();
        let tag = origin.clone();
        let map_st = st.clone();
        let emit: xita_loop::SharedEmit = std::sync::Arc::new(move |e: AgentEvent| {
            let v = e.to_json();
            let name = v["type"].as_str().unwrap_or("event").to_string();
            relay_event(&map_st.live, &open, &events, &tag, &name, v);
        });
        // 턴 안에서 패닉해도 클라이언트가 끝을 받게 한다 (안 그러면 화면의 스피너가 멈추지 않는다)
        let res =
            futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(guard.turn(&input, images, emit, &cancel)))
                .await
                .unwrap_or_else(|p| Err(format!("xita bug: {}", xita_loop::panic_text(p.as_ref())).into()));
        let end = match &res {
            Ok(out) => TurnEnd {
                ok: out.result.reason == xita_loop::TurnEndReason::Completed,
                text: last_answer(&out.result.text, guard.session.records()),
                answers: turn_answers(&input, guard.session.records()),
            },
            Err(e) => TurnEnd { ok: false, text: e.to_string(), answers: Vec::new() },
        };
        /* handoff rekeying (새, 2026-11-20)
         * 변경 전 정책: 턴이 세션을 바꾸는 일은 없어 열린 세션 맵의 키가 그대로였다.
         * 변경 후 정책: Runner 가 handoff 했으면 같은 Live 를 새 세션 id 키로 옮긴다. 화면은 session/handoff
         *   이벤트로 sid 를 바꾸고, 이후 요청은 새 키로 같은 Live(지켜보기·홀더 포함)를 찾는다.
         * 변경 이유: 자동 handoff 뒤 화면의 다음 턴·명령이 새 세션으로 가게 (브리프 ④).
         * 영향 범위: handoff 한 턴뿐. 옛 id 는 맵에서 빠져 나중에 열면 로그에서 새로 연다. */
        if let Ok(out) = &res
            && let Some((from, to)) = &out.handoff
        {
            let mut map = st.live.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            map.remove(from);
            map.insert(to.clone(), live.clone());
            drop(map);
            take_snapshot(&live, &guard);
        }
        let (name, mut v) = match res {
            Ok(out) => {
                ("summary", serde_json::to_value(xita_harness::commands::summary(&out, &guard)).unwrap_or_default())
            }
            Err(e) => ("error", json!({"error": e.to_string()})),
        };
        let _ = tx.send(Event::default().event(name).data(v.to_string()));
        *live.cancel.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *live.current.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        live.cards.clear();
        *live.stream.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        if let Some(f) = on_end {
            f();
        }
        // 대기열: 정상 종료면 멈춤 없이 그대로, 취소·오류면 멈추고 알린다 (`queue` 모듈 주석)
        queue::on_turn_end(&live, end.ok);
        // 지켜보는 화면에는 턴 잠금을 푼 뒤에 끝을 알린다 (받자마자 다음 턴을 보내도 409 가 나지 않게)
        drop(guard);
        v["origin"] = json!(origin);
        let _ = live.watch.send((name.into(), v.to_string()));
        if end.ok {
            tokio::spawn(queue::drain(st, live));
        }
        end
    });
    (rx, handle)
}

/// 워커 모드 턴 띄우기 (`[turn] worker`, turn-cli-worker 작업 3). 별도 CLI 프로세스로 돌리고 이벤트 파일을 중계한다.
/// 셋업·마무리는 `start_turn`과 같고 실행만 워커 spawn+tail이다. 워커는 detached라 데몬 재시작에 죽지 않는다(작업 4에서 재연결).
/// 그림은 세션 폴더 파일로 워커에 넘긴다(`worker::spawn`).
pub(crate) fn start_turn_worker(
    st: Shared,
    live: Arc<Live>,
    mut guard: tokio::sync::OwnedMutexGuard<Runner>,
    input: String,
    images: Vec<xita_llm::Image>,
    origin: Option<String>,
    on_end: Option<Box<dyn FnOnce() + Send>>,
) -> (mpsc::UnboundedReceiver<Event>, tokio::task::JoinHandle<TurnEnd>) {
    take_snapshot(&live, &guard);
    let cancel = Cancel::default();
    *live.cancel.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cancel.clone());
    queue::persist(&live);
    let (tx, rx) = mpsc::unbounded_channel::<Event>();
    *live.stream.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((tx.clone(), origin.clone()));
    let t_ms =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let start = json!({"origin": origin, "input": input, "images": images.len(), "t": t_ms}).to_string();
    *live.current.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(start.clone());
    live.cards.clear();
    let _ = live.watch.send(("watch/turn".into(), start));
    let sel = guard.sel.clone();
    let session_dir = guard.session.dir().to_path_buf();
    let sid = guard.session.id.clone();
    let terminal = guard.approvals.client_env();
    let handle = tokio::spawn(async move {
        let events = tx.clone();
        let open = live.clone();
        let tag = origin.clone();
        let map_st = st.clone();
        // 워커가 handoff(세션 교체)하면 대상 id를 기억했다가 그 세션에서 다시 읽는다.
        let handoff_to: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
        let info = worker::TurnInfo { input: &input, t: t_ms, origin: &origin, images: images.len() };
        let (name, mut v, end) = match worker::spawn(&map_st.home, &session_dir, &sid, &input, &images, &sel, &terminal)
        {
            Ok(wh) => {
                *open.worker.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(wh.clone());
                worker::write_registry(&map_st.home, &sid, &wh, &info);
                let ht = handoff_to.clone();
                let res = worker::tail(&wh, 0, |name, v| {
                    if name == "session/handoff"
                        && let Some(to) = v["to"].as_str()
                    {
                        *ht.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(to.to_string());
                        // 재시작 뒤 새 id 로 연 화면도 이 워커에 붙게 (감사 D4)
                        worker::write_registry(&map_st.home, to, &wh, &info);
                    }
                    relay_event(&map_st.live, &open, &events, &tag, &name, v)
                })
                .await;
                match res {
                    Ok((name, v)) => {
                        let ok = name == "summary" && v["reason"] == "Completed";
                        // 워커가 남긴 세션 로그를 데몬 Runner에 다시 읽는다(워커 실행 전 것이라 stale).
                        // handoff 했으면 새 세션 폴더에서 읽어야 /view·새로고침이 맞다.
                        let final_sid = handoff_to
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone()
                            .unwrap_or_else(|| sid.clone());
                        let final_dir = map_st.home.join("sessions").join(&final_sid);
                        let (text, answers) = match xita_session::Session::open(&final_dir) {
                            Ok(fresh) => {
                                let t = last_answer("", fresh.records());
                                let a = turn_answers(&input, fresh.records());
                                guard.session = fresh;
                                // 워커가 턴 중 /models 로 바꾼 선택(세션 저장)을 데몬도 따라간다.
                                let _ = guard.restore_selection(None, None, None);
                                (t, a)
                            }
                            Err(_) => (String::new(), Vec::new()),
                        };
                        (name, v, TurnEnd { ok, text, answers })
                    }
                    Err(e) => {
                        ("error".into(), json!({"error": e}), TurnEnd { ok: false, text: e, answers: Vec::new() })
                    }
                }
            }
            Err(e) => ("error".into(), json!({"error": e}), TurnEnd { ok: false, text: e, answers: Vec::new() }),
        };
        let _ = tx.send(Event::default().event(name.clone()).data(v.to_string()));
        *open.cancel.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *open.current.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        open.cards.clear();
        *open.stream.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *open.worker.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        worker::clear_registry(&map_st.home, &sid);
        if let Some(to) = handoff_to.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_deref() {
            worker::clear_registry(&map_st.home, to);
        }
        if let Some(f) = on_end {
            f();
        }
        queue::on_turn_end(&open, end.ok);
        drop(guard);
        v["origin"] = json!(origin);
        let _ = open.watch.send((name, v.to_string()));
        if end.ok {
            tokio::spawn(queue::drain(map_st, open));
        }
        end
    });
    (rx, handle)
}

/* 그림 턴도 워커로 (변경, 2026-12-05)
 * 변경 전 정책: 워커 모드여도 그림이 붙은 턴은 워커가 글만 받아 데몬 안에서(in-daemon) 돌렸다. 그 턴은 데몬 재시작에 같이 끊겼고
 *   (fragile_turns), 도는 동안 `xita update`·앱이 재시작을 미뤄 옛 번들 데몬이 전체 디스크 접근을 잃었다.
 * 변경 후 정책: 워커 모드면 그림이 있어도 워커로 돌린다 (그림은 세션 폴더 파일로 넘긴다, `worker::spawn`).
 *   워커 바이너리가 없거나 워커 모드가 꺼져 있을 때만 데몬 안에서 돈다.
 * 변경 이유: 재시작을 미룰 데몬 안 턴을 없앤다 (사용자 2026-12-05 "남은 것 모두 처리").
 * 영향 범위: 그림이 붙은 데몬 턴(웹·데스크탑·cli 첨부). 모델이 받는 요청은 같다(워커도 같은 Runner::turn).
 */
/// 플래그(`[turn] worker`)에 따라 워커 또는 in-daemon 턴을 띄운다.
pub(crate) fn start_turn_auto(
    st: Shared,
    live: Arc<Live>,
    guard: tokio::sync::OwnedMutexGuard<Runner>,
    input: String,
    images: Vec<xita_llm::Image>,
    origin: Option<String>,
    on_end: Option<Box<dyn FnOnce() + Send>>,
) -> (mpsc::UnboundedReceiver<Event>, tokio::task::JoinHandle<TurnEnd>) {
    let worker_mode = xita_harness::config::load(&layers(&st.home)).map(|c| c.turn.worker).unwrap_or(false);
    if worker_mode && worker::available() {
        start_turn_worker(st, live, guard, input, images, origin, on_end)
    } else {
        start_turn(st, live, guard, input, images, origin, on_end)
    }
}

/// 데몬 재시작 복구 (turn-cli-worker 작업 4): 레지스트리의 생존 워커에 다시 붙는다.
/// 워커는 detached라 데몬이 죽어도 살아있다. 다시 뜬 데몬이 이벤트 파일을 tail해 지켜보기로 중계하고,
/// 턴 잠금을 잡아 busy·409·취소를 현행과 같이 유지한다. 원래 요청자 스트림은 없으므로 지켜보기 broadcast로만 보낸다.
/*
 * 세션을 여는 순간 그 세션의 워커에 붙는다 (변경, 2026-12-04)
 * 변경 전 정책: 데몬이 뜰 때 한 번만 레지스트리의 생존 워커에 붙었다. 그 뒤 화면의 close 등으로 그 세션이 열린 목록에서
 *   빠지면(복구한 세션은 연 화면 수가 0 이라 첫 close 에 바로 빠진다) 워커는 계속 도는데, 다시 연 세션은 워커를 몰라
 *   busy=false 로 보이고 새 턴이 409 를 받았다. 워커가 끝난 뒤에는 그 답이 대화에 보이지 않았다(열 때 읽은 옛 대화로 굳음).
 * 변경 후 정책: 세션을 여는 모든 길(`AppState::open` — HTTP 열기·보기·지켜보기·턴·명령, 보고함 처리)이 열 때마다 그 세션의
 *   생존 워커를 보고, 그 pid 를 손잡이로 가진 열린 세션이 없으면 그 자리에서 붙는다(`attach_worker`). 데몬이 뜰 때는 레지스트리의
 *   세션을 한 번씩 열어 같은 길로 붙는다. pid 로 보는 것은 handoff 로 열린 세션의 키가 바뀌어도 같은 워커에 두 번 붙지 않게 하려는 것이다.
 * 변경 이유: 데몬 재시작 뒤 다른 세션에서 409 "a turn is already running" (사용자 2026-12-04). 길마다 따로 막지 않고 한 곳에서 지킨다.
 * 영향 범위: 워커 턴이 도는 세션을 열 때. 워커 레지스트리가 비면 폴더 하나 읽는 것 말고 하는 일이 없다.
 */
fn spawn_recovery(st: Shared) {
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        for e in worker::live_registrations(&st.home) {
            let _ = st.live(Some(&e.sid), &Choice::default(), true);
        }
        // 세션 폴더에 대기열이 남은 세션도 연다 — 열면(`AppState::open`) 멈춰 있지 않은 대기열을 이어서 돈다 (`queue` 모듈 주석)
        if let Ok(dirs) = std::fs::read_dir(st.home.join("sessions")) {
            for dir in dirs.flatten() {
                if dir.path().join("queue.json").is_file()
                    && let Some(sid) = dir.file_name().to_str()
                {
                    let _ = st.live(Some(sid), &Choice::default(), true);
                }
            }
        }
    });
}

/// 이 워커(pid)를 손잡이로 가진 열린 세션이 있나
fn worker_adopted(map: &LiveMap, pid: u32) -> bool {
    map.lock().unwrap_or_else(std::sync::PoisonError::into_inner).values().any(|l| {
        l.worker.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().is_some_and(|h| h.pid == pid)
    })
}

/// 이 세션의 생존 워커에 아무 열린 세션도 붙어 있지 않으면 `live` 로 붙는다 (`AppState::open` 이 부른다)
fn adopt_session_worker(st: &Shared, sid: &str, live: &Arc<Live>) {
    // 런타임 밖(동기 테스트)에서는 붙을 수 없다 — 붙는 작업은 tail 을 띄운다
    if tokio::runtime::Handle::try_current().is_err() || !worker::registry_path(&st.home, sid).is_file() {
        return;
    }
    for e in worker::live_registrations(&st.home) {
        if e.sid == sid && !worker_adopted(&st.live, e.handle.pid) {
            attach_worker(st.clone(), sid.to_string(), live.clone(), e);
        }
    }
}

/* 잠금이 잠깐 잡혀 있어도 붙는다 (변경, 2026-12-10)
 * 변경 전 정책: Runner 잠금을 바로 얻지 못하면(try_lock 실패) 아무 흔적 없이 붙기를 포기했다. 세션 조회·보기·모델 목록 갱신처럼
 *   잠금을 잠깐 쥐는 요청과 겹치면, 워커는 계속 도는데 이 세션은 도는 턴이 없는 것으로 보였다(지켜보기 머리 없음).
 * 변경 후 정책: 데몬 안에서 도는 턴이 쥐고 있으면 전처럼 붙지 않는다. 그 밖이면 30초까지 잠금을 기다렸다가, 그 사이 다른 길이
 *   이미 붙지 않았고 워커가 살아 있으면 붙는다. 붙음·미룸·포기를 데몬 로그에 시각과 함께 남긴다.
 * 변경 이유: 업데이트(데몬 재시작) 때마다 xita cli 가 '재시작되는 사이 이 턴이 끝났거나 멈췄다' 로 손을 놓음 (사용자 2026-12-10).
 * 영향 범위: 데몬 재시작 뒤·세션 열기 때 살아 있는 워커에 붙는 경로. 잠금이 비어 있으면 전과 같다.
 */
/// 살아 있는 워커의 턴에 붙는다: 턴 잠금·스냅샷·busy·카드 다시 보내기, 이벤트 파일 tail, 끝나면 워커가 남긴 로그 다시 읽기.
/// 데몬 안 턴이 잠금을 쥐고 있으면 붙지 않는다.
fn attach_worker(st: Shared, sid: String, live: Arc<Live>, e: worker::RegistryEntry) {
    let guard = match live.runner.clone().try_lock_owned() {
        Ok(g) => g,
        Err(_) => {
            let in_daemon_turn = live.cancel.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some()
                && live.worker.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_none();
            if in_daemon_turn {
                worker::log(&format!("worker attach skipped (in-daemon turn): session {sid} pid {}", e.handle.pid));
                return;
            }
            worker::log(&format!("worker attach deferred (runner busy): session {sid} pid {}", e.handle.pid));
            tokio::spawn(async move {
                let Ok(g) =
                    tokio::time::timeout(std::time::Duration::from_secs(30), live.runner.clone().lock_owned()).await
                else {
                    worker::log(&format!("worker attach gave up after 30s: session {sid} pid {}", e.handle.pid));
                    return;
                };
                let pid = e.handle.pid;
                let already = live.worker.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some()
                    || worker_adopted(&st.live, pid);
                let running = worker::live_registrations(&st.home).iter().any(|r| r.handle.pid == pid);
                if already || !running {
                    return;
                }
                attach_with(st, sid, live, e, g);
            });
            return;
        }
    };
    attach_with(st, sid, live, e, guard);
}

/// [`attach_worker`] 의 본문: Runner 잠금을 쥔 채로 붙는다
fn attach_with(
    st: Shared,
    sid: String,
    live: Arc<Live>,
    e: worker::RegistryEntry,
    mut guard: tokio::sync::OwnedMutexGuard<Runner>,
) {
    let home = st.home.clone();
    let map = st.live.clone();
    worker::log(&format!("worker attached: session {sid} pid {}", e.handle.pid));
    {
        {
            /*
             * 변경 전 정책: 재시작 복구는 턴 잠금만 잡고 화면(snapshot)을 찍지 않았다. 워커 턴이 도는 동안 /view·열기는
             *   읽을 스냅샷이 없어 턴 잠금을 기다렸고, 화면은 빈 채로 멈춰 busy를 몰라 새 턴을 보내 409를 받았다.
             * 변경 후 정책: start_turn_worker처럼 복구 시점의 화면을 스냅샷으로 찍는다. /view·열기는 바로 응답하고,
             *   화면은 /events의 watch/turn으로 busy를 알아 계속 도는 턴을 잇는다. 턴이 끝나면(워커 사망 포함)
             *   워커가 남긴 로그를 다시 읽는다.
             * 변경 이유: 업데이트(데몬 재시작) 뒤 대화가 끊긴 것처럼 보이고 리로드해도 안 열림 (사용자 2026-12-04).
             * 영향 범위: 데몬 재시작 뒤 생존 워커에 재연결하는 경로만. 정상 턴·워커 없는 경로는 무영향.
             */
            take_snapshot(&live, &guard);
            let cancel = Cancel::default();
            *live.cancel.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cancel.clone());
            queue::persist(&live);
            /* 복구는 앞부분을 다시 방송하지 않는다 (변경, 2026-12-05)
             * 변경 전 정책: tail 이 이벤트 파일을 처음부터 읽어 지난 이벤트 전부를 지켜보기로 다시 보냈다(중복·lagged).
             *   이미 답한 카드도 도구 결과가 없으면 다시 열렸고, origin 은 null·그림 0 이었다.
             * 변경 후 정책: 앞부분은 prescan 으로 읽어 handoff 별칭·열린 카드만 되살린다(답한 카드 제외). 그 뒤 watch/turn 과
             *   열린 카드(replay)를 지켜보는 화면에 보내고, tail 은 prescan 이 읽은 뒤부터 중계한다. origin·그림 수는 레지스트리 값.
             * 변경 이유: 사용자 2026-12-05 근본 점검 (감사 D1·D2·D3).
             * 영향 범위: 데몬 재시작 뒤 생존 워커에 붙는 경로. 화면은 붙을 때 저장된 대화 + 열린 카드 + 그 뒤 출력을 받는다. */
            let origin = e.origin.clone();
            let answered = worker::answered_ids(&e.handle);
            let (past, skip) = worker::prescan(&e.handle);
            live.cards.clear();
            let mut handoff_seen: Option<String> = None;
            for (name, mut v) in past {
                rekey_handoff(&map, &live, &name, &v);
                if name == "session/handoff"
                    && let Some(to) = v["to"].as_str()
                {
                    handoff_seen = Some(to.to_string());
                }
                if v["id"].as_str().is_some_and(|id| answered.contains(id)) && name != "tool/result" {
                    continue;
                }
                v["origin"] = json!(origin);
                live.cards.note(&name, &v);
            }
            let start = json!({"origin": origin, "input": e.input, "images": e.images, "t": e.t}).to_string();
            *live.current.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(start.clone());
            let _ = live.watch.send(("watch/turn".into(), start));
            for card in live.cards.replay() {
                let _ = live.watch.send(card);
            }
            *live.worker.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(e.handle.clone());
            let (tx, _rx) = mpsc::unbounded_channel::<Event>();
            let open = live.clone();
            let map_st = map;
            let st_for_drain = st.clone();
            let handle = e.handle.clone();
            // 워커가 handoff(세션 교체)하면 대상 id를 기억했다가 그 세션에서 다시 읽는다 (start_turn_worker와 같다).
            let handoff_to: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(handoff_seen));
            tokio::spawn(async move {
                let ht = handoff_to.clone();
                let res = worker::tail(&handle, skip, |name, v| {
                    if name == "session/handoff"
                        && let Some(to) = v["to"].as_str()
                    {
                        *ht.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(to.to_string());
                    }
                    relay_event(&map_st, &open, &tx, &origin, &name, v)
                })
                .await;
                // 워커가 남긴 세션 로그를 데몬 Runner에 다시 읽는다(복구 시점 것이라 stale). /view·새로고침이 맞게.
                // 정상 종료든 사망(강제 종료·크래시)이든 읽는다 — 사망 뒤 화면이 복구 시점에 멈추지 않게.
                let final_sid = handoff_to
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
                    .unwrap_or_else(|| sid.clone());
                let final_dir = home.join("sessions").join(&final_sid);
                if let Ok(fresh) = xita_session::Session::open(&final_dir) {
                    guard.session = fresh;
                    // 워커가 턴 중 바꾼 선택(세션 저장)을 데몬도 따라간다.
                    let _ = guard.restore_selection(None, None, None);
                }
                let (name, v) = match res {
                    Ok((n, v)) => (n, v),
                    Err(er) => ("error".into(), json!({"error": er})),
                };
                *open.cancel.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                *open.current.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                open.cards.clear();
                *open.worker.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                // handoff 로 두 id 에 적힌 레지스트리도 같이 (같은 워커 pid 전부)
                worker::clear_registry(&home, &sid);
                worker::clear_registry_pid(&home, handle.pid);
                let ok = name == "summary" && v["reason"] == "Completed";
                queue::on_turn_end(&open, ok);
                drop(guard);
                let mut v = v;
                v["origin"] = json!(origin);
                let _ = open.watch.send((name, v.to_string()));
                if ok {
                    tokio::spawn(queue::drain(st_for_drain.clone(), open.clone()));
                }
            });
        }
    }
}

/// 세션 턴 이벤트 지켜보기 (SSE). 턴이 도는 중에 붙으면 `watch/turn` 를 먼저 다시 보내고, 답을 기다리는 질문·승인
/// 카드를 `replay: true` 로 이어 보낸다 ([`OpenCards`]).
/// 늦어서 이벤트를 놓치면 `watch/lagged` 를 보낸다 (화면은 턴이 끝난 뒤 `/view` 로 다시 읽는다).
async fn watch_events(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<Sse<impl futures::Stream<Item = Result<Event, Infallible>>>> {
    // 데몬이 다시 떠 세션이 닫혀 있어도 턴처럼 다시 연다 (화면이 다시 붙게)
    let (_, l) = st.live(Some(&id), &Choice::default(), addr.ip().is_loopback())?;
    let rx = l.watch.subscribe();
    let first = l.current.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    let replay = if first.is_some() { l.cards.replay() } else { vec![] };
    // 처음 붙은 화면에는 늘 대기열 상태를 보낸다 (`queue`) — 비어 있어도 보내야 떠나기 전 카드를 기억한 화면이 비운다
    let queued = Some(queue::snapshot(&l).to_string());
    let head = futures::stream::iter(
        first
            .map(|d| ("watch/turn".to_string(), d))
            .into_iter()
            .chain(queued.map(|d| ("queue".to_string(), d)))
            .chain(replay)
            .map(|(name, data)| Ok(Event::default().event(name).data(data))),
    );
    let rest = futures::stream::unfold(rx, |mut rx| async move {
        match rx.recv().await {
            Ok((name, data)) => Some((Ok(Event::default().event(name).data(data)), rx)),
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                Some((Ok(Event::default().event("watch/lagged").data("{}")), rx))
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => None,
        }
    });
    Ok(Sse::new(futures::StreamExt::chain(head, rest)).keep_alive(KeepAlive::default()))
}

async fn cancel(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<Json<Value>> {
    let live = st.find(&id, addr.ip().is_loopback());
    let Some(l) = live else { return Ok(Json(json!({"cancelled": false}))) };
    /*
     * 취소 손잡이는 워커를 기다리기 전에 잡는다 (변경, 2026-12-05)
     * 변경 전 정책: 워커가 죽을 때까지 기다린 뒤 취소 손잡이를 읽었다. 그 사이 tail 이 턴 끝을 보고 손잡이를 지워,
     *   실제로 멈췄는데도 `cancelled: false` 를 돌려줬다.
     * 변경 후 정책: 기다리기 전에 손잡이와 워커를 잡아 두고, 둘 중 하나라도 있었으면 취소한 것이다.
     * 변경 이유: 재시작 매트릭스 4번이 잡은 거짓 응답 (2026-12-05).
     * 영향 범위: POST cancel 의 응답 값. 멈추는 동작은 같다.
     */
    let token = l.cancel.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    let wh = worker::handle(&l);
    l.approvals.deny_all();
    if let Some(wh) = &wh {
        worker::cancel(wh).await;
    }
    if let Some(c) = &token {
        c.cancel();
    }
    Ok(Json(json!({"cancelled": token.is_some() || wh.is_some()})))
}

/*
 * 변경 전 정책: 데몬은 연 세션을 닫지 않았다. 세션이 띄운 백그라운드 job 은 데몬이 끝날 때까지 남았다.
 * 변경 후 정책: 화면(TUI)이 끝날 때 close 를 보내면 그 세션의 job 을 끝내고 열린 세션 목록에서 뺀다
 *   (로그는 그대로라 다시 열 수 있다). 턴이 도는 중이면 먼저 멈춘다.
 *   2026-11-02: 같은 세션을 `POST /v1/sessions` 로 연 화면이 여럿이면(xita cli 와 xita 데스크탑이 같은 폴더의 최근 대화를 이어 엶)
 *   마지막 화면의 close 에서만 거둔다. 앞선 close 는 `closed: false, holders: 남은 수` 만 돌려준다.
 * 변경 이유: 백그라운드 job 을 올바르게 거두기 (사용자 요청). xita 데스크탑도 close 를 보내게 되면서,
 *   한 화면이 닫을 때 다른 화면의 턴·job 까지 끊기지 않게.
 * 영향 범위: close 를 보낸 세션. 한 화면만 연 세션은 전과 같다. 연 기록이 없는 세션(데몬 재시작 뒤 다른 요청으로 다시 열림)은 바로 거둔다.
 */
async fn close(State(st): State<Shared>, UrlPath(id): UrlPath<String>) -> ApiResult<Json<Value>> {
    let l = {
        let mut map = st.live.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(l) = map.get(&id).cloned() else {
            return Ok(Json(json!({"closed": false})));
        };
        let left = l
            .holders
            .fetch_update(std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst, |n| {
                Some(n.saturating_sub(1))
            })
            .unwrap_or(0)
            .saturating_sub(1);
        if left > 0 {
            return Ok(Json(json!({"closed": false, "holders": left})));
        }
        /*
         * 워커 턴은 화면을 닫아도 잊지 않는다 (새, 2026-12-04)
         * 변경 전 정책: 마지막 화면이 닫으면 도는 턴이 워커여도 열린 목록에서 빼고, 턴 잠금을 10초까지 기다렸다. 워커는 멈추지 않아
         *   다시 연 세션이 워커를 몰라 busy=false·409 가 났다.
         * 변경 후 정책: 워커 턴이 돌면 목록에 그대로 두고 바로 돌려준다(`running: true`). 턴은 명시적인 취소로만 멈춘다.
         *   데몬 안 턴은 전처럼 멈추고 거둔다.
         * 변경 이유: 화면(TUI /reload·종료, 앱 창 닫기)이 도는 턴을 버리지 않게 (사용자 2026-12-04 409).
         * 영향 범위: 워커 턴이 도는 세션의 close. 끝난 뒤 다음 close 는 전처럼 거둔다.
         */
        if worker::handle(&l).is_some() {
            return Ok(Json(json!({"closed": false, "running": true})));
        }
        map.remove(&id);
        l
    };
    l.approvals.deny_all();
    if let Some(c) = l.cancel.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone() {
        c.cancel();
    }
    // 턴이 정리되며 Runner 를 놓을 때까지 잠깐 기다린다
    let r = tokio::time::timeout(std::time::Duration::from_secs(10), l.runner.lock()).await;
    if let Ok(r) = r {
        r.bench.jobs.kill_all();
        r.bench.tasks.kill_all();
    }
    Ok(Json(json!({"closed": true})))
}

/// 첨부 한 개 상한 (base64 로 오면 4/3 배라 요청 상한은 두 배로 둔다)
const ATTACH_MAX: usize = 20 * 1024 * 1024;

#[derive(Deserialize)]
struct AttachReq {
    name: String,
    /// base64
    data: String,
}

/// 파일 이름에서 경로·숨김·제어 문자를 뺀다 (비면 None)
fn attach_name(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String =
        base.chars().filter(|c| !c.is_control()).collect::<String>().trim().trim_start_matches('.').to_string();
    (!clean.is_empty() && clean.len() <= 200).then_some(clean)
}

/*
 * 첨부 파일 (새)
 * 변경 전 정책: xita 웹 채팅은 그림(PNG·JPEG·GIF·WebP)만 붙여 모델에 바로 보냈다. 다른 파일은 붙일 수 없었다.
 * 변경 후 정책: 그림이 아닌 파일은 여기로 올리면 세션 작업 폴더의 `.xita/attachments/` 에 저장하고(같은 이름이면 번호를 붙임,
 *   폴더에 `*` 한 줄 .gitignore 를 둬 커밋되지 않게) 작업 폴더 기준 경로를 돌려준다. 화면은 그 경로를 메시지에 적어
 *   에이전트가 파일 도구로 읽게 한다. 한 파일 20MB 까지.
 * 변경 이유: 소유자 요청 (2026-11-03) — 채팅 입력부 '그림' 을 첨부로 바꾸고 파일도 붙이게.
 * 영향 범위: 세션 작업 폴더 아래 `.xita/attachments/` 만 쓴다. 다른 경로·이름 조작은 거절한다.
 */
async fn attach(
    State(st): State<Shared>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<AttachReq>,
) -> ApiResult<Json<Value>> {
    use base64::Engine as _;
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(err(StatusCode::BAD_REQUEST, "bad session id"));
    }
    let Some(name) = attach_name(&body.name) else { return Err(err(StatusCode::BAD_REQUEST, "bad file name")) };
    let cwd = std::fs::read_to_string(st.home.join("sessions").join(&id).join("cwd"))
        .map(|s| PathBuf::from(s.trim()))
        .map_err(|_| err(StatusCode::NOT_FOUND, format!("session not found: {id}")))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(body.data.trim())
        .map_err(|e| err(StatusCode::BAD_REQUEST, format!("bad data: {e}")))?;
    if bytes.len() > ATTACH_MAX {
        return Err(err(StatusCode::PAYLOAD_TOO_LARGE, "파일은 20MB 까지 붙일 수 있습니다"));
    }
    let dir = cwd.join(".xita").join("attachments");
    std::fs::create_dir_all(&dir).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        let _ = std::fs::write(&ignore, "*\n");
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.clone(), String::new()),
    };
    let mut file = name.clone();
    let mut n = 2;
    while dir.join(&file).exists() {
        file = format!("{stem}-{n}{ext}");
        n += 1;
    }
    std::fs::write(dir.join(&file), &bytes).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({"ok": true, "name": file, "path": format!(".xita/attachments/{file}"), "size": bytes.len()})))
}

#[derive(Deserialize)]
struct SteerReq {
    text: String,
}

/// 도는 중인 턴에 사용자 말을 끼워 넣는다. 다음 모델 요청 전에 들어가면 SSE 로 `steered` 가 온다.
/// 턴이 끝나 버렸으면 버려지므로, 보낸 쪽은 `steered` 를 못 받은 말을 다음 턴으로 보낸다.
async fn steer(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<SteerReq>,
) -> ApiResult<Json<Value>> {
    if body.text.trim().is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "text is empty"));
    }
    let live = st.find(&id, addr.ip().is_loopback());
    let Some(l) = live else { return Err(err(StatusCode::NOT_FOUND, format!("session not open: {id}"))) };
    /* steer 가 닿았는지 알린다 (변경, 2026-12-05)
     * 변경 전 정책: 워커 소켓에 못 보내도(워커가 막 끝났거나 아직 소켓을 열기 전) 늘 queued:true 였다. 말이 조용히 사라졌다.
     * 변경 후 정책: 워커 턴이면 소켓에 보낸 결과를 queued 로 돌려준다. 화면은 false 면 그 말을 다음 턴으로 보낸다.
     * 변경 이유: 사용자 2026-12-05 근본 점검 (감사 D8).
     * 영향 범위: POST steer 응답 값. 데몬 안 턴은 그대로 true. */
    let queued = if let Some(wh) = worker::handle(&l) {
        wh.send_control(json!({"type": "steer", "text": body.text})).await
    } else {
        l.steer.push(body.text);
        true
    };
    Ok(Json(json!({"queued": queued})))
}

#[derive(Deserialize)]
struct ApproveReq {
    /// `approval/request` 이벤트의 id (도구 호출 id)
    id: String,
    decision: xita_harness::permissions::Decision,
    /// 거절 메모: 어떻게 다르게 하라는 소유자의 말 (deny 일 때만 쓰고 다른 결정이면 무시한다). 없어도 된다
    #[serde(default)]
    note: Option<String>,
}

/*
 * 변경 전 정책: 데몬 턴의 도구는 묻지 않고 실행했다.
 * 변경 후 정책: ask 모드에서 턴이 `approval/request` 이벤트를 보내고 기다리면, 화면이 여기로 allow·always·deny 를 보낸다.
 * 변경 이유: TUI(데몬 경유)·xita 데스크탑에서도 실행 전 확인을 받게 (사용자 요청).
 * 영향 범위: ask 모드 세션의 도구 실행. 기다리는 요청이 없으면 `answered: false`.
 */
/* 거절 메모 받기
 * 변경 전 정책: 본문은 `{id, decision}` 뿐이라 거절할 때 어떻게 다르게 하라는 말을 함께 보낼 수 없었다.
 * 변경 후 정책: 선택 필드 `note` 를 받는다. decision 이 deny 이고 메모가 비어 있지 않으면 모델이 받는 도구 결과에
 *   "Owner's instruction: <note>" 로 실린다 (`Approvals::answer_with_note`). 다른 결정의 note 는 무시한다. note 가 없으면 전과 같다.
 * 변경 이유: 승인 창의 '아니요, 다르게 하라고 말하기' (소유자 2026-11-13).
 * 영향 범위: `POST /v1/sessions/{id}/approve` 본문. 응답(`answered`)과 옛 화면(note 없음)은 그대로.
 */
async fn approve(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<ApproveReq>,
) -> ApiResult<Json<Value>> {
    let live = st.find(&id, addr.ip().is_loopback());
    let Some(l) = live else { return Err(err(StatusCode::NOT_FOUND, format!("session not open: {id}"))) };
    let answered = if let Some(wh) = worker::handle(&l) {
        let ok = wh
            .send_control(json!({"type": "approve", "id": body.id, "decision": body.decision, "note": body.note}))
            .await;
        if ok {
            l.close_card(&body.id, "approval/request", "approval");
        }
        ok
    } else {
        let a = l.approvals.answer_with_note(&body.id, body.decision, body.note.as_deref());
        if a {
            l.close_card(&body.id, "approval/request", "approval");
        }
        a
    };
    Ok(Json(json!({"answered": answered})))
}

#[derive(Deserialize)]
struct AnswerReq {
    /// 질문한 `ask_user` 도구 호출 id (`tool/call` 이벤트의 id)
    id: String,
    /// 질문마다 하나 (질문 순서대로): 고른 선택지 label 들과 직접 쓴 말
    #[serde(default)]
    answers: Vec<xita_harness::questions::Answer>,
    /// 답하지 않고 닫는다 (answers 는 무시)
    #[serde(default)]
    dismiss: bool,
}

/*
 * 질문 답 (새, 2026-11-14)
 * 변경 전 정책: 에이전트가 소유자에게 물을 도구가 없어 답을 받을 곳도 없었다.
 * 변경 후 정책: 턴이 `ask_user` 를 부르면 화면이 `tool/call` 로 질문 카드를 띄우고 여기로 답(`answers`) 또는 닫기(`dismiss`)를 보낸다.
 *   도구가 기다리기 전에 온 답도 받아 둔다. 이미 끝난 질문이면 `answered: false`.
 * 변경 이유: 대화형 객관식 질문 도구 지원 (2026-11-14).
 * 영향 범위: `POST /v1/sessions/{id}/answer` 하나 추가. 다른 API 는 그대로.
 */
async fn answer(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<AnswerReq>,
) -> ApiResult<Json<Value>> {
    let live = st.find(&id, addr.ip().is_loopback());
    let Some(l) = live else { return Err(err(StatusCode::NOT_FOUND, format!("session not open: {id}"))) };
    let answered = if let Some(wh) = worker::handle(&l) {
        let ok = wh
            .send_control(json!({"type": "answer", "id": body.id, "answers": body.answers, "dismiss": body.dismiss}))
            .await;
        if ok {
            l.close_card(&body.id, "tool/call", "question");
        }
        ok
    } else {
        let reply = if body.dismiss {
            xita_harness::questions::Reply::Dismissed
        } else {
            xita_harness::questions::Reply::Answers(body.answers)
        };
        let a = l.approvals.questions.answer(&body.id, reply);
        if a {
            l.close_card(&body.id, "tool/call", "question");
        }
        a
    };
    Ok(Json(json!({"answered": answered})))
}

async fn projects(State(st): State<Shared>) -> ApiResult<Json<Value>> {
    let docs = st.ws.list("product").map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let rows: Vec<Value> = docs
        .iter()
        .filter(|d| d.meta.get("archived").and_then(|v| v.as_bool()) != Some(true))
        .map(|d| {
            json!({
                "id": d.id(),
                "name": d.get_str("name"),
                "status": d.get_str("status"),
                "production_status": d.get_str("production_status"),
                "monetization": d.get_str("monetization"),
                "summary": d.get_str("summary"),
                "updated_at": d.get_str("updated_at"),
            })
        })
        .collect();
    Ok(Json(json!({"projects": rows})))
}

async fn project_work(State(st): State<Shared>, UrlPath(id): UrlPath<String>) -> ApiResult<Json<Value>> {
    xita_domain::work::board(&st.ws, &id).map(Json).map_err(|e| err(StatusCode::NOT_FOUND, e))
}

#[derive(Deserialize)]
struct EventsQuery {
    limit: Option<usize>,
    product: Option<String>,
}

async fn events(State(st): State<Shared>, Query(q): Query<EventsQuery>) -> Json<Value> {
    let text = std::fs::read_to_string(st.ws.meta_dir().join("events.jsonl")).unwrap_or_default();
    let limit = q.limit.unwrap_or(50).min(500);
    let rows: Vec<Value> = text
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| q.product.as_deref().is_none_or(|p| v["product"] == p))
        .take(limit)
        .collect();
    Json(json!({"events": rows}))
}

#[derive(Deserialize, Default)]
struct UndoReq {
    op_id: Option<String>,
}

async fn undo(State(st): State<Shared>, body: Option<Json<UndoReq>>) -> ApiResult<Json<Value>> {
    let op_id = body.and_then(|b| b.0.op_id);
    st.ws
        .undo(op_id.as_deref())
        .map(|op| Json(json!({"undone": op.summary, "op_id": op.op_id})))
        .map_err(|e| err(StatusCode::BAD_REQUEST, e))
}

/// `$XITA_HOME/daemon.token` (0600). 없으면 새로 만든다.
fn ensure_token(home: &Path) -> std::io::Result<String> {
    let path = home.join("daemon.token");
    if let Ok(t) = std::fs::read_to_string(&path)
        && !t.trim().is_empty()
    {
        return Ok(t.trim().to_string());
    }
    std::fs::create_dir_all(home)?;
    let mut bytes = [0u8; 32];
    use std::io::Read;
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    std::fs::write(&path, &token)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(token)
}

/*
 * 변경 전 정책: plist 에 XITA_HOME 만 넣고 API 키는 EnvironmentVariables 에 직접 넣으라고 안내했다.
 * 변경 후 정책: 키는 넣지 않는다(`$XITA_HOME/auth.toml` 에서 읽음). 대신 지금 셸의 PATH 를 넣고, 다시 띄우는 간격을 10초로 둔다.
 * 변경 이유: plist 의 키는 평문이고, launchd 기본 PATH 에는 opencode·claude·python3(훅) 경로가 없어 provider·훅이 깨진다.
 * 영향 범위: `xitad plist` 출력과 scripts/install-macos.sh 가 설치하는 LaunchAgent.
 */
const LABEL: &str = "app.xita.xitad";

fn report(r: Result<Vec<String>, String>) -> i32 {
    match r {
        Ok(lines) => {
            for l in lines {
                println!("{l}");
            }
            0
        }
        Err(e) => {
            eprintln!("xitad: {e}");
            1
        }
    }
}

fn launchctl(args: &[&str]) -> Result<(), String> {
    let out = std::process::Command::new("launchctl").args(args).output().map_err(|e| e.to_string())?;
    if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).trim().to_string()) }
}

/// (gui 도메인, plist 경로)
fn agent() -> Result<(String, PathBuf), String> {
    let out = std::process::Command::new("id").arg("-u").output().map_err(|e| e.to_string())?;
    let uid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
    Ok((format!("gui/{uid}"), PathBuf::from(home).join("Library/LaunchAgents").join(format!("{LABEL}.plist"))))
}

/// 떠 있으면 내리고 다 내려갈 때까지 기다린다 (bootout 은 기다리지 않고 돌아와 바로 bootstrap 하면 error 5)
fn unload(domain: &str, plist: &Path) {
    let target = format!("{domain}/{LABEL}");
    if launchctl(&["print", &target]).is_err() {
        return;
    }
    if launchctl(&["bootout", &target]).is_err() {
        let _ = launchctl(&["bootout", domain, &plist.display().to_string()]);
    }
    for _ in 0..20 {
        if launchctl(&["print", &target]).is_err() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/*
 * 앱 번들이 등록한 데몬 (새, 2026-11-26)
 * 변경 전 정책: Xita.app 이 `xitad install` 을 부르면 ~/Library/LaunchAgents/app.xita.xitad.plist 를 써서 launchctl 로 등록했다.
 *   그러면 macOS 권한(전체 디스크 접근 등)의 주체가 데몬(app.xita.xitad) 이라 앱·데몬·CLI 를 따로 허용해야 했다.
 * 변경 후 정책: 앱은 번들 안 plist(Contents/Library/LaunchAgents)로 SMAppService 에 등록한다 — 권한의 주체가 Xita 앱 하나다.
 *   그 plist 는 정적 파일이라 사용자 값(로그 셸 PATH·로그 파일 경로)을 못 넣는다. 대신 XITA_BUNDLED_AGENT=1 을 주고,
 *   데몬이 시작할 때 그 값을 스스로 정한다 (`bundled_agent_setup`).
 * 변경 이유: 소유자 결정 (2026-11-26) — "Xita 하나만 권한 켜면 앱·데몬이 다 되게".
 * 영향 범위: 번들 plist 로 띄워진 xitad 의 시작 (PATH 와 stdout·stderr 가 가는 곳). CLI 로 등록한 데몬은 그대로.
 */
const BUNDLED_AGENT_FLAG: &str = "XITA_BUNDLED_AGENT";

/// 시작할 때 한 번: 번들 plist 로 띄워졌으면 로그인 셸 PATH 로 바꾸고 stdout·stderr 을 로그 파일로 돌린다
fn bundled_agent_setup(home: &Path) {
    if std::env::var_os(BUNDLED_AGENT_FLAG).is_none() {
        return;
    }
    apply_login_path(login_path, |p| {
        // SAFETY: serve 가 시작되기 전에 한 번만 부른다. 이때 다른 스레드(런타임 대기 스레드)는 환경 변수를 읽지 않는다
        unsafe { std::env::set_var("PATH", p) };
    });
    redirect_stdio(home);
}

/*
 * 데몬 시작 시 공용 CLI 경로 보강 (새, 2026-12-14 / HOME 폴백 보강, 2026-12-17)
 * 변경 전 정책: XITA_BUNDLED_AGENT=1 일 때만 login_path() 로 PATH 를 덮어썼고,
 *   login_path() 가 5초 타임아웃으로 실패하거나 번들 외 경로로 뜬 데몬은 좁은 기본 PATH 를 그대로 썼다.
 *   또한 HOME 환경변수가 비어 있거나 누락되면 ~/.local/bin 을 붙이지 못했다.
 * 변경 후 정책: 데몬이 serve 를 시작하기 전에 현재 PATH 뒤에 ~/.local/bin·/opt/homebrew/bin·/usr/local/bin 중
 *   빠진 경로를 항상 덧붙인다(기존 PATH 우선순위는 유지). HOME 이 없거나 비어 있으면 unix passwd 항목에서 홈을 조회한다.
 * 변경 이유: agy·claude·aside 등 공식 설치 경로(~/.local/bin)가 데몬 기본 PATH 에 없어
 *   `cannot run `agy`: No such file or directory` 오류가 발생했다.
 * 영향 범위: xitad 와 그 자식 프로세스(turn-worker·CLI provider·도구 실행)의 기본 PATH.
 */
fn user_home_dir() -> Option<PathBuf> {
    if let Some(h) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(h));
    }
    #[cfg(unix)]
    {
        use std::ffi::CStr;
        use std::os::unix::ffi::OsStrExt;
        // SAFETY: getuid 는 항상 안전하고, getpwuid 반환 포인터는 즉시 복사해 쓰며 serve 시작 전 단일 시점에 호출한다.
        let pw = unsafe { libc::getpwuid(libc::getuid()) };
        if !pw.is_null() {
            let dir = unsafe { (*pw).pw_dir };
            if !dir.is_null() {
                let bytes = unsafe { CStr::from_ptr(dir) }.to_bytes();
                if !bytes.is_empty() {
                    return Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)));
                }
            }
        }
    }
    None
}

fn ensure_common_path() {
    let current = std::env::var_os("PATH");
    let home = user_home_dir();
    let next = xita_llm::augment_path(current.as_deref(), home.as_deref());
    if current.as_deref() != Some(next.as_os_str()) {
        // SAFETY: serve 가 시작되기 전에 한 번만 부른다 (bundled_agent_setup 과 같은 시점).
        unsafe { std::env::set_var("PATH", next) };
    }
}

/// `login_path()` 로 얻은 PATH 를 `set_var` 로 적용한다 (얻지 못하면 그대로). 바꿨으면 true
fn apply_login_path(login_path: impl FnOnce() -> Option<String>, set_var: impl FnOnce(String)) -> bool {
    match login_path() {
        Some(p) => {
            set_var(p);
            true
        }
        None => false,
    }
}

/// stdout(1)·stderr(2) 을 `$home/logs/xitad.{out,err}.log` 에 덧붙인다 — 번들 plist 는 StandardOutPath 에 쓸 사용자 경로가 없다.
/// 실패하면 조용히 건너뛴다 (launchd 처럼 /dev/null 로 간다)
fn redirect_stdio(home: &Path) -> bool {
    let logs = home.join("logs");
    let mut ok = true;
    for (fd, name) in [(1, "xitad.out.log"), (2, "xitad.err.log")] {
        let moved = open_log(&logs, name).and_then(|f| {
            use std::os::fd::AsRawFd;
            // SAFETY: dup2 는 이 프로세스의 fd 표만 바꾼다. 1·2 로 쓰던 다른 스레드의 출력은 대상 파일만 바뀌고 깨지지 않는다
            let r = unsafe { libc::dup2(f.as_raw_fd(), fd) };
            if r == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
        });
        if moved.is_err() {
            ok = false;
        }
    }
    ok
}

/// 로그 파일을 (없으면 폴더와 함께) 만들고 덧붙이기용으로 연다
fn open_log(dir: &Path, name: &str) -> std::io::Result<std::fs::File> {
    std::fs::create_dir_all(dir)?;
    std::fs::OpenOptions::new().create(true).append(true).open(dir.join(name))
}

/*
 * `xitad install`·`xitad uninstall` 과 앱이 등록한 서비스 (변경, 2026-11-26)
 * 변경 전 정책: `xitad install` 은 어디서 실행되든 ~/Library/LaunchAgents/app.xita.xitad.plist 를 써서 (내렸다가) 등록했고,
 *   `uninstall` 은 plist 파일만 지웠다.
 * 변경 후 정책: (1) 실행 파일이 등록용 plist 를 든 Xita.app 안에 있으면 plist 를 쓰지 않고 앱을 연다 — 앱이 번들 plist 로 등록한다.
 *   (2) plist 파일이 없는데 같은 Label 의 job 이 떠 있으면(`app_managed`) 앱이 등록한 것이다. install 은 그 job 만 다시 띄우고,
 *   uninstall 은 건드리지 않고 끄는 법을 알린다 (앱이 등록한 서비스는 CLI 에서 해제할 수 없다).
 * 변경 이유: 앱 번들 안 xitad 로 옛 방식 plist 를 쓰면 권한의 주체가 다시 데몬이 되고, 앱이 등록한 것과 Label 이 겹친다.
 * 영향 범위: 앱 번들 안 Xita.app 에서 실행한 `xitad install`, 앱이 데몬을 등록한 맥에서의 `install`·`uninstall`.
 *   CLI 만 설치한 맥은 예전대로 (plist 를 쓴다).
 */
/// 실행 파일이 등록용 plist 를 든 앱 번들 안에 있으면 그 앱의 경로 (심볼릭 링크는 실제 위치로 푼다)
fn app_bundle_with_agent(exe: &Path) -> Option<PathBuf> {
    let real = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let s = real.as_os_str().to_str()?;
    let end = s.find(".app/")? + 4;
    let app = PathBuf::from(&s[..end]);
    app.join("Contents/Library/LaunchAgents").join(format!("{LABEL}.plist")).is_file().then_some(app)
}

/// plist 파일 없이 job 이 떠 있으면 앱이 등록한 서비스다
fn app_managed(plist_exists: bool, job_loaded: bool) -> bool {
    !plist_exists && job_loaded
}

fn install(home: &Path) -> Result<Vec<String>, String> {
    let (domain, path) = agent()?;
    std::fs::create_dir_all(home.join("logs")).map_err(|e| e.to_string())?;
    if let Some(app) = app_bundle_with_agent(&std::env::current_exe().unwrap_or_else(|_| "xitad".into())) {
        // 앱이 번들 plist 로 등록한다: 앱을 연다 (앱이 시작할 때 등록·갱신한다). -g 는 앞으로 가져오지 않는다
        let opened = std::process::Command::new("open").arg("-g").arg(&app).output();
        match opened {
            Ok(o) if o.status.success() => {}
            Ok(o) => return Err(format!("open {}: {}", app.display(), String::from_utf8_lossy(&o.stderr).trim())),
            Err(e) => return Err(format!("open {}: {e}", app.display())),
        }
        return Ok(vec![
            tr!("Xita.app 가 데몬을 등록합니다: {}", "Xita.app registers the daemon: {}", app.display()),
            tr!(
                "✓ Xita.app 을 열었다 (앱이 시작할 때 데몬을 등록·갱신한다)",
                "✓ Opened Xita.app (it registers or refreshes the daemon at launch)"
            ),
        ]);
    }
    let target = format!("{domain}/{LABEL}");
    let managed = app_managed(path.exists(), launchctl(&["print", &target]).is_ok());
    let p = path.display().to_string();
    if managed {
        let _ = launchctl(&["kickstart", "-k", &target]);
    } else {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, plist(home)).map_err(|e| format!("{}: {e}", path.display()))?;
        unload(&domain, &path);
        if launchctl(&["bootstrap", &domain, &p]).is_err() {
            std::thread::sleep(std::time::Duration::from_secs(1));
            launchctl(&["bootstrap", &domain, &p])?;
        }
    }
    for _ in 0..20 {
        if std::net::TcpStream::connect("127.0.0.1:4317").is_ok() {
            return Ok(if managed {
                vec![tr!(
                    "Xita.app 가 등록한 데몬을 다시 띄움 (등록은 앱이 한다)",
                    "Restarted the daemon registered by Xita.app (the app owns the registration)"
                )]
            } else {
                vec![
                    format!("LaunchAgent: {p}"),
                    tr!("✓ xitad 실행 중: http://127.0.0.1:4317", "✓ xitad running: http://127.0.0.1:4317"),
                ]
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    Err(tr!(
        "xitad 가 응답하지 않는다. 로그: {}",
        "xitad did not respond. log: {}",
        home.join("logs/xitad.err.log").display()
    ))
}

fn uninstall() -> Result<Vec<String>, String> {
    let (domain, path) = agent()?;
    if app_managed(path.exists(), launchctl(&["print", &format!("{domain}/{LABEL}")]).is_ok()) {
        return Err(tr!(
            "이 데몬은 Xita.app 가 등록했다. 시스템 설정 > 일반 > 로그인 항목에서 Xita 를 끄거나 앱을 지운다",
            "This daemon is registered by Xita.app. Turn Xita off in System Settings > General > Login Items, or remove the app"
        ));
    }
    unload(&domain, &path);
    let _ = std::fs::remove_file(&path);
    Ok(vec![tr!("xitad LaunchAgent 해제: {} 삭제", "xitad LaunchAgent removed: {}", path.display())])
}

/// 로그인 셸의 PATH (못 얻으면 None). 대화형(-i)이어야 .zshrc 의 PATH 까지 들어온다. 5초 안에 끝나지 않으면 버린다.
fn login_path() -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    const MARK: &str = "__XITA_PATH__";
    let shell = std::env::var("SHELL").ok().filter(|s| s.starts_with('/')).unwrap_or_else(|| "/bin/zsh".into());
    let mut child = Command::new(shell)
        .args(["-ilc", &format!("printf '{MARK}%s{MARK}' \"$PATH\"")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    for _ in 0..50 {
        if child.try_wait().ok()?.is_some() {
            let mut out = String::new();
            child.stdout.take()?.read_to_string(&mut out).ok()?;
            let path = out.split(MARK).nth(1)?.trim();
            return (!path.is_empty()).then(|| path.to_string());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let _ = child.kill();
    None
}

/*
 * 변경 전 정책: plist 의 PATH 는 `login_path()` 또는 실행 프로세스 PATH 를 그대로 넣었다.
 * 변경 후 정책: 로그인 셸(-il)의 PATH(못 얻으면 지금 PATH, 없으면 시스템 기본값)에 공용 CLI 경로(~/.local/bin·/opt/homebrew/bin·/usr/local/bin)를 보강해 넣는다.
 * 변경 이유: Xita.app(GUI)·brew cask 나 비표준 셸 환경에서 `xitad install` 을 실행해도 agy·claude·opencode·훅 경로가 plist PATH 에서 빠지지 않게.
 * 영향 범위: ~/Library/LaunchAgents/app.xita.xitad.plist 의 EnvironmentVariables.PATH.
 */
fn plist_path(raw: Option<&str>, home: Option<&Path>) -> String {
    let base = raw.unwrap_or("/usr/bin:/bin:/usr/sbin:/sbin");
    xita_llm::augment_path(Some(std::ffi::OsStr::new(base)), home).to_string_lossy().into_owned()
}

fn plist(home: &Path) -> String {
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "xitad".into());
    let log = home.join("logs");
    let raw = login_path().or_else(|| std::env::var("PATH").ok());
    let path = plist_path(raw.as_deref(), user_home_dir().as_deref());
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- `xitad install`(또는 scripts/install-macos.sh)이 ~/Library/LaunchAgents/app.xita.xitad.plist 로 설치한다.
     API 키는 넣지 않는다: xitad 는 $XITA_HOME/auth.toml (xita auth set) 에서 읽는다. -->
<plist version="1.0">
<dict>
  <key>Label</key><string>app.xita.xitad</string>
  <key>ProgramArguments</key>
  <array><string>{exe}</string><string>serve</string></array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>XITA_HOME</key><string>{home}</string>
    <key>PATH</key><string>{path}</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>StandardOutPath</key><string>{log}/xitad.out.log</string>
  <key>StandardErrorPath</key><string>{log}/xitad.err.log</string>
</dict>
</plist>
"#,
        exe = esc(&exe),
        home = esc(&home.display().to_string()),
        path = esc(&path),
        log = esc(&log.display().to_string()),
    )
}

#[cfg(test)]
mod agent_tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xita-agent-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    /// 실행 파일이 등록용 plist 를 든 앱 번들 안일 때만 그 앱을 돌려준다 (임시 폴더만 — 실제 사용자 홈은 읽지 않는다)
    #[test]
    fn detects_the_app_bundle_that_owns_the_agent() {
        let d = tmp("bundle");
        let helpers = d.join("Xita.app/Contents/Helpers");
        std::fs::create_dir_all(&helpers).unwrap();
        let xitad = helpers.join("xitad");
        std::fs::write(&xitad, b"").unwrap();
        assert_eq!(app_bundle_with_agent(&xitad), None, "plist 가 없는 앱은 옛 방식");

        let plists = d.join("Xita.app/Contents/Library/LaunchAgents");
        std::fs::create_dir_all(&plists).unwrap();
        std::fs::write(plists.join(format!("{LABEL}.plist")), b"<plist/>").unwrap();
        assert_eq!(app_bundle_with_agent(&xitad), Some(d.join("Xita.app")));

        // PATH 에 링크한 xitad (/opt/homebrew/bin/xitad → 앱 안) 도 실제 위치로 찾는다
        std::fs::create_dir_all(d.join("bin")).unwrap();
        let link = d.join("bin/xitad");
        std::os::unix::fs::symlink(&xitad, &link).unwrap();
        assert_eq!(app_bundle_with_agent(&link), Some(d.join("Xita.app")));

        let loose = d.join("prefix/xitad");
        std::fs::create_dir_all(loose.parent().unwrap()).unwrap();
        std::fs::write(&loose, b"").unwrap();
        assert_eq!(app_bundle_with_agent(&loose), None, "앱 밖 xitad");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// plist 파일 없이 job 이 떠 있어야 앱이 등록한 것이다
    #[test]
    fn only_a_job_without_a_plist_file_belongs_to_the_app() {
        assert!(app_managed(false, true));
        assert!(!app_managed(true, true), "plist 파일이 있으면 CLI 가 등록한 것이다");
        assert!(!app_managed(false, false), "둘 다 없으면 미설치");
    }

    #[test]
    fn plist_path_appends_common_cli_dirs() {
        let got = plist_path(Some("/usr/bin:/bin"), Some(Path::new("/Users/tester")));
        assert!(got.contains("/Users/tester/.local/bin"), "{got}");
        assert!(got.contains("/opt/homebrew/bin"), "{got}");
        assert!(got.contains("/usr/local/bin"), "{got}");
        assert!(got.starts_with("/usr/bin:/bin:"), "{got}");
    }

    #[test]
    fn login_path_is_applied_only_when_it_can_be_read() {
        let mut got: Option<String> = None;
        assert!(apply_login_path(|| Some("/a:/b".into()), |p| got = Some(p)));
        assert_eq!(got.as_deref(), Some("/a:/b"));
        assert!(!apply_login_path(|| None, |_| panic!("얻지 못했으면 바꾸지 않는다")));
    }

    /// 번들 plist 로 띄운 데몬의 로그는 `$XITA_HOME/logs/xitad.{out,err}.log` (옛 plist 의 StandardOutPath 자리)
    #[test]
    fn daemon_logs_open_in_the_home_logs_folder() {
        let d = tmp("logs");
        for name in ["xitad.out.log", "xitad.err.log"] {
            assert!(open_log(&d.join("logs"), name).is_ok(), "{name}");
            assert!(d.join("logs").join(name).is_file());
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 폴더가 없으면(권한이 없을 때와 같다) 조용히 false, 임시 홈의 폴더가 열리면 true — 사용자 홈은 읽지 않는다
    #[test]
    fn full_disk_access_follows_whether_the_mail_or_safari_folder_opens() {
        let d = tmp("fda");
        assert!(!full_disk_access(&d), "둘 다 없으면 false");
        std::fs::create_dir_all(d.join("Library/Safari")).unwrap();
        assert!(full_disk_access(&d), "Mail 이 없으면 Safari 를 본다");
        std::fs::create_dir_all(d.join("Library/Mail")).unwrap();
        assert!(full_disk_access(&d), "둘 다 있으면 열 수 있다");
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod attach_tests {
    #[test]
    fn attach_names_stay_in_the_folder() {
        assert_eq!(super::attach_name("report.pdf").as_deref(), Some("report.pdf"));
        assert_eq!(super::attach_name("../../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(super::attach_name("C:\\x\\a.txt").as_deref(), Some("a.txt"));
        assert_eq!(super::attach_name(".env").as_deref(), Some("env"), "숨김 파일로 만들지 않는다");
        assert_eq!(super::attach_name("dir/"), None);
        assert_eq!(super::attach_name(".."), None);
    }
}

#[cfg(test)]
mod cards_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn cards_open_for_questions_and_approvals_and_close_on_result_or_answer() {
        let c = OpenCards::default();
        c.note("tool/call", &json!({"id": "q1", "name": "ask_user", "arguments": "{}", "origin": "a"}));
        c.note("tool/call", &json!({"id": "s1", "name": "shell", "arguments": "{}"}));
        c.note("approval/request", &json!({"id": "s1", "name": "shell", "summary": "$ ls"}));
        c.note("approval/request", &json!({"id": "s1", "name": "shell", "summary": "$ ls"}));
        let r = c.replay();
        let names: Vec<&str> = r.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["tool/call", "approval/request"], "질문·승인만, 같은 것은 한 번, 열린 차례대로");
        let first: Value = serde_json::from_str(&r[0].1).unwrap();
        assert_eq!(
            (first["id"].as_str(), first["origin"].as_str(), first["replay"].as_bool()),
            (Some("q1"), Some("a"), Some(true))
        );
        c.close("s1", "approval/request");
        assert_eq!(c.replay().len(), 1, "승인에 답하면 닫힌다");
        c.note("tool/result", &json!({"id": "q1", "name": "ask_user", "content": "x"}));
        assert!(c.replay().is_empty(), "같은 id 의 결과가 오면 닫힌다");
        c.note("approval/request", &json!({"id": "s2"}));
        c.note("approval/request", &json!({"name": "no id"}));
        assert_eq!(c.replay().len(), 1, "id 없는 이벤트는 무시");
        c.clear();
        assert!(c.replay().is_empty());
    }

    /// 목록·집계가 쓸 대기 요약을 준다 (C8+D2)
    #[test]
    fn waiting_summary_counts_open_cards_and_names_the_first_kind() {
        let c = OpenCards::default();
        assert_eq!(c.waiting(), (0, None), "열린 카드가 없으면 0");
        c.note("tool/call", &json!({"id": "q1", "name": "ask_user", "arguments": "{}"}));
        assert_eq!(c.waiting(), (1, Some("question")));
        c.note("approval/request", &json!({"id": "s1", "name": "shell", "summary": "$ ls"}));
        assert_eq!(c.waiting(), (2, Some("question")), "먼저 열린 것이 종류를 정한다");
        c.close("q1", "tool/call");
        assert_eq!(c.waiting(), (1, Some("approval")), "질문에 답하면 승인이 남는다");
        // 일반 도구 호출은 대기가 아니다
        c.clear();
        c.note("tool/call", &json!({"id": "t1", "name": "read_file", "arguments": "{}"}));
        assert_eq!(c.waiting(), (0, None), "질문·승인만 센다");
    }

    /// 첫 요청엔 `ask_user` 를 부르고, 도구 결과가 오면 "got: <결과>" 로 답한다 (OpenAI chat 스트림).
    /// 질문의 도구 호출 id 는 이 목 모델에서 `q1`·`q2`… 로 하나씩 다르다 — 같은 세션에서 턴이 여러 번 돌아도
    /// 앞 턴에 답한 질문의 답을 뒤 턴이 그대로 받지 않게 (승인 저장소는 id 로 답을 찾는다).
    async fn mock_llm() -> u16 {
        let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handler = move |Json(body): Json<Value>| {
            let n = n.clone();
            async move {
                // 마지막 메시지가 도구 결과일 때만 답한다 — 앞 턴이 남긴 도구 결과는 새 턴의 요청이 아니다
                let result = body["messages"]
                    .as_array()
                    .and_then(|m| m.last())
                    .filter(|m| m["role"] == "tool")
                    .and_then(|m| m["content"].as_str())
                    .map(str::to_string);
                let chunks = match result {
                    None => {
                        let id = format!("q{}", n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1);
                        let args = json!({"questions": [{"question": "어느 쪽으로 할까요?", "options": [{"label": "A"}, {"label": "B"}]}]});
                        let call = json!({"index": 0, "id": id, "type": "function", "function": {"name": "ask_user", "arguments": args.to_string()}});
                        vec![
                            json!({"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [call]}}]}),
                            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
                        ]
                    }
                    Some(r) => vec![
                        json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": format!("got: {r}")}}]}),
                        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
                    ],
                };
                let mut out: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
                out.push_str("data: [DONE]\n\n");
                ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], out)
            }
        };
        let app = Router::new().route("/v1/chat/completions", post(handler));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(l, app).await;
        });
        port
    }

    /// mock_llm 과 같되 도구 결과를 받은 뒤 두 번째 응답이 매달려 있다.
    /// 질문 답 뒤 워커가 턴 도중 사망(강제 종료)하는 경로를 결정적으로 재현하는 데 쓴다.
    async fn mock_llm_hang_after_answer() -> u16 {
        let handler = |Json(body): Json<Value>| async move {
            let answered = body["messages"].as_array().into_iter().flatten().any(|m| m["role"] == "tool");
            let chunks = if answered {
                tokio::time::sleep(Duration::from_secs(60)).await;
                vec![json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})]
            } else {
                let args = json!({"questions": [{"question": "어느 쪽으로 할까요?", "options": [{"label": "A"}, {"label": "B"}]}]});
                let call = json!({"index": 0, "id": "q1", "type": "function", "function": {"name": "ask_user", "arguments": args.to_string()}});
                vec![
                    json!({"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [call]}}]}),
                    json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
                ]
            };
            let mut out: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
            out.push_str("data: [DONE]\n\n");
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], out)
        };
        let app = Router::new().route("/v1/chat/completions", post(handler));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(l, app).await;
        });
        port
    }

    /// SSE 글에서 (이벤트 이름, 데이터 JSON)
    fn parse(buf: &str) -> Vec<(String, Value)> {
        buf.split("\n\n")
            .filter_map(|block| {
                let (mut name, mut data) = (None, None);
                for line in block.lines() {
                    if let Some(n) = line.strip_prefix("event:") {
                        name = Some(n.trim().to_string());
                    }
                    if let Some(d) = line.strip_prefix("data:") {
                        data = Some(d.trim().to_string());
                    }
                }
                Some((name?, serde_json::from_str(&data?).unwrap_or(Value::Null)))
            })
            .collect()
    }

    async fn read_until(resp: &mut reqwest::Response, buf: &mut String, needle: &str) {
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            while !buf.contains(needle) {
                match resp.chunk().await {
                    Ok(Some(b)) => buf.push_str(&String::from_utf8_lossy(&b)),
                    _ => break,
                }
            }
        })
        .await;
    }

    /// 실제 데몬 라우터·턴: 질문을 기다리는 동안 늦게 붙은 화면이 카드를 다시 받고, 그 카드로 답하면 턴이 이어 끝난다
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_late_watcher_gets_the_waiting_question_and_can_answer_it() {
        let root = std::env::temp_dir().join(format!("xita-cards-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        let port = mock_llm().await;
        let cfg = format!(
            "default_provider = \"mock\"\n\n[[providers]]\nid = \"mock\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nmodels = [\"m\"]\ntimeout_secs = 10\n\n[retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n\n[turn]\nworker = false\n"
        );
        std::fs::write(root.join("home/config.toml"), cfg).unwrap();
        let st = Arc::new(AppState {
            home: root.join("home"),
            token: "tok".into(),
            ws: Workspace::open(&root),
            live: Default::default(),
            portfolio: Default::default(),
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let app = router(st.clone());
        tokio::spawn(async move {
            let _ = axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>()).await;
        });
        let c = reqwest::Client::new();
        let v: Value =
            c.post(format!("{base}/v1/sessions")).bearer_auth("tok").send().await.unwrap().json().await.unwrap();
        let sid = v["id"].as_str().unwrap().to_string();
        let turn = tokio::spawn({
            let (c, url) = (c.clone(), format!("{base}/v1/sessions/{sid}/turn"));
            async move {
                let r = c.post(url).bearer_auth("tok").json(&json!({"input": "고를 게 있어", "origin": "screen-a"}));
                r.send().await.unwrap().text().await.unwrap()
            }
        });
        let live = || st.live.lock().unwrap().get(&sid).cloned().unwrap();
        for _ in 0..200 {
            if !live().approvals.questions.waiting().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(live().approvals.questions.waiting(), ["q1"], "턴이 질문에 답을 기다린다");
        assert_eq!(turn_counts(&st), (1, 1), "데몬 안 턴은 재시작에 같이 끊기는 턴(fragile)으로 센다");

        // 늦게 붙은 화면: 턴 시작 다음에 기다리는 질문 카드를 다시 받는다. 시작 이벤트엔 서버 시작 시각 t 가 달려 있다
        let mut w = c.get(format!("{base}/v1/sessions/{sid}/events")).bearer_auth("tok").send().await.unwrap();
        let mut buf = String::new();
        read_until(&mut w, &mut buf, "event: tool/call").await;
        // 대기열 상태(`queue`)도 머리에 실려 온다 (2026-12-21) — 이 테스트가 보는 것은 턴 머리·다시 보낸 카드뿐이라 뺀다
        let ev: Vec<(String, Value)> = parse(&buf).into_iter().filter(|e| e.0 != "queue").collect();
        assert_eq!(ev.first().map(|e| e.0.as_str()), Some("watch/turn"), "{buf}");
        let t = ev[0].1["t"].as_u64().expect("watch/turn carries the server start time (epoch ms)");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        assert!(now.saturating_sub(t) < 60_000, "t 는 방금 찍힌 시각이다: t={t} now={now}");
        let card = &ev.get(1).expect("replayed card").1;
        assert_eq!(ev[1].0, "tool/call");
        assert_eq!(
            (card["name"].as_str(), card["id"].as_str(), card["replay"].as_bool(), card["origin"].as_str()),
            (Some("ask_user"), Some("q1"), Some(true), Some("screen-a"))
        );
        assert!(card["arguments"].as_str().unwrap_or_default().contains("어느 쪽으로 할까요?"));

        /* 목록 행과 보고함 숫자에도 대기가 잡힌다 (C8+D2, 2026-11-19) */
        let rows: Value =
            c.get(format!("{base}/v1/sessions")).bearer_auth("tok").send().await.unwrap().json().await.unwrap();
        let row = rows["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"].as_str() == Some(sid.as_str()))
            .expect("세션이 목록에 있다");
        assert_eq!((row["waiting"].as_u64(), row["waiting_kind"].as_str()), (Some(1), Some("question")));
        let pf: Value =
            c.get(format!("{base}/v1/portfolio")).bearer_auth("tok").send().await.unwrap().json().await.unwrap();
        assert_eq!(pf["totals"]["waiting_cards"].as_u64(), Some(1), "보고함이 대기 카드를 센다");
        assert!(pf["totals"]["needs_you"].as_u64().unwrap_or(0) >= 1, "needs_you 에도 잡힌다");

        // 그 카드로 답하면 턴이 그 답으로 끝나고 카드가 닫힌다
        let answer =
            |body: Value| c.post(format!("{base}/v1/sessions/{sid}/answer")).bearer_auth("tok").json(&body).send();
        let a: Value =
            answer(json!({"id": "q1", "answers": [{"selected": ["B"]}]})).await.unwrap().json().await.unwrap();
        assert_eq!(a["answered"], true);
        // 지켜보던 화면도 카드가 닫혔다는 것을 받는다 (턴을 보낸 화면의 origin 을 달아)
        read_until(&mut w, &mut buf, "event: card/closed").await;
        let closed = parse(&buf).into_iter().find(|e| e.0 == "card/closed").expect("card/closed on the watch").1;
        assert_eq!(
            (closed["id"].as_str(), closed["kind"].as_str(), closed["origin"].as_str()),
            (Some("q1"), Some("question"), Some("screen-a"))
        );
        let body = tokio::time::timeout(Duration::from_secs(10), turn).await.expect("turn ends").unwrap();
        assert!(body.contains("event: summary") && body.contains("got: The owner answered:"), "{body}");
        let own =
            parse(&body).into_iter().find(|e| e.0 == "card/closed").expect("card/closed on the sender's stream").1;
        assert_eq!(
            (own["id"].as_str(), own["kind"].as_str()),
            (Some("q1"), Some("question")),
            "턴을 보낸 화면도 받는다"
        );
        assert!(live().cards.replay().is_empty(), "턴이 끝나면 다시 보낼 카드가 없다");
        let a: Value = answer(json!({"id": "q1", "dismiss": true})).await.unwrap().json().await.unwrap();
        assert_eq!(a["answered"], false, "끝난 질문");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 조건이 참될 때까지 최대 5초 기다린다
    async fn wait_for(mut f: impl FnMut() -> bool) {
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            while !f() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
    }

    /// `needle` 턴이 앞 턴의 질문(`prev`)과 다른 질문을 기다리기 시작하면 그 id 를 돌려준다 (최대 10초, 못 기다리면 빈 문자열).
    /// 대기 목록은 잠깐 비었다가 다시 차릴 수 있어 조건이 맞을 때까지 폴링한다
    async fn next_question(live: impl Fn() -> Arc<Live>, prev: &str, needle: &str) -> String {
        let mut id = String::new();
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let l = live();
                let running = l.current.lock().unwrap().as_deref().is_some_and(|c| c.contains(needle));
                if running && let Some(q) = l.approvals.questions.waiting().into_iter().find(|q| q != prev) {
                    id = q;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
        id
    }

    /* 대기열은 데몬이 가진다 (새, 2026-12-21)
     * 변경 전 정책: 도는 턴이 있으면 새 턴은 409 였고 대기열은 웹 페이지 메모리에만 있었다.
     * 변경 후 정책: 도는 턴이 있을 때 보낸 말은 202 로 대기열에 들어가고, 턴이 정상 종료하면 데몬이 순서대로 띄운다.
     * 변경 이유: 페이지가 숨어도 작업이 끝나면 다음 메시지가 자동으로 실행되게 (소유자 2026-12-21).
     * 영향 범위: 테스트만. */
    /// 정상 종료 뒤: 보낸 화면이 없어도(요청은 202 만 받고 끝) 데몬이 대기열의 다음 턴을 차례로 돌린다
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_turns_are_run_by_the_daemon_after_a_normal_end() {
        let root = std::env::temp_dir().join(format!("xita-queue-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        let port = mock_llm().await;
        let cfg = format!(
            "default_provider = \"mock\"\n\n[[providers]]\nid = \"mock\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nmodels = [\"m\"]\ntimeout_secs = 10\n\n[retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n\n[turn]\nworker = false\n"
        );
        std::fs::write(root.join("home/config.toml"), cfg).unwrap();
        let st = Arc::new(AppState {
            home: root.join("home"),
            token: "tok".into(),
            ws: Workspace::open(&root),
            live: Default::default(),
            portfolio: Default::default(),
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let app = router(st.clone());
        tokio::spawn(async move {
            let _ = axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>()).await;
        });
        let c = reqwest::Client::new();
        let v: Value =
            c.post(format!("{base}/v1/sessions")).bearer_auth("tok").send().await.unwrap().json().await.unwrap();
        let sid = v["id"].as_str().unwrap().to_string();
        let live = || st.live.lock().unwrap().get(&sid).cloned().unwrap();
        let session = || {
            let (c, url) = (c.clone(), format!("{base}/v1/sessions/{sid}"));
            async move { c.get(url).bearer_auth("tok").send().await.unwrap().json::<Value>().await.unwrap() }
        };
        let answer = |body: Value| {
            let (c, url) = (c.clone(), format!("{base}/v1/sessions/{sid}/answer"));
            async move { c.post(url).bearer_auth("tok").json(&body).send().await.unwrap().json::<Value>().await.unwrap() }
        };
        let turn = tokio::spawn({
            let (c, url) = (c.clone(), format!("{base}/v1/sessions/{sid}/turn"));
            async move {
                c.post(url)
                    .bearer_auth("tok")
                    .json(&json!({"input": "첫째", "origin": "screen-a"}))
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap()
            }
        });
        wait_for(|| live().approvals.questions.waiting() == ["q1"]).await;

        // 도는 턴에 보낸 말은 409 가 아니라 대기열(202) — SSE 응답이 아니라 JSON 이다
        for (i, text) in ["둘째", "셋째"].iter().enumerate() {
            let resp = c
                .post(format!("{base}/v1/sessions/{sid}/turn"))
                .bearer_auth("tok")
                .json(&json!({"input": text, "origin": "screen-a"}))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::ACCEPTED, "도는 턴이 있으면 대기열에 넣는다");
            let q: Value = resp.json().await.unwrap();
            assert_eq!((q["queued"].as_bool(), q["position"].as_u64()), (Some(true), Some(i as u64 + 1)), "{q}");
        }
        let s = session().await;
        assert_eq!(s["busy"], true, "{s}");
        assert_eq!(s["queue"].as_array().unwrap().len(), 2, "조회에 대기열이 보인다");

        // 첫 턴이 질문에 답해 정상 종료하면 — 보낸 화면이 없어도 — 데몬이 '둘째' 를 띄운다
        assert_eq!(answer(json!({"id": "q1", "answers": [{"selected": ["B"]}]})).await["answered"], true);
        let first = tokio::time::timeout(Duration::from_secs(10), turn).await.expect("first turn ends").unwrap();
        assert!(first.contains("event: summary"), "{first}");
        wait_for(|| live().current.lock().unwrap().as_deref().is_some_and(|c| c.contains("둘째"))).await;
        let s = session().await;
        assert_eq!(s["queue"].as_array().unwrap().len(), 1, "'둘째' 가 대기열에서 빠져 돈다: {s}");
        assert_eq!(s["queue"][0]["input"], "셋째");

        // 그 턴이 끝나면 '셋째' 까지 이어 간다
        let q2 = next_question(&live, "q1", "둘째").await;
        assert!(!q2.is_empty(), "둘째 턴이 자기 질문을 기다린다: {}", session().await);
        answer(json!({"id": q2, "answers": [{"selected": ["B"]}]})).await;
        let q3 = next_question(&live, &q2, "셋째").await;
        assert!(!q3.is_empty(), "셋째 턴이 이어서 돈다: {}", session().await);
        let s = session().await;
        assert!(s["queue"].as_array().unwrap().is_empty() && s["held"] == false, "대기열이 비었다: {s}");
        answer(json!({"id": q3, "answers": [{"selected": ["B"]}]})).await;
        wait_for(|| live().cancel.lock().unwrap().is_none() && live().current.lock().unwrap().is_none()).await;
        // 대기열 턴도 세션 기록에 남는다
        let s = session().await;
        let said: Vec<&str> = s["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["role"] == "user")
            .filter_map(|i| i["text"].as_str())
            .collect();
        assert_eq!(said, ["첫째", "둘째", "셋째"], "순서대로 기록에 남는다: {said:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 취소로 끝나면: 남은 대기열은 멈추고(held) 보내지 않는다 — `continue` 로 풀고 `remove` 로 뺄 수 있다
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_turn_holds_the_queue_until_continued() {
        let root = std::env::temp_dir().join(format!("xita-queue-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        let port = mock_llm().await;
        let cfg = format!(
            "default_provider = \"mock\"\n\n[[providers]]\nid = \"mock\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nmodels = [\"m\"]\ntimeout_secs = 10\n\n[retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n\n[turn]\nworker = false\n"
        );
        std::fs::write(root.join("home/config.toml"), cfg).unwrap();
        let st = Arc::new(AppState {
            home: root.join("home"),
            token: "tok".into(),
            ws: Workspace::open(&root),
            live: Default::default(),
            portfolio: Default::default(),
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let app = router(st.clone());
        tokio::spawn(async move {
            let _ = axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>()).await;
        });
        let c = reqwest::Client::new();
        let v: Value =
            c.post(format!("{base}/v1/sessions")).bearer_auth("tok").send().await.unwrap().json().await.unwrap();
        let sid = v["id"].as_str().unwrap().to_string();
        let live = || st.live.lock().unwrap().get(&sid).cloned().unwrap();
        let session = || {
            let (c, url) = (c.clone(), format!("{base}/v1/sessions/{sid}"));
            async move { c.get(url).bearer_auth("tok").send().await.unwrap().json::<Value>().await.unwrap() }
        };
        let queue = |body: Value| {
            let (c, url) = (c.clone(), format!("{base}/v1/sessions/{sid}/queue"));
            async move { c.post(url).bearer_auth("tok").json(&body).send().await.unwrap() }
        };
        let turn = tokio::spawn({
            let (c, url) = (c.clone(), format!("{base}/v1/sessions/{sid}/turn"));
            async move {
                c.post(url)
                    .bearer_auth("tok")
                    .json(&json!({"input": "첫째", "origin": "screen-a"}))
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap()
            }
        });
        wait_for(|| live().approvals.questions.waiting() == ["q1"]).await;
        for text in ["둘째", "셋째"] {
            let resp = c
                .post(format!("{base}/v1/sessions/{sid}/turn"))
                .bearer_auth("tok")
                .json(&json!({"input": text}))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::ACCEPTED);
        }
        // 멈추면 대기열은 보내지 않고 멈춘다
        let k: Value = c
            .post(format!("{base}/v1/sessions/{sid}/cancel"))
            .bearer_auth("tok")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(k["cancelled"], true);
        let body = tokio::time::timeout(Duration::from_secs(10), turn).await.expect("turn ends").unwrap();
        assert!(body.contains("event: summary") && body.contains("Cancelled"), "{body}");
        let s = session().await;
        assert_eq!(
            (s["busy"].as_bool(), s["held"].as_bool(), s["queue"].as_array().map(|q| q.len())),
            (Some(false), Some(true), Some(2)),
            "멈추고 알린다: {s}"
        );
        wait_for(|| live().current.lock().unwrap().is_none()).await;
        assert!(live().approvals.questions.waiting().is_empty(), "멈춘 동안 다음 말을 보내지 않는다");

        // 없는 id 로 빼기는 거절, 한 개를 빼면 남은 것만, 계속하면 풀려 다음 턴이 돈다
        let bad = queue(json!({"action": "remove", "id": 99})).await;
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        let first_id = session().await["queue"][0]["id"].as_u64().unwrap();
        let r: Value = queue(json!({"action": "remove", "id": first_id})).await.json().await.unwrap();
        assert_eq!((r["queue"].as_array().unwrap().len(), r["held"].as_bool()), (1, Some(true)), "{r}");
        let go: Value = queue(json!({"action": "continue"})).await.json().await.unwrap();
        assert_eq!(go["held"], false);
        wait_for(|| {
            live().current.lock().unwrap().as_deref().is_some_and(|c| c.contains("셋째"))
                && live().approvals.questions.waiting().len() == 1
        })
        .await;
        assert!(session().await["queue"].as_array().unwrap().is_empty(), "'셋째' 가 돌고 대기열이 비었다");
        // 비우면 돌지 않는 채 끝난다
        let k: Value = c
            .post(format!("{base}/v1/sessions/{sid}/cancel"))
            .bearer_auth("tok")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(k["cancelled"], true);
        wait_for(|| live().current.lock().unwrap().is_none()).await;
        let clear: Value = queue(json!({"action": "clear"})).await.json().await.unwrap();
        assert_eq!((clear["queue"].as_array().unwrap().len(), clear["held"].as_bool()), (0, Some(false)), "{clear}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 라우터를 임의 포트에 띄우고 주소를 돌려준다 (같은 홈을 쓰는 새 데몬 상태를 만들 때마다 부른다)
    async fn serve(st: Shared) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let app = router(st.clone());
        tokio::spawn(async move {
            let _ = axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>()).await;
        });
        base
    }

    fn queue_home(root: &Path, port: u16) {
        std::fs::create_dir_all(root.join("home")).unwrap();
        let cfg = format!(
            "default_provider = \"mock\"\n\n[[providers]]\nid = \"mock\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nmodels = [\"m\"]\ntimeout_secs = 10\n\n[retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n\n[turn]\nworker = false\n"
        );
        std::fs::write(root.join("home/config.toml"), cfg).unwrap();
    }

    /* 대기열은 세션 폴더에 남는다 (보강, 2026-12-21)
     * 변경 전 정책: 대기열은 데몬 메모리에만 있어 데몬이 재시작하면 사라졌다.
     * 변경 후 정책: 세션 폴더 `queue.json` 에 남아 새 데몬이 열면 되살아난다. 쉬던 세션에 남은 것은 바로 이어서 돌고,
     *   도는 중이던 데몬 안 턴과 함께 끊긴 것은 멈춘 상태로 돌아온다('계속' 필요). 넣을 때 함께 온 추론 선택은 그 턴에 적용된다.
     * 변경 이유: 업데이트로 데몬이 재시작해도 보내 둔 말이 사라지지 않게 (소유자 2026-12-21).
     * 영향 범위: 테스트만. */
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_queue_survives_a_daemon_restart_and_the_queued_choice_is_applied() {
        let root = std::env::temp_dir().join(format!("xita-queue-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let port = mock_llm().await;
        queue_home(&root, port);
        let mk = || {
            Arc::new(AppState {
                home: root.join("home"),
                token: "tok".into(),
                ws: Workspace::open(&root),
                live: Default::default(),
                portfolio: Default::default(),
            })
        };
        let a = mk();
        let base_a = serve(a.clone()).await;
        let c = reqwest::Client::new();
        let v: Value =
            c.post(format!("{base_a}/v1/sessions")).bearer_auth("tok").send().await.unwrap().json().await.unwrap();
        let sid = v["id"].as_str().unwrap().to_string();
        let turn = tokio::spawn({
            let (c, url) = (c.clone(), format!("{base_a}/v1/sessions/{sid}/turn"));
            async move {
                c.post(url)
                    .bearer_auth("tok")
                    .json(&json!({"input": "첫째"}))
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap()
            }
        });
        let live_a = || a.live.lock().unwrap().get(&sid).cloned().unwrap();
        wait_for(|| live_a().approvals.questions.waiting().len() == 1).await;

        // 도는 턴에 추론 선택을 실어 보낸다 — 202 로 대기열에 들어가고 세션 폴더에 파일이 생긴다
        let resp = c
            .post(format!("{base_a}/v1/sessions/{sid}/turn"))
            .bearer_auth("tok")
            .json(&json!({"input": "둘째", "effort": "low"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let file = root.join("home/sessions").join(&sid).join("queue.json");
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(saved.contains("둘째") && saved.contains("\"low\"") && saved.contains("\"running\": true"), "{saved}");

        // 데몬 재시작: 같은 홈의 새 데몬 상태가 그 세션을 연다. (실제로는 옛 데몬이 사라져 도는 중이던 데몬 안 턴이 세션 잠금과 함께
        //   풀린다 — 같은 프로세스에서는 옛 턴이 잠금을 쥐고 있어 새 데몬의 턴이 못 나가므로, 여기서는 취소로 그 자리를 만든다.
        //   취소로 끝난 턴 뒤의 대기열은 멈춘 상태로 저장되고, '재시작으로 끊긴 턴' 의 멈춤 되살리기는 queue::tests 가 따로 확인한다)
        let k: Value = c
            .post(format!("{base_a}/v1/sessions/{sid}/cancel"))
            .bearer_auth("tok")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(k["cancelled"], true);
        let _ = tokio::time::timeout(Duration::from_secs(10), turn).await.expect("old turn ends").unwrap();
        let b = mk();
        let base_b = serve(b.clone()).await;
        b.live(Some(&sid), &Choice::default(), true).unwrap();
        let live_b = || b.live.lock().unwrap().get(&sid).cloned().unwrap();
        assert!(live_b().cancel.lock().unwrap().is_none(), "새 데몬에는 도는 턴이 없다");
        let s: Value =
            c.get(format!("{base_b}/v1/sessions/{sid}")).bearer_auth("tok").send().await.unwrap().json().await.unwrap();
        assert_eq!(
            (s["busy"].as_bool(), s["held"].as_bool(), s["queue"].as_array().map(|q| q.len())),
            (Some(false), Some(true), Some(1)),
            "{s}"
        );

        // '계속' — 데몬이 '둘째' 를 돌리고 그 턴은 넣을 때 온 추론(low)으로 돈다
        let go: Value = c
            .post(format!("{base_b}/v1/sessions/{sid}/queue"))
            .bearer_auth("tok")
            .json(&json!({"action": "continue"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(go["held"], false, "{go}");
        let q = next_question(&live_b, "q1", "둘째").await;
        assert!(!q.is_empty(), "둘째 턴이 자기 질문을 기다린다: {}", {
            c.get(format!("{base_b}/v1/sessions/{sid}")).bearer_auth("tok").send().await.unwrap().text().await.unwrap()
        });
        c.post(format!("{base_b}/v1/sessions/{sid}/answer"))
            .bearer_auth("tok")
            .json(&json!({"id": q, "answers": [{"selected": ["B"]}]}))
            .send()
            .await
            .unwrap();
        wait_for(|| live_b().cancel.lock().unwrap().is_none() && live_b().current.lock().unwrap().is_none()).await;
        let s: Value =
            c.get(format!("{base_b}/v1/sessions/{sid}")).bearer_auth("tok").send().await.unwrap().json().await.unwrap();
        assert_eq!(s["effort"], "low", "넣을 때 보낸 추론이 그 턴에 적용된다: {s}");
        assert!(s["queue"].as_array().unwrap().is_empty() && s["held"] == false, "{s}");
        assert!(!file.exists(), "비면 파일을 지운다");
        let said: Vec<&str> = s["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["role"] == "user")
            .filter_map(|i| i["text"].as_str())
            .collect();
        assert_eq!(said, ["첫째", "둘째"], "{said:?}");

        // 쉬던 세션에 남은 대기열은 멈추지 않고 바로 이어서 돈다
        let v: Value =
            c.post(format!("{base_b}/v1/sessions")).bearer_auth("tok").send().await.unwrap().json().await.unwrap();
        let sid2 = v["id"].as_str().unwrap().to_string();
        let file2 = root.join("home/sessions").join(&sid2).join("queue.json");
        std::fs::write(&file2, r#"{"queue":[{"id":1,"input":"혼자 도는 말","images":[]}],"seq":1}"#).unwrap();
        let d = mk();
        d.live(Some(&sid2), &Choice::default(), true).unwrap();
        let live_d = || d.live.lock().unwrap().get(&sid2).cloned().unwrap();
        let q = next_question(&live_d, "", "혼자 도는 말").await;
        assert!(!q.is_empty(), "파일에서 되살아난 대기열이 요청 없이 돈다");
        let _ = std::fs::remove_dir_all(&root);
    }

    /* 기획 변경은 출처 IP 가 아니라 토큰으로만 가른다 (2026-11-26 로컬 가드 제거 회귀)
     * 변경 전 정책: 기획 변경은 loopback 출발지만 받아, 같은 맥이라도 Tailscale 주소로 접속하면 막혔다.
     * 변경 후 정책: 토큰만 맞으면 비-loopback(Tailscale)에서도 기획 변경이 핸들러까지 도달한다. 토큰이 없으면 여전히 401.
     * 변경 이유: 외부 기기에서도 기획 작업이 가능해야 한다 (소유자 결정). 로컬 가드가 다시 들어오면 이 테스트가 잡는다.
     * 영향 범위: 테스트만. Tailscale 주소가 있는 맥에서는 비-loopback 으로, 없으면 loopback 으로 붙어 인증·처리를 확인한다. */
    #[tokio::test]
    async fn planning_mutation_is_gated_by_token_not_source_ip() {
        let root = std::env::temp_dir().join(format!("xita-plan-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        let st = Arc::new(AppState {
            home: root.join("home"),
            token: "tok".into(),
            ws: Workspace::open(&root),
            live: Default::default(),
            portfolio: Default::default(),
        });
        // 비-loopback 출발지를 만들 수 있게 Tailscale 주소에 붙는다 (없으면 loopback — 인증 확인은 그대로)
        let bind = tailscale_ip().map(|ip| SocketAddr::from((ip, 0))).unwrap_or_else(|| "127.0.0.1:0".parse().unwrap());
        let l = tokio::net::TcpListener::bind(bind).await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let app = router(st.clone());
        tokio::spawn(async move {
            let _ = axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>()).await;
        });
        let c = reqwest::Client::new();
        let url = format!("{base}/v1/plans/no-such-plan/confirm");
        // 토큰이 없으면 출처와 상관없이 막힌다 (인증 경계는 그대로)
        let r = c.post(&url).send().await.unwrap();
        assert_eq!(r.status(), 401, "토큰 없이 기획 변경은 막혀야 한다");
        // 토큰이 있으면 출발지 IP 와 상관없이 핸들러까지 도달한다 (없는 id 라 '기획을 찾을 수 없습니다')
        let v: Value = c.post(&url).bearer_auth("tok").send().await.unwrap().json().await.unwrap();
        assert_eq!(v["ok"], false);
        assert_eq!(v["message"], "기획을 찾을 수 없습니다", "출처 IP 가드가 아니라 기획 조회까지 도달해야 한다: {v}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 워커 모드([turn] worker): 턴이 별도 CLI 프로세스로 돌고 이벤트가 중계되며, 질문 답이 소켓으로 전달돼 턴이 이어 끝난다.
    /// 워커 바이너리(target/debug/xita)가 없으면 건너뛴다 (`cargo build -p xita-cli` 후 실행).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_mode_runs_turn_in_a_child_process_and_relays_events() {
        let bin = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/xita");
        let Ok(bin) = bin.canonicalize() else {
            eprintln!("skip: xita binary not built");
            return;
        };
        unsafe { std::env::set_var("XITA_WORKER_BIN", &bin) };
        let root = std::env::temp_dir().join(format!("xita-worker-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        let port = mock_llm().await;
        let cfg = format!(
            "default_provider = \"mock\"\n\n[[providers]]\nid = \"mock\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nmodels = [\"m\"]\ntimeout_secs = 10\n\n[retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n\n[turn]\nworker = true\n"
        );
        std::fs::write(root.join("home/config.toml"), cfg).unwrap();
        let st = Arc::new(AppState {
            home: root.join("home"),
            token: "tok".into(),
            ws: Workspace::open(&root),
            live: Default::default(),
            portfolio: Default::default(),
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let app = router(st.clone());
        tokio::spawn(async move {
            let _ = axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>()).await;
        });
        let c = reqwest::Client::new();
        let v: Value =
            c.post(format!("{base}/v1/sessions")).bearer_auth("tok").send().await.unwrap().json().await.unwrap();
        let sid = v["id"].as_str().unwrap().to_string();
        let mut resp = c
            .post(format!("{base}/v1/sessions/{sid}/turn"))
            .bearer_auth("tok")
            .json(&json!({"input": "고를 게 있어", "origin": "screen-a"}))
            .send()
            .await
            .unwrap();
        let mut buf = String::new();
        read_until(&mut resp, &mut buf, "event: tool/call").await;
        assert!(buf.contains("ask_user"), "워커 이벤트가 중계된다: {buf}");
        assert!(
            worker::handle(&st.live.lock().unwrap().get(&sid).cloned().unwrap()).is_some(),
            "워커 손잡이가 잡혀 있다"
        );
        let a: Value = c
            .post(format!("{base}/v1/sessions/{sid}/answer"))
            .bearer_auth("tok")
            .json(&json!({"id": "q1", "answers": [{"selected": ["A"]}]}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(a["answered"], true, "답이 워커로 전달된다");
        read_until(&mut resp, &mut buf, "event: summary").await;
        assert!(buf.contains("got:"), "답으로 턴이 이어 끝난다: {buf}");
        // 테스트 워커를 거둔다 (detached 누수 방지).
        let wh = st.live.lock().unwrap().get(&sid).cloned().and_then(|l| worker::handle(&l));
        if let Some(wh) = wh {
            worker::cancel(&wh).await;
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 재시작 복구(작업 4): 워커가 질문 대기로 살아있는 동안 새 데몬 상태가 레지스트리로 재연결한다.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recovery_reattaches_to_a_surviving_worker() {
        let bin = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/xita");
        let Ok(bin) = bin.canonicalize() else {
            eprintln!("skip: xita binary not built");
            return;
        };
        unsafe { std::env::set_var("XITA_WORKER_BIN", &bin) };
        let root = std::env::temp_dir().join(format!("xita-worker-recover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        let port = mock_llm().await;
        let cfg = format!(
            "default_provider = \"mock\"\n\n[[providers]]\nid = \"mock\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nmodels = [\"m\"]\ntimeout_secs = 10\n\n[retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n\n[turn]\nworker = true\n"
        );
        std::fs::write(root.join("home/config.toml"), cfg).unwrap();
        let mk = || {
            Arc::new(AppState {
                home: root.join("home"),
                token: "tok".into(),
                ws: Workspace::open(&root),
                live: Default::default(),
                portfolio: Default::default(),
            })
        };
        let a = mk();
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let app = router(a.clone());
        tokio::spawn(async move {
            let _ = axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>()).await;
        });
        let c = reqwest::Client::new();
        let v: Value =
            c.post(format!("{base}/v1/sessions")).bearer_auth("tok").send().await.unwrap().json().await.unwrap();
        let sid = v["id"].as_str().unwrap().to_string();
        let mut resp = c
            .post(format!("{base}/v1/sessions/{sid}/turn"))
            .bearer_auth("tok")
            .json(&json!({"input": "고를 게 있어", "origin": "screen-a"}))
            .send()
            .await
            .unwrap();
        let mut buf = String::new();
        read_until(&mut resp, &mut buf, "event: tool/call").await;
        assert!(worker::registry_path(&root.join("home"), &sid).exists(), "레지스트리 기록");

        // 새 데몬 상태(재시작 가정)가 생존 워커에 재연결한다
        let b = mk();
        spawn_recovery(b.clone());
        let reattached = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(l) = b.live.lock().unwrap().get(&sid).cloned()
                    && worker::handle(&l).is_some()
                {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap_or(false);
        assert!(reattached, "새 데몬이 워커에 재연결한다");
        // 턴이 도는 중에도 /view는 스냅샷으로 바로 응답해야 한다 — 잠금을 기다리면 리로드한 화면이 빈 채로 멈춘다.
        let live_b = b.live.lock().unwrap().get(&sid).cloned().unwrap();
        let view = tokio::time::timeout(Duration::from_secs(2), view_now(&live_b))
            .await
            .expect("view가 턴 잠금을 기다리지 않는다");
        assert!(view.to_string().contains("고를 게 있어"), "복구 시점까지의 대화가 스냅샷에 있다: {view}");
        // 화면의 close 는 워커 턴이 도는 세션을 열린 목록에서 빼지 않는다.
        let old_pid = worker::handle(&live_b).expect("복구한 워커 손잡이").pid;
        let closed = close(State(b.clone()), UrlPath(sid.clone())).await.unwrap().0;
        assert_eq!(closed["running"], json!(true), "워커 턴은 닫아도 잊지 않는다: {closed}");
        assert!(
            Arc::ptr_eq(&b.live.lock().unwrap().get(&sid).cloned().unwrap(), &live_b),
            "같은 세션이 그대로 열려 있다"
        );
        // 다른 길로 목록에서 빠져도 세션을 여는 순간 같은 워커에 다시 붙는다 — 타이밍 의존 없음.
        b.live.lock().unwrap().remove(&sid);
        let (_, live_b) = b.live(Some(&sid), &Choice::default(), true).unwrap();
        assert!(worker::handle(&live_b).is_some_and(|h| h.pid == old_pid), "여는 즉시 워커에 붙는다");
        assert!(live_b.cancel.lock().unwrap().is_some(), "다시 붙은 세션은 busy 로 보인다 (409 대신 대기)");
        assert_eq!(turn_counts(&b), (1, 0), "워커 턴은 도는 턴이지만 재시작에 끊기지 않는다");
        let (_, again) = b.live(Some(&sid), &Choice::default(), true).unwrap();
        assert!(Arc::ptr_eq(&again, &live_b), "다시 열어도 같은 세션");
        let holders =
            b.live.lock().unwrap().values().filter(|l| worker::handle(l).is_some_and(|h| h.pid == old_pid)).count();
        assert_eq!(holders, 1, "같은 워커에 두 번 붙지 않는다");
        // 질문 답으로 턴을 끝내면 복구가 워커가 남긴 로그를 다시 읽어야 한다.
        let wh = worker::handle(&live_b).expect("재연결된 워커 손잡이");
        assert!(
            wh.send_control(json!({"type": "answer", "id": "q1", "answers": [{"selected": ["A"]}]})).await,
            "답이 워커로 전달된다"
        );
        let ended = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if live_b.runner.try_lock().is_ok() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap_or(false);
        assert!(ended, "턴이 끝나 잠금이 풀린다");
        let view2 = tokio::time::timeout(Duration::from_secs(2), view_now(&live_b)).await.expect("턴 뒤 view");
        assert!(view2.to_string().contains("got:"), "워커가 남긴 답을 다시 읽었다: {view2}");
        // 테스트 워커를 거둔다 — 안 하면 detached 워커가 질문 대기로 남아 새어 나간다.
        let wh = b.live.lock().unwrap().get(&sid).cloned().and_then(|l| worker::handle(&l));
        if let Some(wh) = wh {
            worker::cancel(&wh).await;
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn recovery_reloads_log_when_worker_dies() {
        let bin = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/xita");
        let Ok(bin) = bin.canonicalize() else {
            eprintln!("skip: xita binary not built");
            return;
        };
        unsafe { std::env::set_var("XITA_WORKER_BIN", &bin) };
        let root = std::env::temp_dir().join(format!("xita-worker-die-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        let port = mock_llm_hang_after_answer().await;
        let cfg = format!(
            "default_provider = \"mock\"\n\n[[providers]]\nid = \"mock\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nmodels = [\"m\"]\ntimeout_secs = 10\n\n[retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n\n[turn]\nworker = true\n"
        );
        std::fs::write(root.join("home/config.toml"), cfg).unwrap();
        let mk = || {
            Arc::new(AppState {
                home: root.join("home"),
                token: "tok".into(),
                ws: Workspace::open(&root),
                live: Default::default(),
                portfolio: Default::default(),
            })
        };
        let a = mk();
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let app = router(a.clone());
        tokio::spawn(async move {
            let _ = axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>()).await;
        });
        let c = reqwest::Client::new();
        let v: Value =
            c.post(format!("{base}/v1/sessions")).bearer_auth("tok").send().await.unwrap().json().await.unwrap();
        let sid = v["id"].as_str().unwrap().to_string();
        let mut resp = c
            .post(format!("{base}/v1/sessions/{sid}/turn"))
            .bearer_auth("tok")
            .json(&json!({"input": "고를 게 있어", "origin": "screen-a"}))
            .send()
            .await
            .unwrap();
        let mut buf = String::new();
        read_until(&mut resp, &mut buf, "event: tool/call").await;

        // 재시작 가정: 새 데몬이 생존 워커에 재연결한다.
        let b = mk();
        spawn_recovery(b.clone());
        let reattached = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(l) = b.live.lock().unwrap().get(&sid).cloned()
                    && worker::handle(&l).is_some()
                {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap_or(false);
        assert!(reattached, "새 데몬이 워커에 재연결한다");
        let live_b = b.live.lock().unwrap().get(&sid).cloned().unwrap();
        let wh = worker::handle(&live_b).expect("재연결된 워커 손잡이");
        // 답 → 워커가 도구 결과를 로그에 남김 → 두 번째 모델 요청은 매달림. 그 틈에 워커를 강제 종료한다.
        assert!(
            wh.send_control(json!({"type": "answer", "id": "q1", "answers": [{"selected": ["사망경로표식"]}]})).await,
            "답이 워커로 전달된다"
        );
        let log = root.join("home/sessions").join(&sid).join("session.v1.jsonl");
        let logged = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if std::fs::read_to_string(&log).unwrap_or_default().contains("사망경로표식") {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap_or(false);
        assert!(logged, "워커가 답을 로그에 남겼다");
        unsafe { libc::kill(wh.pid as i32, libc::SIGKILL) };
        let ended = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if live_b.runner.try_lock().is_ok() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap_or(false);
        assert!(ended, "워커 사망 뒤 잠금이 풀린다");
        // 사망 경로에서도 워커가 남긴 로그를 다시 읽어야 한다 — 복구 시점엔 없던 도구 결과 줄이 화면에 보여야 한다.
        let view = tokio::time::timeout(Duration::from_secs(2), view_now(&live_b)).await.expect("사망 뒤 view");
        assert!(view.to_string().contains("ask_user Ok"), "사망 뒤에도 워커가 남긴 답을 다시 읽었다: {view}");
        assert!(!worker::registry_path(&root.join("home"), &sid).exists(), "레지스트리 정리");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod session_list_tests {
    use super::*;

    #[tokio::test]
    async fn sessions_list_is_newest_used_first() {
        let root = std::env::temp_dir().join(format!("xita-sesslist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let sessions = home.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        // 만든 순서(id)와 마지막 사용 순서를 다르게 해, 사용 최신순으로 정렬되는지 본다.
        let base = std::time::SystemTime::now();
        for (id, age_secs) in [("aaa-old", 300u64), ("bbb-mid", 100), ("ccc-new", 10)] {
            let dir = sessions.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            let log = dir.join("session.v1.jsonl");
            std::fs::write(&log, "{\"seq\":0,\"type\":\"user/message\",\"text\":\"hi\"}\n").unwrap();
            let t = base - std::time::Duration::from_secs(age_secs);
            std::fs::File::options().write(true).open(&log).unwrap().set_modified(t).unwrap();
        }
        let st: Shared = Arc::new(AppState {
            home: home.clone(),
            token: "tok".into(),
            ws: Workspace::open(&root),
            live: Default::default(),
            portfolio: Default::default(),
        });
        let rows = list_sessions(State(st), Query(SessionsQuery { dir: None })).await.0;
        let ids: Vec<&str> = rows["sessions"].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["ccc-new", "bbb-mid", "aaa-old"], "마지막 사용 최신순");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod listen_tests {
    use super::*;

    #[test]
    fn tailscale_range_is_cgnat_only() {
        assert!(is_tailscale("100.101.2.3".parse().unwrap()));
        assert!(is_tailscale("100.64.0.1".parse().unwrap()));
        assert!(!is_tailscale("100.128.0.1".parse().unwrap()));
        assert!(!is_tailscale("192.168.0.10".parse().unwrap()));
    }
}

#[cfg(test)]
mod remote_cwd_tests {
    use super::*;

    /* 원격 제품 채팅 폴더 (2026-12-03) — 원격 요청은 등록된 제품 폴더만 cwd 로 받고 임의 경로는 workspace 루트.
     * 같은 맥 요청은 전처럼 아무 폴더나 받는다. 제품 내 채팅이 전역으로 잡히던 회귀를 잡는다. */
    #[tokio::test]
    async fn remote_session_honors_registered_product_folder_only() {
        let root = std::env::temp_dir().join(format!("xita-remote-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        let repo = root.join("myapp");
        let other = root.join("other");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(
            root.join("home/config.toml"),
            "default_provider = \"mock\"\n\n[[providers]]\nid = \"mock\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"m\"]\ntimeout_secs = 10\n",
        )
        .unwrap();
        let ws = Workspace::open(&root);
        let mut p = xita_domain::Doc::default();
        p.set("name", "MyApp");
        p.set("repo_path", repo.display().to_string());
        ws.upsert("product", "myapp", p).unwrap();
        let st = Arc::new(AppState {
            home: root.join("home"),
            token: "tok".into(),
            ws,
            live: Default::default(),
            portfolio: Default::default(),
        });
        let cwd_of =
            |id: &str| PathBuf::from(std::fs::read_to_string(root.join("home/sessions").join(id).join("cwd")).unwrap());

        // 원격 + 등록 제품 폴더 → 그 폴더에서 연다
        let (id, _) = st.open(&Open { cwd: Some(repo.clone()), ..Default::default() }, false).unwrap();
        assert_eq!(cwd_of(&id).canonicalize().unwrap(), repo.canonicalize().unwrap());
        // 원격 + 등록 안 된 임의 폴더 → workspace 루트 (보안 유지)
        let (id2, _) = st.open(&Open { cwd: Some(other.clone()), ..Default::default() }, false).unwrap();
        assert_eq!(cwd_of(&id2).canonicalize().unwrap(), root.canonicalize().unwrap());
        // 같은 맥 + 제품 폴더 → 그 폴더 (기존 동작 그대로)
        let (id3, _) = st.open(&Open { cwd: Some(repo.clone()), ..Default::default() }, true).unwrap();
        assert_eq!(cwd_of(&id3).canonicalize().unwrap(), repo.canonicalize().unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }
}
