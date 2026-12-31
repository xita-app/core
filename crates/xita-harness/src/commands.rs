//! 슬래시 명령과 화면용 요약. CLI(TUI·줄 단위)와 xitad 가 같이 쓴다.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use xita_llm::Effort;
use xita_session::Event;

use crate::config::Config;
use crate::{Runner, Selection, TurnOutcome, opencode_free, remote_models};

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct CommandResult {
    pub lines: Vec<String>,
    pub exit: bool,
    pub clear_screen: bool,
    /// 세션이 바뀌어 화면 기록을 새로 그려야 함
    pub session_changed: bool,
    /// 바뀐 뒤의 세션 id (`session_changed` 일 때)
    #[serde(default)]
    pub session: Option<String>,
    /// TUI 가 띄울 선택기. 있으면 TUI 는 `lines` 대신 이걸 보여 준다 (줄 단위 모드는 `lines`).
    #[serde(default)]
    pub pick: Option<Pick>,
    /// 명령 뒤에 이어서 보낼 사용자 메시지 (사용자 정의 명령, `/go`). 화면이 보통 메시지처럼 보낸다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit: Option<String>,
    /// 입력창에 채워 둘 글 (대화 되감기 뒤 그 턴의 메시지)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill: Option<String>,
}

impl CommandResult {
    fn say(lines: impl IntoIterator<Item = String>) -> Self {
        Self { lines: lines.into_iter().collect(), ..Default::default() }
    }

    fn with_pick(mut self, pick: Pick) -> Self {
        self.pick = Some(pick);
        self
    }
}

/// 인자 없이 부른 명령의 선택지. 고르면 `"{command} {value}"` 를 실행한다.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Pick {
    pub title: String,
    pub command: String,
    pub items: Vec<PickItem>,
    /// 묶음 머리줄 (`PickItem.group` 과 같은 id). 있으면 TUI 는 묶음별로 나누고 설명을 이름 아래 줄에 둔다.
    #[serde(default)]
    pub groups: Vec<PickGroup>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PickGroup {
    pub id: String,
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PickItem {
    pub value: String,
    pub label: String,
    /// 흐리게 붙는 설명 (창 크기·키 없음·세션 id 등)
    pub detail: String,
    /// 지금 쓰는 값
    pub current: bool,
    /// 속한 묶음 id (`Pick.groups`)
    #[serde(default)]
    pub group: String,
}

/*
 * 변경 전 정책: 인자 없는 /model·/provider·/effort·/resume·/sessions 는 안내 문장만 출력하고, 바꾸려면 값을 직접 쳐야 했다.
 * 변경 후 정책: 같은 출력(줄 단위 모드용)에 선택지(`Pick`)를 같이 돌려준다. TUI 는 선택기를 띄우고 고른 값으로 명령을 다시 실행한다.
 * 변경 이유: 명령에서 선택지를 바로 골라 쓸 수 있게. 선택지를 하네스가 만들어 데몬 경유에서도 같다.
 * 영향 범위: 위 다섯 명령의 응답 (`pick` 필드 추가). 인자를 준 호출과 줄 단위 출력은 그대로다.
 */
/*
 * 변경 전 정책: 모델 선택기는 `provider/model` 을 한 줄씩 나열하고 옆에 창 크기·키 없음만 붙였다.
 * 변경 후 정책: provider 별로 묶어 머리줄(wire 형식·주소·키 상태)을 두고, 모델 이름 아래 줄에
 *   창 크기·받아 온 목록 여부·알아낸 effort 지원을 붙인다 (사용 중은 ● 표시).
 * 변경 이유: 모델이 많아져 provider 가 섞여 보이고 메타정보가 한 줄에 들어가지 않았다.
 * 영향 범위: `/models` 선택기 (TUI). 고르면 `/models provider/model` 로 바꾸는 동작은 같다.
 */
fn model_pick(runner: &Runner) -> Pick {
    let efforts = crate::effort::EffortCache::load(runner.home.join("cache").join("effort.json"));
    let mut items = Vec::new();
    let mut groups = Vec::new();
    for p in &runner.cfg.providers {
        groups.push(PickGroup { id: p.id.clone(), detail: provider_detail(p) });
        for m in &p.models {
            let current = runner.sel.provider == p.id && runner.sel.model == *m;
            let mut meta = vec![format!("ctx {}", window_text(p.window_for(m)))];
            if p.remote.0.contains(m) {
                meta.push("listed by provider".into());
            }
            let e = efforts.get(&format!("{}/{}/{m}", p.id, p.api));
            if !e.accepted.is_empty() {
                meta.push(format!("effort {}", e.accepted.iter().map(|e| e.as_str()).collect::<Vec<_>>().join("·")));
            }
            if !e.rejected.is_empty() {
                meta.push(format!("rejects {}", e.rejected.iter().map(|e| e.as_str()).collect::<Vec<_>>().join("·")));
            }
            items.push(PickItem {
                value: format!("{}/{m}", p.id),
                label: m.clone(),
                detail: meta.join(" · "),
                current,
                group: p.id.clone(),
            });
        }
    }
    Pick { title: crate::i18n::t("모델", "Models").into(), command: "/models".into(), items, groups }
}

/// 262K, 1M, 1.5M
fn window_text(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let m = format!("{:.1}", tokens as f64 / 1_000_000.0);
        format!("{}M", m.strip_suffix(".0").unwrap_or(&m))
    } else {
        format!("{}K", tokens / 1000)
    }
}

/// 묶음 머리줄: wire 형식 · 어디로 · 키 상태
fn provider_detail(p: &crate::config::ProviderSection) -> String {
    let target = match p.api.as_str() {
        "claude-cli" => format!("{} -p (subscription)", p.command.as_deref().unwrap_or("claude")),
        "opencode-cli" => format!("{} run", p.command.as_deref().unwrap_or("opencode")),
        "agy-cli" => format!("{} -p (subscription)", p.command.as_deref().unwrap_or("agy")),
        _ => p.base_url.split("://").nth(1).unwrap_or(&p.base_url).to_string(),
    };
    let mut d = format!("{} · {target}", p.api);
    if p.catalog.is_some() {
        d.push_str(" · free");
    }
    if let Some(env) = &p.api_key_env
        && crate::secrets::api_key(env).is_none()
    {
        d.push_str(&format!(" · no key ({env})"));
    }
    d
}

fn effort_pick(runner: &Runner) -> Pick {
    let s = runner.effort_support();
    let mut items: Vec<PickItem> = EFFORT_ARGS
        .iter()
        .filter_map(|v| {
            let e = Effort::parse(v)?;
            let detail = if s.accepted.contains(&e) {
                "accepted"
            } else if s.rejected.contains(&e) {
                "rejected"
            } else {
                ""
            };
            Some(PickItem {
                value: v.to_string(),
                label: v.to_string(),
                detail: detail.into(),
                current: runner.sel.effort == Some(e),
                ..Default::default()
            })
        })
        .collect();
    items.push(PickItem {
        value: "default".into(),
        label: "default".into(),
        detail: "provider default".into(),
        current: runner.sel.effort.is_none(),
        ..Default::default()
    });
    items.push(PickItem {
        value: "probe".into(),
        label: "probe".into(),
        detail: "test which levels this model accepts".into(),
        current: false,
        ..Default::default()
    });
    Pick {
        title: crate::i18n::t("추론 강도", "Reasoning effort").into(),
        command: "/effort".into(),
        items,
        ..Default::default()
    }
}

/*
 * 변경 전 정책: 세션 선택기·`/sessions` 는 모든 폴더의 세션을 최근 순으로 섞어 보여 줬다.
 * 변경 후 정책: 지금 폴더(`runner.cwd`)에서 시작한 세션만 보여 준다. `/sessions all` 은 전체를 폴더와 함께 보여 준다.
 *   `/resume <id>` 는 폴더와 상관없이 그대로 이어간다.
 * 변경 이유: 다른 폴더(테스트·다른 프로젝트)의 세션이 위를 덮어 이 프로젝트에서 한 대화를 찾을 수 없었다.
 * 영향 범위: `/sessions`·`/resume` 선택기, 자동완성 후보(`view`), `xita sessions`(`--all` 로 전체). 세션 파일은 그대로다.
 */
fn session_pick(runner: &Runner, all: bool) -> Pick {
    // 아무 말도 안 한 세션(TUI 를 열고 닫기만 한 것)은 고를 이유가 없다
    let items = list_sessions(&runner.home)
        .into_iter()
        .filter(|s| !s.empty && (all || s.in_dir(&runner.cwd)))
        .take(30)
        .map(|s| PickItem {
            current: s.id == runner.session.id,
            label: s.title,
            detail: if all { format!("{}  {}", s.id, s.cwd) } else { s.id.clone() },
            value: s.id,
            ..Default::default()
        })
        .collect();
    Pick {
        title: crate::i18n::t("세션 이어가기", "Resume session").into(),
        command: "/resume".into(),
        items,
        ..Default::default()
    }
}

/// 슬래시 명령 하나 (도움말·TUI 자동완성 공용)
#[derive(Debug, Clone, Copy)]
pub struct Spec {
    pub name: &'static str,
    /// 인자 모양. `<...>` 필수, `[...]` 선택, 빈 문자열이면 인자 없음
    pub args: &'static str,
    /// 설명 (영어)
    pub about: &'static str,
    /// 설명 (한국어)
    pub ko: &'static str,
}

impl Spec {
    /// 화면 언어에 맞는 설명
    pub fn describe(&self) -> &'static str {
        crate::i18n::t(self.ko, self.about)
    }
}

pub const COMMANDS: &[Spec] = &[
    Spec {
        name: "/models",
        args: "[provider/name | refresh]",
        about: "Pick or switch the model · refresh re-fetches lists from providers",
        ko: "모델 고르기·바꾸기 · refresh 는 provider 에서 목록을 다시 받는다",
    },
    Spec {
        name: "/connect",
        args: "",
        about: "Add a provider (LiteLLM, Ollama, Z.ai, Anthropic, custom…)",
        ko: "provider 연결 추가 (LiteLLM, Ollama, Z.ai, Anthropic, 직접 입력…)",
    },
    Spec {
        name: "/disconnect",
        args: "[id]",
        about: "Remove a provider added with /connect",
        ko: "/connect 로 추가한 provider 연결 해제",
    },
    Spec {
        name: "/effort",
        args: "[level | default | probe]",
        about: "Reasoning effort none…ultra (steps down if unsupported)",
        ko: "추론 강도 none…ultra (지원하지 않으면 한 단계씩 낮춘다)",
    },
    Spec {
        name: "/mode",
        args: "[auto | ask | plan]",
        about: "Tool permissions: auto, ask before edits/commands, plan (read-only)",
        ko: "도구 권한: auto, ask(수정·명령 전에 묻기), plan(읽기만)",
    },
    Spec { name: "/context-usage", args: "", about: "Show context usage", ko: "컨텍스트 사용량 보기" },
    Spec { name: "/cost", args: "", about: "Tokens and cost of this session", ko: "이 세션의 토큰과 비용" },
    Spec {
        name: "/context-window",
        args: "[size | default]",
        about: "Set the context window of the current model (e.g. 200k, 1m)",
        ko: "지금 모델의 컨텍스트 창 크기 정하기 (예: 200k, 1m)",
    },
    Spec {
        name: "/fallback",
        args: "[add provider/model | remove n | set … | clear | default]",
        about: "Models to continue a failed turn with, in order",
        ko: "실패한 턴을 이어서 돌릴 모델 순서",
    },
    Spec { name: "/compact", args: "", about: "Compact the conversation now", ko: "지금 대화를 압축" },
    Spec {
        name: "/checks",
        args: "",
        about: "Show verification checks and receipt freshness",
        ko: "검증 체크 목록과 영수증 신선도 보기",
    },
    Spec {
        name: "/rewind",
        args: "[turn]",
        about: "Undo file edits made by the agent (latest turn, or back to a turn)",
        ko: "에이전트가 고친 파일 되돌리기 (마지막 턴, 또는 고른 턴까지)",
    },
    Spec {
        name: "/jobs",
        args: "",
        about: "Background jobs started by the agent",
        ko: "에이전트가 띄운 백그라운드 작업",
    },
    Spec {
        name: "/agents",
        args: "[id]",
        about: "Subagent sessions of this conversation (pick one to read its transcript)",
        ko: "이 대화의 서브에이전트 세션 (id 를 주면 그 기록 보기)",
    },
    Spec { name: "/new", args: "", about: "Start a new session", ko: "새 세션 시작" },
    Spec {
        name: "/fork",
        args: "",
        about: "Copy this conversation into a new session and continue there",
        ko: "이 대화를 새 세션으로 복사해 거기서 이어가기",
    },
    Spec {
        name: "/sessions",
        args: "[all]",
        about: "Recent sessions in this folder (pick one to resume) · all = every folder",
        ko: "이 폴더의 최근 세션 (골라서 이어가기) · all = 모든 폴더",
    },
    Spec { name: "/resume", args: "[id]", about: "Resume a session", ko: "세션 이어가기" },
    Spec {
        name: "/harness",
        args: "",
        about: "Show the loaded harness (rules, skills, hooks, policy)",
        ko: "불러온 하네스 보기 (규칙·스킬·훅·정책)",
    },
    Spec {
        name: "/mcp",
        args: "",
        about: "MCP servers from config ([[mcp]]) and their tools",
        ko: "설정의 MCP 서버([[mcp]])와 그 도구",
    },
    Spec {
        name: "/memory",
        args: "",
        about: "Saved memory notes for this project and all projects",
        ko: "이 프로젝트와 모든 프로젝트에 저장된 기억",
    },
    Spec {
        name: "/permissions",
        args: "[clear [kind]]",
        about: "Kinds you allowed for good in ask mode · clear removes them",
        ko: "ask 모드에서 항상 허용한 종류 · clear 로 지우기",
    },
    Spec {
        name: "/go",
        args: "[auto | ask]",
        about: "Leave plan mode and carry out the plan (default auto)",
        ko: "plan 모드를 끝내고 계획대로 진행 (기본 auto)",
    },
    Spec {
        name: "/rename",
        args: "<title>",
        about: "Name this session (shown in /sessions and the tab title)",
        ko: "이 세션 이름 짓기 (/sessions 와 탭 제목에 보인다)",
    },
    Spec {
        name: "/work",
        args: "[id] [instructions]",
        about: "Pick an open work item of this folder's product and start on it",
        ko: "이 폴더 제품의 열린 할 일을 골라 시작 (id 뒤에 추가 지침을 붙일 수 있다)",
    },
    Spec {
        name: "/language",
        args: "[ko | en]",
        about: "Interface language (한국어 / English)",
        ko: "화면 언어 (한국어 / English)",
    },
    Spec { name: "/clear", args: "", about: "Clear the screen", ko: "화면 지우기" },
    Spec {
        name: "/reload",
        args: "",
        about: "Restart xita on this session (new binary, config, harness, MCP)",
        ko: "이 세션으로 xita 다시 시작 (새 바이너리·설정·하네스·MCP)",
    },
    Spec {
        name: "/update",
        args: "",
        about: "Quit, update xita (and Xita.app), then reopen this session",
        ko: "끝내고 xita(와 Xita.app)를 업데이트한 뒤 이 세션으로 다시 열기",
    },
    Spec { name: "/help", args: "", about: "Show commands and keys", ko: "명령과 키 보기" },
    Spec { name: "/exit", args: "", about: "Quit", ko: "끝내기" },
];

