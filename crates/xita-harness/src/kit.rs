//! 사용자 하네스를 파일에서 읽는다. 코드를 다시 빌드하지 않고 갈아 끼운다.
//!
//! 하네스 폴더(`harness_dirs`, 뒤에 오는 폴더가 같은 이름을 덮어쓴다) 안의 구성:
//!
//! | 경로 | 역할 | 모델에 보이는 방식 |
//! | --- | --- | --- |
//! | `AGENTS.md`, `CLAUDE.md`, `rules/*.md` | 규칙·페르소나 | system 메시지에 이어 붙임 |
//! | `skills/<name>/SKILL.md` (frontmatter `name`, `description`) | 스킬 | system 에는 목록만, 본문은 `skill` 도구로 필요할 때 |
//! | `hooks.toml`, `hooks.d/*.toml` | 훅 (아래 표). 설치기가 만든 훅은 `hooks.d/` 에 | 실행 파일. 결과만 도구 결과·사용자 메시지로 보인다 |
//! | `policy.toml` | 도구 허용·차단 | 차단된 도구는 아예 보이지 않는다 |
//!
//! Claude Code 의 `~/.claude` 구조(`CLAUDE.md`, `skills/*/SKILL.md`)와 같아서 그 폴더를 그대로 넣어도 된다.
//!
//! 프로젝트 스킬: 세션 작업 폴더에서 git 저장소 맨 위까지(비-git 이면 작업 폴더 + 바로 아래 하위 저장소들)
//! `project_skill_dirs`(기본 `.agents/skills`·`.claude/skills`)를 스캔해 스킬 목록에 더한다([`Kit::set_project_skills`]).
//! 같은 이름은 하네스 스킬이 이기고, 프로젝트 안에서는 목록 뒤쪽(가까운 폴더·하위 저장소)이 이긴다.
//!
//! 훅 규약 (Claude Code 와 같음): stdin 으로 JSON, 종료 코드 2 = 막음(stderr 가 사유), 그 밖의 실패는 경고만.
//! `pre_tool` 은 stdout JSON `hookSpecificOutput.permissionDecision` 도 읽는다: `deny` 는 막고, `ask` 는
//! 사람에게 승인 카드로 묻고(auto 모드에서도), `allow` 는 통과한다. 물을 사람이 없으면 거절한다.
//! payload 에는 xita 필드(`event`, `tool`, `arguments`)와 Claude Code 호환 필드(`hook_event_name`, `tool_name`,
//! `tool_input`, `cwd`)를 함께 넣어 Claude Code 용으로 만든 훅을 그대로 쓴다. 승인 통로가 있으면 지금
//! `mode`(auto·ask·plan)·`attended`·`hands_off` 도 실어 훅이 무인 실행과 사람 앞을 구분할 수 있게 한다.
//! `post_tool` 의 stdout 은 도구 결과 뒤에 붙는다 (모델이 본다 → 세션에 기록된다).
//! 훅 프로세스 환경에는 턴을 보낸 터미널의 식별 변수([`TERMINAL_ENV`], 예: `TERM_PROGRAM`·`__CFBundleIdentifier`·`TMUX_PANE`)가
//! 들어간다 — xita cli 가 데몬·턴 워커에 턴을 맡겨도 훅은 그 터미널에서 돈 것처럼 보인다 (Claude Code 훅과 같다).
//!
//! | event | Claude Code 이름 | 시점 | 막기 |
//! | --- | --- | --- | --- |
//! | `session_start` | SessionStart | 세션의 첫 턴 직전 | - |
//! | `prompt` | UserPromptSubmit | 사용자 입력마다 | - |
//! | `pre_tool` | PreToolUse | 도구 실행 직전 | exit 2 또는 `permissionDecision:"deny"` → 도구 오류, `"ask"` → 승인 카드 |
//! | `post_tool` | PostToolUse | 도구 결과 기록 직전 | - |
//! | `stop` | Stop | 모델이 턴을 끝내려 할 때 | exit 2(stderr) 또는 stdout `{"decision":"block","reason":..}` → 사유를 사용자 메시지로 남기고 이어서 돈다 |
//! | `turn_end` | - | 턴이 닫힌 뒤 (알림용) | - |
//! | `notification` | Notification | 사람이 봐야 할 때: 도구 승인 대기(`permission_prompt`), 턴이 끝나 입력 대기(`idle_prompt`). `tools` 는 `notification_type` 거르기 | - |
//!
//! ## Model Experience
//! - What the model sees: 규칙 본문 + 스킬 이름·설명 목록(프로젝트 스킬 포함) + `skill` 도구 + 허용된 도구만.
//! - Token effect: 규칙 전문과 스킬 한 줄씩. 스킬 본문은 부를 때만. 프로젝트 스킬도 목록에 한 줄씩 늘어난다.
//! - KV Cache effect: 세션 첫 system 메시지로 한 번 기록되고 바뀌지 않는다. 하네스를 고치면 새 세션부터 반영된다.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use xita_llm::{BoxFuture, ToolCall, ToolSpec};
use xita_loop::{Hook, PreTool};
use xita_tools::{Concurrency, Registry, Tool, ToolOutput};

#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    pub name: String,
    pub path: PathBuf,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub dir: PathBuf,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HookDef {
    /// [`EVENTS`] 중 하나
    pub event: String,
    /// 도구 이름 패턴 (`*` 와일드카드). 비우면 전부. `notification` 훅에서는 `notification_type` 패턴.
    #[serde(default)]
    pub tools: Vec<String>,
    /// 실행 argv (셸을 거치지 않는다). 상대 경로는 하네스 폴더 기준.
    pub command: Vec<String>,
    #[serde(default = "default_hook_timeout")]
    pub timeout_secs: u64,
    #[serde(skip)]
    pub base: PathBuf,
}

pub const EVENTS: [&str; 7] = ["session_start", "prompt", "pre_tool", "post_tool", "stop", "turn_end", "notification"];

