//! `xita` — 에이전트 CLI.
//!
//! - `xita` / `xita chat`: 터미널이면 TUI, 아니면 줄 단위 대화
//! - `xita run "..."`: 한 번 묻고 끝 (`--json` 이면 NDJSON 이벤트)
//! - `xita models`, `xita efforts`, `xita config`, `xita sessions`
//! - xitad 가 떠 있으면 턴은 데몬에서 돈다 (권한이 Xita 하나로 모인다). `--local` 이면 이 프로세스에서.

mod backend;
mod clip;
mod commands;
mod graphics;
mod mermaid_svg;
mod metrics;
mod render;
mod theme;
mod tui;
mod update;
mod worker;

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use backend::Backend;
use clap::{Args, Parser, Subcommand};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};
use xita_harness::commands::Summary;
use xita_harness::config::{self, Layers};
use xita_harness::tr;
use xita_llm::Effort;
use xita_loop::{AgentEvent, Cancel};

#[derive(Parser)]
#[command(name = "xita", version = release_version(), about = "XITA agent CLI")]
struct Cli {
    #[command(flatten)]
    opts: Opts,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Args, Clone, Default)]
pub struct Opts {
    /// provider id (설정의 [[providers]] id)
    #[arg(long, short, global = true)]
    provider: Option<String>,
    /// 모델 이름 (`xita models` 로 본다). `provider/model` 로 주면 그 provider 의 모델을 고른다
    #[arg(long, short, global = true)]
    model: Option<String>,
    /// 추론 강도: none|low|medium|high|xhigh|max|ultra (지원하지 않으면 한 단계씩 낮춰 요청)
    #[arg(long, short, global = true, value_parser = parse_effort)]
    effort: Option<Effort>,
    /// $XITA_HOME/profiles/<name>.toml 층을 얹는다
    #[arg(long, global = true)]
    profile: Option<String>,
    /// 맨 위에 얹을 TOML 파일 (여러 번 가능)
    #[arg(long, global = true)]
    patch: Vec<PathBuf>,
    /// 이어갈 세션 id
    #[arg(long, short, global = true)]
    session: Option<String>,
    /// xitad 에 맡기지 않고 이 프로세스에서 돈다 (`XITA_LOCAL=1` 과 같다)
    #[arg(long, global = true)]
    local: bool,
    /// 도구 권한: auto(묻지 않음) · ask(수정·명령 전에 묻기, TUI 에서만 답할 수 있다) · plan(읽기만)
    #[arg(long, global = true, value_parser = ["auto", "ask", "plan"])]
    mode: Option<String>,
}

fn parse_effort(s: &str) -> Result<Effort, String> {
    Effort::parse(s).ok_or_else(|| "none|low|medium|high|xhigh|max|ultra".into())
}