/// `/effort` 에 줄 수 있는 값
pub const EFFORT_ARGS: &[&str] = &["none", "low", "medium", "high", "xhigh", "max", "ultra", "default", "probe"];

pub fn keys() -> &'static str {
    crate::i18n::t(
        "키: Enter 보내기 · Shift+Enter/Alt+Enter/Ctrl+J 줄바꿈 · ↑↓ 줄 이동·입력 기록 · → 제안 채우기 · Shift+Tab 모드 · Ctrl+V 그림 붙이기 · @경로 첨부 · !명령 셸 실행 · 휠/PageUp·PageDown 대화 스크롤 · Esc 멈춤 · Ctrl+D 끝내기 · / 명령",
        "Keys: Enter send · Shift+Enter/Alt+Enter/Ctrl+J newline · ↑↓ move by line/history · → use suggestion · Shift+Tab mode · Ctrl+V paste image · @path attach · !command run in the shell · wheel/PageUp·PageDown scroll · Esc stop · Ctrl+D quit · / commands",
    )
}

pub fn help_lines(kit: &crate::kit::Kit) -> Vec<String> {
    let mut out: Vec<String> = COMMANDS
        .iter()
        .map(|c| {
            let usage = if c.args.is_empty() { c.name.to_string() } else { format!("{} {}", c.name, c.args) };
            format!("{usage:<34} {}", c.describe())
        })
        .collect();
    out.extend(kit.commands.iter().map(|c| format!("{:<34} {}", format!("/{} [args]", c.name), c.description)));
    out.push(keys().into());
    out
}

pub async fn run_command(runner: &mut Runner, line: &str) -> CommandResult {
    let mut parts = line.split_whitespace();
    let cmd = parts.next().unwrap_or("");
    let args: Vec<&str> = parts.collect();
    match cmd {
        "/help" | "/?" => CommandResult::say(help_lines(&runner.kit)),
        "/exit" | "/quit" => CommandResult { exit: true, ..Default::default() },
        "/reload" => CommandResult::say(vec![crate::tr!(
            "/reload 는 TUI 에서만 된다. 줄 단위 모드에서는 끝내고 `xita -s {}` 로 다시 연다",
            "/reload works in the TUI only. In line mode, quit and run `xita -s {}`",
            runner.session.id
        )]),
        "/update" => CommandResult::say(vec![crate::tr!(
            "/update 는 TUI 에서만 된다. 줄 단위 모드에서는 끝내고 `xita update` 후 `xita -s {}` 로 다시 연다",
            "/update works in the TUI only. In line mode, quit, run `xita update`, then `xita -s {}`",
            runner.session.id
        )]),
        "/clear" => CommandResult { clear_screen: true, ..Default::default() },
        "/harness" => CommandResult::say(harness_lines(&runner.kit)),
        "/memory" => CommandResult::say(memory_lines(runner)),
        "/permissions" => permissions_command(runner, &args),
        "/go" => go_command(runner, &args),
        "/rename" => rename_command(runner, &args),
        "/work" => work_command(runner, &args),
        _ if cmd.starts_with('!') => shell_command(runner, line.trim_start()[1..].trim()).await,
        "/mcp" => {
            if runner.cfg.mcp.is_empty() {
                return CommandResult::say([crate::tr!(
                    "MCP 서버가 없습니다. config.toml 에 [[mcp]] id·command(또는 url) 를 적는다",
                    "no MCP servers. Add [[mcp]] with id and command (or url) to config.toml"
                )]);
            }
            if let Err(e) = runner.start_mcp().await {
                return CommandResult::say([format!("! {e}")]);
            }
            CommandResult::say(runner.mcp.status().into_iter().map(|(id, n, err)| match err {
                None => crate::tr!("{id} · 도구 {n}개", "{id} · {n} tools"),
                Some(e) => crate::tr!("! {id} · 실패: {e}", "! {id} · failed: {e}"),
            }))
        }
        "/models" if args.first() == Some(&"refresh") => {
            let mut lines = match opencode_free::refresh_if_needed(&runner.cfg, &runner.home, true).await {
                Some(r) => {
                    opencode_free::apply(&mut runner.cfg, &runner.home);
                    report_lines(&r)
                }
                None => vec![],
            };
            lines.extend(remote_models::refresh(&runner.cfg, &runner.home).await);
            remote_models::apply(&mut runner.cfg, &runner.home);
            lines.push(crate::tr!("모델 고르기: /models", "pick a model: /models"));
            CommandResult::say(lines)
        }
        // 입력 단계가 있는 흐름이라 TUI 가 직접 띄운다. 줄 단위 모드는 터미널 명령으로 안내.
        "/connect" => CommandResult::say([crate::tr!(
            "provider 추가: TUI 에서 /connect, 또는 터미널에서 `xita connect`",
            "add a provider: /connect in the TUI, or `xita connect` in a terminal"
        )]),
        "/disconnect" => disconnect_command(runner, &args),
        /*
         * 변경 전 정책: /model 이 모델 선택·전환, /models 는 목록 출력만 했다.
         * 변경 후 정책: /models 하나로 합친다. 인자 없으면 목록(줄 단위) + 선택기(TUI), 이름을 주면 전환,
         *   refresh 는 다시 받기. /model 은 없앴다.
         * 변경 이유: 고르는 명령과 보는 명령이 갈라져 있을 이유가 없다 (사용자 요청).
         * 영향 범위: 슬래시 명령 (TUI·줄 단위·데몬 공통). `/model` 은 알 수 없는 명령이 된다.
         */
        "/models" => match args.first() {
            None => CommandResult::say(models_lines(&runner.cfg, Some(&runner.sel))).with_pick(model_pick(runner)),
            Some(arg) => {
                let (provider, model) = match arg.split_once('/') {
                    Some((p, m)) if crate::provider_section(&runner.cfg, p).is_ok() => (p.to_string(), m.to_string()),
                    _ => (runner.sel.provider.clone(), arg.to_string()),
                };
                switch(runner, Some(provider), Some(model), None)
            }
        },
        "/effort" => match args.first() {
            None => {
                let s = runner.effort_support();
                let names = |set: &std::collections::BTreeSet<Effort>| {
                    if set.is_empty() {
                        "-".to_string()
                    } else {
                        set.iter().map(|e| e.as_str()).collect::<Vec<_>>().join(", ")
                    }
                };
                CommandResult::say([
                    crate::tr!(
                        "추론 강도: {} · 바꾸기: /effort none|low|medium|high|xhigh|max|ultra|default · 확인: /effort probe",
                        "effort: {} · change: /effort none|low|medium|high|xhigh|max|ultra|default · test: /effort probe",
                        runner.sel.effort.map_or(crate::i18n::t("provider 기본값", "provider default"), Effort::as_str)
                    ),
                    crate::tr!(
                        "이 모델에서 확인됨 — 받음: {} · 거부: {}",
                        "seen on this model — accepted: {} · rejected: {}",
                        names(&s.accepted),
                        names(&s.rejected)
                    ),
                ])
                .with_pick(effort_pick(runner))
            }
            Some(&"probe") => match runner.probe_effort().await {
                Ok(rows) => CommandResult::say(rows.into_iter().map(|(e, r)| {
                    let state = match r {
                        crate::effort::ProbeResult::Supported => crate::tr!("지원", "supported"),
                        crate::effort::ProbeResult::Rejected => crate::tr!("거부", "rejected"),
                        crate::effort::ProbeResult::Unknown(m) => crate::tr!("확인 못 함 ({m})", "unknown ({m})"),
                    };
                    format!("  {:<7} {state}", e.as_str())
                })),
                Err(e) => CommandResult::say([format!("! {e}")]),
            },
            Some(&"default") => {
                // 마지막에 쓴 값을 지워 config·provider 기본값으로 돌아간다 (settings.toml 의 effort 도 지운다)
                runner.cfg.last_effort = None;
                let sel = crate::select(&runner.cfg, Some(&runner.sel.provider), Some(&runner.sel.model), None);
                match sel {
                    Ok(s) => {
                        let mut r = apply(runner, s);
                        if let Err(e) = crate::settings::update(&runner.home, |s| s.effort = None) {
                            r.lines.push(format!("! settings: {e}"));
                        }
                        r
                    }
                    Err(e) => CommandResult::say([format!("! {e}")]),
                }
            }
            Some(e) => match Effort::parse(e) {
                Some(effort) => {
                    runner.cfg.last_effort = Some(effort.as_str().to_string());
                    switch(runner, None, None, Some(effort))
                }
                None => CommandResult::say([crate::tr!(
                    "! none|low|medium|high|xhigh|max|ultra|default|probe 중 하나",
                    "! one of none|low|medium|high|xhigh|max|ultra|default|probe"
                )]),
            },
        },
        "/context-usage" => {
            let c = runner.context();
            CommandResult::say([
                crate::tr!(
                    "컨텍스트 {}{} / {} 토큰 ({}%) · 자동 압축 기준 {} · 캐시 적중 {}",
                    "context {}{} / {} tokens ({}%) · auto-compact at {} · cache hit {}",
                    if c.estimated { "~" } else { "" },
                    c.used,
                    c.window,
                    c.used * 100 / c.window.max(1),
                    c.threshold,
                    c.cache_read
                ),
                crate::tr!(
                    "모델에 보이는 메시지 {}개 · 세션 {}",
                    "{} messages visible to the model · session {}",
                    runner.session.messages().len(),
                    runner.session.id
                ),
            ])
        }
        "/context-window" => context_window_command(runner, &args),
        "/fallback" => fallback_command(runner, &args),
        "/cost" => {
            let mut u = xita_llm::Usage::default();
            let mut requests = 0;
            for r in runner.session.records() {
                if let Event::Assistant { usage, .. } = &r.event {
                    requests += 1;
                    u.input_tokens += usage.input_tokens;
                    u.output_tokens += usage.output_tokens;
                    u.cache_read_tokens += usage.cache_read_tokens;
                    u.cache_write_tokens += usage.cache_write_tokens;
                }
            }
            let (cost, known) = crate::pricing::session_cost(&runner.session);
            let money = if known == 0 {
                crate::tr!(
                    "비용 모름 (provider 가 알려 주지 않음 · 설정 prices 로 단가를 적으면 계산한다)",
                    "cost unknown (the provider doesn't report it · set prices in the provider config)"
                )
            } else if known < requests {
                crate::tr!(
                    "${cost:.4} (요청 {requests}개 중 {known}개만 앎)",
                    "${cost:.4} (known for {known} of {requests} requests)"
                )
            } else {
                format!("${cost:.4}")
            };
            CommandResult::say([
                crate::tr!(
                    "세션 {} · 요청 {requests}개 · 입력 {} · 출력 {} · 캐시 읽기 {} · 캐시 쓰기 {}",
                    "session {} · {requests} requests · in {} · out {} · cache read {} · cache write {}",
                    runner.session.id,
                    u.input_tokens,
                    u.output_tokens,
                    u.cache_read_tokens,
                    u.cache_write_tokens
                ),
                money,
            ])
        }
        "/rewind" => rewind_command(runner, &args),
        "/mode" => mode_command(runner, &args),
        "/jobs" => {
            let jobs = runner.bench.jobs.list();
            if jobs.is_empty() {
                return CommandResult::say([crate::tr!("백그라운드 job 이 없습니다", "no background jobs")]);
            }
            CommandResult::say(jobs.into_iter().map(|(id, cmd, status, age)| {
                let cmd: String = cmd.chars().take(80).collect();
                format!("{id:>3}  {status:<16} {:>6}s  {cmd}", age.as_secs())
            }))
        }
        "/language" => language_command(&runner.home, &args),
        // 색은 화면(TUI)이 칠한다. 줄 단위 모드에는 바꿀 화면이 없다.
        "/compact" => match runner.compact_now(true).await {
            Ok(Some(r)) => CommandResult::say([crate::tr!(
                "압축했습니다: 메시지 {}개 요약 · ~{} → ~{} 토큰",
                "compacted: {} messages summarized · ~{} → ~{} tokens",
                r.summarized_messages,
                r.before_tokens,
                r.after_tokens
            )]),
            Ok(None) => CommandResult::say([crate::tr!("압축할 앞부분이 없습니다", "nothing to compact yet")]),
            Err(e) => CommandResult::say([crate::tr!("! 압축 실패: {e}", "! compaction failed: {e}")]),
        },
        "/checks" => {
            let eff = crate::verify::resolve_effective(&runner.cfg.verification, &runner.cwd);
            if eff.checks.is_empty() {
                CommandResult::say([crate::tr!(
                    "설정된 검증 체크가 없습니다 ([verification] checks / projects 참고)",
                    "no verification checks configured (see [verification] checks / projects)"
                )])
            } else {
                let unsettled = runner.bench.jobs.list().iter().any(|(_, _, status, _)| status == "running")
                    || runner.bench.tasks.any_running();
                let rows = crate::verify::evaluate_checks(&runner.cwd, runner.session.dir(), &eff, unsettled);
                let source = if eff.auto_detected { " (auto-detected)" } else { "" };
                let mut lines = vec![format!("gate: {:?}{source}", eff.gate).to_lowercase()];
                for r in rows {
                    let st = match r.state {
                        crate::verify::CheckState::Passed => "passed".to_string(),
                        crate::verify::CheckState::NotRun => "not_run".to_string(),
                        crate::verify::CheckState::Failed(msg) => format!("failed ({msg})"),
                        crate::verify::CheckState::Stale(msg) => format!("stale ({msg})"),
                    };
                    lines.push(format!("  {:<16} {:<12} {}", r.name, st, r.command));
                }
                CommandResult::say(lines)
            }
        }
        "/new" => match runner.new_session() {
            Ok(()) => CommandResult {
                lines: vec![crate::tr!("새 세션 {}", "new session {}", runner.session.id)],
                session_changed: true,
                session: Some(runner.session.id.clone()),
                ..Default::default()
            },
            Err(e) => CommandResult::say([format!("! {e}")]),
        },
        "/fork" => match runner.fork() {
            Ok(from) => CommandResult {
                lines: vec![crate::tr!(
                    "세션 {from} 을 복사해 {} 로 이어갑니다 (원래 세션은 그대로)",
                    "forked {from} into {} (the original is unchanged)",
                    runner.session.id
                )],
                session_changed: true,
                session: Some(runner.session.id.clone()),
                ..Default::default()
            },
            Err(e) => CommandResult::say([format!("! {e}")]),
        },
        "/agents" => agents_command(runner, &args),
        "/sessions" => {
            let all = args.first() == Some(&"all");
            let list: Vec<SessionInfo> =
                list_sessions(&runner.home).into_iter().filter(|s| all || s.in_dir(&runner.cwd)).collect();
            if list.is_empty() {
                return CommandResult::say([crate::tr!(
                    "이 폴더에 저장된 세션이 없습니다 (/sessions all 로 전체)",
                    "no saved sessions in this folder (/sessions all for every folder)"
                )]);
            }
            CommandResult::say(list.into_iter().take(10).map(|s| match all {
                true => format!("{}  {}  ({})", s.id, s.title, s.cwd),
                false => format!("{}  {}", s.id, s.title),
            }))
            .with_pick(session_pick(runner, all))
        }
        "/resume" => match args.first() {
            None => CommandResult::say([crate::tr!(
                "사용법: /resume <id> (/sessions 로 확인)",
                "usage: /resume <id> (see /sessions)"
            )])
            .with_pick(session_pick(runner, false)),
            Some(id) => match runner.resume(id) {
                Ok(()) => CommandResult {
                    lines: vec![crate::tr!("세션 {id} 를 이어갑니다", "resuming session {id}")],
                    session_changed: true,
                    session: Some(runner.session.id.clone()),
                    ..Default::default()
                },
                Err(e) => CommandResult::say([format!("! {e}")]),
            },
        },
        _ => match runner.kit.commands.iter().find(|c| cmd.strip_prefix('/') == Some(c.name.as_str())) {
            Some(c) => {
                let rest = line.trim_start().strip_prefix(cmd).unwrap_or("");
                CommandResult { submit: Some(c.expand(rest)), ..Default::default() }
            }
            None => CommandResult::say([crate::tr!("모르는 명령: {cmd} (/help)", "unknown command: {cmd} (/help)")]),
        },
    }
}