fn default_hook_timeout() -> u64 {
    10
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct HooksFile {
    #[serde(default)]
    hooks: Vec<HookDef>,
}

#[derive(Debug, Default, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// 비어 있지 않으면 이 패턴에 맞는 도구만 쓴다
    #[serde(default)]
    pub allow: Vec<String>,
    /// 이 패턴에 맞는 도구는 쓰지 않는다
    #[serde(default)]
    pub deny: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyFile {
    #[serde(default)]
    tools: Policy,
}

#[derive(Debug, Default, Clone)]
pub struct Kit {
    pub dirs: Vec<PathBuf>,
    pub rules: Vec<Rule>,
    pub skills: Vec<Skill>,
    pub hooks: Vec<HookDef>,
    pub policy: Policy,
    /// `commands/<이름>.md` — 사용자 정의 슬래시 명령 (이름순)
    pub commands: Vec<UserCommand>,
    /// 하네스 폴더에서 읽은 스킬 원본. [`Kit::set_project_skills`] 가 프로젝트 몫을 갈아끼울 때 기준으로 쓴다.
    harness_skills: Vec<Skill>,
}

/*
 * 변경 전 정책: 슬래시 명령은 xita 에 들어 있는 것뿐이라, 자주 쓰는 지시는 매번 직접 쳐야 했다.
 * 변경 후 정책: 하네스 폴더의 `commands/<이름>.md` 가 `/<이름>` 이 된다. 실행하면 본문(frontmatter 뒤)을 사용자 메시지로
 *   보낸다. 본문의 `$ARGUMENTS` 는 명령 뒤에 친 글로 바꾸고, 없으면 끝에 붙인다. frontmatter `description` 은 목록 설명.
 *   뒤 폴더가 같은 이름을 덮어쓰고, 내장 명령과 같은 이름은 무시한다.
 * 변경 이유: 사용자 정의 명령으로 반복 지시를 묶어 두게 (사용자 요청).
 * 영향 범위: 하네스 폴더의 `commands/`. 보낸 글은 보통 메시지와 같이 로그에 남는다.
 */
#[derive(Debug, Clone, PartialEq)]
pub struct UserCommand {
    /// `/` 를 뺀 이름
    pub name: String,
    pub description: String,
    pub body: String,
    pub path: PathBuf,
}

impl UserCommand {
    /// 보낼 메시지
    pub fn expand(&self, args: &str) -> String {
        let args = args.trim();
        if self.body.contains("$ARGUMENTS") {
            self.body.replace("$ARGUMENTS", args)
        } else if args.is_empty() {
            self.body.clone()
        } else {
            format!("{}\n\n{args}", self.body)
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{path}: {message}")]
pub struct KitError {
    pub path: String,
    pub message: String,
}

/* 맨 `~` 도 홈으로 편다 (새)
 * 변경 전 정책: `~/…` 만 홈으로 풀고 맨 `~` 는 그대로 두어 `$XITA_HOME/~` 라는 폴더를 가리켰다.
 *   `[tools] roots = ["~"]` 처럼 적으면 홈이 아니라 존재하지 않는 폴더가 허용 목록에 들어갔다.
 * 변경 후 정책: 맨 `~` 하나도 홈으로 편다. 파일 도구의 경로 해석(fs_tools::real_path)과 같은 규칙이다.
 * 변경 이유: 같은 `~` 표기가 모듈마다 다르게 풀려 설정이 의도와 달리 적용됐다 (2026-11-19 불일치 전수 조사).
 * 영향 범위: `[tools] roots` 등 이 함수로 푸는 설정 경로. `~/…`·절대 경로·상대 경로는 전과 같다.
 */
pub fn expand(home: &Path, p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if s == "~" {
        return PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rest);
    }
    if p.is_absolute() { p.to_path_buf() } else { home.join(p) }
}

/// 폴더들을 차례로 읽는다. 없는 폴더는 건너뛴다. 잘못된 파일은 바로 실패한다.
pub fn load(home: &Path, dirs: &[PathBuf]) -> Result<Kit, KitError> {
    let mut rules: BTreeMap<String, Rule> = BTreeMap::new();
    let mut skills: BTreeMap<String, Skill> = BTreeMap::new();
    let mut hooks = Vec::new();
    let mut policy = Policy::default();
    let mut used = Vec::new();
    let mut commands: BTreeMap<String, UserCommand> = BTreeMap::new();
    for d in dirs {
        let dir = expand(home, d);
        if !dir.is_dir() {
            continue;
        }
        used.push(dir.clone());
        for top in ["AGENTS.md", "CLAUDE.md"] {
            let p = dir.join(top);
            if p.is_file() {
                rules.insert(format!("0-{top}"), Rule { name: top.into(), text: read(&p)?, path: p });
            }
        }
        for p in sorted_entries(&dir.join("rules")).into_iter().filter(|p| p.extension().is_some_and(|e| e == "md")) {
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            rules.insert(format!("1-{name}"), Rule { name, text: read(&p)?, path: p });
        }
        for sd in sorted_entries(&dir.join("skills")).into_iter().filter(|p| p.is_dir()) {
            if !sd.join("SKILL.md").is_file() {
                continue;
            }
            let skill = read_skill(&sd)?;
            skills.insert(skill.name.clone(), skill);
        }
        for p in sorted_entries(&dir.join("commands")).into_iter().filter(|p| p.extension().is_some_and(|e| e == "md"))
        {
            let name = p.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let builtin = crate::commands::COMMANDS.iter().any(|c| c.name.trim_start_matches('/') == name);
            if builtin || name.is_empty() || name.contains(char::is_whitespace) {
                continue;
            }
            let text = read(&p)?;
            let fm = frontmatter(&text);
            let body = strip_frontmatter(&text).trim().to_string();
            let description = fm
                .get("description")
                .cloned()
                .unwrap_or_else(|| body.lines().next().unwrap_or_default().chars().take(80).collect());
            commands.insert(name.clone(), UserCommand { name, description, body, path: p });
        }
        let mut hook_files = vec![dir.join("hooks.toml")];
        hook_files.extend(
            sorted_entries(&dir.join("hooks.d")).into_iter().filter(|p| p.extension().is_some_and(|e| e == "toml")),
        );
        for hp in hook_files.into_iter().filter(|p| p.is_file()) {
            let f: HooksFile = parse_toml(&hp)?;
            for mut h in f.hooks {
                if !EVENTS.contains(&h.event.as_str()) || h.command.is_empty() {
                    return Err(KitError {
                        path: hp.display().to_string(),
                        message: format!("hook event must be {} with a command (got {})", EVENTS.join("|"), h.event),
                    });
                }
                h.base = dir.clone();
                hooks.push(h);
            }
        }
        let pp = dir.join("policy.toml");
        if pp.is_file() {
            let f: PolicyFile = parse_toml(&pp)?;
            if !f.tools.allow.is_empty() {
                policy.allow = f.tools.allow;
            }
            policy.deny.extend(f.tools.deny);
        }
    }
    let harness_skills: Vec<Skill> = skills.values().cloned().collect();
    Ok(Kit {
        dirs: used,
        rules: rules.into_values().collect(),
        skills: harness_skills.clone(),
        hooks,
        policy,
        commands: commands.into_values().collect(),
        harness_skills,
    })
}

/*
 * 변경 전 정책: 프로젝트 탐색 범위는 git 저장소 맨 위 → 작업 폴더뿐이어서, 작업 폴더가 git 저장소가 아니면
 *   작업 폴더 하나만 읽었다. xita-app 처럼 저장소들을 담은 모노레포 래퍼에서 세션을 열면 바로 아래
 *   core/·desktop/ 저장소의 지침(AGENTS.md)과 스킬이 실리지 않았다.
 * 변경 후 정책: 작업 폴더가 git 저장소가 아니면 작업 폴더에 이어 바로 아래 하위 git 저장소들(`.git` 있는 폴더, 이름순)도
 *   탐색 범위에 넣는다. 프로젝트 지침과 프로젝트 스킬이 이 범위를 공유하므로 둘 다 하위 저장소를 인식한다.
 *   하위 저장소는 루트만 읽는다(재귀 없음). git 저장소 안에서 연 세션은 전과 같다(형제·하위 저장소는 안 읽음).
 * 변경 이유: 데스크탑 제품 채팅은 모노레포 맨 위 폴더에서 세션을 열므로, 래퍼에서 열어도 하위 저장소 규칙을 따르게 (사용자 요청).
 * 영향 범위: 비-git 작업 폴더에서 여는 새 세션의 지침·스킬 목록. 지침은 기존 상한(파일당 32KB·합 64KB)을 그대로 쓴다.
 *   하위 저장소가 많은 폴더(예: ~/workspace)에서 열면 그만큼 목록이 늘어난다. 기존 세션 로그는 그대로다.
 */
/// 프로젝트 탐색 폴더: git 저장소 맨 위 → 작업 폴더 순서 (둘 다 포함).
/// git 저장소가 아니면 작업 폴더 + 바로 아래 하위 git 저장소들(이름순).
/// 프로젝트 지침(`crate::project_instructions`)과 프로젝트 스킬이 같은 범위를 쓴다.
pub(crate) fn project_dirs(cwd: &Path) -> Vec<PathBuf> {
    let root = std::process::Command::new("git")
        .args(["-C", &cwd.display().to_string(), "rev-parse", "--show-toplevel"])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
        .and_then(|p| p.canonicalize().ok());
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    // 저장소 맨 위 → 작업 폴더 순서
    match root.filter(|r| cwd.starts_with(r)) {
        Some(r) => {
            let mut v: Vec<PathBuf> =
                cwd.ancestors().take_while(|d| d.starts_with(&r)).map(Path::to_path_buf).collect();
            v.reverse();
            v
        }
        None => {
            // 모노레포 래퍼: 작업 폴더 다음에 바로 아래 하위 저장소들 (이름순)
            let mut v = vec![cwd.clone()];
            for child in sorted_entries(&cwd) {
                if child.is_dir() && child.join(".git").exists() {
                    v.push(child);
                }
            }
            v
        }
    }
}

impl Kit {
    /*
     * 변경 전 정책: 스킬은 하네스 폴더(`harness_dirs`)의 `skills/` 만 읽었다. 프로젝트 저장소의
     *   `.agents/skills`·`.claude/skills` 에 넣어 둔 스킬은 세션에 실리지 않았다.
     * 변경 후 정책: 세션 작업 폴더에서 git 저장소 맨 위까지(비-git 이면 작업 폴더 + 바로 아래 하위 저장소, `project_dirs`)
     *   `project_skill_dirs`(기본 `.agents/skills`·`.claude/skills`)를 위 폴더부터 순서대로 스캔해 스킬 목록에 더한다.
     *   같은 이름은 하네스 스킬이 이기고, 프로젝트 안에서는
     *   가까운 폴더·목록 뒤쪽이 이긴다. 읽기 실패한 프로젝트 파일은 건너뛴다(프로젝트 지침과 같은 정책).
     *   `dirs` 가 비면 끔. 세션을 다시 열 때마다 이전 프로젝트 몫을 빼고 새로 읽는다.
     * 변경 이유: 프로젝트에 넣어 둔 스킬을 자동으로 읽어 쓰게 (사용자 요청).
     * 영향 범위: 세션을 열 때의 스킬 목록(system)과 `skill` 도구. 기존 세션 로그는 그대로다.
     *   프로젝트마다 목록이 달라져 프로젝트끼리는 system 앞부분 캐시를 나누지 않는다 (같은 프로젝트 안에서는 같다).
     */
    pub fn set_project_skills(&mut self, cwd: &Path, dirs: &[String]) {
        self.skills = self.harness_skills.clone();
        if dirs.is_empty() {
            return;
        }
        let mut project: BTreeMap<String, Skill> = BTreeMap::new();
        for d in project_dirs(cwd) {
            for name in dirs {
                for sd in sorted_entries(&d.join(name)).into_iter().filter(|p| p.is_dir()) {
                    if !sd.join("SKILL.md").is_file() {
                        continue;
                    }
                    let Ok(skill) = read_skill(&sd) else { continue };
                    project.insert(skill.name.clone(), skill);
                }
            }
        }
        let mut merged: BTreeMap<String, Skill> =
            self.harness_skills.iter().cloned().map(|s| (s.name.clone(), s)).collect();
        for (name, skill) in project {
            merged.entry(name).or_insert(skill);
        }
        self.skills = merged.into_values().collect();
    }

    /// persona 뒤에 붙일 system 내용
    pub fn system_text(&self, persona: Option<&str>) -> Option<String> {
        let mut parts: Vec<String> = persona.map(str::to_string).into_iter().collect();
        for r in &self.rules {
            let t = r.text.trim();
            if !t.is_empty() {
                parts.push(t.to_string());
            }
        }
        if !self.skills.is_empty() {
            let list: Vec<String> = self
                .skills
                .iter()
                .map(|s| format!("- {}: {}", s.name, s.description.lines().next().unwrap_or_default()))
                .collect();
            parts.push(format!(
                "## Skills\nWhen a request matches a skill below, load it with the `skill` tool before acting and follow it.\n{}",
                list.join("\n")
            ));
        }
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    }

    pub fn allows(&self, tool: &str) -> bool {
        (self.policy.allow.is_empty() || self.policy.allow.iter().any(|p| glob(p, tool)))
            && !self.policy.deny.iter().any(|p| glob(p, tool))
    }

    /// 정책을 적용하고 스킬 도구를 더한다
    pub fn apply(&self, mut registry: Registry) -> Registry {
        if !self.skills.is_empty() {
            let _ = registry.register(Arc::new(SkillTool { skills: self.skills.clone() }));
        }
        for spec in registry.specs() {
            if !self.allows(&spec.name) {
                registry.remove(&spec.name);
            }
        }
        registry
    }

    /// `cwd` 는 세션의 작업 폴더 (훅 payload 의 `cwd`). 데몬은 세션마다 다르다.
    pub fn hook(
        &self,
        session_dir: PathBuf,
        cwd: PathBuf,
        approvals: Option<std::sync::Arc<crate::permissions::Approvals>>,
    ) -> Option<Arc<dyn Hook>> {
        (!self.hooks.is_empty())
            .then(|| Arc::new(ShellHooks { hooks: self.hooks.clone(), session_dir, cwd, approvals }) as Arc<dyn Hook>)
    }

    /// 결과를 쓰지 않는 훅 (`session_start`·`prompt`·`turn_end`·`notification`). payload 에 Claude Code 호환 필드를 더한다.
    /// `terminal` = 턴을 보낸 터미널의 식별 변수 ([`Approvals::client_env`](crate::permissions::Approvals::client_env)). 훅 환경에 넣는다.
    pub async fn fire(&self, event: &str, session_dir: &Path, cwd: &Path, mut payload: Value, terminal: &TerminalEnv) {
        if !self.hooks.iter().any(|h| h.event == event) {
            return;
        }
        if let Value::Object(m) = &mut payload {
            m.insert("event".into(), json!(event));
            m.insert("hook_event_name".into(), json!(claude_event(event)));
            m.insert("session_id".into(), json!(session_id_of(session_dir)));
            m.insert("session_dir".into(), json!(session_dir));
            m.insert("cwd".into(), json!(cwd));
        }
        let kind = payload["notification_type"].as_str().unwrap_or_default().to_string();
        for h in self.hooks.iter().filter(|h| h.event == event) {
            // notification 훅의 tools 는 알림 종류 거르기 (비우면 전부)
            if event == "notification" && !h.tools.is_empty() && !h.tools.iter().any(|p| glob(p, &kind)) {
                continue;
            }
            let _ = run_hook(h, &payload, terminal).await;
        }
    }
}

/* 턴을 보낸 터미널을 훅에 (새, 2026-12-10)
 * 변경 전 정책: 훅은 훅을 띄운 프로세스의 환경을 그대로 물려받았다. xita cli 는 턴을 데몬(xitad)·턴 워커에 맡기므로 훅은 launchd
 *   데몬 환경에서 돌아 `TERM_PROGRAM`·`__CFBundleIdentifier` 같은 터미널 식별 변수가 비었다. 그래서 훅을 받는 알림 앱이 어느
 *   터미널로 가야 할지 몰랐다(Muxy 에서 띄운 xita 의 알림 → 터미널 대신 Xita 앱이 열림).
 * 변경 후 정책: xita cli 가 턴을 보낼 때 자기 터미널 식별 변수(아래 목록만, 토큰류는 없음)를 함께 보내고, 데몬·워커는 그 값을
 *   훅 자식 프로세스의 환경에만 넣는다 (워커·셸 도구 전체 환경은 그대로). 웹·데스크탑 턴은 보내지 않으므로 전과 같다.
 * 변경 이유: Claude Code 훅처럼 훅이 그 터미널에서 돈 것으로 보이게 — 특정 앱 연동이 아니라 표준 터미널 신호 (소유자 2026-12-10).
 * 영향 범위: 데몬 경유 xita cli 턴의 모든 훅(pre_tool·post_tool·stop·session_start·prompt·turn_end·notification).
 *   --local 턴은 원래 그 터미널 프로세스에서 돌아 같다.
 */
/// 터미널을 가리키는 표준 환경 변수 (값에 비밀이 없는 것만). 이 밖의 이름은 받아도 버린다
pub const TERMINAL_ENV: &[&str] = &[
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "TERM_SESSION_ID",
    "ITERM_SESSION_ID",
    "TMUX",
    "TMUX_PANE",
    "KITTY_WINDOW_ID",
    "WEZTERM_PANE",
    "GHOSTTY_RESOURCES_DIR",
    "WT_SESSION",
    "MUXY_SESSION_ID",
    // xita 데스크탑 앱 안 터미널 탭 (`xita://terminal?id=` 로 그 탭을 연다)
    "XITA_TERMINAL_ID",
    /* BeamLink 터미널 탭 (2026-12-13 소유자 결정)
     * 변경 전 정책: 목록에 없어 데몬 경유 턴의 훅이 BeamLink 의 어느 탭에서 온 턴인지 알 수 없었다.
     * 변경 후 정책: BeamLink pane 의 식별 변수(`BEAMLINK_TERMINAL_ID`, 값은 `w3` 같은 탭 id — 비밀 아님)도 넘긴다.
     * 변경 이유: 터미널 쪽 훅이 자기 탭에 상태를 알릴 수 있게 — 다른 터미널 식별 변수와 같은 공통 방식.
     * 영향 범위: BeamLink 안에서 띄운 xita cli 턴의 훅 환경에 변수 하나가 더 들어간다. 그 밖의 턴은 같다.
     */
    "BEAMLINK_TERMINAL_ID",
    "__CFBundleIdentifier",
    "VSCODE_PID",
    "CURSOR_TRACE_ID",
    "ZED_TERM",
    "WARP_IS_LOCAL_SHELL_SESSION",
];

/// 터미널 식별 변수 (이름 → 값)
pub type TerminalEnv = BTreeMap<String, String>;

/// 데몬이 턴 워커에 터미널 식별 변수를 넘기는 환경 변수 (JSON 객체). 워커는 읽어서 훅 환경에만 쓴다
pub const CLIENT_TERMINAL_VAR: &str = "XITA_CLIENT_TERMINAL";

/// 목록에 있는 이름만, 값은 한 줄·512자 이하만 남긴다 (화면이 보낸 값을 그대로 믿지 않는다)
pub fn clean_terminal_env(env: TerminalEnv) -> TerminalEnv {
    env.into_iter()
        .filter(|(k, v)| {
            TERMINAL_ENV.contains(&k.as_str()) && !v.is_empty() && v.len() <= 512 && !v.contains(['\0', '\n', '\r'])
        })
        .collect()
}

/// 이 프로세스(xita cli 가 뜬 터미널)의 식별 변수
pub fn terminal_env_here() -> TerminalEnv {
    clean_terminal_env(TERMINAL_ENV.iter().filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v))).collect())
}