#[derive(Subcommand)]
enum Cmd {
    /// 한 번 묻고 끝낸다
    Run {
        prompt: Vec<String>,
        /// 이벤트를 NDJSON 으로 출력
        #[arg(long)]
        json: bool,
    },
    /// 데몬이 띄우는 headless 턴 워커 — 이벤트 NDJSON 파일 + 제어 unix socket (턴 실행 CLI 통일)
    TurnWorker {
        /// 턴 입력
        #[arg(long)]
        input: String,
        /// 이벤트를 남길 NDJSON 파일 (데몬이 tail 해 중계)
        #[arg(long)]
        events: PathBuf,
        /// 승인/답/steer/cancel 을 받을 unix socket 경로
        #[arg(long)]
        control: PathBuf,
        /// 턴에 붙일 그림 (데몬이 세션 폴더에 쓴 JSON 배열 `[{media_type, data}]`). 워커가 읽고 지운다
        #[arg(long)]
        images: Option<PathBuf>,
    },
    /// 대화 (터미널이면 TUI). 말을 주면 시작하자마자 보낸다 (예: `xita chat "/work <id>"`)
    Chat { first: Vec<String> },
    /// provider 와 모델 목록
    Models {
        /// provider 에 직접 물어본다 (/models)
        #[arg(long)]
        remote: bool,
        /// JSON 으로 출력 (모델별 알아낸 effort 지원 포함, 다른 앱·스크립트가 읽는다)
        #[arg(long)]
        json: bool,
    },
    /// 추론 강도(effort) 단계와 이 모델에서 알아낸 지원 여부 (`-p`·`-m` 으로 모델을 고른다)
    Efforts {
        /// 강도마다 짧은 요청을 보내 직접 확인한다 (토큰을 쓴다)
        #[arg(long)]
        probe: bool,
        /// JSON 으로 출력
        #[arg(long)]
        json: bool,
    },
    /// 합쳐진 설정을 출력
    Config,
    /// 저장된 세션 목록 (지금 폴더에서 시작한 것)
    Sessions {
        /// 모든 폴더의 세션
        #[arg(long)]
        all: bool,
    },
    /// 불러온 하네스 (규칙·스킬·훅·정책)
    Harness,
    /// provider API 키 ($XITA_HOME/auth.toml, 0600). 보통은 `xita connect` 를 쓴다 (스크립트용으로 남겨 둔다)
    #[command(hide = true)]
    Auth {
        #[command(subcommand)]
        cmd: AuthCmd,
    },
    /// provider 연결 (목록에서 고르고 이름·주소·키를 넣는다. /models 로 확인한 뒤 저장)
    Connect {
        /// 프리셋 id (zai·claude·openai·ollama·custom …). 없으면 목록에서 고른다
        preset: Option<String>,
    },
    /// 연결한 provider 해제 (없으면 목록에서 고른다)
    Disconnect { id: Option<String> },
    /// xita 웹을 브라우저로 연다 (데몬이 떠 있어야 한다)
    Web,
    /// GitHub Release 의 최신 버전으로 xita·xitad 를 바꾼다 (gh 로그인 필요)
    Update {
        /// 확인만 한다
        #[arg(long)]
        check: bool,
        /* 확인 결과 JSON (앱용)
         * 변경 전 정책: 확인 결과를 사람이 읽는 한 줄로만 내었다 — xita 데스크탑이 기계로 읽기 어려웠다.
         * 변경 후 정책: --check --json 은 앱(xita 데스크탑)이 버전 확인에 쓰는 구조화 결과를 낸다.
         * 변경 이유: 설정 화면에서 업데이트 확인·실행을 하게 (소유자 2026-11-10).
         * 영향 범위: `xita update --check` 에 --json 만 더한 것. 없으면 예전 사람용 한 줄 그대로. */
        /// 확인 결과를 JSON 으로 (xita 데스크탑 설정 화면이 쓴다)
        #[arg(long, requires = "check")]
        json: bool,
        /// 최신이어도 다시 설치 (안정으로 낮출 때도)
        #[arg(long)]
        force: bool,
        /// 베타 채널(변경마다 나오는 빌드)로 바꿔 저장한다. 없으면 저장된 채널, 그것도 없으면 깔린 버전의 채널
        #[arg(long, conflicts_with = "stable")]
        beta: bool,
        /// 안정 채널 (버전 태그만)로 바꿔 저장한다
        #[arg(long)]
        stable: bool,
    },
}

#[derive(Subcommand)]
enum AuthCmd {
    /// 키 저장. 값은 화면에 보이지 않게 입력받는다 (파이프로 넣어도 된다).
    /// 이름 없이 부르면 provider 를 골라 연결하는 화면을 띄운다 (`/connect` 와 같다)
    Set { name: Option<String> },
    /// 키 삭제
    Remove { name: String },
    /// 설정의 provider 키가 어디 있는지 (값은 보여 주지 않는다)
    List,
}

fn main() {
    let cli = Cli::parse();
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    let code = rt.block_on(async {
        match real_main(cli).await {
            Ok(code) => code,
            Err(e) => {
                // 터미널이 이미 닫혔으면(작업 터미널의 데몬이 다시 뜬 경우 등) eprintln! 은 패닉해 abort 한다. 쓰기 실패는 무시한다
                use std::io::Write;
                let _ = writeln!(std::io::stderr(), "xita: {e}");
                1
            }
        }
    });
    std::process::exit(code);
}