/// `/memory`: 범위별 기억 한 줄씩과 폴더 (모델에게 보낸 목록이 아니라 지금 파일 기준)
fn memory_lines(runner: &Runner) -> Vec<String> {
    if !runner.cfg.memory.enabled {
        return vec![crate::tr!(
            "기억이 꺼져 있습니다 ([memory] enabled = false)",
            "memory is off ([memory] enabled = false)"
        )];
    }
    let store = crate::memory::Store::new(&runner.home, &runner.cwd);
    let mut out = Vec::new();
    for (scope, title) in [
        ("project", crate::tr!("이 프로젝트", "this project")),
        ("global", crate::tr!("모든 프로젝트", "all projects")),
    ] {
        let list = store.entries(scope);
        out.push(format!("{title} · {} · {}", crate::i18n::commas(list.len() as u64), store.dir(scope).display()));
        out.extend(list.iter().map(|e| format!("  {} ({}) — {}", e.name, e.kind, e.description)));
    }
    out.push(crate::tr!(
        "\"기억해\"라고 말하면 저장합니다. 새 목록은 다음 세션부터 모델에게 보입니다",
        "say \"remember …\" to save one. The model sees the new list from the next session"
    ));
    out
}

/// `/disconnect` → 고르기, `/disconnect <id>` → 확인, `/disconnect <id> confirm` → 지운다.
fn disconnect_command(runner: &mut Runner, args: &[&str]) -> CommandResult {
    match args {
        [] => {
            let list = crate::connect::connected(&runner.home);
            if list.is_empty() {
                return CommandResult::say([crate::tr!(
                    "/connect 로 추가한 provider 가 없습니다",
                    "no providers added with /connect"
                )]);
            }
            let lines = list.iter().map(|(id, url)| format!("{id}  {url}")).collect::<Vec<_>>();
            let items = list
                .into_iter()
                .map(|(id, url)| PickItem {
                    current: id == runner.sel.provider,
                    label: id.clone(),
                    detail: url,
                    value: id,
                    ..Default::default()
                })
                .collect();
            CommandResult::say(lines).with_pick(Pick {
                title: crate::i18n::t("연결 해제", "Disconnect").into(),
                command: "/disconnect".into(),
                items,
                ..Default::default()
            })
        }
        [id] => CommandResult::say([crate::tr!(
            "지우려면: /disconnect {id} confirm",
            "to remove: /disconnect {id} confirm"
        )])
        .with_pick(Pick {
            title: crate::tr!("{id} 연결을 해제할까요?", "Remove {id}?"),
            command: "/disconnect".into(),
            items: vec![
                PickItem {
                    value: format!("{id} confirm"),
                    label: format!("Remove {id}"),
                    detail: "deletes its row and key".into(),
                    ..Default::default()
                },
                PickItem { label: "Cancel".into(), ..Default::default() },
            ],
            ..Default::default()
        }),
        [id, "confirm"] => {
            let mut lines = match crate::connect::disconnect(&runner.home, &runner.layers, id) {
                Ok(l) => l,
                Err(e) => return CommandResult::say([format!("! {e}")]),
            };
            match runner.reload_providers() {
                Ok(()) => lines.push(status_line(runner)),
                Err(e) => lines.push(format!("! {e}")),
            }
            CommandResult::say(lines)
        }
        _ => CommandResult::say([crate::tr!("사용법: /disconnect [id]", "usage: /disconnect [id]")]),
    }
}

/// 연결하고(검증·저장) 그 provider 로 바꾼다. 키가 들어 있으므로 명령 줄이 아니라 구조체로 받는다.
pub async fn apply_connect(runner: &mut Runner, draft: &crate::connect::Draft) -> CommandResult {
    let done = match crate::connect::connect(&runner.home, &runner.cfg, draft).await {
        Ok(c) => c,
        Err(e) => return CommandResult::say([format!("! {e}")]),
    };
    let mut lines = done.lines;
    if let Err(e) = runner.reload_providers() {
        lines.push(format!("! {e}"));
        return CommandResult::say(lines);
    }
    remote_models::apply(&mut runner.cfg, &runner.home);
    let mut res = switch(runner, Some(done.id), Some(done.model), None);
    lines.append(&mut res.lines);
    res.lines = lines;
    res
}

/*
 * 변경 전 정책: 도구는 언제나 묻지 않고 실행했다 (위험 명령만 하네스 훅이 막았다).
 * 변경 후 정책: `/mode` 로 권한 모드를 고른다. auto(묻지 않음), ask(파일 수정·셸·외부 도구 전에 묻기),
 *   plan(읽기만, 계획 먼저). 기본값은 설정 `[tools] mode` (기본 auto). 바꾼 모드는 이 Runner 가 끝날 때까지 간다.
 * 변경 이유: 권한 모드로 맡기는 정도를 고르게 (사용자 요청).
 * 영향 범위: 이 Runner(TUI 한 번, 데몬 세션 하나)의 도구 실행. `xita run` 처럼 답할 화면이 없으면 ask 의 질문은 거절된다.
 */
fn mode_command(runner: &mut Runner, args: &[&str]) -> CommandResult {
    use crate::permissions::Mode;
    let now = runner.approvals.mode();
    let about = |m: Mode| match m {
        Mode::Auto => crate::tr!("묻지 않고 실행", "run tools without asking"),
        Mode::Ask => crate::tr!("파일 수정·명령 전에 묻기", "ask before edits and commands"),
        Mode::Plan => crate::tr!("읽기만 · 계획 먼저", "read-only · plan first"),
    };
    let target = match args.first() {
        None => {
            let items = Mode::ALL
                .iter()
                .map(|m| PickItem {
                    value: m.as_str().into(),
                    label: m.as_str().into(),
                    detail: about(*m),
                    current: *m == now,
                    ..Default::default()
                })
                .collect();
            return CommandResult::say([crate::tr!("권한 모드: {} · {}", "mode: {} · {}", now.as_str(), about(now))])
                .with_pick(Pick {
                    title: crate::i18n::t("모드", "Mode").into(),
                    command: "/mode".into(),
                    items,
                    ..Default::default()
                });
        }
        Some(&"next") => now.next(),
        Some(m) => match Mode::parse(m) {
            Some(m) => m,
            None => return CommandResult::say([crate::tr!("! auto, ask, plan 중 하나", "! one of auto, ask, plan")]),
        },
    };
    runner.set_mode(target);
    CommandResult::say([crate::tr!("권한 모드: {} · {}", "mode: {} · {}", target.as_str(), about(target))])
}

/// 턴 번호 → 그 턴의 사용자 메시지 (앞 60자)
fn turn_prompts(runner: &Runner) -> std::collections::HashMap<u64, String> {
    let mut out = std::collections::HashMap::new();
    let mut turn = 0;
    for r in runner.session.records() {
        match &r.event {
            Event::TurnStart { turn: t } => turn = *t,
            Event::User { text, .. } => {
                out.entry(turn)
                    .or_insert_with(|| strip_note(text).lines().next().unwrap_or_default().chars().take(60).collect());
            }
            _ => {}
        }
    }
    out
}

/*
 * 변경 전 정책: `/rewind` 는 edit_file·write_file 이 바꾼 파일만 턴 단위로 되돌렸다. 대화는 되돌릴 수 없어
 *   잘못 간 대화를 지우려면 새 세션을 열어야 했다.
 * 변경 후 정책: `/rewind` → 턴 고르기(모든 턴) → 범위 고르기: 대화와 파일 · 대화만 · 파일만(그 턴 뒤에 파일 수정이 있을 때).
 *   대화를 되돌리면 그 턴 앞까지를 새 세션으로 복사해 이어가고(원래 세션은 그대로), 그 턴의 메시지를 입력창에 채운다.
 *   파일만 되돌리면 이전과 같다. 어느 쪽이든 다음 메시지에 무엇이 되돌려졌는지 모델에게 알린다.
 * 변경 이유: 대화와 코드 변경을 함께 되감게 (사용자 요청).
 * 영향 범위: `/rewind` 명령. `/rewind <턴> files` 는 예전 `/rewind <턴>` 과 같다.
 */