/// `*` 만 지원하는 단순 패턴
pub fn glob(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == name;
    }
    let mut rest = name;
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            let Some(r) = rest.strip_prefix(part) else { return false };
            rest = r;
        } else if i == parts.len() - 1 {
            return rest.ends_with(part);
        } else {
            let Some(pos) = rest.find(part) else { return false };
            rest = &rest[pos + part.len()..];
        }
    }
    true
}

fn claude_event(event: &str) -> &'static str {
    match event {
        "session_start" => "SessionStart",
        "prompt" => "UserPromptSubmit",
        "pre_tool" => "PreToolUse",
        "post_tool" => "PostToolUse",
        "stop" => "Stop",
        "notification" => "Notification",
        _ => "TurnEnd",
    }
}

fn session_id_of(dir: &Path) -> String {
    dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// stop 훅 결과에서 막는 사유: exit 2 의 stderr(없으면 stdout), 또는 stdout JSON `decision: "block"`
fn stop_block(run: &HookRun) -> Option<String> {
    if run.code == Some(2) {
        let reason = if run.stderr.is_empty() { &run.stdout } else { &run.stderr };
        return Some(if reason.is_empty() { "blocked by stop hook".into() } else { reason.clone() });
    }
    if run.code != Some(0) {
        return None;
    }
    let v: Value = serde_json::from_str(&run.stdout).ok()?;
    (v["decision"] == "block").then(|| v["reason"].as_str().unwrap_or("blocked by stop hook").to_string())
}

fn read(p: &Path) -> Result<String, KitError> {
    std::fs::read_to_string(p).map_err(|e| KitError { path: p.display().to_string(), message: e.to_string() })
}

fn parse_toml<T: for<'de> Deserialize<'de>>(p: &Path) -> Result<T, KitError> {
    toml::from_str(&read(p)?).map_err(|e| KitError { path: p.display().to_string(), message: e.to_string() })
}

fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> =
        std::fs::read_dir(dir).map(|it| it.filter_map(|e| e.ok().map(|e| e.path())).collect()).unwrap_or_default();
    v.sort();
    v
}