async fn real_main(cli: Cli) -> Result<i32, xita_harness::Error> {
    let home = config::home();
    let layers = Layers { home: home.clone(), profile: cli.opts.profile.clone(), patches: cli.opts.patch.clone() };
    xita_harness::i18n::load(&home);
    match cli.cmd.unwrap_or(Cmd::Chat { first: vec![] }) {
        Cmd::Config => {
            let merged = config::merged(&layers)?;
            config::load(&layers)?; // 검증까지 통과해야 보여준다
            print!("{}", toml::to_string_pretty(&merged)?);
            Ok(0)
        }
        Cmd::Harness => {
            let cfg = config::load(&layers)?;
            let mut kit = xita_harness::kit::load(&home, &cfg.harness_dirs)?;
            if let Ok(cwd) = std::env::current_dir() {
                kit.set_project_skills(&cwd, &cfg.project_skill_dirs);
            }
            for l in xita_harness::commands::harness_lines(&kit) {
                println!("{l}");
            }
            if let Some(text) = kit.system_text(None) {
                println!(
                    "{}",
                    tr!("--- system 에 붙는 내용 ({}자)", "--- appended to system ({} chars)", text.chars().count())
                );
                println!("{text}");
            }
            Ok(0)
        }
        /*
         * 변경 전 정책: `xita connect` 는 줄 단위로 번호를 묻고, 목록 화면은 `xita auth set`(이름 없음)으로만 열렸다.
         *   키는 `xita auth set ZAI_API_KEY` 처럼 대문자 키 이름으로 넣었고, `xita disconnect` 는 id 가 꼭 필요했다.
         * 변경 후 정책: 터미널에서 `xita connect` 는 /connect 와 같은 목록 화면을 띄운다 (프리셋을 주면 줄 단위 질문).
         *   `xita disconnect` 는 id 가 없으면 연결한 provider 목록에서 골라 해제한다. `xita auth` 는 도움말에서 숨긴다.
         * 변경 이유: 키 이름을 몰라도 연결·해제를 고르기만으로 하게 (사용자 요청).
         * 영향 범위: `xita connect`·`xita disconnect`·`xita auth set`(이름 없음은 connect 화면으로). 저장 규칙은 같다.
         */
        Cmd::Auth { cmd: AuthCmd::Set { name: None } } | Cmd::Connect { preset: None } if interactive() => {
            let lines = tui::connect_only(Backend::Setup(layers.clone()), home.clone()).await?;
            print_outcome(lines)
        }
        Cmd::Disconnect { id: None } if interactive() => {
            let lines = tui::disconnect_only(Backend::Setup(layers.clone()), home.clone()).await?;
            print_outcome(lines)
        }
        Cmd::Auth { cmd } => auth(&home, &layers, cmd),
        Cmd::Connect { preset } => connect_cmd(&home, &layers, preset).await,
        Cmd::Disconnect { id: None } => Err("provider id required when not in a terminal: xita disconnect <id>".into()),
        Cmd::Disconnect { id: Some(id) } => {
            for l in xita_harness::connect::disconnect(&home, &layers, &id)? {
                println!("{l}");
            }
            Ok(0)
        }
        Cmd::Update { check, force, beta, stable, json } => {
            let channel = match (beta, stable) {
                (true, _) => Some(update::Channel::Beta),
                (_, true) => Some(update::Channel::Stable),
                _ => None,
            };
            if let Some(ch) = channel {
                update::save_channel(&home, ch)?;
                println!("{}", tr!("앞으로 {:?} 채널로 받는다", "from now on: {:?} channel", ch));
            }
            if check {
                let ch = channel.unwrap_or_else(|| update::channel(&home));
                if json {
                    println!("{}", update::check_json(&home, ch));
                    return Ok(0);
                }
                let latest = update::latest(update::REPO, ch)?;
                println!(
                    "{}",
                    tr!(
                        "xita·xitad 지금: {}  {:?} 최신: {latest}",
                        "xita/xitad installed: {}  latest {:?}: {latest}",
                        update::version_text(),
                        ch
                    )
                );
                if let Some(app) = update::bundled_app().or_else(update::desktop_app) {
                    let mine = update::desktop_version(&app).map_or("local build".to_string(), |v| v.to_string());
                    let latest =
                        update::latest(update::DESKTOP_REPO, ch).map_or_else(|e| format!("? ({e})"), |v| v.to_string());
                    println!(
                        "{}",
                        tr!("Xita.app 지금: {mine}  최신: {latest}", "Xita.app installed: {mine}  latest: {latest}")
                    );
                }
                return Ok(0);
            }
            let home = home.clone();
            let lines = tokio::task::spawn_blocking(move || update::update(&home, channel, force)).await??;
            for l in lines {
                println!("{l}");
            }
            Ok(0)
        }
        Cmd::Web => web(&home).await,
        Cmd::Sessions { all } => {
            let here = std::env::current_dir()?;
            for s in xita_harness::commands::list_sessions(&home) {
                if all {
                    println!("{}  {}  ({})", s.id, s.title, s.cwd);
                } else if s.in_dir(&here) {
                    println!("{}  {}", s.id, s.title);
                }
            }
            Ok(0)
        }
        Cmd::Models { remote, json } => {
            let cfg = config::load(&layers)?;
            if json {
                println!("{}", commands::models_json(&cfg, &home, remote).await);
            } else {
                print!("{}", commands::models_text(&cfg, &home, remote).await);
            }
            Ok(0)
        }
        Cmd::Efforts { probe, json } => {
            let cfg = config::load(&layers)?;
            let sel =
                xita_harness::select(&cfg, cli.opts.provider.as_deref(), cli.opts.model.as_deref(), cli.opts.effort)?;
            let probed = if probe { Some(commands::efforts_probe(&cfg, &home, &sel).await?) } else { None };
            if json {
                println!("{}", commands::efforts_json(&cfg, &home, &sel, probed.as_deref()));
            } else {
                for l in commands::efforts_lines(&cfg, &home, &sel, probed.as_deref()) {
                    println!("{l}");
                }
            }
            Ok(0)
        }
        Cmd::Run { prompt, json } => {
            let prompt = prompt.join(" ");
            if prompt.trim().is_empty() {
                return Err("prompt is empty".into());
            }
            let backend = Backend::connect(&cli.opts, &layers, cli.opts.local).await?;
            let cancel = Cancel::default();
            spawn_ctrl_c(Arc::new(Mutex::new(cancel.clone())));
            let s = line_turn(&backend, &prompt, json, &cancel, &mut None::<(String, String)>).await;
            backend.shutdown().await;
            Ok(if s?.reason == "Completed" { 0 } else { 2 })
        }
        Cmd::TurnWorker { input, events, control, images } => {
            worker::run(&cli.opts, &layers, &input, events, control, images).await
        }
        Cmd::Chat { first } => {
            let first = (!first.is_empty()).then(|| first.join(" "));
            let backend = Backend::connect(&cli.opts, &layers, cli.opts.local).await?;
            backend.refresh_model_lists_in_background();
            update::check_in_background(home.clone());
            if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                if let Some(r) = tui::run(backend, home.clone(), first).await? {
                    let note = if r.update { Some(update_before_reload(&home).await) } else { None };
                    return Err(reexec(&r, note.as_deref()).into());
                }
                return Ok(0);
            }
            let code = line_chat(&backend).await;
            backend.shutdown().await;
            code
        }
    }
}