fn rewind_command(runner: &mut Runner, args: &[&str]) -> CommandResult {
    let prompts = turn_prompts(runner);
    let file_turns = runner.bench.checkpoints.turns();
    let edited_from = |turn: u64| file_turns.iter().filter(|t| t.turn >= turn).map(|t| t.files.len()).sum::<usize>();
    let Some(arg) = args.first() else {
        let mut turns: Vec<u64> = prompts.keys().copied().filter(|t| *t > 0).collect();
        turns.sort_unstable_by(|a, b| b.cmp(a));
        if turns.is_empty() {
            return CommandResult::say([crate::tr!("되돌릴 턴이 없습니다", "no turns to rewind")]);
        }
        let lines = turns.iter().map(|t| format!("turn {t} · {}", prompts[t])).collect::<Vec<_>>();
        let items = turns
            .iter()
            .map(|t| PickItem {
                value: t.to_string(),
                label: format!("turn {t} · {}", prompts[t]),
                detail: match edited_from(*t) {
                    0 => crate::tr!("이 턴부터 파일 수정 없음", "no file edits from here"),
                    n => crate::tr!("이 턴부터 파일 {}개 수정", "{} file edits from here", n),
                },
                ..Default::default()
            })
            .collect();
        return CommandResult::say(lines).with_pick(Pick {
            title: crate::tr!("되돌리기 · 이 턴 앞으로", "Rewind · back to before this turn"),
            command: "/rewind".into(),
            items,
            ..Default::default()
        });
    };
    let Ok(from) = arg.parse::<u64>() else {
        return CommandResult::say([crate::tr!(
            "사용법: /rewind [턴 [all|chat|files]]",
            "usage: /rewind [turn [all|chat|files]]"
        )]);
    };
    let Some(scope) = args.get(1) else {
        let mut items = vec![PickItem {
            value: format!("{from} chat"),
            label: crate::tr!("대화만", "conversation only"),
            detail: crate::tr!("파일은 지금 그대로", "files stay as they are"),
            ..Default::default()
        }];
        if edited_from(from) > 0 {
            items.insert(
                0,
                PickItem {
                    value: format!("{from} all"),
                    label: crate::tr!("대화와 파일", "conversation and files"),
                    detail: crate::tr!("이 턴 앞 상태로", "back to before this turn"),
                    ..Default::default()
                },
            );
            items.push(PickItem {
                value: format!("{from} files"),
                label: crate::tr!("파일만", "files only"),
                detail: crate::tr!("대화는 그대로", "the conversation stays"),
                ..Default::default()
            });
        }
        return CommandResult::say([crate::tr!(
            "/rewind {from} all|chat|files 로 범위를 정한다",
            "choose a scope: /rewind {from} all|chat|files"
        )])
        .with_pick(Pick {
            title: crate::tr!("turn {from} · 무엇을 되돌릴까", "turn {from} · what to rewind"),
            command: "/rewind".into(),
            items,
            ..Default::default()
        });
    };
    let (files, chat) = match *scope {
        "all" => (true, true),
        "chat" => (false, true),
        "files" => (true, false),
        _ => return CommandResult::say([crate::tr!("! all, chat, files 중 하나", "! one of all, chat, files")]),
    };
    if chat && !prompts.contains_key(&from) {
        return CommandResult::say([crate::tr!("! turn {from} 이 없습니다", "! no turn {from}")]);
    }
    let mut lines = Vec::new();
    let mut note = Vec::new();
    if files && edited_from(from) > 0 {
        match runner.bench.checkpoints.rewind(Some(from)) {
            Ok(done) => {
                let restored: Vec<String> = done.iter().filter(|l| !l.starts_with('!')).cloned().collect();
                note.push(format!(
                    "The owner rewound file edits from turn {from} onward; these files are back to their earlier content (read them again before editing):\n{}",
                    restored.join("\n")
                ));
                lines.extend(done);
                lines.push(crate::tr!(
                    "셸 명령이 바꾼 파일은 되돌리지 않았다",
                    "files changed by shell commands were not restored"
                ));
            }
            Err(e) => return CommandResult::say([format!("! {e}")]),
        }
    }
    let mut result = CommandResult::default();
    if chat {
        match runner.rewind_chat(from) {
            Ok((old, prompt)) => {
                if !files && edited_from(from) > 0 {
                    note.push(format!(
                        "The conversation was rewound to before turn {from}, but files edited after that point were kept as they are now. Read files again before editing them."
                    ));
                }
                lines.push(crate::tr!(
                    "turn {from} 앞까지의 대화를 새 세션 {} 로 이어갑니다 (원래 세션 {old} 은 그대로)",
                    "continuing from before turn {from} in a new session {} (the original {old} is unchanged)",
                    runner.session.id
                ));
                result.session_changed = true;
                result.session = Some(runner.session.id.clone());
                result.fill = Some(prompt);
            }
            Err(e) => return CommandResult::say([format!("! {e}")]),
        }
    }
    if !note.is_empty() {
        lines.push(crate::tr!(
            "다음 메시지에 되돌린 사실을 모델에게 같이 알린다",
            "the model is told about the rewind with your next message"
        ));
    }
    for n in note {
        runner.bench.note(n);
    }
    result.lines = lines;
    result
}

/// `/permissions` → 저장된 "항상 허용" 목록, `/permissions clear [종류]` → 지우기
fn permissions_command(runner: &mut Runner, args: &[&str]) -> CommandResult {
    match args {
        ["clear", rest @ ..] => match runner.approvals.forget(rest.first().copied()) {
            Ok(n) => {
                CommandResult::say([crate::tr!("항상 허용 {n}개를 지웠습니다", "removed {n} always-allowed kinds")])
            }
            Err(e) => CommandResult::say([format!("! {e}")]),
        },
        _ => {
            let list = runner.approvals.remembered();
            if list.is_empty() {
                return CommandResult::say([crate::tr!(
                    "항상 허용한 종류가 없습니다 (ask 모드 승인에서 r)",
                    "nothing is always allowed (press r on an ask-mode approval)"
                )]);
            }
            let mut out = vec![crate::tr!("항상 허용 (다시 묻지 않음):", "always allowed (not asked again):")];
            out.extend(list.iter().map(|k| format!("  {k}")));
            out.push(crate::tr!("지우기: /permissions clear [종류]", "remove: /permissions clear [kind]"));
            CommandResult::say(out)
        }
    }
}

/*
 * 변경 전 정책: plan 모드에서 계획을 받은 뒤 실행하려면 모드를 직접 바꾸고(/mode·Shift+Tab) "진행해"를 따로 쳐야 했다.
 * 변경 후 정책: `/go [auto|ask]` 가 모드를 바꾸고(기본 auto) "계획대로 진행" 메시지를 바로 보낸다.
 * 변경 이유: 계획 → 실행을 한 번에 (사용자 요청).
 * 영향 범위: `/go` 명령. plan 이 아닐 때도 모드만 바꾸고 보낸다.
 */
fn go_command(runner: &mut Runner, args: &[&str]) -> CommandResult {
    use crate::permissions::Mode;
    let target = match args.first() {
        None => Mode::Auto,
        Some(m) => match Mode::parse(m).filter(|m| *m != Mode::Plan) {
            Some(m) => m,
            None => return CommandResult::say([crate::tr!("! auto 또는 ask", "! auto or ask")]),
        },
    };
    runner.set_mode(target);
    CommandResult {
        lines: vec![crate::tr!(
            "권한 모드: {} · 계획대로 진행합니다",
            "mode: {} · carrying out the plan",
            target.as_str()
        )],
        submit: Some("Go ahead and carry out the plan you proposed.".into()),
        ..Default::default()
    }
}

/*
 * 변경 전 정책: 할 일을 에이전트에게 맡기려면 xita 데스크탑의 "에이전트에게 전달"로 handoff 파일을 만들거나, id 를 말로 전해야 했다.
 * 변경 후 정책: `/work` 가 작업 폴더에 연결된 제품의 진행 중 할 일을 보여 주고, 고르면(`/work <id>`) 그 할 일을 시작하라는
 *   메시지를 보낸다. 모델은 `xita_work_start` 로 BUILD 로 옮기고 handoff 를 받아 일한 뒤 `xita_work_finish` 로 마친다
 *   (에이전트 기록은 바로 SHIPPED 로 닫히고, 소유자 할 일은 REVIEW 로 남는다 — 2026-11-28).
 * 변경 이유: 할 일 ↔ 세션을 이어 xita 데스크탑 보드와 CLI 작업이 같은 흐름이 되게 (사용자 요청).
 * 영향 범위: `/work` 명령. 연결된 제품이 없으면 안내만 한다 (`/work <id>` 는 어느 제품의 할 일이든 된다).
 */
/* 추가 지침 (추가)
 * 변경 전 정책: `/work <id>` 뒤에 적은 말은 무시됐다.
 * 변경 후 정책: id 뒤의 나머지 말을 추가 지침으로 시작 문장에 덧붙인다. 데몬의 작업 실행(`/v1/runs` `instruction`)도
 *   `/work <id> <지침>` 으로 합쳐 보내므로 두 경로가 같아진다.
 * 변경 이유: 이슈를 골라 바로 작업을 시작할 때 시작 지침을 함께 주기 위해 (소유자 요청 2026-11-20).
 * 영향 범위: `/work <id>` 시작 문장. 지침이 없으면 예전 문장 그대로다. */
/// `/work <id> [지침]` 이 모델에게 보내는 시작 문장
fn work_submit(id: &str, note: &str) -> String {
    let mut s = format!(
        "Start work item `{id}`: call xita_work_start, follow its handoff, verify the result, then call xita_work_finish with a short summary."
    );
    if !note.is_empty() {
        s.push_str(&format!(" Additional instruction from the owner: {note}"));
    }
    s
}

fn work_command(runner: &mut Runner, args: &[&str]) -> CommandResult {
    if let Some(id) = args.first() {
        // 이름이 없는 세션이면 할 일 이름을 세션 이름으로 (목록·탭·xita 데스크탑에서 알아보게)
        let title = runner.session.dir().join("title");
        if !title.exists()
            && let Ok(Some(c)) = xita_domain::Workspace::open(crate::tools::workspace_root()).read("change", id)
            && let Some(name) = c.get_str("name")
        {
            let _ = std::fs::write(&title, crate::tr!("작업: {name}", "work: {name}"));
        }
        return CommandResult { submit: Some(work_submit(id, &args[1..].join(" "))), ..Default::default() };
    }
    let Some(p) = crate::linked_product(&runner.cfg, &runner.cwd) else {
        return CommandResult::say([crate::tr!(
            "이 폴더에 연결된 제품이 없습니다 (제품의 저장소 경로가 이 폴더를 가리키게 하거나 /work <할 일 id>)",
            "no product is linked to this folder (set the product's repository path, or use /work <work item id>)"
        )]);
    };
    let ws = xita_domain::Workspace::open(crate::tools::workspace_root());
    let open: Vec<xita_domain::Doc> = ws
        .list("change")
        .unwrap_or_default()
        .into_iter()
        .filter(|c| c.get_str("product") == Some(p.id()))
        .filter(|c| !matches!(c.get_str("status"), Some("SHIPPED" | "CANCELLED")))
        .collect();
    if open.is_empty() {
        return CommandResult::say([crate::tr!(
            "{} 에 진행 중인 할 일이 없습니다",
            "{} has no open work items",
            p.get_str("name").unwrap_or(p.id())
        )]);
    }
    let lines = open
        .iter()
        .map(|c| {
            format!("{} [{}] {}", c.id(), c.get_str("status").unwrap_or("IDEA"), c.get_str("name").unwrap_or_default())
        })
        .collect::<Vec<_>>();
    let items = open
        .iter()
        .map(|c| PickItem {
            value: c.id().to_string(),
            label: c.get_str("name").unwrap_or(c.id()).to_string(),
            detail: format!("{} · {}", c.get_str("status").unwrap_or("IDEA"), c.id()),
            ..Default::default()
        })
        .collect();
    CommandResult::say(lines).with_pick(Pick {
        title: crate::tr!("{} · 시작할 할 일", "{} · work item to start", p.get_str("name").unwrap_or(p.id())),
        command: "/work".into(),
        items,
        ..Default::default()
    })
}

/// `/rename <제목>` → 세션 폴더의 `title` (목록·탭 제목에 첫 메시지 대신 쓴다)
fn rename_command(runner: &mut Runner, args: &[&str]) -> CommandResult {
    let title = args.join(" ");
    let title = title.trim();
    if title.is_empty() {
        return CommandResult::say([crate::tr!("사용법: /rename <제목>", "usage: /rename <title>")]);
    }
    match std::fs::write(runner.session.dir().join("title"), title) {
        Ok(()) => CommandResult::say([crate::tr!("세션 이름: {title}", "session name: {title}")]),
        Err(e) => CommandResult::say([format!("! {e}")]),
    }
}

/*
 * 변경 전 정책: 대화 중에 셸 명령을 직접 돌리려면 다른 터미널로 가거나 모델에게 시켜야 했다.
 * 변경 후 정책: 입력이 `!` 로 시작하면 그 명령을 작업 폴더에서 바로 실행해 결과를 보여 주고(셸 도구와 같은 환경·시간 제한),
 *   다음 메시지에 명령과 결과(앞 8,000자)를 모델에게 알린다. 셸이 꺼져 있으면(`[tools] shell = false`) 실행하지 않는다.
 * 변경 이유: `!` 접두사로 셸 명령을 빠르게 실행하고 결과를 대화에 넣게 (사용자 요청).
 * 영향 범위: `!` 로 시작하는 입력 (TUI·줄 단위·데몬 명령). 사람이 직접 친 명령이라 권한 모드와 상관없이 실행한다.
 */
async fn shell_command(runner: &mut Runner, command: &str) -> CommandResult {
    if command.is_empty() {
        return CommandResult::say([crate::tr!("사용법: !<명령>", "usage: !<command>")]);
    }
    if !runner.cfg.tools.shell {
        return CommandResult::say([crate::tr!(
            "! 셸이 꺼져 있습니다 ([tools] shell)",
            "! the shell is off ([tools] shell)"
        )]);
    }
    let out = runner.run_shell(command).await;
    let text = match &out {
        Ok(t) | Err(t) => t.clone(),
    };
    let cut: String = text.chars().take(8_000).collect();
    let more = if cut.len() < text.len() { "\n… (cut)" } else { "" };
    runner.bench.note(format!("The owner ran this in the shell themselves:\n$ {command}\n{cut}{more}"));
    let total = text.lines().count();
    let mut lines: Vec<String> = text.lines().take(200).map(str::to_string).collect();
    if total > 200 {
        lines.push(crate::tr!("… ({}줄 더)", "… ({} more lines)", total - 200));
    }
    if out.is_err()
        && let Some(first) = lines.first_mut()
    {
        *first = format!("! {first}");
    }
    CommandResult::say(lines)
}

/// 고를 수 있는 창 크기
const WINDOW_SIZES: &[u64] = &[32_000, 64_000, 128_000, 200_000, 256_000, 400_000, 1_000_000, 2_000_000];