/// 스킬 폴더 하나를 읽는다 (`SKILL.md` + frontmatter `name`·`description`).
fn read_skill(sd: &Path) -> Result<Skill, KitError> {
    let text = read(&sd.join("SKILL.md"))?;
    let fm = frontmatter(&text);
    let dir_name = sd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name = fm.get("name").cloned().unwrap_or(dir_name);
    let description = fm.get("description").cloned().unwrap_or_default();
    Ok(Skill { name, description, dir: sd.to_path_buf() })
}

fn frontmatter(text: &str) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return m;
    }
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            m.insert(k.trim().to_string(), v.trim().trim_matches('"').trim_matches('\'').to_string());
        }
    }
    m
}

/// 스킬 폴더 안의 파일만 읽는다 (폴더 밖 경로·심볼릭 링크 탈출 차단, 200KB 제한)
fn read_skill_file(dir: &Path, file: &str) -> ToolOutput {
    const LIMIT: u64 = 200_000;
    let Ok(base) = dir.canonicalize() else { return ToolOutput::error("skill folder is missing") };
    let Ok(target) = base.join(file).canonicalize() else {
        return ToolOutput::error(format!("no such file in skill: {file}"));
    };
    if !target.starts_with(&base) {
        return ToolOutput::error("file must be inside the skill folder");
    }
    if target.is_dir() {
        let names: Vec<String> = sorted_entries(&target)
            .into_iter()
            .filter_map(|p| p.strip_prefix(&base).ok().map(|r| r.display().to_string()))
            .collect();
        return ToolOutput::ok(format!("{file}/ contains: {}", names.join(", ")));
    }
    match std::fs::metadata(&target) {
        Ok(m) if m.len() > LIMIT => ToolOutput::error(format!("{file} is too large ({} bytes)", m.len())),
        Ok(_) => match std::fs::read_to_string(&target) {
            Ok(t) => ToolOutput::ok(t),
            Err(e) => ToolOutput::error(format!("{file}: {e}")),
        },
        Err(e) => ToolOutput::error(format!("{file}: {e}")),
    }
}

fn strip_frontmatter(text: &str) -> &str {
    if let Some(rest) = text.strip_prefix("---")
        && let Some(end) = rest.find("\n---")
    {
        return rest[end + 4..].trim_start_matches(['\r', '\n']);
    }
    text
}

/// `skill` 도구: 스킬 본문과 같은 폴더의 파일 목록을 돌려준다.
struct SkillTool {
    skills: Vec<Skill>,
}

impl Tool for SkillTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "skill".into(),
            description: "Load the full instructions of a skill listed in the system prompt. Pass `file` to read one of the skill's reference files (path relative to the skill folder, e.g. references/developer.md).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "skill name"},
                    "file": {"type": "string", "description": "optional file inside the skill folder"}
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }
    fn concurrency(&self, _args: &Value) -> Concurrency {
        Concurrency::Safe
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let name = args["name"].as_str().unwrap_or_default();
            let Some(s) = self.skills.iter().find(|s| s.name == name) else {
                let known: Vec<&str> = self.skills.iter().map(|s| s.name.as_str()).collect();
                return ToolOutput::error(format!("unknown skill: {name} (known: {})", known.join(", ")));
            };
            if let Some(file) = args["file"].as_str().filter(|f| !f.trim().is_empty()) {
                return read_skill_file(&s.dir, file);
            }
            match std::fs::read_to_string(s.dir.join("SKILL.md")) {
                Ok(text) => {
                    let others: Vec<String> = sorted_entries(&s.dir)
                        .into_iter()
                        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                        .filter(|n| n != "SKILL.md")
                        .collect();
                    let mut out = strip_frontmatter(&text).to_string();
                    if !others.is_empty() {
                        out.push_str(&format!(
                            "\n\n(skill folder {} also has: {})",
                            s.dir.display(),
                            others.join(", ")
                        ));
                    }
                    ToolOutput::ok(out)
                }
                Err(e) => ToolOutput::error(e.to_string()),
            }
        })
    }
}