fn auth(home: &std::path::Path, layers: &Layers, cmd: AuthCmd) -> Result<i32, xita_harness::Error> {
    use xita_harness::secrets;
    match cmd {
        AuthCmd::Set { name: None } => return Err("key name required: xita auth set <NAME>".into()),
        AuthCmd::Set { name: Some(name) } => {
            let value = read_secret(&format!("{name}: "))?;
            if value.is_empty() {
                return Err("empty value; nothing saved".into());
            }
            secrets::store(home, &name, Some(&value))?;
            println!("{}", tr!("{name} 저장: {}", "{name} saved: {}", secrets::path(home).display()));
        }
        AuthCmd::Remove { name } => {
            secrets::store(home, &name, None)?;
            println!("{}", tr!("{name} 삭제 ({})", "{name} removed ({})", secrets::path(home).display()));
        }
        AuthCmd::List => {
            let cfg = config::load(layers)?;
            let mut names: Vec<String> = cfg.providers.iter().filter_map(|p| p.api_key_env.clone()).collect();
            names.extend(secrets::names(home));
            names.sort();
            names.dedup();
            let mut env_only = false;
            for n in names {
                let used: Vec<&str> = cfg
                    .providers
                    .iter()
                    .filter(|p| p.api_key_env.as_deref() == Some(n.as_str()))
                    .map(|p| p.id.as_str())
                    .collect();
                let found = secrets::lookup(home, &n).map(|(_, s)| s);
                env_only |= found == Some(secrets::Source::Env);
                println!(
                    "{n}  {}  ({})",
                    found.map_or(xita_harness::i18n::t("없음", "missing"), secrets::Source::as_str),
                    if used.is_empty() {
                        xita_harness::i18n::t("쓰는 provider 없음", "unused").into()
                    } else {
                        used.join(", ")
                    }
                );
            }
            if env_only {
                println!(
                    "{}",
                    xita_harness::i18n::t(
                        "※ 환경변수 키는 이 셸에서만 보인다. xitad(앱·데몬)에서도 쓰려면 `xita auth set <이름>` 으로 저장한다.",
                        "※ env keys are visible only in this shell. To use them from xitad (app/daemon), save with `xita auth set <NAME>`."
                    )
                );
            }
        }
    }
    Ok(0)
}