/*
 * 변경 전 정책: 모델 창 크기는 config.toml·providers.toml 을 손으로 고쳐야 바꿀 수 있었다.
 * 변경 후 정책: `/context-window` 로 지금 모델의 창 크기를 고르거나(선택기) 적는다(`200k`, `1m`).
 *   settings.toml `[context_windows]` 에 `provider/model` 로 저장되고 설정·받아 온 값보다 우선한다. `default` 는 지운다.
 * 변경 이유: provider 가 알려 주지 않거나 틀린 창 크기를 대화 중에 바로잡게 (압축 시점이 이 값을 따른다).
 * 영향 범위: 지금 provider/model 의 압축 기준·/context-usage·/models 표시. 다른 모델은 그대로.
 */
fn context_window_command(runner: &mut Runner, args: &[&str]) -> CommandResult {
    let key = format!("{}/{}", runner.sel.provider, runner.sel.model);
    let before = runner.policy().window;
    let overridden = crate::settings::load(&runner.home).context_windows.get(&key).copied();
    let Some(arg) = args.first() else {
        let mut items: Vec<PickItem> = WINDOW_SIZES
            .iter()
            .map(|n| PickItem {
                value: n.to_string(),
                label: window_text(*n),
                current: *n == before,
                ..Default::default()
            })
            .collect();
        if !items.iter().any(|i| i.current) {
            items.insert(
                0,
                PickItem {
                    value: before.to_string(),
                    label: window_text(before),
                    detail: crate::tr!("지금 값", "current"),
                    current: true,
                    ..Default::default()
                },
            );
        }
        items.push(PickItem {
            value: "default".into(),
            label: "default".into(),
            detail: crate::tr!("설정·provider 값으로 되돌리기", "back to the configured / provider value"),
            ..Default::default()
        });
        let source = if overridden.is_some() {
            crate::tr!("직접 정함", "set by you")
        } else {
            crate::tr!("설정", "config")
        };
        return CommandResult::say([crate::tr!(
            "{key} 창 {} ({source}) · /context-window 200k 처럼 바꾼다",
            "{key} window {} ({source}) · change with /context-window 200k",
            window_text(before)
        )])
        .with_pick(Pick {
            title: crate::tr!("컨텍스트 창 · {key}", "Context window · {key}"),
            command: "/context-window".into(),
            items,
            ..Default::default()
        });
    };
    let value = if matches!(*arg, "default" | "reset") {
        None
    } else {
        match crate::settings::parse_tokens(arg) {
            Some(n) => Some(n),
            None => {
                return CommandResult::say([crate::tr!(
                    "! 크기를 모르겠다: {arg} (예: 128k, 200000, 1m)",
                    "! unknown size: {arg} (e.g. 128k, 200000, 1m)"
                )]);
            }
        }
    };
    let saved = crate::settings::update(&runner.home, |s| match value {
        Some(n) => {
            s.context_windows.insert(key.clone(), n);
        }
        None => {
            s.context_windows.remove(&key);
        }
    });
    if let Err(e) = saved.map_err(|e| e.to_string()).and_then(|_| runner.reload_providers().map_err(|e| e.to_string()))
    {
        return CommandResult::say([format!("! {e}")]);
    }
    let after = runner.policy().window;
    CommandResult::say([crate::tr!(
        "{key} 창 {} → {}",
        "{key} window {} → {}",
        window_text(before),
        window_text(after)
    )])
}

/*
 * 변경 전 정책: 모델 대체 순서는 config.toml `[fallback] chain` 을 손으로 고쳐야 정할 수 있었다.
 * 변경 후 정책: `/fallback` 으로 보고(선택기에서 더하기·빼기) `add`·`remove`·`set`·`clear`(끔)·`default`(config 값) 로 고친다.
 *   settings.toml `fallback` 에 저장되고 다음 실패부터 모든 세션에 쓰인다. 정의되지 않은 provider 는 받지 않는다.
 * 변경 이유: 대체 순서를 사용자가 지정하게 (소유자 요청 2026-11-02).
 * 영향 범위: 턴 단위 모델 대체와 기획 위저드의 대체 순서. 다른 설정은 그대로.
 */
fn fallback_command(runner: &mut Runner, args: &[&str]) -> CommandResult {
    let custom = crate::settings::load(&runner.home).fallback;
    let mut chain: Vec<String> = crate::settings::fallback_chain(&runner.cfg, &runner.home)
        .into_iter()
        .map(|(p, m)| format!("{p}/{m}"))
        .collect();
    let known = |e: &str| -> Result<(), String> {
        match e.split_once('/') {
            Some((p, m)) if !m.is_empty() && runner.cfg.providers.iter().any(|s| s.id == p) => Ok(()),
            Some((p, m)) if !m.is_empty() => {
                Err(crate::tr!("! 정의되지 않은 provider: {p}", "! provider {p} is not defined"))
            }
            _ => Err(crate::tr!("! provider/model 로 적는다: {e}", "! write it as provider/model: {e}")),
        }
    };
    let show = |chain: &[String]| -> String {
        if chain.is_empty() {
            crate::tr!("모델 대체: 꺼짐", "model fallback: off")
        } else {
            let list: Vec<String> = chain.iter().enumerate().map(|(i, e)| format!("{}. {e}", i + 1)).collect();
            crate::tr!("모델 대체: {}", "model fallback: {}", list.join(" → "))
        }
    };
    let Some(&verb) = args.first() else {
        let source =
            if custom.is_some() { crate::tr!("직접 정함", "set by you") } else { crate::tr!("설정", "config") };
        let mut items = Vec::new();
        let mut groups = Vec::new();
        if !chain.is_empty() {
            groups.push(PickGroup {
                id: "chain".into(),
                detail: crate::tr!("지금 순서 · 고르면 뺀다", "current order · pick to remove"),
            });
        }
        for (i, e) in chain.iter().enumerate() {
            items.push(PickItem {
                value: format!("remove {}", i + 1),
                label: format!("{}. {e}", i + 1),
                current: true,
                group: "chain".into(),
                ..Default::default()
            });
        }
        for p in &runner.cfg.providers {
            let add: Vec<&String> = p.models.iter().filter(|m| !chain.contains(&format!("{}/{m}", p.id))).collect();
            if add.is_empty() {
                continue;
            }
            groups.push(PickGroup {
                id: p.id.clone(), detail: crate::tr!("고르면 끝에 더한다", "pick to append")
            });
            for m in add {
                items.push(PickItem {
                    value: format!("add {}/{m}", p.id),
                    label: m.clone(),
                    detail: if crate::missing_key(p).is_some() {
                        crate::tr!("키 없음", "no key")
                    } else {
                        String::new()
                    },
                    group: p.id.clone(),
                    ..Default::default()
                });
            }
        }
        groups.push(PickGroup { id: "reset".into(), detail: String::new() });
        items.push(PickItem {
            value: "clear".into(),
            label: "clear".into(),
            detail: crate::tr!("끄기", "turn off"),
            group: "reset".into(),
            ..Default::default()
        });
        items.push(PickItem {
            value: "default".into(),
            label: "default".into(),
            detail: crate::tr!("설정(config.toml) 값으로 되돌리기", "back to the config.toml value"),
            group: "reset".into(),
            ..Default::default()
        });
        return CommandResult::say([
            format!("{} ({source})", show(&chain)),
            crate::tr!(
                "재시도까지 실패한 턴을 앞에서부터 이어서 돌린다 · /fallback add zai/glm-5.3",
                "a turn that fails after retries continues on these, in order · /fallback add zai/glm-5.3"
            ),
        ])
        .with_pick(Pick {
            title: crate::tr!("모델 대체 순서", "Model fallback"),
            command: "/fallback".into(),
            items,
            groups,
        });
    };
    let rest = &args[1..];
    let next: Option<Vec<String>> = match verb {
        "add" => {
            let Some(e) = rest.first() else {
                return CommandResult::say(["! /fallback add provider/model".to_string()]);
            };
            if let Err(m) = known(e) {
                return CommandResult::say([m]);
            }
            if chain.iter().any(|c| c == e) {
                return CommandResult::say([crate::tr!("이미 있다: {e}", "already in the list: {e}")]);
            }
            chain.push(e.to_string());
            Some(chain)
        }
        "remove" | "rm" => {
            let Some(arg) = rest.first() else {
                return CommandResult::say([crate::tr!("! /fallback remove 번호", "! /fallback remove n")]);
            };
            let at = match arg.parse::<usize>() {
                Ok(n) if (1..=chain.len()).contains(&n) => Some(n - 1),
                _ => chain.iter().position(|c| c == arg),
            };
            let Some(at) = at else {
                return CommandResult::say([crate::tr!("! 목록에 없다: {arg}", "! not in the list: {arg}")]);
            };
            chain.remove(at);
            Some(chain)
        }
        "set" => {
            let mut list: Vec<String> = Vec::new();
            for e in rest {
                if let Err(m) = known(e) {
                    return CommandResult::say([m]);
                }
                if !list.iter().any(|c| c == e) {
                    list.push(e.to_string());
                }
            }
            Some(list)
        }
        "clear" | "off" => Some(Vec::new()),
        "default" | "reset" => None,
        _ => {
            return CommandResult::say([crate::tr!(
                "! 모르는 하위 명령: {verb} (add · remove · set · clear · default)",
                "! unknown subcommand: {verb} (add · remove · set · clear · default)"
            )]);
        }
    };
    if let Err(e) = crate::settings::update(&runner.home, |s| s.fallback = next) {
        return CommandResult::say([format!("! {e}")]);
    }
    let now: Vec<String> = crate::settings::fallback_chain(&runner.cfg, &runner.home)
        .into_iter()
        .map(|(p, m)| format!("{p}/{m}"))
        .collect();
    CommandResult::say([show(&now)])
}

/// `/language`: 인자 없으면 선택기, `ko`·`en` 이면 저장하고 바로 바꾼다.
fn language_command(home: &Path, args: &[&str]) -> CommandResult {
    let now = crate::i18n::current();
    let Some(arg) = args.first() else {
        let items = crate::i18n::LANGS
            .iter()
            .map(|(l, code, name)| PickItem {
                value: (*code).into(),
                label: (*name).into(),
                detail: (*code).into(),
                current: *l == now,
                ..Default::default()
            })
            .collect();
        return CommandResult::say([crate::tr!(
            "화면 언어: 한국어 · /language en",
            "Language: English · /language ko"
        )])
        .with_pick(Pick {
            title: crate::i18n::t("언어", "Language").into(),
            command: "/language".into(),
            items,
            ..Default::default()
        });
    };
    let Some(lang) = crate::i18n::Lang::parse(arg) else {
        return CommandResult::say([crate::tr!("! ko 또는 en", "! ko or en")]);
    };
    if let Err(e) = crate::settings::update(home, |s| s.language = Some(lang.code().into())) {
        return CommandResult::say([format!("! {e}")]);
    }
    crate::i18n::set(lang);
    CommandResult::say([crate::tr!("화면 언어를 한국어로 바꿨다", "Language set to English")])
}

fn switch(
    runner: &mut Runner,
    provider: Option<String>,
    model: Option<String>,
    effort: Option<Effort>,
) -> CommandResult {
    let provider_changed = provider.as_ref().is_some_and(|p| *p != runner.sel.provider);
    let p = provider.unwrap_or_else(|| runner.sel.provider.clone());
    // provider 를 바꾸면서 모델을 안 줬으면 그 provider 의 첫 모델
    let m = model.or_else(|| (!provider_changed).then(|| runner.sel.model.clone()));
    let carried = if effort.is_none() && !provider_changed { runner.sel.effort } else { None };
    let res = match crate::select(&runner.cfg, Some(&p), m.as_deref(), effort.or(carried)) {
        // 이어받은 effort 가 새 모델에서 안 되면 모델 기본값으로 바꾸고 알린다
        Err(_) if carried.is_some() => crate::select(&runner.cfg, Some(&p), m.as_deref(), None).map(|sel| {
            let note = crate::tr!(
                "(이 모델은 effort {} 를 지원하지 않아 기본값으로 바꿨습니다)",
                "(this model doesn't support effort {}, switched to its default)",
                carried.map_or("", Effort::as_str)
            );
            (sel, Some(note))
        }),
        other => other.map(|sel| (sel, None)),
    };
    match res {
        Ok((sel, note)) => {
            let mut r = apply(runner, sel);
            r.lines.extend(note);
            r
        }
        Err(e) => CommandResult::say([format!("! {e}")]),
    }
}

fn apply(runner: &mut Runner, sel: Selection) -> CommandResult {
    let known =
        crate::provider_section(&runner.cfg, &sel.provider).map(|p| p.models.contains(&sel.model)).unwrap_or(false);
    match runner.switch(sel) {
        Ok(()) => {
            let (provider, model) = (runner.sel.provider.clone(), runner.sel.model.clone());
            // effort 는 고른 적이 있을 때만 남긴다 (기본값으로 도는 세션이 다른 세션이 고른 값을 지우지 않게)
            let effort =
                runner.cfg.last_effort.is_some().then(|| runner.sel.effort.map(|e| e.as_str().to_string())).flatten();
            let mut lines = vec![status_line(runner)];
            // 고른 모델·effort 는 새 세션의 기본값으로 남긴다 (settings::apply)
            if let Err(e) = crate::settings::update(&runner.home, |s| {
                s.provider = Some(provider);
                s.model = Some(model);
                if effort.is_some() {
                    s.effort = effort;
                }
            }) {
                lines.push(format!("! settings: {e}"));
            }
            if !known {
                lines.push(crate::tr!(
                    "(설정 목록에 없는 모델입니다. provider 가 받으면 그대로 씁니다)",
                    "(not in the configured list; used as-is if the provider accepts it)"
                ));
            }
            CommandResult::say(lines)
        }
        Err(e) => CommandResult::say([format!("! {e}")]),
    }
}