struct ShellHooks {
    hooks: Vec<HookDef>,
    session_dir: PathBuf,
    cwd: PathBuf,
    /// 훅이 낸 "확인 필요"를 승인 카드로 잇고, payload 에 지금 모드를 실어 보낸다 (없으면 ask 는 거절)
    approvals: Option<std::sync::Arc<crate::permissions::Approvals>>,
}

impl ShellHooks {
    fn matching<'a>(&'a self, event: &'a str, tool: &'a str) -> impl Iterator<Item = &'a HookDef> {
        self.hooks
            .iter()
            .filter(move |h| h.event == event && (h.tools.is_empty() || h.tools.iter().any(|p| glob(p, tool))))
    }

    fn payload(&self, event: &str, call: &ToolCall, output: Option<&ToolOutput>) -> Value {
        let args: Value = serde_json::from_str(&call.arguments).unwrap_or(Value::String(call.arguments.clone()));
        let mut p = json!({
            "event": event,
            "tool": call.name,
            "call_id": call.id,
            "arguments": args,
            "output": output.map(|o| json!({"content": o.content, "is_error": o.is_error})),
            "session_dir": self.session_dir,
            // Claude Code 훅 호환
            "hook_event_name": claude_event(event),
            "session_id": session_id_of(&self.session_dir),
            "tool_name": call.name,
            "tool_input": args,
            "cwd": self.cwd,
        });
        // 지금 모드·지켜보는 사람 (훅이 auto 모드에서 에이전트 작업 부산물을 다르게 판정할 수 있게)
        if let Some(a) = &self.approvals {
            p["mode"] = json!(a.mode().as_str());
            p["attended"] = json!(a.attended());
            p["hands_off"] = json!(a.hands_off());
        }
        p
    }

    /// 훅이 사람에게 확인을 요구했다. 승인 통로가 없으면 거절한다 (물을 사람이 없다)
    fn ask_owner(&self, call: &ToolCall, reason: String) -> PreTool {
        match &self.approvals {
            Some(a) => a.hook_ask(call, reason),
            None => PreTool::Deny(reason),
        }
    }

    /// 이번 턴을 보낸 터미널의 식별 변수 (훅 환경에 넣는다)
    fn terminal(&self) -> TerminalEnv {
        self.approvals.as_ref().map(|a| a.client_env()).unwrap_or_default()
    }
}

/// 훅 stdout 의 Claude Code 판정 (`hookSpecificOutput.permissionDecision`, 맨 위 필드도 받는다) → (판정, 사유)
fn decision(stdout: &str) -> Option<(&'static str, String)> {
    let v: Value = serde_json::from_str(stdout.trim()).ok()?;
    let out = v.get("hookSpecificOutput").unwrap_or(&v);
    let level = match out.get("permissionDecision")?.as_str()? {
        "deny" => "deny",
        "ask" => "ask",
        "allow" => "allow",
        _ => return None,
    };
    let reason = out
        .get("permissionDecisionReason")
        .and_then(Value::as_str)
        .unwrap_or("a harness hook asked the owner to confirm this call")
        .to_string();
    Some((level, reason))
}

pub struct HookRun {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

async fn run_hook(h: &HookDef, payload: &Value, terminal: &TerminalEnv) -> Result<HookRun, String> {
    let mut argv = h.command.clone();
    let program = {
        let p = PathBuf::from(&argv[0]);
        if argv[0].contains('/') && p.is_relative() {
            h.base.join(p).to_string_lossy().into_owned()
        } else {
            argv[0].clone()
        }
    };
    argv.remove(0);
    let mut child = tokio::process::Command::new(&program)
        .args(&argv)
        .envs(terminal)
        .current_dir(&h.base)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot run hook {program}: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload.to_string().as_bytes()).await;
    }
    match tokio::time::timeout(Duration::from_secs(h.timeout_secs), child.wait_with_output()).await {
        Ok(Ok(out)) => Ok(HookRun {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).trim().to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        }),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("hook {program} timed out after {}s", h.timeout_secs)),
    }
}

impl Hook for ShellHooks {
    /*
     * 변경 전 정책: 훅 판정을 종료 코드로만 봤다 (2 = 차단). Claude Code 규약의 stdout JSON
     *   `permissionDecision` 은 읽지 않아, 훅의 "확인 필요(ask)"가 즉시 차단으로 굳었다. auto 모드에서도
     *   사용자가 승인할 길이 없어 임시파일 정리·테스트 실행 같은 에이전트 작업이 멈췄다.
     * 변경 후 정책: 종료 코드 2 는 전처럼 차단. 그 밖에는 stdout JSON 의 permissionDecision 을 읽어
     *   deny 는 차단, ask 는 승인 카드(`Approvals::hook_ask`), allow 는 통과로 잇는다. JSON 이 없으면 전처럼 통과.
     * 변경 이유: 같은 훅이 Claude Code 에서는 승인 창으로 뜨고 xita 에서는 차단이 됐다 (소유자 제보 2026-11-19).
     * 영향 범위: pre_tool 훅을 쓰는 모든 세션. payload 에 mode·attended·hands_off 가 더해져 훅이 모드를 안다.
     *   deny 판정과 종료 코드 규약은 그대로다.
     */
    fn pre_tool<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, PreTool> {
        Box::pin(async move {
            let payload = self.payload("pre_tool", call, None);
            let terminal = self.terminal();
            for h in self.matching("pre_tool", &call.name) {
                let Ok(run) = run_hook(h, &payload, &terminal).await else { continue };
                // 종료 코드 2 는 막는다. 실행 실패·다른 코드는 경고만 (Claude Code 와 같은 규약)
                if run.code == Some(2) {
                    let reason = if run.stderr.is_empty() { "denied by pre_tool hook".into() } else { run.stderr };
                    return PreTool::Deny(reason);
                }
                match decision(&run.stdout) {
                    Some(("deny", reason)) => return PreTool::Deny(reason),
                    Some(("ask", reason)) => return self.ask_owner(call, reason),
                    _ => {}
                }
            }
            PreTool::Allow
        })
    }