/// 터미널이면 입력을 화면에 보이지 않게 받는다
/// 터미널에서 묻는 `xita connect`. TUI 의 /connect 와 같은 순서·검증.
async fn connect_cmd(
    home: &std::path::Path,
    layers: &Layers,
    preset: Option<String>,
) -> Result<i32, xita_harness::Error> {
    use xita_harness::connect::{self, KeyNeed};
    let ask = |prompt: &str, default: &str| -> Result<String, xita_harness::Error> {
        if default.is_empty() {
            eprint!("{prompt}: ");
        } else {
            eprint!("{prompt} [{default}]: ");
        }
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        let v = line.trim();
        Ok(if v.is_empty() { default.to_string() } else { v.to_string() })
    };
    let preset = match preset {
        Some(p) => connect::preset(&p).ok_or_else(|| format!("unknown preset: {p}"))?,
        None => {
            for (i, p) in connect::PRESETS.iter().enumerate() {
                eprintln!("  {}. {} ({})", i + 1, p.name, p.id);
            }
            let pick = ask("provider", "1")?;
            let n: usize = pick.parse().map_err(|_| format!("pick a number 1-{}", connect::PRESETS.len()))?;
            connect::PRESETS.get(n.wrapping_sub(1)).ok_or("out of range")?
        }
    };
    let id = ask("profile name", preset.id)?;
    connect::check_name(&id)?;
    let api = if preset.api.is_empty() {
        for (i, (a, about)) in connect::APIS.iter().enumerate() {
            eprintln!("  {}. {a} — {about}", i + 1);
        }
        let n: usize = ask("protocol", "1")?.parse().map_err(|_| "pick a number")?;
        connect::APIS.get(n.wrapping_sub(1)).ok_or("out of range")?.0.to_string()
    } else {
        preset.api.to_string()
    };
    let cli = config::is_cli_api(preset.api);
    let base_url = if cli { String::new() } else { connect::check_url(&ask("base URL", preset.base_url)?)? };
    let key = if cli || preset.key == KeyNeed::None {
        None
    } else {
        eprintln!("  {}", preset.key_hint);
        Some(read_secret("API key (Enter keeps a saved key): ")?).filter(|k| !k.is_empty())
    };
    let cfg = config::load(layers)?;
    let draft = connect::Draft { preset: preset.id.into(), id, api, base_url, key };
    let done = connect::connect(home, &cfg, &draft).await?;
    for l in done.lines {
        println!("{l}");
    }
    println!("use it: /models {}/{}", done.id, done.model);
    Ok(0)
}

fn interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// 화면을 닫은 뒤 결과 줄을 터미널에 남긴다 (`!` 로 시작하면 실패)
fn print_outcome(lines: Vec<String>) -> Result<i32, xita_harness::Error> {
    let failed = lines.iter().any(|l| l.starts_with('!'));
    for l in lines {
        println!("{l}");
    }
    Ok(i32::from(failed))
}

fn read_secret(prompt: &str) -> Result<String, xita_harness::Error> {
    let tty = std::io::stdin().is_terminal();
    if tty {
        eprint!("{prompt}");
        let _ = std::process::Command::new("stty").arg("-echo").stdin(std::process::Stdio::inherit()).status();
    }
    let mut line = String::new();
    let res = std::io::stdin().read_line(&mut line);
    if tty {
        let _ = std::process::Command::new("stty").arg("echo").stdin(std::process::Stdio::inherit()).status();
        eprintln!();
    }
    res?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// 터미널이 아닐 때 (파이프·스크립트)
async fn line_chat(backend: &Backend) -> Result<i32, xita_harness::Error> {
    let via = if backend.is_remote() { " · xitad" } else { "" };
    let view = backend.view().await?;
    eprintln!("xita · {}{via} · session {} · /exit", view.status_line, view.status.session);
    let current = Arc::new(Mutex::new(Cancel::default()));
    spawn_ctrl_c(current.clone());
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut effort_noted: Option<(String, String)> = None;
    while let Some(line) = lines.next_line().await? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "/exit" || line == "/quit" {
            break;
        }
        if line.starts_with('/') || line.starts_with('!') {
            let res = backend.command(line).await;
            for l in &res.lines {
                eprintln!("{l}");
            }
            // 사용자 정의 명령·`/go` 는 펼친 글을 이어서 보낸다
            if let Some(text) = res.submit {
                let cancel = Cancel::default();
                *current.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = cancel.clone();
                if let Err(e) = line_turn(backend, &text, false, &cancel, &mut effort_noted).await {
                    eprintln!("! {e}");
                }
            }
            continue;
        }
        let cancel = Cancel::default();
        *current.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = cancel.clone();
        if let Err(e) = line_turn(backend, line, false, &cancel, &mut effort_noted).await {
            eprintln!("! {e}");
        }
    }
    Ok(0)
}