pub fn harness_lines(kit: &crate::kit::Kit) -> Vec<String> {
    // 하네스 폴더가 없어도 프로젝트 스킬이 있으면 목록은 보여준다
    if kit.dirs.is_empty() && kit.skills.is_empty() {
        return vec![crate::tr!(
            "하네스 폴더가 없습니다 (기본: $XITA_HOME/harness, 설정 harness_dirs)",
            "no harness folders (default: $XITA_HOME/harness, config harness_dirs)"
        )];
    }
    let mut out = Vec::new();
    if !kit.dirs.is_empty() {
        out.push(crate::tr!(
            "폴더: {}",
            "folders: {}",
            kit.dirs.iter().map(|d| d.display().to_string()).collect::<Vec<_>>().join(", ")
        ));
    }
    out.push(crate::tr!(
        "규칙 {}개: {}",
        "{} rules: {}",
        kit.rules.len(),
        kit.rules.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ")
    ));
    out.push(crate::tr!(
        "스킬 {}개: {}",
        "{} skills: {}",
        kit.skills.len(),
        kit.skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", ")
    ));
    for h in &kit.hooks {
        let tools = if h.tools.is_empty() { "*".to_string() } else { h.tools.join(",") };
        out.push(crate::tr!("훅 {} [{tools}] → {}", "hook {} [{tools}] → {}", h.event, h.command.join(" ")));
    }
    if !kit.policy.allow.is_empty() {
        out.push(crate::tr!("허용 도구: {}", "allowed tools: {}", kit.policy.allow.join(", ")));
    }
    if !kit.policy.deny.is_empty() {
        out.push(crate::tr!("차단 도구: {}", "denied tools: {}", kit.policy.deny.join(", ")));
    }
    out
}

pub fn status_line(runner: &Runner) -> String {
    if runner.sel.provider.is_empty() {
        return crate::tr!("선택된 모델 없음", "no model selected");
    }
    format!(
        "{} / {} · {} · effort {}",
        runner.sel.provider,
        runner.sel.model,
        runner.api(),
        runner.sel.effort.map_or("default", Effort::as_str)
    )
}

pub fn models_lines(cfg: &Config, current: Option<&Selection>) -> Vec<String> {
    let mut out = Vec::new();
    for p in &cfg.providers {
        let key = match &p.api_key_env {
            Some(env) if crate::secrets::api_key(env).is_none() => crate::tr!(" · 키 없음({env})", " · no key ({env})"),
            _ => String::new(),
        };
        let target = if p.api == "claude-cli" {
            crate::tr!(
                "`{} -p` (구독 로그인)",
                "`{} -p` (subscription login)",
                p.command.as_deref().unwrap_or("claude")
            )
        } else if p.api == "agy-cli" {
            crate::tr!("`{} -p` (구독 로그인)", "`{} -p` (subscription login)", p.command.as_deref().unwrap_or("agy"))
        } else if p.api == "opencode-cli" {
            crate::tr!("`{} run` (공식 CLI)", "`{} run` (official CLI)", p.command.as_deref().unwrap_or("opencode"))
        } else {
            p.base_url.clone()
        };
        out.push(format!("{} · {} · {target}{key}", p.id, p.api));
        for m in &p.models {
            let mark = if current.is_some_and(|s| s.provider == p.id && &s.model == m) { "*" } else { " " };
            out.push(crate::tr!("  {mark} {m}  (창 {}k)", "  {mark} {m}  (window {}k)", p.window_for(m) / 1000));
        }
    }
    out
}

/// 무료 모델 갱신 결과
pub fn report_lines(r: &opencode_free::Report) -> Vec<String> {
    let mut lines = vec![crate::tr!("OpenCode Zen 무료 모델 {}개", "OpenCode Zen free models: {}", r.models.len())];
    for m in &r.models {
        lines.push(crate::tr!(
            "  {}  {}  (창 {}k, {})",
            "  {}  {}  (window {}k, {})",
            m.id,
            m.name,
            m.context_window / 1000,
            m.reason
        ));
    }
    if !r.dropped.is_empty() {
        // 이유별 개수만 (모델 이름 나열은 화면을 덮는다)
        let mut why: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        for (_, w) in &r.dropped {
            *why.entry(w).or_default() += 1;
        }
        let d: Vec<String> = why.iter().map(|(w, n)| format!("{w} {n}")).collect();
        lines.push(crate::tr!("  제외 {}개 ({})", "  excluded {} ({})", r.dropped.len(), d.join(", ")));
    }
    lines.extend(r.warnings.iter().map(|w| format!("  ! {w}")));
    lines
}

pub struct SessionInfo {
    pub id: String,
    pub title: String,
    /// 사용자 메시지가 하나도 없음
    pub empty: bool,
    /// 세션을 시작한 폴더 (세션 디렉터리의 `cwd` 파일, 없으면 빈 문자열)
    pub cwd: String,
}

impl SessionInfo {
    pub fn in_dir(&self, dir: &Path) -> bool {
        Path::new(&self.cwd) == dir
    }
}

/// 최근 순. 제목은 첫 사용자 메시지.
/* 목록 제목은 첫 줄에서 멈춰 읽는다 (변경, 2026-11-30)
 * 변경 전 정책: 첫 사용자 메시지 한 줄을 찾으려고 세션 로그를 read_to_string 으로 통째로 읽었다. 대화가 커지면
 *   (실측 최대 7MB) 목록 한 번에 수백 MB를 읽고 파싱했다.
 * 변경 후 정책: 줄 단위로 읽다가 첫 user/message 를 만나면 멈춘다(first_user_message). 제목은 로그 앞쪽에 있으므로
 *   대부분 몇 줄만 읽는다.
 * 변경 이유: 앱·웹 채팅 목록·내역 로딩이 느림 (소유자 2026-11-30).
 * 영향 범위: list_sessions 의 읽기량만. 반환값(제목·empty 판정)은 전과 같다. */
pub fn list_sessions(home: &Path) -> Vec<SessionInfo> {
    let root = home.join("sessions");
    session_ids(home)
        .into_iter()
        .map(|id| {
            let title: Option<String> = first_user_message(&root.join(&id).join("session.v1.jsonl"))
                .map(|text| strip_note(&text).chars().take(60).collect());
            let cwd =
                std::fs::read_to_string(root.join(&id).join("cwd")).map(|s| s.trim().to_string()).unwrap_or_default();
            // `/rename` 으로 붙인 이름이 첫 메시지보다 먼저다
            let named = std::fs::read_to_string(root.join(&id).join("title")).ok().map(|t| t.trim().to_string());
            SessionInfo {
                id,
                cwd,
                empty: title.is_none(),
                title: named
                    .filter(|t| !t.is_empty())
                    .or(title)
                    .unwrap_or_else(|| crate::tr!("(비어 있음)", "(empty)")),
            }
        })
        .collect()
}

/// 세션 id 만, 최근 순 (파일을 열지 않는다)
pub fn session_ids(home: &Path) -> Vec<String> {
    let mut ids: Vec<String> = std::fs::read_dir(home.join("sessions"))
        .map(|it| it.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    ids.sort_by(|a, b| b.cmp(a));
    ids
}

/// 로그의 첫 user/message 원문. 첫 줄을 찾으면 읽기를 멈춘다 (로그 전체를 읽지 않는다)
pub fn first_user_message(log: &Path) -> Option<String> {
    use std::io::BufRead;
    let file = std::fs::File::open(log).ok()?;
    for line in std::io::BufReader::new(file).lines() {
        let line = line.ok()?;
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
        if v["type"] == "user/message" {
            return Some(v["text"].as_str().unwrap_or("").to_string());
        }
    }
    None
}

/* 폴더로 거른 세션 id (새, 2026-11-30)
 * 변경 전 정책: 대화 화면(view)이 이 폴더의 최근 세션 id 20개를 얻으려고 제목까지 만드는 list_sessions 를 불렀다.
 *   그 함수는 세션마다 로그를 읽으므로, 화면 한 번 열기에 폴더와 무관한 모든 세션 로그를 읽었다(실측 283개·235MB).
 * 변경 후 정책: 제목이 필요 없는 이 경로는 id 와 `cwd` 파일만 읽는다(session_ids_in_dir). 로그는 열지 않는다.
 * 변경 이유: 앱·웹 채팅 내역 로딩이 느림 (소유자 2026-11-30).
 * 영향 범위: view 응답의 sessions 배열 값은 전과 같다(같은 폴더·같은 순서·같은 20개). 읽기량만 줄어든다. */
pub fn session_ids_in_dir(home: &Path, dir: &Path, limit: usize) -> Vec<String> {
    let root = home.join("sessions");
    session_ids(home)
        .into_iter()
        .filter(|id| std::fs::read_to_string(root.join(id).join("cwd")).is_ok_and(|s| Path::new(s.trim()) == dir))
        .take(limit)
        .collect()
}

/// 화면 상태줄 (TUI·데몬 응답 공용)
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Status {
    pub provider: String,
    pub model: String,
    pub api: String,
    pub effort: String,
    pub ctx_used: u64,
    pub ctx_window: u64,
    pub ctx_estimated: bool,
    pub cache_read: u64,
    pub session: String,
    pub cwd: String,
    /// 권한 모드 (auto·ask·plan)
    #[serde(default)]
    pub mode: String,
    /// 작업 폴더의 git 브랜치 (분리된 HEAD 면 짧은 커밋, 저장소가 아니면 빈 값)
    #[serde(default)]
    pub branch: String,
}

/* 상태의 git 브랜치 (새)
 * 변경 전 정책: 채팅 상태 줄은 작업 폴더만 보였고 브랜치는 보이지 않았다.
 * 변경 후 정책: 작업 폴더에서 위로 `.git` 을 찾아 HEAD 를 읽는다 (워크트리의 `.git` 파일도 따라간다). git 을 실행하지 않는다.
 * 변경 이유: 앱·웹 입력창 아래 상태에 브랜치도 (소유자 2026-11-04).
 * 영향 범위: `Status.branch` (화면 표시만). */
pub fn git_branch(cwd: &Path) -> Option<String> {
    let dot = cwd.ancestors().map(|d| d.join(".git")).find(|g| g.exists())?;
    let dir = if dot.is_file() {
        let text = std::fs::read_to_string(&dot).ok()?;
        let rel = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
        if rel.is_absolute() { rel } else { dot.parent()?.join(rel) }
    } else {
        dot
    };
    let head = std::fs::read_to_string(dir.join("HEAD")).ok()?;
    let head = head.trim();
    Some(match head.strip_prefix("ref: refs/heads/") {
        Some(b) => b.to_string(),
        None => head.chars().take(7).collect(),
    })
}

pub fn status(r: &Runner) -> Status {
    let c = r.context();
    Status {
        provider: r.sel.provider.clone(),
        model: r.sel.model.clone(),
        api: r.api().to_string(),
        effort: r.sel.effort.map_or("default", Effort::as_str).to_string(),
        ctx_used: c.used,
        ctx_window: c.window,
        ctx_estimated: c.estimated,
        cache_read: c.cache_read,
        session: r.session.id.clone(),
        cwd: r.cwd.display().to_string(),
        mode: r.approvals.mode().as_str().into(),
        branch: git_branch(&r.cwd).unwrap_or_default(),
    }
}

/// 이어가는 세션을 화면에 다시 그릴 때 쓰는 줄. `kind` = user·assistant·reasoning·tool·notice
/// `at` = 그 줄의 로그 시각(epoch ms). 화면이 턴 시작–끝·소요와 메시지 시각을 그리는 데 쓴다.
/// 옛 데몬 응답에는 키가 없을 수 있어 기본값 없음으로 받는다(추가 키라 옛 화면 무영향).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Line {
    pub kind: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
}

pub fn transcript(r: &Runner) -> Vec<Line> {
    transcript_of(r.session.records())
}

/* 턴 도중의 대화를 로그 파일에서 읽기 (새, 2026-12-19)
 * 변경 전 정책: 대화 줄은 열린 Runner 의 메모리 기록에서만 만들었다. 턴이 도는 동안(Runner 잠금을 쥔 채) 데몬은
 *   턴 시작 때 찍어 둔 화면을 줬고, 그 턴에서 이미 나온 답·도구 결과는 빠졌다.
 * 변경 후 정책: 세션 폴더의 로그(`session.v1.jsonl`)를 읽어 `transcript` 와 같은 규칙으로 줄을 만든다. 턴을 도는 쪽(데몬 안·
 *   워커 프로세스)이 기록을 바로 덧붙이므로 지금까지의 대화가 다 나온다. 아직 다 쓰이지 않은 마지막 줄·모르는 이벤트는 건너뛴다.
 * 변경 이유: 긴 작업이 도는 중에 새로고침하거나 다시 열면 이전 대화가 보이지 않았다 (소유자 2026-12-19, 전역 채팅).
 * 영향 범위: 데몬이 턴 도중 열기·보기에 돌려주는 transcript. 로그가 없거나 읽지 못하면 None (호출 쪽이 찍어 둔 화면을 쓴다). */
/// 세션 폴더의 로그로 만든 대화 줄 (`transcript` 와 같은 규칙). 로그를 읽지 못하면 None
pub fn transcript_from_log(dir: &Path) -> Option<Vec<Line>> {
    let text = std::fs::read_to_string(dir.join("session.v1.jsonl")).ok()?;
    let records: Vec<xita_session::Record> =
        text.lines().filter_map(|l| serde_json::from_str::<xita_session::Record>(l).ok()).collect();
    Some(transcript_of(&records))
}