    fn post_tool<'a>(&'a self, call: &'a ToolCall, output: ToolOutput) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let mut output = output;
            let payload = self.payload("post_tool", call, Some(&output));
            let terminal = self.terminal();
            for h in self.matching("post_tool", &call.name) {
                if let Ok(run) = run_hook(h, &payload, &terminal).await
                    && !run.stdout.is_empty()
                {
                    output.content.push_str(&format!("\n\n[hook] {}", run.stdout));
                }
            }
            output
        })
    }

    fn on_stop<'a>(&'a self, active: bool, last_text: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let payload = json!({
                "event": "stop",
                "session_dir": self.session_dir,
                "hook_event_name": "Stop",
                "session_id": session_id_of(&self.session_dir),
                "stop_hook_active": active,
                "last_assistant_message": last_text,
                "cwd": self.cwd,
            });
            let terminal = self.terminal();
            for h in self.hooks.iter().filter(|h| h.event == "stop") {
                if let Ok(run) = run_hook(h, &payload, &terminal).await
                    && let Some(reason) = stop_block(&run)
                {
                    return Some(reason);
                }
            }
            None
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("xita-kit-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    #[test]
    fn glob_patterns() {
        assert!(glob("xita_*", "xita_projects"));
        assert!(glob("*", "anything"));
        assert!(glob("a*c*e", "abcde"));
        assert!(!glob("xita_*", "clock"));
        assert!(glob("clock", "clock"));
    }

    #[test]
    fn loads_layers_rules_skills_and_policy() {
        let base = tmp();
        let over = tmp();
        write(&base.join("AGENTS.md"), "Speak Korean.");
        write(&base.join("commands/review.md"), "---\ndescription: Review the diff\n---\nReview $ARGUMENTS carefully.");
        write(&base.join("commands/plain.md"), "Run the tests.");
        write(&base.join("commands/help.md"), "shadowed by the built-in");
        write(&base.join("rules/10-safety.md"), "Never delete data.");
        write(
            &base.join("skills/deploy/SKILL.md"),
            "---\nname: deploy\ndescription: Release an app\n---\n# Deploy\nsteps",
        );
        write(&base.join("policy.toml"), "[tools]\ndeny = [\"clock\"]\n");
        write(&over.join("rules/10-safety.md"), "Never delete data without approval.");
        let kit = load(&base, &[base.clone(), over.clone(), PathBuf::from("missing")]).unwrap();
        assert_eq!(kit.dirs.len(), 2, "없는 폴더는 건너뛴다");
        let sys = kit.system_text(Some("persona")).unwrap();
        assert!(sys.starts_with("persona\n\nSpeak Korean.\n\nNever delete data without approval."), "{sys}");
        assert!(sys.contains("- deploy: Release an app"));
        assert!(!kit.allows("clock"));
        assert!(kit.allows("xita_projects"));
        let names: Vec<&str> = kit.commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["plain", "review"], "내장 명령(/help)과 같은 이름은 무시");
        let review = &kit.commands[1];
        assert_eq!(review.description, "Review the diff");
        assert_eq!(review.expand("src/lib.rs"), "Review src/lib.rs carefully.");
        assert_eq!(kit.commands[0].expand(" fast "), "Run the tests.\n\nfast", "$ARGUMENTS 가 없으면 끝에 붙인다");
        assert_eq!(kit.commands[0].expand(""), "Run the tests.");
    }

    #[tokio::test]
    async fn skill_tool_returns_body_without_frontmatter() {
        let dir = tmp();
        write(&dir.join("skills/deploy/SKILL.md"), "---\nname: deploy\ndescription: d\n---\n# Deploy\nsteps");
        write(&dir.join("skills/deploy/check.sh"), "echo");
        let kit = load(&dir, std::slice::from_ref(&dir)).unwrap();
        let reg = kit.apply(Registry::default());
        let out = reg.get("skill").unwrap().execute(json!({"name": "deploy"})).await;
        assert!(out.content.starts_with("# Deploy\nsteps"), "{}", out.content);
        assert!(out.content.contains("check.sh"));
        let tool = reg.get("skill").unwrap();
        assert_eq!(tool.execute(json!({"name": "deploy", "file": "check.sh"})).await.content, "echo");
        let escape = tool.execute(json!({"name": "deploy", "file": "../../../etc/hosts"})).await;
        assert!(escape.is_error, "스킬 폴더 밖은 못 읽는다");
    }

    #[test]
    fn project_skills_scan_git_root_to_cwd_and_harness_wins() {
        let harness = tmp();
        write(&harness.join("skills/shared/SKILL.md"), "---\nname: shared\ndescription: harness version\n---\n# H");
        write(&harness.join("skills/global-only/SKILL.md"), "---\ndescription: g\n---\n# G");
        let repo = tmp();
        std::process::Command::new("git").arg("-C").arg(&repo).args(["init", "-q"]).output().unwrap();
        let sub = repo.join("packages/app");
        write(&repo.join(".agents/skills/shared/SKILL.md"), "---\nname: shared\ndescription: root version\n---\n# R");
        write(&repo.join(".agents/skills/root-skill/SKILL.md"), "---\ndescription: r\n---\n# R");
        write(&repo.join(".agents/skills/dup/SKILL.md"), "---\nname: dup\ndescription: far\n---\n# F");
        write(&sub.join(".agents/skills/dup/SKILL.md"), "---\nname: dup\ndescription: near\n---\n# N");
        write(&sub.join(".claude/skills/near-skill/SKILL.md"), "---\ndescription: n\n---\n# N");
        let mut kit = load(&harness, std::slice::from_ref(&harness)).unwrap();
        kit.set_project_skills(&sub, &[".agents/skills".into(), ".claude/skills".into()]);
        let names: Vec<&str> = kit.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["dup", "global-only", "near-skill", "root-skill", "shared"], "이름순 목록");
        let shared = kit.skills.iter().find(|s| s.name == "shared").unwrap();
        assert_eq!(shared.description, "harness version", "하네스 스킬이 같은 이름을 이긴다");
        assert!(shared.dir.starts_with(&harness));
        let dup = kit.skills.iter().find(|s| s.name == "dup").unwrap();
        assert_eq!(dup.description, "near", "프로젝트 안에서는 가까운 폴더가 이긴다");
        let sys = kit.system_text(None).unwrap();
        assert!(sys.contains("- near-skill: n"), "{sys}");
        assert!(sys.contains("- root-skill: r"), "{sys}");
    }

    #[tokio::test]
    async fn project_skill_body_loads_through_skill_tool() {
        let harness = tmp();
        let repo = tmp();
        std::process::Command::new("git").arg("-C").arg(&repo).args(["init", "-q"]).output().unwrap();
        write(&repo.join(".agents/skills/deploy/SKILL.md"), "---\nname: deploy\ndescription: d\n---\n# Deploy\nsteps");
        write(&repo.join(".agents/skills/deploy/check.sh"), "echo");
        let mut kit = load(&harness, std::slice::from_ref(&harness)).unwrap();
        kit.set_project_skills(&repo, &[".agents/skills".into()]);
        let reg = kit.apply(Registry::default());
        let out = reg.get("skill").unwrap().execute(json!({"name": "deploy"})).await;
        assert!(out.content.starts_with("# Deploy\nsteps"), "{}", out.content);
        assert!(out.content.contains("check.sh"));
    }

    #[test]
    fn project_skills_non_git_scans_cwd_only_and_empty_dirs_disables() {
        let harness = tmp();
        write(&harness.join("skills/g/SKILL.md"), "---\ndescription: g\n---\n# G");
        let proj = tmp();
        let sub = proj.join("sub");
        write(&proj.join(".agents/skills/parent-skill/SKILL.md"), "---\ndescription: p\n---\n# P");
        write(&sub.join(".claude/skills/own/SKILL.md"), "---\ndescription: o\n---\n# O");
        let mut kit = load(&harness, std::slice::from_ref(&harness)).unwrap();
        kit.set_project_skills(&sub, &[".agents/skills".into(), ".claude/skills".into()]);
        let names: Vec<&str> = kit.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["g", "own"], "git 저장소가 아니면 작업 폴더와 하위 저장소만 읽는다 (부모 폴더는 안 읽는다)");
        kit.set_project_skills(&sub, &[]);
        let names: Vec<&str> = kit.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["g"], "목록을 비우면 끔");
    }

    #[test]
    fn project_dirs_includes_immediate_sub_repos_only_when_cwd_is_not_git() {
        let wrapper = tmp();
        let core_repo = wrapper.join("core");
        let desk_repo = wrapper.join("desktop");
        let plain = wrapper.join("docs-folder");
        std::fs::create_dir_all(&plain).unwrap();
        for r in [&core_repo, &desk_repo] {
            std::fs::create_dir_all(r).unwrap();
            std::process::Command::new("git").arg("-C").arg(r).args(["init", "-q"]).output().unwrap();
        }
        // 하위 저장소 안쪽의 손자 저장소는 안 읽는다 (바로 아래만)
        let nested = core_repo.join("vendor/inner");
        std::fs::create_dir_all(&nested).unwrap();
        std::process::Command::new("git").arg("-C").arg(&nested).args(["init", "-q"]).output().unwrap();
        let dirs = project_dirs(&wrapper);
        assert_eq!(
            dirs,
            vec![wrapper.canonicalize().unwrap(), core_repo.canonicalize().unwrap(), desk_repo.canonicalize().unwrap()],
            "작업 폴더 + 바로 아래 하위 저장소(이름순), .git 없는 폴더는 제외"
        );
        // git 저장소 안에서 열면 기존 범위 그대로 (형제·하위 저장소는 안 읽는다)
        let inside = project_dirs(&core_repo);
        assert_eq!(inside, vec![core_repo.canonicalize().unwrap()]);
    }

    #[test]
    fn project_skills_include_sub_repos_in_a_non_git_wrapper() {
        let harness = tmp();
        write(&harness.join("skills/shared/SKILL.md"), "---\nname: shared\ndescription: harness\n---\n# H");
        let wrapper = tmp();
        let sub = wrapper.join("app-repo");
        std::fs::create_dir_all(&sub).unwrap();
        std::process::Command::new("git").arg("-C").arg(&sub).args(["init", "-q"]).output().unwrap();
        write(&wrapper.join(".agents/skills/wrapper-skill/SKILL.md"), "---\ndescription: w\n---\n# W");
        write(&sub.join(".agents/skills/shared/SKILL.md"), "---\nname: shared\ndescription: sub\n---\n# S");
        write(&sub.join(".claude/skills/sub-skill/SKILL.md"), "---\ndescription: s\n---\n# S");
        let mut kit = load(&harness, std::slice::from_ref(&harness)).unwrap();
        kit.set_project_skills(&wrapper, &[".agents/skills".into(), ".claude/skills".into()]);
        let names: Vec<&str> = kit.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["shared", "sub-skill", "wrapper-skill"], "하위 저장소 스킬도 목록에");
        let shared = kit.skills.iter().find(|s| s.name == "shared").unwrap();
        assert_eq!(shared.description, "harness", "하위 저장소 스킬도 하네스가 이긴다");
    }

    #[test]
    fn project_skills_refresh_replaces_previous_and_skips_unreadable() {
        let harness = tmp();
        write(&harness.join("skills/g/SKILL.md"), "---\ndescription: g\n---\n# G");
        let a = tmp();
        let b = tmp();
        write(&a.join(".agents/skills/old/SKILL.md"), "---\ndescription: o\n---\n# O");
        write(&b.join(".agents/skills/new/SKILL.md"), "---\ndescription: n\n---\n# N");
        // UTF-8 이 아닌 SKILL.md 는 읽기 실패 → 건너뛴다 (프로젝트 지침과 같은 정책)
        std::fs::create_dir_all(b.join(".agents/skills/broken")).unwrap();
        std::fs::write(b.join(".agents/skills/broken/SKILL.md"), [0xff, 0xfe, 0x00]).unwrap();
        let mut kit = load(&harness, std::slice::from_ref(&harness)).unwrap();
        kit.set_project_skills(&a, &[".agents/skills".into()]);
        assert!(kit.skills.iter().any(|s| s.name == "old"));
        kit.set_project_skills(&b, &[".agents/skills".into()]);
        let names: Vec<&str> = kit.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["g", "new"], "이전 프로젝트 몫은 빠지고 하네스는 남는다");
    }

    #[test]
    fn harness_lines_show_project_skills_without_harness_folders() {
        let repo = tmp();
        write(&repo.join(".agents/skills/only/SKILL.md"), "---\ndescription: o\n---\n# O");
        let mut kit = load(&repo, &[PathBuf::from("missing-harness")]).unwrap();
        assert!(kit.dirs.is_empty());
        kit.set_project_skills(&repo, &[".agents/skills".into()]);
        let lines = crate::commands::harness_lines(&kit);
        assert!(lines.len() >= 2, "폴더가 없어도 스킬 목록은 보인다: {lines:?}");
        assert!(lines.iter().any(|l| l.contains("only")), "{lines:?}");
    }

    #[tokio::test]
    async fn shell_hooks_block_with_exit_2_and_append_post_output() {
        let dir = tmp();
        write(&dir.join("deny.sh"), "#!/bin/sh\ncat >/dev/null\necho 'no clocks today' >&2\nexit 2\n");
        write(&dir.join("note.sh"), "#!/bin/sh\ncat >/dev/null\necho checked\n");
        write(&dir.join("broken.sh"), "#!/bin/sh\nexit 1\n");
        for f in ["deny.sh", "note.sh", "broken.sh"] {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.join(f), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        write(
            &dir.join("hooks.toml"),
            "[[hooks]]\nevent = \"pre_tool\"\ntools = [\"clock\"]\ncommand = [\"./deny.sh\"]\n\n[[hooks]]\nevent = \"pre_tool\"\ncommand = [\"./broken.sh\"]\n\n[[hooks]]\nevent = \"post_tool\"\ntools = [\"xita_*\"]\ncommand = [\"./note.sh\"]\n",
        );
        let kit = load(&dir, std::slice::from_ref(&dir)).unwrap();
        let hook = kit.hook(dir.clone(), dir.clone(), None).unwrap();
        let clock = ToolCall { id: "1".into(), name: "clock".into(), arguments: "{}".into() };
        assert_eq!(hook.pre_tool(&clock).await, PreTool::Deny("no clocks today".into()));
        let other = ToolCall { id: "2".into(), name: "xita_projects".into(), arguments: "{}".into() };
        assert_eq!(hook.pre_tool(&other).await, PreTool::Allow, "exit 1 은 경고만");
        let out = hook.post_tool(&other, ToolOutput::ok("rows")).await;
        assert_eq!(out.content, "rows\n\n[hook] checked");
    }

    /// 훅이 낸 ask 는 승인 카드로 가고, payload 에는 지금 모드가 실린다 (Claude Code permissionDecision)
    #[tokio::test]
    async fn a_hook_ask_becomes_an_approval_card_and_the_payload_carries_the_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp();
        let seen = dir.join("seen.json");
        // Claude Code 와 같은 출력: 종료 코드 0 + permissionDecision JSON
        write(
            &dir.join("ask.sh"),
            &format!(
                "#!/bin/sh\ncat > {}\necho '{{\"hookSpecificOutput\":{{\"hookEventName\":\"PreToolUse\",\"permissionDecision\":\"ask\",\"permissionDecisionReason\":\"임시파일 정리 확인\"}}}}'\n",
                seen.display()
            ),
        );
        write(
            &dir.join("deny.sh"),
            "#!/bin/sh\ncat >/dev/null\necho '{\"hookSpecificOutput\":{\"permissionDecision\":\"deny\",\"permissionDecisionReason\":\"금지된 작업\"}}'\n",
        );
        for f in ["ask.sh", "deny.sh"] {
            std::fs::set_permissions(dir.join(f), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        write(
            &dir.join("hooks.toml"),
            "[[hooks]]\nevent = \"pre_tool\"\ntools = [\"shell\"]\ncommand = [\"./ask.sh\"]\n\n[[hooks]]\nevent = \"pre_tool\"\ntools = [\"edit_file\"]\ncommand = [\"./deny.sh\"]\n",
        );
        let kit = load(&dir, std::slice::from_ref(&dir)).unwrap();
        let a = std::sync::Arc::new(crate::permissions::Approvals::new(crate::permissions::Mode::Auto));
        a.set_attended(true);
        let hook = kit.hook(dir.clone(), dir.clone(), Some(a.clone())).unwrap();
        let rm = ToolCall {
            id: "h1".into(),
            name: "shell".into(),
            arguments: r#"{"command":"rm -rf ./target/tmp"}"#.into(),
        };

        // auto 모드여도 훅이 ask 를 내면 카드로 올라간다 (전에는 즉시 차단이었다)
        assert_eq!(hook.pre_tool(&rm).await, PreTool::Ask("임시파일 정리 확인".into()));
        assert_eq!(a.scope("h1").unwrap(), crate::permissions::scope_label("shell:rm"), "허용 범위도 같은 규칙");
        let payload = std::fs::read_to_string(&seen).unwrap();
        assert!(payload.contains("\"mode\":\"auto\""), "{payload}");
        assert!(payload.contains("\"attended\":true"), "{payload}");
        assert!(payload.contains("\"hands_off\":false"), "{payload}");

        // "이 세션 동안 허용" 뒤에는 같은 종류를 다시 묻지 않는다
        assert!(a.answer("h1", crate::permissions::Decision::Always));
        let again = ToolCall { id: "h2".into(), ..rm.clone() };
        assert_eq!(hook.pre_tool(&again).await, PreTool::Allow);

        // deny JSON 은 종료 코드와 상관없이 막는다
        let edit = ToolCall { id: "h3".into(), name: "edit_file".into(), arguments: "{}".into() };
        assert_eq!(hook.pre_tool(&edit).await, PreTool::Deny("금지된 작업".into()));

        // 지켜보는 사람이 없으면 물을 수 없으니 거절하고 사유를 돌린다
        let alone = std::sync::Arc::new(crate::permissions::Approvals::new(crate::permissions::Mode::Auto));
        let hook2 = kit.hook(dir.clone(), dir.clone(), Some(alone)).unwrap();
        let unattended = ToolCall { id: "h4".into(), ..rm.clone() };
        assert!(matches!(hook2.pre_tool(&unattended).await, PreTool::Deny(r) if r.contains("nobody is attending")));

        // 승인 통로가 없으면 (훅만 쓰는 자리) ask 는 거절
        let hook3 = kit.hook(dir.clone(), dir.clone(), None).unwrap();
        let no_channel = ToolCall { id: "h5".into(), ..rm.clone() };
        assert_eq!(hook3.pre_tool(&no_channel).await, PreTool::Deny("임시파일 정리 확인".into()));
    }

    #[tokio::test]
    async fn stop_hooks_block_by_exit_2_or_json_and_fire_passes_claude_fields() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp();
        let log = dir.join("seen.jsonl");
        // stop_hook_active 면 통과, 아니면 JSON 으로 막는다 (Claude Code stop 훅과 같은 출력)
        write(
            &dir.join("gate.sh"),
            "#!/bin/sh\nin=$(cat)\ncase \"$in\" in *'\"stop_hook_active\":true'*) exit 0;; esac\necho '{\"decision\":\"block\",\"reason\":\"review first\"}'\n",
        );
        write(&dir.join("log.sh"), &format!("#!/bin/sh\ncat >> {}\necho >> {}\n", log.display(), log.display()));
        for f in ["gate.sh", "log.sh"] {
            std::fs::set_permissions(dir.join(f), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        write(
            &dir.join("hooks.toml"),
            "[[hooks]]\nevent = \"stop\"\ncommand = [\"./gate.sh\"]\n\n[[hooks]]\nevent = \"session_start\"\ncommand = [\"./log.sh\"]\n\n[[hooks]]\nevent = \"prompt\"\ncommand = [\"./log.sh\"]\n",
        );
        let kit = load(&dir, std::slice::from_ref(&dir)).unwrap();
        let session_dir = dir.join("sessions").join("s-123");
        let hook = kit.hook(session_dir.clone(), session_dir.clone(), None).unwrap();
        assert_eq!(hook.on_stop(false, "done").await, Some("review first".into()));
        assert_eq!(hook.on_stop(true, "done").await, None, "이미 막힌 턴은 통과");

        let none = TerminalEnv::new();
        kit.fire("session_start", &session_dir, &session_dir, json!({"source": "startup"}), &none).await;
        kit.fire("prompt", &session_dir, &session_dir, json!({"prompt": "hi"}), &none).await;
        let seen: Vec<Value> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(seen[0]["hook_event_name"], "SessionStart");
        assert_eq!(seen[0]["session_id"], "s-123");
        assert_eq!(seen[1]["hook_event_name"], "UserPromptSubmit");
        assert_eq!(seen[1]["prompt"], "hi");
        assert!(seen[1]["cwd"].as_str().is_some_and(|c| !c.is_empty()));
    }

    #[tokio::test]
    async fn notification_hooks_filter_by_type() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp();
        let log = dir.join("note.jsonl");
        write(&dir.join("log.sh"), &format!("#!/bin/sh\ncat >> {}\necho >> {}\n", log.display(), log.display()));
        std::fs::set_permissions(dir.join("log.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        write(
            &dir.join("hooks.toml"),
            "[[hooks]]\nevent = \"notification\"\ntools = [\"permission_*\"]\ncommand = [\"./log.sh\"]\n",
        );
        let kit = load(&dir, std::slice::from_ref(&dir)).unwrap();
        let s = dir.join("sessions").join("s-1");
        let none = TerminalEnv::new();
        kit.fire("notification", &s, &s, json!({"notification_type": "idle_prompt", "message": "done"}), &none).await;
        kit.fire("notification", &s, &s, json!({"notification_type": "permission_prompt", "message": "allow?"}), &none)
            .await;
        let seen: Vec<Value> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(seen.len(), 1, "idle_prompt 는 걸렀다");
        assert_eq!(seen[0]["hook_event_name"], "Notification");
        assert_eq!(seen[0]["message"], "allow?");
    }

    /// 턴을 보낸 터미널의 식별 변수가 훅 환경에 들어간다 — 알림(fire)·도구 훅(ShellHooks) 모두. 목록 밖 이름·여러 줄 값은 버린다
    #[tokio::test]
    async fn hooks_run_with_the_sending_terminals_identity() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp();
        let log = dir.join("env.txt");
        write(
            &dir.join("env.sh"),
            &format!(
                "#!/bin/sh\ncat > /dev/null\necho \"$TERM_PROGRAM|$__CFBundleIdentifier|$TMUX_PANE|${{SECRET_TOKEN:-none}}\" >> {}\n",
                log.display()
            ),
        );
        std::fs::set_permissions(dir.join("env.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        write(
            &dir.join("hooks.toml"),
            "[[hooks]]\nevent = \"notification\"\ncommand = [\"./env.sh\"]\n\n[[hooks]]\nevent = \"pre_tool\"\ncommand = [\"./env.sh\"]\n",
        );
        let kit = load(&dir, std::slice::from_ref(&dir)).unwrap();
        let s = dir.join("sessions").join("s-2");
        let sent: TerminalEnv = [
            ("TERM_PROGRAM", "xita-test-term"),
            ("__CFBundleIdentifier", "com.example.term"),
            ("TMUX_PANE", "bad\nvalue"),
            ("SECRET_TOKEN", "must-not-pass"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let a = std::sync::Arc::new(crate::permissions::Approvals::new(crate::permissions::Mode::Auto));
        a.set_client_env(sent);
        assert_eq!(a.client_env().len(), 2, "목록 밖 이름·여러 줄 값은 버린다: {:?}", a.client_env());

        kit.fire("notification", &s, &s, json!({"notification_type": "idle_prompt"}), &a.client_env()).await;
        let hook = kit.hook(s.clone(), s.clone(), Some(a.clone())).unwrap();
        let call = ToolCall { id: "t1".into(), name: "shell".into(), arguments: "{}".into() };
        assert_eq!(hook.pre_tool(&call).await, PreTool::Allow);
        let lines: Vec<String> = std::fs::read_to_string(&log).unwrap().lines().map(str::to_string).collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        for l in &lines {
            assert!(l.starts_with("xita-test-term|com.example.term|"), "{l}");
            assert!(l.ends_with("|none"), "목록 밖 변수는 훅에 가지 않는다: {l}");
            assert!(!l.contains("bad"), "여러 줄 값은 버린다: {l}");
        }
        // 터미널 없는 화면의 턴은 빈 값으로 지운다
        a.set_client_env(TerminalEnv::new());
        assert!(a.client_env().is_empty());
    }

    #[test]
    fn stop_block_reads_exit_code_and_json() {
        let run = |code, stdout: &str, stderr: &str| HookRun {
            code: Some(code),
            stdout: stdout.into(),
            stderr: stderr.into(),
        };
        assert_eq!(stop_block(&run(2, "", "fix it")), Some("fix it".into()));
        assert_eq!(stop_block(&run(0, r#"{"decision":"block","reason":"r"}"#, "")), Some("r".into()));
        assert_eq!(stop_block(&run(0, r#"{"decision":"approve"}"#, "")), None);
        assert_eq!(stop_block(&run(1, "", "crash")), None, "다른 실패는 막지 않는다");
    }

    #[test]
    fn bad_hook_file_fails_loud() {
        let dir = tmp();
        write(&dir.join("hooks.toml"), "[[hooks]]\nevent = \"before\"\ncommand = [\"x\"]\n");
        assert!(load(&dir, std::slice::from_ref(&dir)).is_err());
    }
}