/*
 * 변경 전 정책: 줄 단위 모드(`xita run`, 파이프 입력)는 끝에 단계·토큰·ctx·전체 시간만 찍고, `--json` summary 도 elapsed_ms 뿐이었다.
 * 변경 후 정책: TUI 와 같은 metrics::Turn 으로 TPS·TTFT 를 재서 사람용 줄에 `TPS · TTFT` 를, JSON summary 에 `tps`·`ttft_ms` 를 넣는다.
 *   모르는 값(출력 토큰 없음, 텍스트 없음)은 사람용 줄에서 빼고 JSON 에서는 null 로 둔다.
 * 변경 이유: 스크립트·비교 실행에서도 모델 속도를 보려고.
 * 영향 범위: line_turn 의 stderr 요약 줄과 `--json` 마지막 summary 객체(키 추가만, 기존 키 그대로).
 */
async fn line_turn(
    backend: &Backend,
    input: &str,
    json: bool,
    cancel: &Cancel,
    effort_noted: &mut Option<(String, String)>,
) -> Result<Summary, xita_harness::Error> {
    let started = std::time::Instant::now();
    let turn = Arc::new(Mutex::new(metrics::Turn::start(started)));
    let t = turn.clone();
    let emit: xita_loop::SharedEmit = Arc::new(move |e: AgentEvent| {
        t.lock().unwrap_or_else(std::sync::PoisonError::into_inner).on_event(&e, std::time::Instant::now());
        if json { print_json(&e) } else { print_human(&e) }
    });
    let s = backend.turn(input, vec![], emit, cancel).await?;
    let ms = started.elapsed().as_millis();
    let mut t = turn.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    t.finish(std::time::Instant::now(), Some(&s.usage));
    let (tps, ttft) = (t.tps(), t.ttft());
    if json {
        println!(
            "{}",
            json!({"type": "summary", "session": s.session, "provider": s.provider, "model": s.model,
                "api": s.api, "effort": s.effort, "effort_sent": s.effort_downgrade.as_ref().map(|(_, sent)| sent),
                "reason": s.reason, "steps": s.steps,
                "input_tokens": s.usage.input_tokens, "output_tokens": s.usage.output_tokens,
                "cache_read_tokens": s.usage.cache_read_tokens, "cache_write_tokens": s.usage.cache_write_tokens, "context_used": s.context_used,
                "context_window": s.context_window, "compacted": s.compacted.is_some(), "elapsed_ms": ms,
                "tps": tps.map(|v| (v * 10.0).round() / 10.0), "ttft_ms": ttft.map(|d| d.as_millis()),
                "cost_usd": s.usage.cost_usd,
                "via": if backend.is_remote() { "xitad" } else { "local" }})
        );
    } else {
        println!();
        // 다운그레이드 안내는 같은 쌍으로 턴마다 반복하지 않는다 (처음·바뀔 때만)
        if s.effort_downgrade != *effort_noted {
            *effort_noted = s.effort_downgrade.clone();
            if let Some((want, sent)) = &s.effort_downgrade {
                eprintln!(
                    "\x1b[2m{}\x1b[0m",
                    tr!("[effort {want} 미지원 → {sent} 로 요청]", "[effort {want} unsupported → requested {sent}]")
                );
            }
        }
        if let Some((n, before, after)) = s.compacted {
            eprintln!("\x1b[2m[compacted {n} messages: ~{before} → ~{after} tokens]\x1b[0m");
        }
        let speed: String =
            [tps.map(|v| format!("TPS {v:.1} · ")), ttft.map(|d| format!("TTFT {} · ", metrics::duration(d)))]
                .into_iter()
                .flatten()
                .collect();
        eprintln!(
            "\x1b[2m[{} · steps {} · in {} / out {} / cache {}{} · ctx {}% · {}{:.1}s · {}{}]\x1b[0m",
            s.reason,
            s.steps,
            s.usage.input_tokens,
            s.usage.output_tokens,
            s.usage.cache_read_tokens,
            s.usage.cost_usd.map(|c| format!(" · {}", metrics::money(c))).unwrap_or_default(),
            s.context_used * 100 / s.context_window.max(1),
            speed,
            ms as f64 / 1000.0,
            s.session,
            if backend.is_remote() { " · xitad" } else { "" }
        );
    }
    Ok(s)
}