fn transcript_of(records: &[xita_session::Record]) -> Vec<Line> {
    let line = |kind: &str, text: String, at: u64| Line { kind: kind.into(), text, at: Some(at) };
    let mut out = Vec::new();
    for rec in records {
        match &rec.event {
            Event::User { text, .. } => out.push(line("user", strip_note(text).to_string(), rec.ts_ms)),
            Event::Assistant { text, reasoning, .. } => {
                if let Some(rs) = reasoning.as_ref().filter(|rs| !rs.text.is_empty()) {
                    out.push(line("reasoning", rs.text.clone(), rec.ts_ms));
                }
                if !text.is_empty() {
                    out.push(line("assistant", text.clone(), rec.ts_ms));
                }
            }
            Event::ToolResult { name, outcome, content, .. } => out.push(line(
                "tool",
                crate::tr!(
                    "← {name} {outcome:?} · {}자",
                    "← {name} {outcome:?} · {} chars",
                    crate::i18n::commas(content.chars().count() as u64)
                ),
                rec.ts_ms,
            )),
            Event::Compaction { .. } => out.push(line(
                "notice",
                crate::tr!("(앞부분은 요약으로 압축됨)", "(earlier part compacted into a summary)"),
                rec.ts_ms,
            )),
            Event::Prune { replacements, .. } => out.push(line(
                "notice",
                crate::tr!("(오래된 도구 결과 {}건 정리됨)", "(pruned {} old tool result(s))", replacements.len()),
                rec.ts_ms,
            )),
            _ => {}
        }
    }
    out
}

/* 자식별 비용·시간 집계 (새, 2026-11-19, C5)
 * 변경 전 정책: 자식 목록은 스텝 수·도구 호출 수·끝났는지만 줬다. 자식이 토큰을 얼마 썼고 몇 분 돌았는지
 *   알려면 자식 기록을 일일이 열어야 했다(부모 /cost 는 부모 턴만 센다).
 * 변경 후 정책: 같은 로그 순회에서 step/end 의 usage 를 더해 입력·출력·캐시 토큰과 비용(USD)을 내고,
 *   로그 줄의 ts_ms 처음·끝 차이로 소요 시간을 낸다. 추가 파일 읽기는 없다.
 * 변경 이유: 어떤 서브에이전트가 비싸고 오래 걸렸는지 목록에서 바로 보게 (분석 C5, 소유자 지시 2026-11-19).
 * 영향 범위: child_stats 반환값과 /v1/sessions/{id}/agents 행, CLI /agents 목록. 비용은 provider 가 알려줬거나
 *   단가로 계산했을 때만 있고(구독형은 API 기준 환산값), 모르면 null 이다. 옛 로그에 usage 가 없으면 0 토큰·null 비용. */
/// 자식 세션 로그 집계 — 스텝·도구 호출·종료 여부와 토큰·비용·소요 시간
#[derive(Clone)]
struct ChildStats {
    steps: u64,
    calls: u64,
    done: bool,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    /// provider 가 알려줬거나 단가로 계산한 비용의 합. 한 번도 모르면 None
    cost_usd: Option<f64>,
    /// 로그 처음·끝 시각 차 (밀리초). 줄이 하나뿐이거나 시각이 없으면 0
    elapsed_ms: u64,
}

fn child_stats(dir: &Path) -> ChildStats {
    let mut s = ChildStats {
        steps: 0,
        calls: 0,
        done: false,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cost_usd: None,
        elapsed_ms: 0,
    };
    let Ok(text) = std::fs::read_to_string(dir.join("session.v1.jsonl")) else { return s };
    // 거꾸로 읽으므로 처음 만나는 ts_ms 가 가장 늦은 시각, 마지막이 가장 이른 시각이다
    let (mut newest, mut oldest) = (0u64, 0u64);
    for line in text.lines().rev() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if let Some(t) = v["ts_ms"].as_u64().filter(|t| *t > 0) {
            if newest == 0 {
                newest = t;
            }
            oldest = t;
        }
        match v["type"].as_str() {
            Some("step/end") => {
                steps_add(&mut s, &v["usage"]);
            }
            Some("tool/result") => s.calls += 1,
            Some("turn/end") if !s.done => s.done = true,
            _ => {}
        }
    }
    s.elapsed_ms = newest.saturating_sub(oldest);
    s
}

/// step/end 의 usage 를 더한다 (토큰은 항상, 비용은 알 때만)
fn steps_add(s: &mut ChildStats, usage: &serde_json::Value) {
    s.steps += 1;
    s.input_tokens += usage["input_tokens"].as_u64().unwrap_or(0);
    s.output_tokens += usage["output_tokens"].as_u64().unwrap_or(0);
    s.cache_read_tokens += usage["cache_read_tokens"].as_u64().unwrap_or(0);
    if let Some(c) = usage["cost_usd"].as_f64() {
        s.cost_usd = Some(s.cost_usd.unwrap_or(0.0) + c);
    }
}

/* 자식 집계는 로그가 자랐을 때만 다시 센다 (새, 2026-11-30)
 * 변경 전 정책: 자식 목록을 볼 때마다 자식마다 로그 전체를 읽어 처음부터 다시 셌다. 화면은 대화를 다시 그릴 때마다,
 *   도는 자식이 있으면 15초마다 이 목록을 부른다 — 자식 22개인 대화에서 매번 22개 로그를 전량 파싱했다.
 * 변경 후 정책: 로그 길이로 캐시한다(자식 로그는 덧붙이기만 한다). 길이가 그대로면 지난 집계를 그대로 쓴다.
 * 변경 이유: 앱·웹 채팅 내역 로딩이 느림 (소유자 2026-11-30).
 * 영향 범위: /v1/sessions/{id}/agents 행과 CLI /agents 목록의 값은 같다. 읽기 횟수만 줄어든다. */
type ChildCache = std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, (u64, ChildStats)>>;
static CHILD_STATS: std::sync::OnceLock<ChildCache> = std::sync::OnceLock::new();

fn child_stats_cached(dir: &Path, len: u64) -> ChildStats {
    let cache = CHILD_STATS.get_or_init(Default::default);
    if let Some((cached_len, st)) = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(dir)
        && *cached_len == len
    {
        return st.clone();
    }
    let st = child_stats(dir);
    cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(dir.to_path_buf(), (len, st.clone()));
    st
}

/// 부모 세션 폴더의 자식(서브에이전트) 세션 요약 행 (최근 먼저). CLI `/agents`·데몬 `/v1/sessions/{id}/agents` 공용.
pub fn agent_children_json(parent: &Path) -> Vec<serde_json::Value> {
    let root = parent.join("agents");
    let mut ids: Vec<String> = std::fs::read_dir(&root)
        .map(|it| {
            it.filter_map(|e| e.ok())
                .filter(|e| e.path().join("session.v1.jsonl").exists())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    ids.sort_by(|a, b| b.cmp(a));
    ids.into_iter().map(|id| agent_child_json(&root.join(&id), &id)).collect()
}

/* 자식 하나만 읽기 (새, 2026-11-30)
 * 변경 전 정책: 자식 상세(`/agents/{child}`)가 자식 하나의 행을 얻으려고 목록 전체를 다시 만든 뒤 그 id 를 찾았다.
 * 변경 후 정책: 행 하나를 만드는 함수(agent_child_json)를 목록과 상세가 같이 쓴다. 상세는 그 자식만 읽는다.
 * 변경 이유: 앱·웹 채팅 내역 로딩이 느림 (소유자 2026-11-30).
 * 영향 범위: 상세 응답의 행 값은 전과 같다. 목록 응답도 같다(같은 함수). */
pub fn agent_child_json(dir: &Path, id: &str) -> serde_json::Value {
    let task = std::fs::read_to_string(dir.join("task.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let meta = std::fs::metadata(dir.join("session.v1.jsonl")).ok();
    let st = child_stats_cached(dir, meta.as_ref().map(|m| m.len()).unwrap_or(0));
    let updated_at = meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    serde_json::json!({
        "id": id,
        "kind": task["kind"].as_str().unwrap_or("explore"),
        "description": task["description"].as_str().unwrap_or_default(),
        "task": task["prompt"].as_str().unwrap_or_default(),
        "steps": st.steps,
        "tool_calls": st.calls,
        /* 자식이 쓴 토큰·비용·시간 (새, 2026-11-19, C5) — 추가 키라 옛 화면은 그대로 */
        "input_tokens": st.input_tokens,
        "output_tokens": st.output_tokens,
        "cache_read_tokens": st.cache_read_tokens,
        "cost_usd": st.cost_usd,
        "elapsed_ms": st.elapsed_ms,
        /* 끊긴 자식을 "진행 중" 으로 보이지 않는다 (변경, 2026-11-19, C3)
         * 변경 전 정책: 상태를 자식 로그의 turn/end 유무로만 가렸다. 데몬이 죽어 중간에 끊긴 자식은
         *   turn/end 가 없으므로 영원히 "진행 중" 으로 보였다.
         * 변경 후 정책: 과제 복구가 자식 표지에 적은 state=interrupted 를 먼저 본다. 없으면 지금처럼 판정.
         * 변경 이유: 끊긴 서브에이전트가 계속 도는 것처럼 보여 소유자가 기다렸다 (C3 조사에서 확인).
         * 영향 범위: /v1/sessions/{id}/agents 행과 CLI /agents 목록의 status 값. done·running 뜻은 그대로. */
        "status": if task["state"].as_str() == Some("interrupted") {
            "interrupted"
        } else if st.done {
            "done"
        } else {
            "running"
        },
        "updated_at": updated_at,
    })
}

/// 자식 세션 기록을 화면 줄로 (없으면 None). CLI `/agents <id>`·데몬 상세 공용.
pub fn agent_transcript(dir: &Path) -> Option<Vec<Line>> {
    let text = std::fs::read_to_string(dir.join("session.v1.jsonl")).ok()?;
    let mut out = Vec::new();
    let line = |kind: &str, text: String, at: Option<u64>| Line { kind: kind.into(), text, at };
    for l in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(l) else { continue };
        let at = v["ts_ms"].as_u64();
        match v["type"].as_str() {
            Some("user/message") => out.push(line("user", v["text"].as_str().unwrap_or_default().to_string(), at)),
            Some("assistant/message") => {
                if let Some(rs) = v["reasoning"]["text"].as_str().filter(|s| !s.is_empty()) {
                    out.push(line("reasoning", rs.to_string(), at));
                }
                let t = v["text"].as_str().unwrap_or_default();
                let calls = v["tool_calls"].as_array().map(|c| c.len()).unwrap_or(0);
                if !t.is_empty() {
                    out.push(line("assistant", t.to_string(), at));
                } else if calls > 0 {
                    out.push(line("assistant", crate::tr!("(도구 {}개 호출)", "({} tool calls)", calls), at));
                }
            }
            Some("tool/result") => out.push(line(
                "tool",
                crate::tr!(
                    "← {} {} · {}자",
                    "← {} {} · {} chars",
                    v["name"].as_str().unwrap_or_default(),
                    v["outcome"].as_str().unwrap_or_default(),
                    v["content"].as_str().unwrap_or_default().chars().count()
                ),
                at,
            )),
            Some("context/compaction") => out.push(line(
                "notice",
                crate::tr!("(앞부분은 요약으로 압축됨)", "(earlier part compacted into a summary)"),
                at,
            )),
            Some("context/prune") => {
                out.push(line("notice", crate::tr!("(오래된 도구 결과 정리됨)", "(pruned old tool results)"), at))
            }
            _ => {}
        }
    }
    Some(out)
}

/// `/agents`: 이 세션의 서브에이전트 자식 목록. id 를 주면 그 기록을 보여 준다.
fn agents_command(runner: &Runner, args: &[&str]) -> CommandResult {
    let rows = agent_children_json(runner.session.dir());
    if let Some(want) = args.first() {
        let found = rows.iter().find(|r| r["id"].as_str().is_some_and(|id| id == *want || id.starts_with(want)));
        let Some(row) = found else {
            return CommandResult::say([crate::tr!(
                "그런 서브에이전트 세션이 없습니다: {want} (/agents 로 확인)",
                "no such subagent session: {want} (see /agents)"
            )]);
        };
        let id = row["id"].as_str().unwrap_or_default().to_string();
        let Some(lines) = agent_transcript(&runner.session.dir().join("agents").join(&id)) else {
            return CommandResult::say([crate::tr!(
                "기록을 읽지 못했습니다: {id}",
                "cannot read the transcript: {id}"
            )]);
        };
        let mut out = vec![format!(
            "{} · {} · {}",
            id,
            row["kind"].as_str().unwrap_or_default(),
            row["description"].as_str().unwrap_or_default()
        )];
        out.extend(lines.into_iter().map(|l| match l.kind.as_str() {
            "user" => crate::tr!("지시: {}", "task: {}", l.text),
            "reasoning" => crate::tr!("(추론) {}", "(reasoning) {}", l.text),
            _ => l.text,
        }));
        return CommandResult::say(out);
    }
    if rows.is_empty() {
        return CommandResult::say([crate::tr!(
            "이 대화에는 서브에이전트 세션이 없습니다",
            "this conversation has no subagent sessions"
        )]);
    }
    CommandResult::say(
        rows.iter()
            .map(|r| {
                let status = match r["status"].as_str() {
                    Some("done") => crate::tr!("마침", "done"),
                    Some("interrupted") => crate::tr!("끊김", "interrupted"),
                    _ => crate::tr!("진행 중", "running"),
                };
                format!(
                    "{}  {}  {}  · {} · {} {} · {} {}{}",
                    r["id"].as_str().unwrap_or_default(),
                    r["kind"].as_str().unwrap_or_default(),
                    r["description"].as_str().unwrap_or_default(),
                    status,
                    r["steps"].as_u64().unwrap_or(0),
                    crate::tr!("단계", "steps"),
                    r["tool_calls"].as_u64().unwrap_or(0),
                    crate::tr!("도구", "tools"),
                    child_cost_span(r),
                )
            })
            .collect::<Vec<String>>(),
    )
}

/* 자식 목록 줄에 쓴 시간·토큰·비용 (새, 2026-11-19, C5)
 * 변경 전 정책: 목록 줄은 상태·단계·도구 수뿐이라 자식이 얼마나 오래 돌고 얼마 썼는지 알 수 없었다.
 * 변경 후 정책: " · 2m 10s · 18,240 토큰 · $0.18" 을 뒤에 붙인다. 시간·토큰이 0 이면 그 부분은 빼고,
 *   비용을 모르면(null) 비용도 뺀다. 아무 값도 없으면 빈 문자열이라 옛 로그의 줄은 지금과 같다.
 * 변경 이유: 비싸고 오래 걸린 서브에이전트를 목록에서 바로 찾게 (분석 C5).
 * 영향 범위: CLI /agents 목록 줄뿐. 표기 규칙은 CLI 메트릭 줄과 같다. */
pub(crate) fn child_cost_span(r: &serde_json::Value) -> String {
    let mut out = String::new();
    let ms = r["elapsed_ms"].as_u64().unwrap_or(0);
    if ms > 0 {
        out.push_str(&format!(" · {}", short_span(ms)));
    }
    let tokens = r["input_tokens"].as_u64().unwrap_or(0) + r["output_tokens"].as_u64().unwrap_or(0);
    if tokens > 0 {
        out.push_str(&format!(" · {} {}", crate::i18n::commas(tokens), crate::tr!("토큰", "tokens")));
    }
    if let Some(c) = r["cost_usd"].as_f64() {
        // $0.0042 · $0.18 — CLI money() 와 같은 규칙
        let money = if c < 0.01 { format!("${c:.4}") } else { format!("${c:.2}") };
        out.push_str(&format!(" · {money}"));
    }
    out
}

/// 820ms · 1.3s · 42s · 1m 30s · 1h 5m — CLI `metrics::duration` 과 같은 모양.
/// xita-harness 는 xita-cli 를 쓸 수 없어(의존 방향) 목록 표시에 필요한 만큼만 여기 둔다.
pub(crate) fn short_span(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    let s = ms as f64 / 1_000.0;
    if s < 10.0 {
        let v = format!("{s:.1}");
        return format!("{}s", v.strip_suffix(".0").unwrap_or(&v));
    }
    if s < 60.0 {
        return format!("{}s", s.round());
    }
    let m = (s / 60.0).floor() as u64;
    if m >= 60 {
        let rest = m % 60;
        return if rest > 0 { format!("{}h {rest}m", m / 60) } else { format!("{}h", m / 60) };
    }
    let rest = (s % 60.0).round() as u64;
    if rest > 0 { format!("{m}m {rest}s") } else { format!("{m}m") }
}

/// Runner 가 붙인 `[xita note]` 는 화면 기록에서 뺀다 (사람이 친 말만 보이게)
pub(crate) fn strip_note(text: &str) -> &str {
    match (text.strip_prefix("[xita note]\n"), text.find("[/xita note]\n\n")) {
        (Some(_), Some(end)) => &text[end + "[/xita note]\n\n".len()..],
        _ => text,
    }
}

/// 한 턴의 결과 요약 (CLI 출력·데몬 `summary` 이벤트 공용)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Summary {
    pub session: String,
    pub provider: String,
    pub model: String,
    pub api: String,
    pub effort: Option<String>,
    /// 요청한 effort 를 받지 않아 낮춰 보냈으면 `[요청, 실제]`
    pub effort_downgrade: Option<(String, String)>,
    /// `Completed`·`Cancelled`·`MaxSteps`·`Failed`
    pub reason: String,
    pub steps: u64,
    pub usage: xita_llm::Usage,
    pub context_used: u64,
    pub context_window: u64,
    /// 압축했으면 `[요약한 메시지 수, 전 토큰, 후 토큰]`
    pub compacted: Option<(usize, u64, u64)>,
}

pub fn summary(out: &TurnOutcome, r: &Runner) -> Summary {
    let ctx = r.context();
    /*
     * 변경 전 정책: summary 가 sel(선택 모델)을 provider/model 로 보고했다. 폴백으로 다른 모델이 응답해도 선택 모델로 표시됐다.
     * 변경 후 정책: 실제 응답한 모델(세션 마지막 요청 헤더)을 보고한다. 헤더가 없으면 sel 로 폴백.
     * 변경 이유: opus 선택 후 인증 만료로 alibaba/deepseek 이 실제 응답하는데 summary·상태가 opus 로 표시됨 (소유자 지적 2026-12-04).
     * 영향 범위: 턴 summary 의 provider/model 표시. effort·usage·context 는 그대로.
     */
    let (provider, model) = match r.session.last_header() {
        Some((p, m, _)) => (p.to_string(), m.to_string()),
        None => (r.sel.provider.clone(), r.sel.model.clone()),
    };
    Summary {
        session: r.session.id.clone(),
        provider,
        model,
        api: r.api().to_string(),
        effort: r.sel.effort.map(|e| e.as_str().to_string()),
        effort_downgrade: r.effort_downgrade(),
        reason: format!("{:?}", out.result.reason),
        steps: out.result.steps,
        usage: out.result.usage.clone(),
        context_used: ctx.used,
        context_window: ctx.window,
        compacted: out.compacted.as_ref().map(|c| (c.summarized_messages, c.before_tokens, c.after_tokens)),
    }
}

/// 자동완성 후보: 모든 `provider/model`
pub fn model_choices(cfg: &Config) -> Vec<String> {
    cfg.providers.iter().flat_map(|p| p.models.iter().map(move |m| format!("{}/{m}", p.id))).collect()
}

/// 세션 화면 한 번에: 상태 + 기록 + 자동완성 후보 (데몬 `GET /v1/sessions/{id}/view`)
/*
 * 변경 전 정책: 자동완성 후보로 사용자 정의 명령(`commands`: [이름, 설명])만 실었다. 내장 명령(`/fork`·`/rename` …)은
 *   xita cli 만 `COMMANDS` 로 알았고, xita 웹·데스크탑은 `/` 를 친 뒤 목록을 보여 줄 수 없었다.
 * 변경 후 정책: `builtin_commands` 에 내장 명령을 `{name, args, about}`(about 은 화면 언어 설명)로 함께 싣는다.
 *   `commands` 는 그대로 둔다.
 * 변경 이유: xita 웹·데스크탑 입력창에 `/` 자동완성 팝업을 제공 (2026-11-14).
 * 영향 범위: view 응답에 필드 하나 추가 (약 40개, 이전 클라이언트는 무시). 모델 요청과 세션 로그는 그대로.
 */
pub fn view(r: &Runner) -> Value {
    let sessions = session_ids_in_dir(&r.home, &r.cwd, 20);
    json!({
        "status": status(r),
        "transcript": transcript(r),
        "status_line": status_line(r),
        "models": model_choices(&r.cfg),
        "language": crate::i18n::current().code(),
        "profiles": crate::connect::profiles(&r.home),
        "sessions": sessions,
        "commands": r.kit.commands.iter().map(|c| (format!("/{}", c.name), c.description.clone())).collect::<Vec<_>>(),
        "builtin_commands": COMMANDS
            .iter()
            .map(|c| json!({"name": c.name, "args": c.args, "about": c.describe()}))
            .collect::<Vec<_>>(),
        "title": std::fs::read_to_string(r.session.dir().join("title")).map(|t| t.trim().to_string()).unwrap_or_default(),
    })
}

#[cfg(test)]
mod session_list_tests {
    use super::*;

    #[test]
    fn transcript_from_log_matches_memory_and_skips_partial_line() {
        let root = std::env::temp_dir().join(format!("xita-tlog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut s = xita_session::Session::create(&root).unwrap();
        s.append(Event::User { text: "[xita note]\nhidden[/xita note]\n\n첫 말".into(), images: vec![] }).unwrap();
        s.append(Event::Assistant {
            text: "답".into(),
            tool_calls: vec![],
            usage: Default::default(),
            reasoning: None,
            effort: None,
        })
        .unwrap();
        let memory = transcript_of(s.records());
        // 다른 프로세스가 아직 쓰는 중인 마지막 줄은 건너뛴다
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(s.dir().join("session.v1.jsonl")).unwrap();
        write!(f, "{{\"seq\":2,\"ts_ms\":1,\"type\":\"user/mess").unwrap();
        let from_log = transcript_from_log(s.dir()).expect("log readable");
        assert_eq!(
            serde_json::to_value(&from_log).unwrap(),
            serde_json::to_value(&memory).unwrap(),
            "로그로 만든 줄이 메모리 기록으로 만든 줄과 같다"
        );
        assert_eq!(from_log.len(), 2);
        assert_eq!(from_log[0].text, "첫 말");
        assert!(transcript_from_log(&root.join("missing")).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn work_submit_carries_extra_instruction() {
        let base = "Start work item `c-1`: call xita_work_start, follow its handoff, verify the result, then call xita_work_finish with a short summary.";
        assert_eq!(work_submit("c-1", ""), base, "지침이 없으면 예전 문장 그대로");
        assert_eq!(
            work_submit("c-1", "fix #12 first"),
            format!("{base} Additional instruction from the owner: fix #12 first")
        );
    }

    #[test]
    fn branch_comes_from_head_without_running_git() {
        let d = std::env::temp_dir().join(format!("xita-branch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("repo/.git")).unwrap();
        std::fs::create_dir_all(d.join("repo/app/src")).unwrap();
        std::fs::write(d.join("repo/.git/HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        assert_eq!(git_branch(&d.join("repo/app/src")).as_deref(), Some("feature/x"));
        // 워크트리: .git 이 파일이고 gitdir 을 가리킨다
        std::fs::create_dir_all(d.join("wt-meta")).unwrap();
        std::fs::write(d.join("wt-meta/HEAD"), "0123456789abcdef\n").unwrap();
        std::fs::create_dir_all(d.join("wt")).unwrap();
        std::fs::write(d.join("wt/.git"), format!("gitdir: {}\n", d.join("wt-meta").display())).unwrap();
        assert_eq!(git_branch(&d.join("wt")).as_deref(), Some("0123456"), "detached HEAD shows a short commit");
        assert_eq!(git_branch(Path::new("/")), None);
    }

    #[test]
    fn sessions_know_their_folder() {
        let home = std::env::temp_dir().join(format!("xita-sl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        for (id, cwd, text) in [("a1", "/p/beam", "hi"), ("a2", "/p/other", "yo"), ("a3", "/p/beam", "")] {
            let d = home.join("sessions").join(id);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("cwd"), format!("{cwd}\n")).unwrap();
            let line = if text.is_empty() {
                String::new()
            } else {
                format!("{{\"type\":\"user/message\",\"text\":\"{text}\"}}\n")
            };
            std::fs::write(d.join("session.v1.jsonl"), line).unwrap();
        }
        let here: Vec<String> = list_sessions(&home)
            .into_iter()
            .filter(|s| !s.empty && s.in_dir(Path::new("/p/beam")))
            .map(|s| s.id)
            .collect();
        assert_eq!(here, ["a1"]);
        assert_eq!(list_sessions(&home).len(), 3);
        let _ = std::fs::remove_dir_all(&home);
    }

    /* 화면(view)의 세션 목록은 제목을 만들지 않아도 같은 값이어야 한다 (2026-11-30) */
    #[test]
    fn ids_in_dir_match_the_titled_list() {
        let home = std::env::temp_dir().join(format!("xita-ids-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        for (id, cwd) in [("b1", "/p/beam"), ("b2", "/p/other"), ("b3", "/p/beam"), ("b4", "/p/beam")] {
            let d = home.join("sessions").join(id);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("cwd"), format!("{cwd}\n")).unwrap();
            // 제목을 찾으려면 로그를 읽어야 한다 — id 만 보는 경로는 이 파일을 열지 않는다
            std::fs::write(d.join("session.v1.jsonl"), "{\"type\":\"user/message\",\"text\":\"hi\"}\n").unwrap();
        }
        let dir = Path::new("/p/beam");
        let titled: Vec<String> = list_sessions(&home).into_iter().filter(|s| s.in_dir(dir)).map(|s| s.id).collect();
        assert_eq!(session_ids_in_dir(&home, dir, 20), titled);
        assert_eq!(session_ids_in_dir(&home, dir, 2), ["b4", "b3"], "최근 순으로 limit 만큼");
        assert!(session_ids_in_dir(&home, Path::new("/p/none"), 20).is_empty());
        let _ = std::fs::remove_dir_all(&home);
    }

    /* 첫 메시지는 로그 앞쪽에서 찾고 끝까지 읽지 않는다 (2026-11-30) */
    #[test]
    fn first_message_stops_at_the_first_user_line() {
        let d = std::env::temp_dir().join(format!("xita-first-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let log = d.join("session.v1.jsonl");
        std::fs::write(&log, "{\"type\":\"session/start\"}\n{\"type\":\"user/message\",\"text\":\"첫 말\"}\n").unwrap();
        assert_eq!(first_user_message(&log).as_deref(), Some("첫 말"));
        // 뒤에 깨진 줄이 있어도 앞의 첫 말을 이미 찾았으므로 영향을 받지 않는다
        std::fs::write(&log, "{\"type\":\"user/message\",\"text\":\"앞\"}\nnot json at all\n").unwrap();
        assert_eq!(first_user_message(&log).as_deref(), Some("앞"));
        std::fs::write(&log, "{\"type\":\"step/end\"}\n").unwrap();
        assert_eq!(first_user_message(&log), None);
        assert_eq!(first_user_message(&d.join("missing.jsonl")), None);
        let _ = std::fs::remove_dir_all(&d);
    }
}