fn spawn_ctrl_c(current: Arc<Mutex<Cancel>>) {
    tokio::spawn(async move {
        while tokio::signal::ctrl_c().await.is_ok() {
            current.lock().unwrap_or_else(std::sync::PoisonError::into_inner).cancel();
        }
    });
}

fn print_human(e: &AgentEvent) {
    match e {
        AgentEvent::Text(t) => {
            print!("{t}");
            std::io::stdout().flush().ok();
        }
        AgentEvent::ToolCall(c) => eprintln!("\x1b[2m→ {} {}\x1b[0m", c.name, c.arguments),
        AgentEvent::ToolResult { name, outcome, content, .. } => {
            eprintln!("\x1b[2m← {name} {outcome:?} ({} chars)\x1b[0m", content.chars().count())
        }
        AgentEvent::StopBlocked { reason } => {
            eprintln!("\x1b[2m↺ stop hook: {}\x1b[0m", reason.lines().next().unwrap_or_default())
        }
        AgentEvent::ApprovalRequest { name, summary, .. } => eprintln!(
            "\x1b[33m? {name} needs approval (declined: answer approvals in the TUI, or use --mode auto)\n  {}\x1b[0m",
            summary.replace('\n', "\n  ")
        ),
        AgentEvent::RequestError { attempt, code, message } => {
            eprintln!("\x1b[33m! attempt {attempt} {code:?}: {}\x1b[0m", message.chars().take(200).collect::<String>())
        }
        AgentEvent::Notice { text } => {
            eprintln!("\x1b[2m{text}\x1b[0m")
        }
        AgentEvent::Fallback { from, to, .. } => {
            eprintln!("\x1b[33m↪ {from} failed · continuing with {to} (partial answer above is discarded)\x1b[0m")
        }
        AgentEvent::Retry { delay_ms, .. } => {
            eprintln!(
                "\x1b[33m↻ retrying in {:.1}s (partial answer above is discarded)\x1b[0m",
                *delay_ms as f64 / 1000.0
            )
        }
        _ => {}
    }
}

fn print_json(e: &AgentEvent) {
    println!("{}", e.to_json());
}

/*
 * 변경 전 정책: 새 바이너리·설정·하네스·MCP 를 반영하려면 xita 를 끝내고 `xita -s <세션>` 으로 다시 열어야 했다.
 * 변경 후 정책: TUI 의 /reload 가 같은 인자에 세션(-s)과 지금 모드(--mode)를 붙여 자기 자신을 다시 실행(exec)한다.
 *   새 프로세스가 같은 세션의 대화를 다시 불러와 보여 준다.
 * 변경 이유: 업데이트·설정 변경 뒤 대화를 끊지 않고 이어가게 (resume 과 같다, 사용자 요청).
 * 영향 범위: /reload 를 고른 TUI. 로컬 실행이면 그 세션의 백그라운드 작업은 끝난다(종료와 같다).
 */
/*
 * 변경 전 정책: 업데이트하려면 xita 를 끝내고 `xita update` 를 친 뒤 `xita -s <세션>` 으로 다시 열어야 했다.
 * 변경 후 정책: TUI 의 /update 가 화면을 닫고 `xita update` 와 같은 일을 한 뒤(진행은 터미널에 찍는다), 새 바이너리로 같은 세션·모드를
 *   다시 띄운다. 결과(새 버전 또는 이미 최신, 실패 사유)는 다시 뜬 화면 첫머리에 한 줄로 보인다. 업데이트가 실패해도 세션은 다시 연다.
 * 변경 이유: 다른 맥에서 테스트하며 자주 받는데, 끝내고 업데이트하고 다시 여는 세 단계를 한 번에 (사용자 요청).
 * 영향 범위: /update 를 고른 TUI. 업데이트 자체는 `xita update` 와 같다 (데몬에 도는 대화가 있으면 데몬은 다시 띄우지 않는다).
 */
async fn update_before_reload(home: &std::path::Path) -> String {
    println!("{}", tr!("xita 업데이트 중…", "updating xita…"));
    let h = home.to_path_buf();
    let res = tokio::task::spawn_blocking(move || update::update(&h, None, false)).await;
    match res {
        Ok(Ok(lines)) => {
            for l in &lines {
                println!("{l}");
            }
            // 버전은 다시 뜬 새 바이너리가 붙인다. 여기서는 업데이트가 남긴 마지막 줄만 넘긴다
            lines.last().cloned().unwrap_or_default()
        }
        Ok(Err(e)) => {
            eprintln!("{e}");
            tr!("업데이트하지 못함: {e}", "update failed: {e}")
        }
        Err(e) => tr!("업데이트하지 못함: {e}", "update failed: {e}"),
    }
}

fn reexec(r: &tui::Reload, updated: Option<&str>) -> String {
    use std::os::unix::process::CommandExt;
    let mut args: Vec<String> = Vec::new();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "-s" | "--session" | "--mode" => {
                it.next();
            }
            _ if a.starts_with("--session=") || a.starts_with("--mode=") => {}
            _ => args.push(a),
        }
    }
    let mut pre = vec!["-s".to_string(), r.session.clone()];
    if !r.mode.is_empty() {
        pre.extend(["--mode".to_string(), r.mode.clone()]);
    }
    pre.extend(args);
    let exe = std::env::current_exe().unwrap_or_else(|_| "xita".into());
    // 성공하면 돌아오지 않는다
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(&pre).env(tui::RELOADED_ENV, "1");
    if let Some(note) = updated {
        cmd.env(tui::UPDATED_ENV, note);
    }
    let err = cmd.exec();
    format!("reload: {}: {err}", exe.display())
}

/*
 * 변경 전 정책: xita 웹은 꺼진 TS 서버(3333)에 있었고 CLI 에서 여는 길이 없었다.
 * 변경 후 정책: `xita web` 이 데몬(`XITA_DAEMON`, 기본 4317)의 `/app/` 을 `#token=…` 을 붙여 브라우저로 연다.
 *   토큰은 주소 조각(#)이라 서버로 가지 않고, 터미널에도 찍지 않는다.
 * 변경 이유: xita 데스크탑과 같은 현황·관리 화면을 브라우저에서도 쓰게.
 * 영향 범위: 새 서브커맨드만.
 */
/// `--version`: 릴리스 빌드면 `0.1.0-beta.N`, 소스 빌드면 Cargo 버전 (`xita update` 가 비교하는 것과 같은 값)
const fn release_version() -> &'static str {
    match option_env!("XITA_RELEASE") {
        Some(v) => v,
        None => env!("CARGO_PKG_VERSION"),
    }
}

async fn web(home: &std::path::Path) -> Result<i32, xita_harness::Error> {
    // xita 데스크탑 설정에서 xita 웹을 꺼 두었으면 열지 않는다 (데몬도 막는다)
    if !xita_harness::settings::load(home).web_enabled() {
        eprintln!(
            "{}",
            tr!(
                "xita 웹이 꺼져 있다. xita 데스크탑 › 설정 › xita 웹에서 켠다",
                "the web console is turned off. Turn it on in xita 데스크탑 › Settings › xita 웹"
            )
        );
        return Ok(1);
    }
    let base = std::env::var("XITA_DAEMON").unwrap_or_else(|_| "http://127.0.0.1:4317".into());
    let base = base.trim_end_matches('/').to_string();
    let alive = reqwest::Client::new()
        .get(format!("{base}/health"))
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await
        .is_ok_and(|r| r.status().is_success());
    if !alive {
        eprintln!(
            "{}",
            tr!(
                "데몬({base})이 떠 있지 않다. Xita 앱을 열거나 `xitad install` 로 띄운다",
                "the daemon ({base}) is not running. Open the Xita app or run `xitad install`"
            )
        );
        return Ok(1);
    }
    let Ok(token) = std::fs::read_to_string(home.join("daemon.token")) else {
        eprintln!("{}", tr!("데몬 토큰 파일이 없다 (xitad token)", "no daemon token file (xitad token)"));
        return Ok(1);
    };
    let url = format!("{base}/app/#token={}", token.trim());
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let ok = std::process::Command::new(opener).arg(&url).status().is_ok_and(|s| s.success());
    if ok {
        println!("{}", tr!("xita 웹을 열었다: {base}/app/", "opened the web console: {base}/app/"));
        Ok(0)
    } else {
        eprintln!("{}", tr!("브라우저를 열지 못했다", "could not open a browser"));
        Ok(1)
    }
}
