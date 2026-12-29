//! xita-harness — 커널 위에 얹는 기본 하네스.
//!
//! 커널(llm·session·tools·loop)은 "어떻게 도는가"만 안다. 무엇을 말하고, 어떤 도구를 주고,
//! 실패와 컨텍스트를 어떻게 다룰지는 전부 여기와 `$XITA_HOME` 의 설정 층이 정한다. 사용자 하네스는
//! 이 crate 를 대신하거나 설정 층으로 덮어쓴다. 화면(CLI·데몬)은 [`Runner`] 하나만 쓴다.
//!
//! ## Model Experience
//! - What the model sees: system 메시지 1개(persona) + 기본 도구 2개(`xita_projects`, `clock`).
//! - Token effect: persona 한 줄 + 도구 스키마 2개. 긴 도구 결과는 spill 로 잘린다. 임계값을 넘으면
//!   앞부분이 요약 1개로 압축된다.
//! - KV Cache effect: persona 는 세션 첫 메시지로 한 번만 기록된다. 압축·모델 변경 직후에만 prefix 가 바뀐다.

pub mod adaptive;
pub mod attach;
pub mod check_probe;
pub mod commands;
pub mod compact;
pub mod config;
pub mod connect;
pub mod danger;
pub mod effort;
pub mod fs_tools;
pub mod git_backup;
pub mod hooks;
pub mod i18n;
pub mod integrity;
pub mod jobs;
pub mod kit;
pub mod language;
pub mod leak;
pub mod mcp;
pub mod memory;
pub mod model_limits;
pub mod model_speed;
pub mod opencode_free;
pub mod permissions;
pub mod pricing;
pub mod prune;
pub mod questions;
pub mod ratelimits;
pub mod remote_models;
pub mod review;
pub mod search;
pub mod secrets;
pub mod settings;
pub mod sha256;
pub mod subagent;
pub mod suggest;
pub mod todo;
pub mod tools;
pub mod verify;
pub mod web;
pub mod work_tools;
pub mod workbench;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use xita_llm::agy_cli::{AgyCli, AgyCliCompat};
use xita_llm::anthropic::{Anthropic, AnthropicCompat, AuthStyle, ThinkingStyle};
use xita_llm::claude_cli::{ClaudeCli, ClaudeCliCompat};
use xita_llm::openai_chat::{ChatCompat, EffortStyle, OpenAiChat, ReasoningPassback};
use xita_llm::openai_responses::{OpenAiResponses, ResponsesCompat};
use xita_llm::opencode_cli::{OpencodeCli, OpencodeCliCompat};
use xita_llm::{Effort, Endpoint, FailureCode, Provider};
use xita_loop::{Agent, AgentEvent, Cancel, Emit, Hook, LoopConfig, LoopError, TurnResult};
use xita_session::{Event, Session};
use xita_tools::Registry;

use config::{Config, ConfigError, ProviderSection};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Selection {
    pub provider: String,
    pub model: String,
    pub effort: Option<Effort>,
}

/* 새 세션 effort (변경)
 * 변경 전 정책: 명시값 → provider 기본 → 전역 기본(내장 low). 새 세션은 바로 전에 쓴 effort 를 잊었다.
 * 변경 후 정책: 명시값 → 마지막에 쓴 effort(settings.toml `effort`) → provider 기본 → 전역 기본(내장 medium).
 * 변경 이유: 새 세션도 가장 최근 쓴 모델·effort 로 시작하게, 내장 기본은 medium (소유자 2026-11-04).
 * 영향 범위: 새 세션(xita cli·데몬·앱)과 /models 로 provider 를 바꿀 때 고르는 effort. `/effort default` 는 마지막 값을 지운다.
 *   지원하지 않는 값은 지금처럼 요청 때 한 단계씩 낮춘다. */
/* 모델 지정 형식 (변경)
 * 변경 전 정책: model 은 그 provider 안의 모델 이름만 받았다. `-m alibaba/glm-5.3` 처럼 provider 를 붙여
 *   주면 `alibaba/glm-5.3` 을 모델 이름 그대로 요청해 provider 가 모르는 모델이 됐다.
 * 변경 후 정책: provider 를 따로 주지 않았고 model 이 `provider/model` 꼴이면, 앞이 등록된 provider id 일 때
 *   그 provider 와 나머지 이름으로 고른다 (TUI `/models <provider/model>` 과 같은 규칙). 지금 provider 의
 *   모델 목록에 그 이름 전체가 있으면 슬래시가 든 모델 id 로 보고 그대로 둔다.
 * 변경 이유: xita 를 띄우는 다른 앱·스크립트가 모델 하나를 `provider/model` 로 넘긴다 (소유자 요청 2026-11-20).
 * 영향 범위: CLI `-m`, 데몬 세션 열기, 웹·데스크탑이 쓰는 select. `-p` 를 함께 주면 전과 같이 모델 이름만 본다.
 *   effort 우선순위와 지원 여부 판단은 그대로다. */
/// 우선순위: 명시값 → 마지막에 쓴 값 → provider 기본 → 전역 기본
pub fn select(
    cfg: &Config,
    provider: Option<&str>,
    model: Option<&str>,
    effort: Option<Effort>,
) -> Result<Selection, ConfigError> {
    let pid = provider.unwrap_or(&cfg.default_provider);
    // 고른 모델이 없다 (새로 설치한 맥 등). 화면은 열고 요청할 때 /models 를 안내한다
    let last = cfg.last_effort.as_deref().and_then(Effort::parse);
    let (pid, model) = match model {
        Some(m) if provider.is_none() => split_provider_model(cfg, pid, m),
        _ => (pid, model),
    };
    if pid.is_empty() {
        let effort = effort.or(last).or_else(|| cfg.effort.as_deref().and_then(Effort::parse));
        return Ok(Selection { provider: String::new(), model: String::new(), effort });
    }
    let p = provider_section(cfg, pid)?;
    let model = match model {
        Some(m) => m.to_string(),
        // provider 기본 모델은 설정 목록의 첫 모델 (받아 온 목록을 최신순으로 정렬해도 그대로)
        None if provider.is_none() => cfg.default_model.clone().unwrap_or_else(|| provider_default(p)),
        None => provider_default(p),
    };
    // 지원 여부는 여기서 정하지 않는다: 요청 때 provider 응답을 보고 낮춘다 (effort::Negotiating)
    let effort = effort
        .or(last)
        .or_else(|| p.effort.as_deref().and_then(Effort::parse))
        .or_else(|| cfg.effort.as_deref().and_then(Effort::parse));
    Ok(Selection { provider: pid.to_string(), model, effort })
}

fn provider_default(p: &ProviderSection) -> String {
    p.default_model().map(str::to_string).unwrap_or_else(|| p.models[0].clone())
}

/// `provider/model` 을 provider 와 모델 이름으로 나눈다. 앞이 등록된 provider 가 아니면 이름 그대로 둔다.
fn split_provider_model<'a>(cfg: &'a Config, pid: &'a str, model: &'a str) -> (&'a str, Option<&'a str>) {
    let Some((p, m)) = model.split_once('/') else { return (pid, Some(model)) };
    if m.is_empty() || provider_section(cfg, p).is_err() {
        return (pid, Some(model));
    }
    // 슬래시가 든 모델 id (ollama `hf.co/…` 등) 가 지금 provider 목록에 있으면 나누지 않는다
    if provider_section(cfg, pid).is_ok_and(|cur| cur.models.iter().any(|listed| listed == model)) {
        return (pid, Some(model));
    }
    (p, Some(m))
}

/// 다음 모델로 넘길 실패인가: 재시도까지 다 쓴 일시적 오류, 또는 키가 없거나 틀린 인증 오류
fn can_fall_back(f: &xita_llm::LlmFailure) -> bool {
    f.code.is_transient() || f.code == FailureCode::Auth
}

/*
 * 폴백 카드의 답 (새, 2026-12-07).
 * 변경 전 정책: 카드 답은 `Option<(provider, model)>` 뿐 — 다른 모델 고르거나 중단.
 * 변경 후 정책: `Model`(다른 모델로 이어감)·`Retry`(막힌 모델로 한 번 더, 새 요청)·`Stop`(중단·닫기·취소·형식 오류) 셋 중 하나.
 * 변경 이유: 소유자 요청 2026-12-07 — 카드의 모델 선택지는 2개만, "재시도" 선택지를 추가.
 * 영향 범위: attended 폴백 카드의 답과 호출부의 분기만. 체인 순서·선택 로직은 그대로.
 */
enum FallbackPick {
    /// 다른 모델로 이어감 (provider, model)
    Model(String, String),
    /// 막힌 모델로 한 번 더 시도
    Retry,
    /// 이 턴을 원래 오류로 끝냄
    Stop,
}

pub fn provider_section<'a>(cfg: &'a Config, id: &str) -> Result<&'a ProviderSection, ConfigError> {
    cfg.providers.iter().find(|p| p.id == id).ok_or_else(|| {
        ConfigError::Invalid(format!(
            "unknown provider: {id} (known: {})",
            cfg.providers.iter().map(|p| p.id.as_str()).collect::<Vec<_>>().join(", ")
        ))
    })
}

/// provider 가 쓰는 키 이름 중 아직 등록되지 않은 것 (키가 필요 없거나 있으면 None)
pub fn missing_key(p: &ProviderSection) -> Option<&str> {
    p.api_key_env.as_deref().filter(|env| secrets::api_key(env).is_none())
}

/// 모델을 고르지 않았거나 키가 없는 provider 자리. 세션·화면은 그대로 열고, 요청할 때만 방법을 알려 준다.
struct Unconnected {
    id: String,
    api: &'static str,
    message: String,
}

impl Provider for Unconnected {
    fn id(&self) -> &str {
        &self.id
    }

    fn api(&self) -> &'static str {
        self.api
    }

    fn complete<'a>(
        &'a self,
        _req: &'a xita_llm::Request,
        _sink: xita_llm::StreamSink<'a>,
    ) -> xita_llm::BoxFuture<'a, Result<xita_llm::Completion, xita_llm::LlmFailure>> {
        Box::pin(async move { Err(xita_llm::LlmFailure::new(FailureCode::Auth, self.message.clone())) })
    }
}

fn unconnected(p: &ProviderSection, env: &str) -> Arc<dyn Provider> {
    let api = match p.api.as_str() {
        OpenAiResponses::API => OpenAiResponses::API,
        Anthropic::API => Anthropic::API,
        ClaudeCli::API => ClaudeCli::API,
        OpencodeCli::API => OpencodeCli::API,
        AgyCli::API => AgyCli::API,
        _ => OpenAiChat::API,
    };
    let message = crate::tr!(
        "provider {} 에 키({env})가 없다. /connect(터미널: xita connect)로 넣거나 /models 로 다른 모델을 고른다",
        "provider {} has no key ({env}). Add it with /connect (terminal: xita connect) or pick another model with /models",
        p.id
    );
    Arc::new(Unconnected { id: p.id.clone(), api, message })
}

fn no_model() -> Arc<dyn Provider> {
    let message = crate::tr!("선택된 모델이 없다. /models 로 고른다", "no model selected. Pick one with /models");
    Arc::new(Unconnected { id: String::new(), api: "-", message })
}

/// `home` 은 CLI provider 의 작업 폴더 위치에 쓴다.
pub fn build_provider(p: &ProviderSection, home: &Path) -> Result<Arc<dyn Provider>, ConfigError> {
    if p.api == ClaudeCli::API {
        let compat = ClaudeCliCompat {
            command: p.command.clone().unwrap_or_else(|| "claude".into()),
            cwd: Some(home.join("claude-cli")),
            extra_args: p.cli_args.clone(),
            sessions_path: Some(home.join("cache").join(format!("claude-cli-{}.json", p.id))),
        };
        return Ok(Arc::new(ClaudeCli::new(&p.id, Duration::from_secs(p.timeout_secs)).with_compat(compat)));
    }
    if p.api == AgyCli::API {
        let compat = AgyCliCompat {
            command: p.command.clone().unwrap_or_else(|| "agy".into()),
            state_dir: home.join("cache").join(format!("agy-cli-{}", p.id)),
            extra_args: p.cli_args.clone(),
        };
        return Ok(Arc::new(AgyCli::new(&p.id, Duration::from_secs(p.timeout_secs)).with_compat(compat)));
    }
    if p.api == OpencodeCli::API {
        let compat = OpencodeCliCompat {
            command: p.command.clone().unwrap_or_else(|| "opencode".into()),
            provider: p.cli_provider.clone().unwrap_or_else(|| "opencode".into()),
            state_dir: home.join("cache").join(format!("opencode-cli-{}", p.id)),
            extra_args: p.cli_args.clone(),
            // 데몬(launchd)은 셸 환경변수가 없으므로 opencode provider 키도 auth.toml·키체인에서 찾아 넘긴다
            env: match &p.api_key_env {
                Some(env) => vec![(
                    env.clone(),
                    secrets::api_key(env).ok_or_else(|| {
                        ConfigError::Invalid(format!("provider {} needs API key {env}: {}", p.id, secrets::hint(env)))
                    })?,
                )],
                None => vec![],
            },
        };
        return Ok(Arc::new(OpencodeCli::new(&p.id, Duration::from_secs(p.timeout_secs)).with_compat(compat)));
    }
    let key = match &p.api_key_env {
        Some(env) => Some(secrets::api_key(env).ok_or_else(|| {
            ConfigError::Invalid(format!("provider {} needs API key {env}: {}", p.id, secrets::hint(env)))
        })?),
        None => None,
    };
    let extra = match &p.extra {
        Some(t) => match serde_json::to_value(t) {
            Ok(Value::Object(m)) => m,
            _ => return Err(ConfigError::Invalid(format!("provider {} extra must be a table", p.id))),
        },
        None => Default::default(),
    };
    let ep = Endpoint::new(&p.id, &p.base_url, key, Duration::from_secs(p.timeout_secs)).with_extra(extra);
    // HTTP provider 는 응답 머리의 호출·토큰 한도를 남긴다 — AI 사용량이 읽는다 (ratelimits.rs)
    let http: Arc<dyn Provider> = match p.api.as_str() {
        OpenAiResponses::API => {
            let mut c = ResponsesCompat::default();
            if let Some(b) = p.encrypted_reasoning {
                c.encrypted_reasoning = b;
            }
            if let Some(k) = &p.prompt_cache_key {
                c.prompt_cache_key = (!k.is_empty()).then(|| k.clone());
            }
            Arc::new(OpenAiResponses::new(ep).with_compat(c))
        }
        Anthropic::API => {
            let mut c = AnthropicCompat::default();
            if let Some(n) = p.default_max_tokens {
                c.default_max_tokens = n;
            }
            if p.thinking_style.as_deref() == Some("adaptive") {
                c.thinking_style = ThinkingStyle::Adaptive;
            }
            if let Some(b) = p.eager_tool_streaming {
                c.eager_tool_streaming = b;
            }
            if p.auth.as_deref() == Some("api_key") {
                c.auth = AuthStyle::ApiKey;
            }
            c.cache_ttl_1h = p.cache_ttl.as_deref() == Some("1h");
            Arc::new(Anthropic::new(ep).with_compat(c))
        }
        _ => {
            let mut c = ChatCompat::default();
            if let Some(f) = &p.max_tokens_field {
                c.max_tokens_field = f.clone();
            }
            if let Some(s) = p.stream_usage {
                c.stream_usage = s;
            }
            c.reasoning_passback = match p.reasoning_passback.as_deref() {
                Some("off") => ReasoningPassback::Off,
                Some("own") => ReasoningPassback::Own,
                _ => ReasoningPassback::Always,
            };
            c.effort_style = match p.effort_style.as_deref() {
                Some("enable_thinking") => EffortStyle::EnableThinking,
                Some("ignore") => EffortStyle::Ignore,
                _ => EffortStyle::ReasoningEffort,
            };
            c.prompt_cache_key = p.prompt_cache_key.clone().filter(|k| !k.is_empty());
            Arc::new(OpenAiChat::new(ep).with_compat(c))
        }
    };
    Ok(Arc::new(ratelimits::Recorded { inner: http, path: ratelimits::path(home) }))
}

pub fn persona(cfg: &Config, home: &Path) -> Result<Option<String>, ConfigError> {
    if let Some(f) = &cfg.persona_file {
        let path = config::resolve_path(home, f);
        return std::fs::read_to_string(&path)
            .map(Some)
            .map_err(|source| ConfigError::Io { path: path.display().to_string(), source });
    }
    Ok(cfg.persona.clone())
}

pub fn default_tools(ctx: work_tools::Context) -> Registry {
    let mut r = Registry::default();
    r.register(Arc::new(tools::Projects { root: tools::workspace_root() })).expect("unique");
    r.register(Arc::new(tools::Clock)).expect("unique");
    work_tools::register(&mut r, &xita_domain::Workspace::open(tools::workspace_root()), ctx);
    r
}

/*
 * 변경 전 정책: 세션은 어느 제품을 다루는지 몰랐다. 모델이 xita_projects 로 찾아 id 를 매번 넘겨야 했고,
 *   xita 데스크탑은 제품에서 그 제품을 다룬 세션을 찾을 수 없었다.
 * 변경 후 정책: 작업 폴더가 workspace 제품의 `repo_path` 안이면(가장 깊은 것, 보관 제외) 그 제품에 연결한다.
 *   새 세션 system 끝(실행 환경 뒤, 기억 목록 앞)에 제품 요약(상태·목표·진행 중 할 일·마일스톤·유효한 결정)을 붙이고,
 *   xita_* 도구의 `product` 를 생략하면 그 제품을 쓴다. `[product] link = false` 면 하지 않는다.
 * 변경 이유: 저장소에서 xita 를 열면 바로 그 제품 맥락으로 일하게 (사용자 요청).
 * 영향 범위: 연결된 제품이 있는 새 세션의 첫 system 메시지(요약 크기만큼), xita_* 도구 실행. 도구 스키마는 그대로다.
 */
/// 작업 폴더에 연결된 제품
pub fn linked_product(cfg: &Config, cwd: &Path) -> Option<xita_domain::Doc> {
    if !cfg.product.link {
        return None;
    }
    xita_domain::records::product_for_dir(&xita_domain::Workspace::open(tools::workspace_root()), cwd)
}

/*
 * 변경 전 정책(2차): 도구 지침은 파일 도구·셸·병렬 호출·읽기 범위만 다뤘다.
 * 변경 후 정책(2차): grep·glob·읽은 뒤 고치기·백그라운드 셸, todo_write, explore 서브에이전트, web 도구 쓰는 법을 더했다.
 * 변경 이유: 새 기본 도구(사용자 요청)를 언제 쓰는지 모델이 알게.
 * 영향 범위: 새 세션의 system 앞부분 (약 130 토큰 증가). 모든 세션이 같은 앞부분이라 캐시는 그대로 나눈다.
 */
/*
 * 변경 전 정책: 기본 하네스는 "충분하면 바로 행동", "범위 안은 끝까지", "범위를 지켜라(관계없는 리팩터링 금지)"만 있었다.
 * 변경 후 정책: 일의 크기에 맞춰 생각하라(단순한 일은 바로, 되돌리기 비싼 판단만 깊게), 바꾸기 전에 같이 바뀌어야 할 곳
 *   (호출부·타입·테스트·문서·설정·마이그레이션·다른 클라이언트)을 찾아 같은 번에 끝내라, 다음에 물을 확인을 미리 하라를 더했다.
 *   "범위를 지켜라"는 같이 바뀌어야 할 일은 범위 안이라고 고쳐 썼다.
 * 변경 이유: xita 하네스의 목표 — 과생각을 줄여 빠르게, 추가 요청 없이 파생·잠재 작업까지 한 번에 끝내기 (사용자 요청).
 * 영향 범위: 새 세션의 system 앞부분 (약 120 토큰 증가). 기존 세션 로그는 그대로.
 */
/// 내장 기본 하네스: 일하는 방식(맥락 확보·끝까지 수행·안전·검증·보고). 사용자 하네스가 뒤에 붙어 우선한다.
pub const BASE_HARNESS: &str = include_str!("base.md");

/*
 * 변경 전 정책: system 메시지 = persona → 내장 기본 하네스(base.md) → 실행 환경(작업 폴더·OS·git·세션 시작 시각, 분 단위)
 *   → 사용자 하네스 순서였다.
 * 변경 후 정책: persona → 기본 하네스 → 사용자 하네스 → 실행 환경(맨 끝). 실행 환경에서 시각을 뺐다
 *   (지금 시각·날짜는 clock 도구로 본다). 실행 환경은 `ENV_HEADING` 으로 시작해 provider 가 앞부분과 나눌 수 있다.
 * 변경 이유: 시각이 들어가 세션마다 system 이 달라져, 새 세션은 앞부분 캐시를 하나도 못 썼다. 바뀌지 않는 부분을 앞에,
 *   폴더·branch 처럼 세션마다 다른 부분을 맨 뒤에 둬 모든 세션이 같은 앞부분 캐시를 쓰게 한다.
 * 영향 범위: 새 세션의 첫 system 메시지 (기존 세션 로그는 그대로). `base_harness = false` 면 실행 환경도 넣지 않는다.
 */
pub fn system_head(persona: Option<&str>, base: bool) -> Option<String> {
    let mut parts: Vec<String> = persona.map(str::to_string).into_iter().collect();
    if base {
        parts.push(BASE_HARNESS.trim().to_string());
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// 실행 환경 묶음의 첫 줄. system 의 맨 끝에 오며, provider 가 이 앞까지를 공유 캐시로 나눈다.
pub const ENV_HEADING: &str = xita_llm::ENV_HEADING;

/// 세션 시작 시점의 실행 환경 (system 맨 끝에 붙는다)
fn environment(cwd: &Path) -> String {
    let cwd = cwd.display().to_string();
    let git = std::process::Command::new("git")
        .args(["-C", &cwd, "rev-parse", "--abbrev-ref", "HEAD"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let git = git.map_or_else(|| "no".to_string(), |b| format!("yes (branch {b})"));
    format!(
        "{ENV_HEADING}\n- Working folder: {cwd}\n- Git repository: {git}\n- Platform: {} {}\n- Current date and time: use the clock tool",
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

/// 사용자 하네스까지 붙은 system 에 실행 환경을 맨 끝에 붙인다
fn with_environment(system: Option<String>, base: bool, cwd: &Path) -> Option<String> {
    if !base {
        return system;
    }
    let env = environment(cwd);
    Some(match system {
        Some(s) => format!("{s}\n\n{env}"),
        None => env,
    })
}

/// 프로젝트 지침 파일 하나의 최대 크기 (넘으면 앞부분만)
const PROJECT_FILE_MAX: usize = 32 * 1024;
/// 프로젝트 지침 전체 최대 크기
const PROJECT_TOTAL_MAX: usize = 64 * 1024;

/*
 * 변경 전 정책(2차): 프로젝트 지침 파일은 AGENTS.md·CLAUDE.md 로 코드에 박혀 있었다.
 * 변경 후 정책(2차): 설정 `instruction_files`(기본 AGENTS.md·CLAUDE.md·DESIGN.md) 를 폴더마다 그 순서로 읽는다.
 * 변경 이유: 디자인 규칙(DESIGN.md)도 따르게 하고, 다른 도구 전용 파일(CLAUDE.md)을 뺄 수 있게 (사용자 요청 — 바뀔 수 있는 값은 설정으로).
 * 영향 범위: 새 세션의 첫 system 메시지. DESIGN.md 가 있는 프로젝트는 그만큼 길어진다 (파일당 32KB·합 64KB 상한은 그대로).
 */
/*
 * 변경 전 정책: system 의 지침은 하네스 폴더(`harness_dirs`, 기본 $XITA_HOME/harness)의 AGENTS.md·CLAUDE.md·rules 뿐이었다.
 *   작업 폴더(프로젝트)의 AGENTS.md·CLAUDE.md 는 읽지 않아, 프로젝트 규칙(빌드·테스트 명령, 금지 사항)이 모델에 가지 않았다.
 * 변경 후 정책: 작업 폴더가 git 저장소면 저장소 맨 위부터 작업 폴더까지, 아니면 작업 폴더 하나에서 AGENTS.md·CLAUDE.md 를
 *   찾아 위 폴더부터 순서대로 "# Project instructions" 아래에 붙인다 (하네스 지침 다음, 실행 환경 앞). 파일당 32KB,
 *   합쳐서 64KB 까지. 하네스 폴더에서 이미 읽은 파일과 내용이 같은 파일은 한 번만 넣는다.
 * 변경 이유: 프로젝트에 적어 둔 규칙을 자동으로 읽어 따르게 (사용자 요청).
 * 영향 범위: 새 세션의 첫 system 메시지 (기존 세션 로그는 그대로). `base_harness = false` 면 넣지 않는다.
 *   프로젝트마다 system 앞부분이 달라져 프로젝트끼리는 앞부분 캐시를 나누지 않는다 (같은 프로젝트 안에서는 같다).
 */
/*
 * 변경 전 정책(3차): 비-git 작업 폴더에서는 작업 폴더 하나의 지침만 읽었다.
 * 변경 후 정책(3차): 탐색 범위를 `kit::project_dirs` 와 공유한다 — 비-git 작업 폴더면 바로 아래 하위 git 저장소들의
 *   지침도 작업 폴더 다음에(이름순) 붙인다. 모노레포 래퍼(xita-app)에서 연 세션이 core/·desktop/ 규칙을 따르게.
 * 변경 이유: 사용자 요청 — 하위 저장소도 인식.
 * 영향 범위: 비-git 작업 폴더에서 여는 새 세션의 system 지침. 상한(파일당 32KB·합 64KB)은 그대로.
 */
pub fn project_instructions(cwd: &Path, files: &[String], skip: &[String]) -> Option<String> {
    let dirs = kit::project_dirs(cwd);
    let mut seen: Vec<String> = skip.iter().map(|t| t.trim().to_string()).collect();
    let mut parts = Vec::new();
    let mut total = 0;
    for d in &dirs {
        for name in files {
            let Ok(text) = std::fs::read_to_string(d.join(name)) else { continue };
            let text = text.trim();
            if text.is_empty() || seen.iter().any(|s| s == text) || total >= PROJECT_TOTAL_MAX {
                continue;
            }
            seen.push(text.to_string());
            let mut body: String = text.chars().take(PROJECT_FILE_MAX).collect();
            if body.len() < text.len() {
                body.push_str("\n… (cut; read the file for the rest)");
            }
            total += body.len();
            let shown = d.strip_prefix(dirs[0].parent().unwrap_or(&dirs[0])).unwrap_or(d).join(name);
            parts.push(format!("## {}\n{body}", shown.display()));
        }
    }
    (!parts.is_empty()).then(|| {
        format!(
            "# Project instructions\nThese files come from the project you are working in. Follow them for work in this project.\n\n{}",
            parts.join("\n\n")
        )
    })
}

/// 새 세션이면 persona 를 첫 system 메시지로 기록한다.
pub fn prime(session: &mut Session, persona: Option<&str>) -> Result<(), xita_session::SessionError> {
    if session.records().is_empty()
        && let Some(p) = persona
    {
        session.append(Event::System { text: p.to_string() })?;
    }
    Ok(())
}

/// 오래된 모델 목록(OpenCode 무료 카탈로그·HTTP provider `/models`)만 다시 받아 캐시에 쓴다.
/// 실패하면 조용히 마지막 캐시를 쓴다. 화면을 막지 않게 뒤에서 부른다.
pub async fn refresh_model_lists(cfg: &Config, home: &Path) {
    tokio::join!(
        opencode_free::refresh_if_needed(cfg, home, false),
        remote_models::refresh_stale(cfg, home),
        model_limits::refresh_stale(home)
    );
}

/*
 * 변경 전 정책: 기본 provider(lite) 가 정해져 있고, 고른 provider 의 키(`api_key_env`)가 없으면 build_agent 가 실패해
 *   세션을 열지 못했다. 새로 설치한 맥에서는 `xita`·`xita run`·앱 대화가 시작부터 막혔다.
 * 변경 후 정책: 고른 모델이 없거나(provider 빈 값) 키가 없어도 세션은 연다. 그 자리에는 Unconnected 를 넣어
 *   요청할 때만 Auth 실패(재시도 안 함)로 `/models`·`/connect` 안내를 돌려준다. 화면은 아무것도 고르게 하지 않는다.
 * 변경 이유: 실행은 막지 않고, 모델·키 준비는 사용자가 원할 때 하게.
 * 영향 범위: 모델을 고르지 않았거나 키가 없는 provider 를 고른 세션 (CLI·데몬·앱). 그 밖에는 전과 같다.
 */
/* 기억 폴더를 파일 도구 기본 허용에 넣는다 (새)
 * 변경 전 정책: 쓰기·고치기 허용 폴더는 작업 폴더 + `[tools] roots` + 임시 폴더뿐이었다. `$XITA_HOME/memory` 는
 *   memory_write 만 직접 쓸 수 있고, edit_file 로는 "outside the allowed folders" 로 막혔다. 다른 프로젝트 기억은
 *   memory_write 로도 못 고친다 (그 도구는 지금 프로젝트·전역만 쓴다).
 * 변경 후 정책: `$XITA_HOME/memory` 를 기본 허용 폴더에 더한다. roots 에 적지 않아도 모든 세션에서 기억을 읽고 고친다.
 * 변경 이유: 기억은 xita 가 직접 만들고 관리하는 자기 자료인데, 오타·외국어 혼입을 고치려 할 때 막히는 게 맞지 않다
 *   (소유자 2026-11-19: "메모리 폴더는 기본으로 허용으로 들어가줘야 하는 거 아닌가"). 설정 파일도 roots 밖이라
 *   에이전트가 스스로 roots 를 고쳐 열 수도 없었다.
 * 영향 범위: xita cli·xitad 대화 세션의 write_file·edit_file 허용 경로에 폴더 1개가 늘어난다. 읽기·검색은 원래 어디든 열고,
 *   인증 정보(auth.toml·daemon.token)는 memory 폴더 밖이라 ask·plan 에서는 그대로 막힌다 (auto 는 2026-11-25 부터 통과). 셸은 원래 경로를 막지 않는다.
 */
/// 파일 도구가 기본으로 여는 폴더: 설정에 적은 roots + 임시 폴더 + 기억 폴더
fn tool_roots(cfg: &Config, home: &Path) -> Vec<PathBuf> {
    cfg.tools
        .roots
        .iter()
        .map(|p| kit::expand(home, p))
        .chain(fs_tools::temp_roots())
        .chain(std::iter::once(memory::Store::folder(home)))
        .collect()
}

/// 지금 선택의 압축 정책. 창 크기는 설정 층(config → providers → models.dev → settings override)이 정한 값에
/// 거절에서 학습한 실효 창을 min 한다 (수동 /context-window 가 있으면 그것이 최종). 창 계산은 `effective_window`
pub fn policy_for(cfg: &Config, sel: &Selection, home: &Path) -> compact::Policy {
    compact::Policy {
        window: effective_window(
            provider_section(cfg, &sel.provider).map(|p| p.window_for(&sel.model)).unwrap_or(131_072),
            &sel.provider,
            &sel.model,
            home,
        ),
        reserve_output: cfg.context.reserve_output,
        retain_ratio: cfg.context.retain_ratio,
        threshold_ratio: cfg.context.threshold_ratio,
    }
}

/*
 * 변경 전 정책: 창 크기 계산이 policy_for 안에만 있었다 — 서브에이전트 자식은 언제나 세션 모델이라 창도 세션 것 하나면 됐다.
 * 변경 후 정책: 계산만 따로 뺀다. 설정 층(provider 행)이 정한 값에 거절에서 학습한 실효 창을 min 한다
 *   (수동 /context-window 가 있으면 그것이 최종). 서브에이전트가 모델이 다른 자식을 띄울 때 같은 계산을 그 모델로 한다.
 * 변경 이유: 모델이 바뀐 자식이 세션 모델의 창으로 압축 시점을 정하지 않게 (2026-11-25).
 * 영향 범위: 없음 — 주 세션의 창은 전과 같은 값이다.
 */
/// 이 모델의 실효 창: `base`(설정 층이 정한 창)에 거절에서 학습한 실효 창을 min 한다. 수동 /context-window 가 있으면 `base`
pub(crate) fn effective_window(base: u64, provider: &str, model: &str, home: &Path) -> u64 {
    let mut window = base;
    let key = format!("{provider}/{model}");
    if !settings::load(home).context_windows.contains_key(&key)
        && let Some(l) = compact::learned_window(home, provider, model)
    {
        window = window.min(l);
    }
    window
}

/// `cwd` = 세션의 작업 폴더 (파일·셸 도구와 훅의 기준). `bench` = 세션의 도구 상태 (에이전트를 다시 만들어도 같다).
#[allow(clippy::too_many_arguments)]
pub fn build_agent(
    cfg: &Config,
    sel: &Selection,
    session: &Session,
    home: &Path,
    kit: &kit::Kit,
    cwd: &Path,
    bench: &Arc<workbench::Workbench>,
    approvals: &Arc<permissions::Approvals>,
    mcp: &mcp::McpHub,
    sub_progress: &Arc<subagent::SubProgress>,
) -> Result<Agent, ConfigError> {
    let section = if sel.provider.is_empty() { None } else { Some(provider_section(cfg, &sel.provider)?) };
    let mut provider: Arc<dyn Provider> = Arc::new(effort::Negotiating {
        inner: match section {
            None => no_model(),
            Some(s) => match missing_key(s) {
                Some(env) => unconnected(s, env),
                None => build_provider(s, home)?,
            },
        },
        cache: Arc::new(effort::EffortCache::load(home.join("cache").join("effort.json"))),
    });
    if let Some(s) = section.filter(|s| !s.prices.is_empty()) {
        provider = Arc::new(pricing::Priced { inner: provider, prices: s.prices.clone() });
    }
    provider = Arc::new(attach::ImageFallback::new(provider));
    let mut loop_cfg = LoopConfig::new(&sel.model);
    loop_cfg.max_steps = cfg.loop_.max_steps;
    loop_cfg.max_parallel = cfg.loop_.max_parallel;
    loop_cfg.max_tokens = cfg.loop_.max_tokens;
    loop_cfg.temperature = cfg.loop_.temperature;
    loop_cfg.effort = sel.effort;
    if let Some(t) = section.and_then(|s| s.model_extra.get(&sel.model)) {
        match serde_json::to_value(t) {
            Ok(Value::Object(m)) => loop_cfg.request_extra = m,
            _ => return Err(ConfigError::Invalid(format!("provider {} model_extra must be a table", sel.provider))),
        }
    }
    loop_cfg.betas = section.and_then(|s| s.model_betas.get(&sel.model)).cloned().unwrap_or_default();
    // 하네스 훅이 원본 결과를 먼저 보고, spill 은 맨 뒤에서 길이를 자른다
    let mut hooks: Vec<Arc<dyn Hook>> = vec![Arc::new(hooks::Retry(cfg.retry.clone()))];
    /* 비밀값 유출·외부 반출 가드 (새, 2026-12-10)
     * 변경 전 정책: 도구 결과는 가리지 않고 사용자 훅·spill·세션 로그·모델로 그대로 갔고, 외부 반출은 따로 판정하지 않았다.
     * 변경 후 정책: leak 훅을 맨 앞에 둔다 — post_tool 가림이 사용자 훅·spill(페이지 파일)보다 먼저, pre_tool 인자 검사가
     *   권한 카드보다 먼저 돈다. 서브에이전트는 같은 훅을 묻지 않고 거절하는 쪽으로 단다. `[leak] guard = false` 면 끈다.
     * 변경 이유: 비밀값을 읽다 출력·유출하는 일과 은밀한 외부 반출을 하네스에서 막는다 (소유자 2026-12-10).
     * 영향 범위: 메인·서브에이전트의 모든 도구 호출과 결과 (leak.rs 주석). */
    if cfg.leak.guard {
        hooks.push(Arc::new(leak::LeakHook::new(approvals.clone(), true)));
    }
    hooks.extend(kit.hook(session.dir().to_path_buf(), cwd.to_path_buf(), Some(approvals.clone())));
    // 하네스 훅(pre_tool)이 먼저 막고, 남은 것만 사람에게 묻는다 (훅이 낸 ask 도 같은 승인 카드로 간다)
    hooks.push(Arc::new(permissions::PermissionHook(approvals.clone())));
    // 허용된 `ask_user` 호출만 여기까지 온다 — 실행 직전 호출 id 를 적어 둔다 (questions 모듈 주석)
    hooks.push(Arc::new(questions::ArmHook(approvals.clone())));
    hooks.push(Arc::new(hooks::Spill::new(cfg.spill.clone(), session.dir().to_path_buf())));
    /* 응답 언어 일관성 가드 (새, 2026-11-26 / 비율 기반 개선 2026-11-29)
     * 변경 전 정책: 응답 언어는 프롬프트·지침의 권고뿐이라, 모델이 한국어 프롬프트에 중국어·일본어·러시아어로 새는 것을 막지 못했다.
     * 변경 후 정책: 사용자 프롬프트 언어(owner_said)와 다른 언어로 새면 on_stop 이 턴 종료를 막고 그 언어로 다시 쓰게 한다.
     *   이탈 판정은 외국 문자의 절대 개수뿐 아니라 산문 대비 비율(min_foreign_ratio, 기본 0.3)도 넘겨야 한다 —
     *   긴 한국어 답에 한자 두어 자 섞인 것은 잡지 않아 같은 답의 재작성·중복 출력을 막는다 (language.rs 주석 참고).
     *   코드·기술 용어는 면제. 무한 반복은 루프 MAX_STOP_BLOCKS 가 막는다. `[language] guard = false` 면 끈다.
     * 변경 이유: 응답이 자꾸 다른 언어(특히 중국어)로 새는 것을 하네스에서 강력 차단 (소유자 2026-11-26). 무조건 중국어 차단이
     *   아니라 프롬프트 언어 기준 상대적. 2026-11-29: stray 한자 몇 자로 같은 응답이 두 번 출력되는 부작용을 비율 판정으로 제거.
     * 영향 범위: 메인 에이전트의 턴 종료 검사. 정상(같은 언어) 턴은 추가 동작 없음. 서브에이전트에는 넣지 않는다. */
    if cfg.language.guard {
        hooks.push(Arc::new(language::LanguageHook::new(
            bench.owner_said.clone(),
            cfg.language.min_foreign_chars,
            cfg.language.min_foreign_ratio,
        )));
    }
    /* 작업 능력 보전 가드 (새, 2026-12-02)
     * 변경 전 정책: 모델이 몰래 테스트·검증을 약화/삭제하거나 가드를 꺼도 하네스가 막지 않았다.
     * 변경 후 정책: 관측 신호(검증 표식 감소·skip 추가·테스트 파일 삭제·가드 끄기)를 감지하면 ask 모드에서는 호출을 보류하고
     *   소유자 승인 카드로 보고한다(거절=중단, 승인=계속). auto 모드(full access)는 보류 없이 허용하고 도구 결과에 감지를 실어
     *   모델이 소유자에게 보고하게 한다 — 카드로 작업 흐름을 끊지 않는다 (소유자 지시 2026-12-02).
     * 변경 이유: 몰래 작업 능력을 깎거나 방해하는 행위 절대 금지, 감지 시 즉시 중단·보고 (소유자 지시).
     * 영향 범위: 메인 에이전트의 도구 실행 전 검사. 신호 없는 호출은 추가 동작 없음. `[integrity] guard = false` 면 끈다. */
    if cfg.integrity.guard {
        hooks.push(Arc::new(integrity::IntegrityHook::new(approvals.clone())));
    }
    // 작업 완주 가드: 연결된 할 일이 BUILD 인 작업 턴의 중간 종료를 한 번 막는다 (work_tools.rs 주석, [work] continue_guard)
    if cfg.work.continue_guard {
        hooks.push(Arc::new(work_tools::WorkContinueHook::new(session.id.clone(), tools::workspace_root())));
    }
    // 지문+영수증 기반 완료 게이트: [verification] 이 켜진 프로젝트에서 미검증 완료를 차단한다 (verify.rs 주석)
    let eff_verify = verify::resolve_effective(&cfg.verification, cwd);
    if eff_verify.is_active() {
        hooks.push(Arc::new(verify::VerificationHook::new(
            cwd.to_path_buf(),
            session.dir().to_path_buf(),
            eff_verify,
            bench.clone(),
        )));
    }
    let ctx = work_tools::Context {
        product: linked_product(cfg, cwd).map(|p| p.id().to_string()),
        session: Some(session.id.clone()),
        approval: cfg.approval.policy(),
        owner: bench.owner_said.clone(),
        home: Some(home.to_path_buf()),
    };
    let mut tools = default_tools(ctx);
    tools
        .register(Arc::new(tools::ContextRecall { pages: hooks::pages_dir(session.dir()) }))
        .expect("unique recall tool");
    let extra = tool_roots(cfg, home);
    let roots = fs_tools::Roots::new(cwd.to_path_buf(), &extra).with_granted(bench.granted.clone());
    // auto 모드가 허용 폴더 밖 쓰기를 묻지 않고 열 때 같은 경계·같은 granted 를 본다. ask·plan 은 여기서 인증 파일을 거절한다
    approvals.set_roots(roots.clone());
    approvals.set_bench(bench.clone());
    fs_tools::register(&mut tools, &roots, bench, cfg.tools.files, cfg.tools.shell, Some(session.id.as_str()));
    tools.register(Arc::new(todo::TodoWrite { bench: bench.clone() })).expect("unique todo_write");
    if cfg.memory.enabled {
        memory::register(&mut tools, &memory::Store::new(home, cwd));
    }
    if cfg.tools.web {
        tools.register(Arc::new(web::WebFetch)).expect("unique web_fetch");
        tools
            .register(Arc::new(web::WebSearch { command: cfg.tools.search_command.clone() }))
            .expect("unique web_search");
    }
    mcp.register(&mut tools);
    let mut tools = kit.apply(tools);
    if kit.allows("agent") {
        let mut child_hooks: Vec<Arc<dyn Hook>> = vec![Arc::new(hooks::Retry(cfg.retry.clone()))];
        if cfg.leak.guard {
            child_hooks.push(Arc::new(leak::LeakHook::new(approvals.clone(), false)));
        }
        child_hooks.extend(kit.hook(session.dir().to_path_buf(), cwd.to_path_buf(), Some(approvals.clone())));
        // 무인 처리(hands-off) 중이면 서브에이전트도 바깥 작업을 하지 않는다
        child_hooks.push(Arc::new(permissions::HandsOffHook(approvals.clone())));
        let system = session.messages().first().filter(|m| m.role == xita_llm::Role::System).map(|m| m.content.clone());
        tools
            .register(Arc::new(subagent::SubAgent {
                provider: provider.clone(),
                config: loop_cfg.clone(),
                system,
                tools: tools.clone(),
                hooks: child_hooks,
                spill: cfg.spill.clone(),
                root: session.dir().join("agents"),
                research: cfg.tools.research_command.clone(),
                progress: sub_progress.clone(),
                bench: bench.clone(),
                policy: policy_for(cfg, sel, home),
                auto_compact: cfg.context.auto_compact,
                adaptive: crate::adaptive::Settings::from_config(&cfg.subagent),
                routing: subagent::Routing::new(cfg, section, &sel.model, home),
            }))
            .expect("unique agent");
        // 백그라운드로 맡긴 과제를 확인·회수한다 (agent 와 한 세트 — 서브에이전트에는 주지 않는다)
        tools.register(Arc::new(subagent::TaskCheck { bench: bench.clone() })).expect("unique task_check");
    }
    /* 소유자에게 묻기 (새, 2026-11-14)
     * 변경 전 정책: 에이전트는 결정이 갈리는 지점에서 글로 물어보고 턴을 끝냈다. 화면은 그 질문을 일반 답으로만 보였다.
     * 변경 후 정책: `ask_user` 도구로 객관식 질문(직접 입력·닫기 가능)을 던지고, 화면이 입력창 자리 카드로 받은 답을 그대로
     *   이어서 쓴다 (questions 모듈). 서브에이전트에는 주지 않는다(답할 화면이 없다 — 그래서 `agent` 뒤에 넣는다).
     *   하네스 정책(`allows`)이 막으면 넣지 않는다. 사람이 없는 세션에서는 기다리지 않고 바로 돌아온다.
     * 변경 이유: 대화형 질문 카드 지원 (2026-11-14 결정).
     * 영향 범위: 메인 에이전트의 도구 목록(도구 하나 추가, 모델이 보는 스키마가 한 번 바뀐다). 질문하지 않는 턴은 그대로. */
    if kit.allows(questions::TOOL) {
        tools.register(Arc::new(questions::AskUser { approvals: approvals.clone() })).expect("unique ask_user");
    }
    let approver: Arc<dyn xita_loop::Approver> = approvals.clone();
    /* 턴 중간 압축 체크 (새, 2026-11-20)
     * 변경 전 정책: 자동 압축은 턴이 끝난 뒤에만 체크했다 — 긴 턴이 턴 안에서 창을 넘겼다.
     * 변경 후 정책: auto_compact 가 켜져 있으면 요청 직전 ContextGuard 가 크기를 재고 임계값을 넘으면 압축한다.
     * 변경 이유: 보이는 사용량이 낮은데 ContextOverflow 로 중단되는 문제 (소유자 보고 2026-11-20).
     * 영향 범위: 메인 에이전트의 매 요청 직전. 꺼져 있으면 None — 전과 같다. 자식도 같은 설정을 따른다. */
    let context_guard: Option<Arc<dyn xita_loop::ContextGuard>> = if cfg.context.auto_compact {
        Some(Arc::new(compact::ContextCompactor {
            provider: provider.clone(),
            model: sel.model.clone(),
            policy: policy_for(cfg, sel, home),
            prune: cfg.context.prune_policy(),
            bench: Some(bench.clone()),
        }))
    } else {
        None
    };
    Ok(Agent { provider, tools, hooks, config: loop_cfg, approver: Some(approver), steer: None, context_guard })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContextStatus {
    /// 직전 요청의 실제 입력 토큰 (없으면 추정치)
    pub used: u64,
    pub estimated: bool,
    pub window: u64,
    pub threshold: u64,
    pub cache_read: u64,
}

pub struct TurnOutcome {
    pub result: TurnResult,
    /// 이번 턴 중·후에 압축했으면 그 결과
    pub compacted: Option<compact::Report>,
    /// 이번 턴에 새 세션으로 이어갔으면 (옛 id, 새 id)
    pub handoff: Option<(String, String)>,
}

/// 화면이 쓰는 단일 진입점: 설정·선택·세션·에이전트를 묶고 모델 전환·압축·재개를 맡는다.
pub struct Runner {
    pub cfg: Config,
    pub home: PathBuf,
    pub sel: Selection,
    pub session: Session,
    /// 파일에서 읽은 사용자 하네스
    pub kit: kit::Kit,
    /// 세션의 작업 폴더. 세션 폴더의 `cwd` 파일에 남아 이어갈 때도 같은 폴더에서 일한다.
    pub cwd: PathBuf,
    /// 설정을 다시 읽을 때 쓰는 층 (연 쪽이 프로필·패치를 채운다. 기본은 `home` 만)
    pub layers: config::Layers,
    /// 세션의 도구 상태 (읽은 파일·체크포인트·백그라운드 job·할 일). 세션이 바뀌면 새로 만든다.
    pub bench: Arc<workbench::Workbench>,
    /// 권한 모드와 승인 대기. Runner 가 살아 있는 동안 같다 (화면이 답을 넣으려고 따로 들고 있다).
    pub approvals: Arc<permissions::Approvals>,
    /// 턴 도중에 들어온 사용자 말 (steer). 승인처럼 화면이 턴 도중에 넣으려고 따로 들고 있다.
    pub steer: Arc<xita_loop::Steer>,
    /// MCP 서버 (첫 턴 전에 띄운다)
    pub mcp: Arc<mcp::McpHub>,
    /// 서브에이전트 진행 싱크 (턴마다 화면 emit 을 넣는다)
    pub sub_progress: Arc<subagent::SubProgress>,
    agent: Agent,
    /// 이 세션에서 `session_start` 훅을 실행했는지
    started: bool,
}

impl Runner {
    /// `cwd` 는 새 세션의 작업 폴더. 이어가는 세션은 기록된 폴더를 쓴다 (없으면 `cwd`).
    pub fn open(
        cfg: Config,
        home: PathBuf,
        sel: Selection,
        session_id: Option<&str>,
        cwd: PathBuf,
    ) -> Result<Self, Error> {
        let mut kit = kit::load(&home, &cfg.harness_dirs)?;
        let (session, cwd) = Self::load_session(&cfg, &home, &mut kit, session_id, cwd)?;
        let bench = Arc::new(workbench::Workbench::new(session.dir()));
        let mode = permissions::Mode::parse(&cfg.tools.mode).unwrap_or(permissions::Mode::Auto);
        let approvals = Arc::new(permissions::Approvals::new(mode));
        approvals.load_remembered(&home);
        approvals.set_cwd(&cwd);
        let mcp = Arc::new(mcp::McpHub::default());
        let sub_progress = Arc::new(subagent::SubProgress::default());
        let agent = build_agent(&cfg, &sel, &session, &home, &kit, &cwd, &bench, &approvals, &mcp, &sub_progress)?;
        let layers = config::Layers { home: home.clone(), profile: None, patches: vec![] };
        let steer = Arc::default();
        let r = Self {
            cfg,
            home,
            sel,
            session,
            kit,
            cwd,
            layers,
            bench,
            approvals,
            steer,
            mcp,
            sub_progress,
            agent,
            started: false,
        };
        match session_id {
            Some(_) => r.restore_mode(),
            None => r.save_mode(),
        }
        Ok(r)
    }

    /*
     * 변경 전 정책: 권한 모드(auto·ask·plan)는 프로세스(데몬은 열린 세션) 메모리에만 있어, 세션을 이어 열면
     *   설정 기본값(보통 auto)으로 돌아갔다. `/reload` 만 `--mode` 로 넘겨 유지했다.
     * 변경 후 정책: 모드를 바꾸거나 세션을 새로 만들 때 세션 폴더의 `mode` 파일에 적고, 이어 열 때 그 값으로 되돌린다.
     *   직접 준 `--mode`(데몬 요청의 mode)는 연 뒤에 [`Runner::set_mode`] 로 덮어 우선한다.
     * 변경 이유: 이어 연 세션이 작업 당시 설정(plan 등)을 잃었다 (사용자 지적 — 세션에 묶인 설정은 모두 유지).
     * 영향 범위: 세션 폴더에 `mode` 파일 하나. 파일이 없는 옛 세션은 지금 모드를 그대로 쓴다.
     *   "이 세션 동안 허용"(ask 의 a)은 안전을 위해 이어 열어도 다시 묻는다.
     */
    pub fn set_mode(&self, m: permissions::Mode) {
        self.approvals.set_mode(m);
        self.save_mode();
    }

    fn save_mode(&self) {
        let _ = std::fs::write(self.session.dir().join("mode"), self.approvals.mode().as_str());
    }

    fn restore_mode(&self) {
        if let Some(m) = std::fs::read_to_string(self.session.dir().join("mode"))
            .ok()
            .and_then(|s| permissions::Mode::parse(s.trim()))
        {
            self.approvals.set_mode(m);
        }
    }

    fn load_session(
        cfg: &Config,
        home: &Path,
        kit: &mut kit::Kit,
        id: Option<&str>,
        cwd: PathBuf,
    ) -> Result<(Session, PathBuf), Error> {
        let root = home.join("sessions");
        let mut session = match id {
            Some(id) => Session::open(&root.join(id))?,
            None => Session::create(&root)?,
        };
        let file = session.dir().join("cwd");
        let cwd = match std::fs::read_to_string(&file).map(|s| PathBuf::from(s.trim())) {
            Ok(p) if p.is_dir() => p,
            _ => {
                std::fs::write(&file, cwd.display().to_string())?;
                cwd
            }
        };
        kit.set_project_skills(&cwd, &cfg.project_skill_dirs);
        let head = system_head(persona(cfg, home)?.as_deref(), cfg.base_harness);
        let mut system = kit.system_text(head.as_deref());
        if cfg.base_harness {
            let owner: Vec<String> = kit.rules.iter().map(|r| r.text.clone()).collect();
            if let Some(project) = project_instructions(&cwd, &cfg.instruction_files, &owner) {
                system = Some(match system {
                    Some(s) => format!("{s}\n\n{project}"),
                    None => project,
                });
            }
        }
        let mut system = with_environment(system, cfg.base_harness, &cwd);
        // 연결된 제품 요약 (실행 환경 뒤)
        if session.records().is_empty()
            && let Some(p) = linked_product(cfg, &cwd)
        {
            let ws = xita_domain::Workspace::open(tools::workspace_root());
            let brief = xita_domain::records::product_brief(&ws, &p, cfg.product.brief_items);
            system = Some(match system {
                Some(s) => format!("{s}\n\n{brief}"),
                None => brief,
            });
        }
        // 기억 목록은 실행 환경 뒤 맨 끝 (새 세션에서만 기록된다. prime 이 이미 시작한 세션은 건드리지 않는다)
        if cfg.memory.enabled
            && session.records().is_empty()
            && let Some(m) = memory::Store::new(home, &cwd).index_text(cfg.memory.index_max_chars)
        {
            system = Some(match system {
                Some(s) => format!("{s}\n\n{m}"),
                None => m,
            });
        }
        prime(&mut session, system.as_deref())?;
        Ok((session, cwd))
    }

    pub fn api(&self) -> &'static str {
        self.agent.provider.api()
    }

    /// provider·model·effort 를 바꾼다. 세션은 그대로 이어진다 (헤더 변경이 기록된다).
    pub fn switch(&mut self, sel: Selection) -> Result<(), Error> {
        self.apply_selection(sel, true)
    }

    /// 선택을 적용한다. `persist=true` 면 세션 폴더에 저장(명시적 선택). 복원 호출은 false 로 저장하지 않는다.
    fn apply_selection(&mut self, sel: Selection, persist: bool) -> Result<(), Error> {
        let agent = build_agent(
            &self.cfg,
            &sel,
            &self.session,
            &self.home,
            &self.kit,
            &self.cwd,
            &self.bench,
            &self.approvals,
            &self.mcp,
            &self.sub_progress,
        )?;
        self.agent = agent;
        self.sel = sel;
        /*
         * 변경 전 정책: 모델 선택은 메모리(sel)와 전역 settings.toml 에만 남았다. 데몬 재시작 때 이 세션의 선택이 사라지고
         *   마지막 요청 헤더(폴백 모델일 수 있음)로 복원돼, 사용자가 고른 모델이 아닌 모델로 돌았다.
         * 변경 후 정책: 명시적 선택(switch)을 세션 폴더 `selection.toml` 에 저장한다. 재시작 복원이 이 파일을 먼저 읽는다.
         * 변경 이유: qwen4-max 로 고른 세션이 재시작 후 opus/폴백 모델로 바뀜 (소유자 지적 2026-12-04).
         * 영향 범위: /models·앱 픽커·턴 choice 로 모델을 바꾸는 모든 경로. 폴백은 sel 을 바꾸지 않으므로 저장되지 않는다.
         */
        if persist {
            let _ = self.save_selection();
        }
        Ok(())
    }

    /// 이 세션의 명시적 모델 선택을 세션 폴더에 저장한다 (재시작 복원용).
    fn save_selection(&self) -> Result<(), Error> {
        let txt = toml::to_string(&self.sel)?;
        std::fs::write(self.session.dir().join("selection.toml"), txt)?;
        Ok(())
    }

    /// 세션 폴더에 저장된 명시적 모델 선택을 읽는다 (없으면 None).
    fn saved_selection(&self) -> Option<Selection> {
        let txt = std::fs::read_to_string(self.session.dir().join("selection.toml")).ok()?;
        toml::from_str(&txt).ok()
    }

    /// provider 목록만 설정 파일에서 다시 읽는다 (`connect`·`disconnect` 뒤). 다른 설정은 그대로 둔다.
    /// 지금 provider 가 없어졌으면 기본 provider 로 바꾼다.
    pub fn reload_providers(&mut self) -> Result<(), Error> {
        let fresh = config::load(&self.layers)?;
        self.cfg.providers = fresh.providers;
        if provider_section(&self.cfg, &self.sel.provider).is_err() {
            self.cfg.default_provider = fresh.default_provider;
            self.cfg.default_model = fresh.default_model;
            let sel = select(&self.cfg, None, None, self.sel.effort)?;
            return self.switch(sel);
        }
        self.switch(self.sel.clone())
    }

    /// 받아 둔 모델 목록 캐시를 다시 붙인다 (파일만 읽는다. [`refresh_model_lists`] 뒤에 부른다)
    pub fn apply_model_lists(&mut self) {
        opencode_free::apply(&mut self.cfg, &self.home);
        remote_models::apply(&mut self.cfg, &self.home);
    }

    pub fn new_session(&mut self) -> Result<(), Error> {
        (self.session, self.cwd) = Self::load_session(&self.cfg, &self.home, &mut self.kit, None, self.cwd.clone())?;
        self.save_mode();
        self.reset_session_state()
    }

    pub fn resume(&mut self, id: &str) -> Result<(), Error> {
        (self.session, self.cwd) =
            Self::load_session(&self.cfg, &self.home, &mut self.kit, Some(id), self.cwd.clone())?;
        self.reset_session_state()?;
        self.restore_mode();
        self.restore_selection(None, None, None)
    }

    /*
     * 변경 전 정책: 세션을 이어 열면(`xita -s`, `/resume`, `/reload`, 데몬 이어 열기) provider·model·effort 는
     *   지금 설정의 기본값(마지막으로 고른 모델)이나 직전 세션의 선택을 그대로 썼다.
     * 변경 후 정책: 세션 로그의 마지막 요청 헤더(`request/header`)에 남은 provider·model·effort 로 되돌린다.
     *   직접 준 값(`-p`·`-m`·`-e`, 데몬 요청의 provider·model·effort)은 그 항목만 우선한다. provider 를 직접 바꾸면
     *   모델은 기록을 쓰지 않는다. 기록된 provider 가 설정에서 사라졌으면 지금 선택을 그대로 둔다.
     *   창 크기(`/context-window`)는 provider/model 별로 저장되므로 모델이 돌아오면 같이 돌아온다.
     * 변경 이유: 이어 연 세션이 작업 당시와 다른 모델·강도·창 크기로 돌았다 (사용자 지적).
     * 영향 범위: 기존 세션을 여는 경로만. 새 세션과 요청을 한 번도 안 보낸 세션(헤더 없음)은 그대로다.
     */
    pub fn restore_selection(
        &mut self,
        provider: Option<&str>,
        model: Option<&str>,
        effort: Option<Effort>,
    ) -> Result<(), Error> {
        /*
         * 변경 전 정책: provider 인자가 빈 문자열("")이면 그대로 써서 provider_section 검증이 실패하고 복원을 건너뛰었다.
         *   데몬 재시작 후 세션을 다시 열 때 기본 sel(빈 provider)로 열면 세션 모델을 복원하지 못해 첫 턴이 기본 모델로 돌았다.
         * 변경 후 정책: 빈 provider/model 은 명시적 선택이 아닌 것으로 보고 None 처리해 세션 마지막 헤더에서 복원한다.
         * 변경 이유: 데몬 재시작(업데이트) 후 채팅 모델이 세션 모델이 아닌 기본값(opus)으로 바뀜 (소유자 지적 2026-12-04).
         * 영향 범위: 빈 provider/model 로 여는 기존 세션의 모델 복원. 명시적 provider/model 선택은 그대로.
         */
        let provider = provider.filter(|s| !s.is_empty());
        let model = model.filter(|s| !s.is_empty());
        /*
         * 변경 전 정책: 복원이 세션 마지막 요청 헤더에서만 읽었다. 헤더는 폴백 모델일 수 있어, 사용자가 고른 모델과 달랐다.
         * 변경 후 정책: 우선순위 = 명시 인자 > 세션에 저장된 명시적 선택(selection.toml) > 마지막 요청 헤더.
         * 변경 이유: 재시작 후 사용자가 고른 모델(qwen4-max)이 아니라 폴백/헤더 모델로 복원됨 (소유자 지적 2026-12-04).
         * 영향 범위: 기존 세션을 다시 열 때 모델 복원. 복원은 저장하지 않는다(폴백 모델이 선택으로 굳지 않게).
         */
        if provider.is_none()
            && model.is_none()
            && effort.is_none()
            && let Some(saved) = self.saved_selection()
            && provider_section(&self.cfg, &saved.provider).is_ok()
        {
            let sel = select(&self.cfg, Some(&saved.provider), Some(&saved.model), saved.effort)?;
            if sel != self.sel {
                self.apply_selection(sel, false)?;
            }
            return Ok(());
        }
        let Some((hp, hm, params)) = self.session.last_header() else {
            return Ok(());
        };
        let p = provider.unwrap_or(hp);
        if provider_section(&self.cfg, p).is_err() {
            return Ok(());
        }
        let m = model.or_else(|| (p == hp).then_some(hm));
        let e = effort.or_else(|| params["effort"].as_str().and_then(Effort::parse));
        let sel = select(&self.cfg, Some(p), m, e)?;
        if sel == self.sel {
            return Ok(());
        }
        self.apply_selection(sel, false)
    }

    /// 그 턴이 시작되기 전까지를 새 세션으로 복사해 옮긴다. (원래 세션 id, 그 턴의 사용자 메시지)
    pub fn rewind_chat(&mut self, turn: u64) -> Result<(String, String), Error> {
        let records = self.session.records();
        let start = records
            .iter()
            .position(|r| matches!(r.event, Event::TurnStart { turn: t } if t == turn))
            .ok_or_else(|| format!("no turn {turn}"))?;
        let prompt = records[start..]
            .iter()
            .find_map(|r| match &r.event {
                Event::User { text, .. } => Some(commands::strip_note(text).to_string()),
                _ => None,
            })
            .unwrap_or_default();
        let from = self.session.id.clone();
        let forked = self.session.fork_prefix(&self.home.join("sessions"), start)?;
        std::fs::write(forked.dir().join("cwd"), self.cwd.display().to_string())?;
        self.session = forked;
        self.save_mode();
        self.reset_session_state()?;
        Ok((from, prompt))
    }

    /// 사람이 입력창에서 `!` 로 친 명령 (셸 도구와 같은 환경·폴더·시간 제한)
    pub async fn run_shell(&self, command: &str) -> Result<String, String> {
        let extra: Vec<PathBuf> = self.cfg.tools.roots.iter().map(|p| kit::expand(&self.home, p)).collect();
        let shell = fs_tools::Shell {
            roots: fs_tools::Roots::new(self.cwd.clone(), &extra),
            bench: self.bench.clone(),
            session_id: Some(self.session.id.clone()),
        };
        shell.run(&serde_json::json!({ "command": command })).await
    }

    /// 설정의 MCP 서버를 (아직이면) 띄우고 그 도구를 에이전트에 붙인다
    pub async fn start_mcp(&mut self) -> Result<(), Error> {
        if self.cfg.mcp.is_empty() || self.mcp.is_started() {
            return Ok(());
        }
        self.mcp.start(&self.cfg.mcp).await;
        self.switch(self.sel.clone())
    }

    /// 지금까지의 대화를 새 세션으로 복사하고 그 세션으로 옮긴다 (작업 폴더는 같다)
    pub fn fork(&mut self) -> Result<String, Error> {
        let from = self.session.id.clone();
        let forked = self.session.fork(&self.home.join("sessions"))?;
        std::fs::write(forked.dir().join("cwd"), self.cwd.display().to_string())?;
        self.session = forked;
        self.save_mode();
        self.reset_session_state()?;
        Ok(from)
    }

    /// 세션이 바뀐 뒤: 도구 상태를 새로 만들고 에이전트를 다시 묶는다
    fn reset_session_state(&mut self) -> Result<(), Error> {
        // 앞 세션의 백그라운드 job 은 그 세션과 함께 끝낸다
        self.bench.jobs.kill_all();
        self.bench.tasks.kill_all();
        self.bench = Arc::new(workbench::Workbench::new(self.session.dir()));
        self.approvals.reset_session();
        self.agent = build_agent(
            &self.cfg,
            &self.sel,
            &self.session,
            &self.home,
            &self.kit,
            &self.cwd,
            &self.bench,
            &self.approvals,
            &self.mcp,
            &self.sub_progress,
        )?;
        self.started = false;
        Ok(())
    }

    pub fn policy(&self) -> compact::Policy {
        policy_for(&self.cfg, &self.sel, &self.home)
    }

    pub fn context(&self) -> ContextStatus {
        let p = self.policy();
        // 압축 이후엔 이전 usage 가 의미 없으므로 추정치를 쓴다
        let compacted_after_usage = self.session.records().iter().rev().find_map(|r| match &r.event {
            Event::Compaction { .. } | Event::Prune { .. } => Some(true),
            Event::Assistant { usage, .. } if usage.input_tokens > 0 => Some(false),
            _ => None,
        });
        let (used, estimated, cache_read) = match (self.session.last_usage(), compacted_after_usage) {
            (Some(u), Some(false)) => (u.input_tokens, false, u.cache_read_tokens),
            _ => (self.session.messages().iter().map(compact::estimate).sum(), true, 0),
        };
        ContextStatus { used, estimated, window: p.window, threshold: p.threshold(), cache_read }
    }

    /// `force` 면 마지막 사용자 메시지만 남기고 최대한 줄인다 (수동 압축, 컨텍스트 초과 복구).
    /// 지금 모델이 받는 effort 를 강도마다 짧은 요청으로 확인한다.
    pub async fn probe_effort(&self) -> Result<Vec<(Effort, effort::ProbeResult)>, Error> {
        let section = provider_section(&self.cfg, &self.sel.provider)?;
        let provider = build_provider(section, &self.home)?;
        let cache = effort::EffortCache::load(self.home.join("cache").join("effort.json"));
        Ok(effort::probe(provider.as_ref(), &self.sel.model, &cache).await)
    }

    /// 요청한 effort 와 실제로 보낸 effort 가 다르면 `(요청, 실제)` (직전 응답 기준)
    pub fn effort_downgrade(&self) -> Option<(String, String)> {
        let requested = self.sel.effort?.as_str().to_string();
        let sent = self.session.records().iter().rev().find_map(|r| match &r.event {
            Event::Assistant { effort, .. } => Some(effort.clone()),
            _ => None,
        })??;
        (sent != requested).then_some((requested, sent))
    }

    /// 지금 모델에 대해 지금까지 알아낸 effort 지원 기록
    pub fn effort_support(&self) -> effort::Support {
        let cache = effort::EffortCache::load(self.home.join("cache").join("effort.json"));
        cache.get(&format!("{}/{}/{}", self.sel.provider, self.api(), self.sel.model))
    }

    /// 다음 말 제안에 필요한 것 (provider·모델·대화 사본). 꺼져 있으면 None.
    /// 요청은 Runner 를 잡지 않고 보낸다: `suggest::next_message(&*p, &m, &msgs)` (그사이 다음 턴이 막히지 않게)
    pub fn suggest_parts(&self) -> Option<(Arc<dyn xita_llm::Provider>, String, Vec<xita_llm::Message>)> {
        if crate::settings::load(&self.home).suggest == Some(false) {
            return None;
        }
        Some((self.agent.provider.clone(), self.sel.model.clone(), self.session.messages().to_vec()))
    }

    pub async fn compact_now(&mut self, force: bool) -> Result<Option<compact::Report>, Error> {
        self.compact_now_capped(force, None).await
    }

    /// 창을 `cap`으로 막은 압축 목표 — 일회성 복구용이며 저장하지 않는다 (overflow 복구 분기의 주석 참고)
    pub async fn compact_now_capped(
        &mut self,
        force: bool,
        cap: Option<u64>,
    ) -> Result<Option<compact::Report>, Error> {
        let mut p = self.policy();
        if let Some(c) = cap {
            p.window = p.window.min(c);
        }
        if force {
            p.retain_ratio = 0.0;
        }
        compact::compact(self.agent.provider.as_ref(), &self.sel.model, &mut self.session, p).await.map_err(Error::from)
    }

    /*
     * overflow 압축 복구 공용 헬퍼 (정책 확장, 2026-12-14)
     * 변경 전 정책: 기본 모델 턴에서만 ContextOverflow 시 압축·재시도를 했고, 폴백 루프(fall_back) 안에서는
     *   ContextOverflow 가 나면 압축 없이 다음 폴백 모델로 바로 넘어갔다.
     * 변경 후 정책: 폴백으로 전환한 모델이 ContextOverflow 를 돌려줘도(예: 긴 세션에서 agy -p 150KB 한도 초과)
     *   기본 턴과 같은 규칙으로 1회 압축 후 같은 폴백 모델로 재시도한다. 압축할 내용이 없거나 재시도에서도
     *   넘치면 그때 다음 폴백 후보로 넘어간다.
     *   provider 가 예산("usable conversation ≈ N" — agy)을 보내면 일회성 압축 상한으로만 쓰고 learned-windows 에
     *   저장하지 않으며(2026-12-08 정책 유지), 예산 표시가 없으면 거절 시점 크기에서 실효 창을 학습한다.
     * 변경 이유: 긴 세션에서 claude-sub → gemini-sub(agy)로 폴백 전환할 때 전체 대화록이 150KB 를 넘어
     *   압축 기회 없이 다음 모델로 연쇄 폴백되는 문제 (소유자 요청 2026-12-14).
     * 영향 범위: Runner::turn 의 기본 턴 및 fall_back() 의 ContextOverflow 복구 흐름.
     */
    async fn compact_for_overflow(&mut self, f: &xita_llm::LlmFailure, emit: Emit<'_>) -> Option<compact::Report> {
        let report = match compact::usable_log_tokens(f) {
            Some(budget) => self.compact_now_capped(true, Some(budget)).await.ok().flatten(),
            None => {
                compact::learn_window(
                    &self.home,
                    &self.sel.provider,
                    &self.sel.model,
                    compact::current_size(&self.session),
                );
                self.compact_now(true).await.ok().flatten()
            }
        };
        if report.is_some() {
            // 자동 복구를 오류 줄 대신 조용한 안내로 (loop 에서 ContextOverflow 오류 줄은 이미 막혀 있다)
            emit(AgentEvent::Notice {
                text: crate::tr!(
                    "컨텍스트를 정리하고 이어갔어요 — 같은 세션에서 계속합니다",
                    "Compacted the conversation and continuing in this session"
                ),
            });
        }
        report
    }

    /* 자동 세션 handoff (새, 2026-11-20)
     * 변경 전 정책: 압축으로도 넘치면 턴이 오류로 끝났고, 막힌 세션은 사람이 /new 를 해야 탈출할 수 있었다.
     * 변경 후 정책: 새 세션을 만들어 handoff 요약(대화 다이제스트 + 이 세션에 연결된 work item + 활성 결정 + git 상태)을
     *   첫 메시지로 넣고 이어간다. 양쪽 세션 폴더에 handoff.json 링크를 남기고, 연결된 할 일의 agent_session 을 새 세션으로 바꾼다.
     * 변경 이유: 브리프 ④ — 압축으로도 안 되면 새 세션으로 자동 이어가기 (소유자 요청 2026-11-20).
     * 영향 범위: overflow → 압축 → 재시도 → 그래도 넘칠 때만. 세션 로그 형식은 그대로(링크는 세션 폴더 파일, 이벤트는 라이브).
     *   요약이 실패하면 최근 대화 잘라내기라도 넣어 handoff 자체는 항상 성공하게 한다. 비밀값은 렌더 단계에서 가린다.
     */
    async fn handoff(&mut self, input: &str, had_images: bool, emit: Emit<'_>) -> Result<(String, String), Error> {
        let from = self.session.id.clone();
        let policy = self.policy();
        let msgs: Vec<&xita_llm::Message> =
            self.session.messages().iter().filter(|m| m.role != xita_llm::Role::System).collect();
        let budget = (policy.summary_budget() / 2).max(1);
        let digest =
            match compact::summarize_messages(self.agent.provider.as_ref(), &self.sel.model, &msgs, budget).await {
                Ok(s) => s,
                Err(_) => {
                    let tail: Vec<&xita_llm::Message> = msgs.iter().rev().take(20).rev().copied().collect();
                    format!("[요약 실패 — 최근 대화 일부]\n{}", compact::render_capped(&tail, 8_000))
                }
            };
        let ws = xita_domain::Workspace::open(tools::workspace_root());
        let linked: Vec<xita_domain::Doc> = ws
            .list("change")
            .unwrap_or_default()
            .into_iter()
            .filter(|d| d.get_str("agent_session") == Some(from.as_str()))
            .collect();
        let mut work = String::new();
        for d in &linked {
            work.push_str(&format!(
                "- {} [{}] {}\n",
                d.id(),
                d.get_str("status").unwrap_or("?"),
                d.get_str("title").unwrap_or("")
            ));
            if let Some(n) = d.get_str("note") {
                let n: String = n.chars().take(600).collect();
                work.push_str(&format!("  메모: {n}\n"));
            }
        }
        let mut decisions = String::new();
        if let Some(p) = linked_product(&self.cfg, &self.cwd)
            && let Ok(v) = xita_domain::records::list(&ws, "decision", Some(p.id()))
        {
            let empty = Vec::new();
            for d in v["items"]
                .as_array()
                .unwrap_or(&empty)
                .iter()
                .filter(|d| d["status"].as_str() == Some("active"))
                .take(10)
            {
                let body: String = d["decision"].as_str().unwrap_or("").chars().take(300).collect();
                decisions.push_str(&format!("- {}: {body}\n", d["name"].as_str().unwrap_or("")));
            }
        }
        let git = std::process::Command::new("git")
            .arg("-C")
            .arg(&self.cwd)
            .args(["status", "--porcelain=v1", "-b"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).chars().take(2_000).collect::<String>())
            .unwrap_or_default();
        let old_dir = self.session.dir().to_path_buf();
        // 원 세션을 다시 열 때 모델이 handoff 사실을 알게 한다 (로그에 남는 사용자 메시지)
        self.session.append(Event::User {
            text: "[xita note] 이 세션은 컨텍스트 한도로 새 세션으로 이어졌습니다 (handoff.json 링크).".to_string(),
            images: vec![],
        })?;
        (self.session, self.cwd) = Self::load_session(&self.cfg, &self.home, &mut self.kit, None, self.cwd.clone())?;
        self.reset_session_state()?;
        let to = self.session.id.clone();
        let mut text = format!(
            "[세션 handoff — {from} 에서 이어옴]\n컨텍스트 한도로 새 세션에서 이어간다. 아래는 이전 대화 요약과 현재 상태다.\n\n## 이전 대화 요약\n{digest}\n"
        );
        if !work.is_empty() {
            text.push_str(&format!("\n## 진행 중 work item\n{work}"));
        }
        if !decisions.is_empty() {
            text.push_str(&format!("\n## 활성 결정\n{decisions}"));
        }
        if !git.is_empty() {
            text.push_str(&format!("\n## git 상태\n{git}"));
        }
        if had_images {
            text.push_str("\n(첨부 이미지는 원 세션 기록에 있다)\n");
        }
        text.push_str(&format!("\n이어할 요청: {input}"));
        self.session.append(Event::User { text, images: vec![] })?;
        let ts_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let link = serde_json::json!({"from": from, "to": to, "reason": "context_overflow", "ts_ms": ts_ms});
        let _ = std::fs::write(old_dir.join("handoff.json"), link.to_string());
        let _ = std::fs::write(self.session.dir().join("handoff.json"), link.to_string());
        for d in &linked {
            let _ = xita_domain::work::edit_change(
                &ws,
                d.id(),
                xita_domain::work::ChangeEdit {
                    title: None,
                    priority: None,
                    note: None,
                    milestone: None,
                    last_note: None,
                    base_commit: None,
                    agent_session: Some(&to),
                    run_attention: None,
                },
            );
        }
        emit(xita_loop::AgentEvent::SessionHandoff { from: from.clone(), to: to.clone() });
        self.kit
            .fire(
                "session_start",
                self.session.dir(),
                &self.cwd,
                serde_json::json!({"source": "handoff"}),
                &self.approvals.client_env(),
            )
            .await;
        self.started = true;
        Ok((from, to))
    }

    /*
     * 변경 전 정책: 재시도(`[retry]`)까지 실패한 턴은 그대로 오류로 끝났다. 다른 모델로 넘기는 일은 없었다.
     * 변경 후 정책: `[fallback] chain` 이 있으면 일시적 오류(요청 한도·서버·시간 초과·연결·빈 응답)와 인증 오류로 끝난 턴을
     *   chain 의 다음 모델로 이어서 돌린다(새 사용자 메시지 없이, 같은 세션 기록에서). 지금 모델·키가 없는 provider·고를 수 없는
     *   항목은 건너뛰고, 넘긴 모델도 같은 이유로 실패하면 다음 항목으로 간다. 턴이 끝나면 원래 모델로 되돌린다(다음 턴은 원래 모델부터).
     *   넘길 때마다 화면에 `request/fallback` 을 보내고, 세션 로그에는 새 요청 헤더로 모델이 바뀐 것이 남는다.
     * 변경 이유: 쿼터 소진·서버 장애 때 대화가 오류로 끝났다 (도메인맵 결정 D4: 커널 루프가 아니라 하네스에서 턴 단위로, 소유자 결정).
     *   같은 요청 재시도(원칙 6)와 추론 출처 규칙(원칙 11)은 그대로다: 넘긴 모델은 자기 요청을 새로 만들고 이전 추론은 보내지 않는다.
     * 영향 범위: chain 을 적은 설정의 Runner 턴(xita cli·데몬·xita 데스크탑). 기본값(빈 chain)은 전과 같다. 서브에이전트·포트폴리오 조언·
     *   압축 요청은 Runner 턴이 아니라 넘기지 않는다. 사용자가 멈춘 턴은 넘기지 않는다.
     */
    async fn fall_back(
        &mut self,
        first: xita_llm::LlmFailure,
        emit: Emit<'_>,
        cancel: &Cancel,
        compacted: &mut Option<compact::Report>,
    ) -> Result<xita_loop::TurnResult, LoopError> {
        let primary = self.sel.clone();
        let mut failure = first;
        let mut from = format!("{}/{}", primary.provider, primary.model);
        let mut targets = settings::fallback_chain(&self.cfg, &self.home);
        /* 막힌 provider 는 건너뛴다 (새, 2026-12-05)
         * 변경 전 정책: 폴백 카드 선택지(최근 모델·체인)와 대체 순서에 실패한 provider 의 다른 모델도 들어 있었다. 키·쿼터처럼
         *   provider 단위로 막힌 경우 그 모델을 고르면 똑같이 실패해 카드 답이 아무 효과 없는 것처럼 보였다.
         * 변경 후 정책: Auth(키 없음·틀림, 쿼터 소진, z.ai 1113)로 실패한 provider 는 이번 턴의 카드 선택지와 대체 순서에서 뺀다.
         *   대체 도중 다른 provider 가 같은 이유로 막혀도 그 provider 를 이후 건너뛴다. 일시적 오류(요청 한도·서버)는 그대로 다른 모델을 시도한다.
         * 변경 이유: 사용자 2026-12-05 — Alibaba 월간 쿼터 소진 때 폴백 카드에서 답해도 같은 쿼터 오류로 끝남.
         * 영향 범위: 폴백 턴의 선택지·대체 순서만. 사용자 선택·체인 설정은 그대로. */
        let mut dead: Vec<String> = Vec::new();
        if failure.code == FailureCode::Auth {
            dead.push(primary.provider.clone());
        }
        /*
         * 변경 전 정책: 쿼터·일시적 오류로 막히면 설정된 체인의 다음 모델로 소리 없이 넘어갔다. 어떤 모델로 가는지 소유자가 몰랐다.
         * 변경 후 정책: 지켜보는 화면이 있으면(attended) 폴백 전에 모델 선택 카드를 띄워 고르게 한다. 최근 사용 모델을 제안하고(없으면 체인,
         *   최대 2개), (자동 최적 판단 없음), 직접 입력으로 아무 모델이나 지정할 수 있다. '재시도'는 막힌 모델로 한 번 더 새로 시도하고,
         *   닫거나 '중단'을 고르면 이 턴은 원래 오류로 끝난다.
         *   무인 실행(hands-off)·attended 아님이면 전처럼 체인 자동 폴백. 고른 모델을 체인 맨 앞에 두고 나머지는 그대로 돌린다.
         * 변경 이유: 쿼터 소진 때 임의 모델로 라우팅되는 걸 소유자가 원치 않음 — 제안 리스트에서 직접 고르게 (소유자 2026-12-04).
         *   선택지 3→2개와 '재시도' 추가는 소유자 요청 2026-12-07.
         * 영향 범위: attended Runner 턴의 폴백. 카드·답은 ask_user 와 같은 경로(questions)를 재사용. 무인·서브에이전트는 무영향.
         */
        if self.approvals.attended() && !self.approvals.hands_off() {
            // 제안 목록: 최근 사용 모델 기준(없으면 체인). 지금 모델 제외, 설정된 provider 만, 최대 2개.
            let pick = |src: &[(String, String)]| -> Vec<(String, String)> {
                src.iter()
                    .filter(|(p, m)| !(p == &primary.provider && m == &primary.model))
                    .filter(|(p, _)| !dead.contains(p))
                    .filter(|(p, _)| provider_section(&self.cfg, p).is_ok())
                    .take(2)
                    .cloned()
                    .collect()
            };
            let recent = settings::recent_used_models(&self.home);
            let mut opts = pick(&recent);
            if opts.is_empty() {
                opts = pick(&targets);
            }
            if !opts.is_empty() {
                match self.ask_fallback_model(&failure, &opts, emit, cancel).await {
                    FallbackPick::Model(p, m) => {
                        let chosen = (p, m);
                        targets.retain(|t| t != &chosen);
                        targets.insert(0, chosen);
                    }
                    FallbackPick::Retry => {
                        // 막힌 모델로 한 번 더 — 새 요청이라 일시적 오류는 다시 풀릴 수 있다. 실패하면 이 턴은 그대로 끝낸다.
                        self.agent.steer = Some(self.steer.clone());
                        return self.agent.run_turn(&mut self.session, None, emit, cancel).await;
                    }
                    FallbackPick::Stop => return Err(LoopError::Llm(failure)),
                }
            }
        }
        let mut result = Err(LoopError::Llm(failure.clone()));
        for (p, m) in targets {
            if cancel.is_cancelled() {
                break;
            }
            if (p == primary.provider && m == primary.model) || dead.contains(&p) {
                continue;
            }
            let Ok(section) = provider_section(&self.cfg, &p) else { continue };
            if missing_key(section).is_some() {
                continue;
            }
            let sel = match select(&self.cfg, Some(&p), Some(&m), None) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("xita fallback: {p}/{m} skipped: {e}");
                    continue;
                }
            };
            /*
             * 변경 전 정책: 폴백 전환이 switch() 라 세션 selection.toml 에 폴백 모델이 저장됐다. 폴백 후 원래 모델로 돌리기 전에
             *   턴이 끊기면 사용자 선택이 폴백 모델로 굳었다(qwen4-max 세션이 opus 로 바뀜).
             * 변경 후 정책: 폴백은 임시 전환이라 저장하지 않는다(apply_selection persist=false). 사용자 선택은 그대로 둔다.
             * 변경 이유: 폴백이 사용자 모델 선택을 덮어씀 (소유자 세션이 opus 로 바뀐 것 발견, 2026-12-04).
             * 영향 범위: 폴백 전환·복원만. /models·픽커 등 명시적 선택의 저장은 그대로.
             */
            if let Err(e) = self.apply_selection(sel, false) {
                eprintln!("xita fallback: {p}/{m} skipped: {e}");
                continue;
            }
            self.agent.steer = Some(self.steer.clone());
            let to = format!("{p}/{m}");
            emit(xita_loop::AgentEvent::Fallback { from: from.clone(), to: to.clone(), reason: failure.to_string() });
            result = self.agent.run_turn(&mut self.session, None, emit, cancel).await;
            if let Err(LoopError::Llm(ref f)) = result
                && f.code == FailureCode::ContextOverflow
                && !cancel.is_cancelled()
            {
                let f = f.clone();
                if let Some(report) = self.compact_for_overflow(&f, emit).await {
                    *compacted = Some(report);
                    self.agent.steer = Some(self.steer.clone());
                    result = self.agent.run_turn(&mut self.session, None, emit, cancel).await;
                }
            }
            match &result {
                // 압축 뒤에도 넘치거나 다른 폴백 대상 오류면 그다음 모델로
                Err(LoopError::Llm(f)) if can_fall_back(f) || f.code == FailureCode::ContextOverflow => {
                    if f.code == FailureCode::Auth {
                        dead.push(p.clone());
                    }
                    failure = f.clone();
                    from = to;
                }
                _ => break,
            }
        }
        // 다음 턴은 원래 모델부터 (되돌리기 실패는 지금 모델로 계속 쓴다). 폴백은 선택을 저장하지 않는다.
        if self.sel.provider != primary.provider || self.sel.model != primary.model {
            let _ = self.apply_selection(primary, false);
            self.agent.steer = Some(self.steer.clone());
        }
        result
    }

    /// 폴백 전 소유자에게 모델을 고르게 하는 카드. 다른 모델로 이어감 `FallbackPick::Model(provider, model)`,
    /// 막힌 모델 재시도 `FallbackPick::Retry`, 중단·닫기·취소 `FallbackPick::Stop`.
    /// ask_user 와 같은 questions 경로를 재사용한다 — 화면은 `tool/call` name=ask_user 를 질문 카드로 띄우고,
    /// 답은 `/answer` 로 들어온다. 자동 최적 판단 없이 최근 사용 모델(없으면 체인, 최대 2개)을 제안하고 직접 입력도 받는다.
    async fn ask_fallback_model(
        &self,
        failure: &xita_llm::LlmFailure,
        opts: &[(String, String)],
        emit: Emit<'_>,
        cancel: &Cancel,
    ) -> FallbackPick {
        use serde_json::json;
        use xita_loop::AgentEvent;
        let id = format!(
            "fallback-{}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
        );
        let mut options: Vec<Value> = opts
            .iter()
            .map(|(p, m)| json!({"label": format!("{p}/{m}"), "description": "이 모델로 이어갑니다"}))
            .collect();
        options
            .push(json!({"label": "재시도", "description": format!("{}(으)로 한 번 더 시도합니다", self.sel.model)}));
        options.push(json!({"label": "중단", "description": "폴백 없이 이 턴을 멈춥니다"}));
        let why: String = failure.to_string().chars().take(80).collect();
        let args = json!({
            "questions": [{
                "question": format!("{} 모델이 막혔습니다 ({why}). 어떤 모델로 이어갈까요? 목록에서 고르거나 `provider/model` 로 직접 입력하세요. 재시도는 같은 모델로 한 번 더, 닫으면 이 턴을 멈춥니다.", self.sel.model),
                "header": "모델 폴백",
                "options": options
            }]
        });
        emit(AgentEvent::ToolCall(xita_llm::ToolCall {
            id: id.clone(),
            name: crate::questions::TOOL.into(),
            arguments: args.to_string(),
        }));
        let (rx, _waiting) = self.approvals.questions.open(&id);
        let reply = tokio::select! {
            r = rx => r.ok(),
            _ = cancel.cancelled() => None,
        };
        emit(AgentEvent::ToolResult {
            call_id: id,
            name: crate::questions::TOOL.into(),
            outcome: xita_session::Outcome::Ok,
            content: "폴백 모델 선택".into(),
        });
        let reply = match reply {
            Some(r) => r,
            // 취소(멈춤)는 중단과 같다
            None => return FallbackPick::Stop,
        };
        match reply {
            crate::questions::Reply::Answers(ans) => {
                let a = ans.first().cloned().unwrap_or_default();
                // 직접 입력이 우선 — `provider/model` 형식만 받는다 (형식이 틀리면 중단)
                if let Some(t) = a.text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                    return match t.split_once('/') {
                        Some((p, m)) => FallbackPick::Model(p.trim().to_string(), m.trim().to_string()),
                        None => FallbackPick::Stop,
                    };
                }
                for label in &a.selected {
                    if label == "중단" {
                        return FallbackPick::Stop;
                    }
                    if label == "재시도" {
                        return FallbackPick::Retry;
                    }
                    if let Some((p, m)) = label.split_once('/') {
                        return FallbackPick::Model(p.to_string(), m.to_string());
                    }
                }
                FallbackPick::Stop
            }
            crate::questions::Reply::Dismissed => FallbackPick::Stop,
        }
    }

    /// 한 턴. 컨텍스트 초과로 실패하면 한 번 압축하고 이어서 돈다. 끝난 뒤 임계값을 넘었으면 자동 압축.
    /// `images` = 화면이 붙인 그림 (클립보드 등). 입력의 `@경로` 는 여기서 파일·폴더·그림으로 붙인다.
    /// `emit` = 화면 이벤트 싱크. 소유한 클로저라 서브에이전트 진행도 같은 싱크로 흘린다.
    pub async fn turn(
        &mut self,
        input: &str,
        images: Vec<xita_llm::Image>,
        emit: xita_loop::SharedEmit,
        cancel: &Cancel,
    ) -> Result<TurnOutcome, Error> {
        self.start_mcp().await?;
        // 턴 단일 writer 잠금(프로세스 간 flock, turn-cli-worker 작업 2). 턴 동안 잡고 끝내면 놓는다.
        let _turn_lock = self.session.lock()?;
        // 사용자가 적은 경로는 이 세션에서 연다 (fs_tools::mentioned_paths)
        self.bench.grant(fs_tools::mentioned_paths(input));
        // 이번 턴의 사용자 말 (배포 직접 지시 확인)
        *self.bench.owner_said.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = input.to_string();
        let mut images = images.into_iter().map(attach::normalize).collect::<Result<Vec<_>, _>>()?;
        let (expanded, mentioned, _) = attach::expand_mentions(input, &self.cwd);
        images.extend(mentioned);
        let input = expanded.as_str();
        // 대화 밖에서 바뀐 일(/rewind 등)은 이번 메시지 앞에 붙여 모델이 알게 한다 (보낸 그대로 로그에 남는다)
        let mut notes = self.bench.take_notes();
        notes.extend(self.bench.jobs.finished_notes());
        if self.approvals.mode() == permissions::Mode::Plan {
            notes.push(
                "Plan mode is on: read and search as needed, but don't change files or run commands. Reply with a concrete plan (steps, files, checks); the owner will switch modes to execute it."
                    .into(),
            );
        }
        let with_notes;
        let input = if notes.is_empty() {
            input
        } else {
            with_notes = format!("[xita note]\n{}\n[/xita note]\n\n{input}", notes.join("\n\n"));
            with_notes.as_str()
        };
        let dir = self.session.dir().to_path_buf();
        // 이 턴을 보낸 터미널 (데몬 경유 xita cli 면 그 터미널의 식별 변수, kit.rs 주석). 모든 훅 환경에 넣는다
        let terminal = self.approvals.client_env();
        if !self.started {
            self.started = true;
            self.kit.fire("session_start", &dir, &self.cwd, serde_json::json!({"source": "startup"}), &terminal).await;
        }
        self.kit.fire("prompt", &dir, &self.cwd, serde_json::json!({"prompt": input}), &terminal).await;
        // 이 턴에 고친 파일의 처음 모습은 이 턴 번호로 남는다 (/rewind)
        self.bench.checkpoints.set_turn(self.session.turns() + 1);
        // 지문+영수증 완료 게이트의 턴 시작 지문을 기록한다 ([verification] 이 꺼져 있으면 무동작)
        verify::begin_turn_state(&self.bench.verify_state, &self.cfg.verification, &self.cwd);
        /*
         * 변경 전 정책: 훅 알림은 turn_end 뿐이라 도구 승인을 기다리는 동안 사람에게 알릴 방법이 없었다.
         * 변경 후 정책: 승인 요청이 나오면 `notification` 훅(permission_prompt)을, 턴이 끝나면(idle_prompt) 보낸다.
         *   Claude Code 의 Notification 훅과 같은 payload(`message`, `notification_type`)라 그 알림 스크립트를 그대로 쓴다.
         * 변경 이유: 자리를 비운 사이 승인 대기·완료를 소리·푸시로 알게 (사용자 요청).
         * 영향 범위: `notification` 훅을 등록한 하네스만. 훅은 뒤에서 돌아 턴을 기다리게 하지 않는다.
         */
        /* 승인 범위 싣기 (새, 2026-11-14)
         * 변경 전 정책: 승인 요청 이벤트는 도구 이름·요약뿐이었다.
         * 변경 후 정책: 루프가 비워 보낸 `scope` 를 여기서 채운다 — 그 요청의 허용 열쇠를 사람이 읽는 글자로 (permissions::scope_label).
         * 변경 이유: 화면이 2·3번 선택지가 덮는 범위를 보이게 (소유자 2026-11-14).
         * 영향 범위: 이 Runner 턴의 `approval/request` 이벤트 (xita cli Local·데몬 경유 화면 모두). */
        let notify = {
            let (kit, dir, cwd, approvals) = (self.kit.clone(), dir.clone(), self.cwd.clone(), self.approvals.clone());
            let screen = emit.clone();
            move |mut e: xita_loop::AgentEvent| {
                if let xita_loop::AgentEvent::ApprovalRequest { id, scope, .. } = &mut e
                    && scope.is_none()
                {
                    *scope = approvals.scope(id);
                }
                if let xita_loop::AgentEvent::ApprovalRequest { name, summary, .. } = &e {
                    let (kit, dir, cwd, terminal) = (kit.clone(), dir.clone(), cwd.clone(), approvals.client_env());
                    let payload = serde_json::json!({
                        "notification_type": "permission_prompt",
                        "message": format!("xita needs your permission to use {name}"),
                        "tool": name,
                        "summary": summary,
                    });
                    tokio::spawn(async move { kit.fire("notification", &dir, &cwd, payload, &terminal).await });
                }
                screen(e);
            }
        };
        // 이 턴 동안 서브에이전트 진행이 같은 화면 싱크로 흐른다 (턴이 끝나면 비운다)
        let screen_sink = emit.clone();
        self.sub_progress.set(screen_sink);
        let _sink = subagent::SinkGuard::new(self.sub_progress.clone());
        let emit: Emit<'_> = &notify;
        let mut compacted = None;
        let mut handoff = None;
        let had_images = !images.is_empty();
        self.agent.steer = Some(self.steer.clone());
        /* 넘침 복구 1단계 (변경, 2026-11-20): 거절 시점 크기를 실효 창으로 학습하고, 압축 실패도 오류로 끝내지 않는다
         * (압축이 못 줄이면 아래 handoff 가 받는다). 전에는 compact_now 오류가 턴을 즉시 끝냈다. */
        let result = match self.agent.run_turn_with(&mut self.session, Some(input), images, emit, cancel).await {
            Err(LoopError::Llm(f)) if f.code == FailureCode::ContextOverflow => {
                compacted = self.compact_for_overflow(&f, emit).await;
                match compacted {
                    Some(_) => self.agent.run_turn(&mut self.session, None, emit, cancel).await,
                    None => Err(LoopError::Llm(f)),
                }
            }
            other => other,
        };
        let result = match result {
            Err(LoopError::Llm(f))
                if can_fall_back(&f) && !settings::fallback_chain(&self.cfg, &self.home).is_empty() =>
            {
                self.fall_back(f, emit, cancel, &mut compacted).await
            }
            other => other,
        };
        /* 넘침 복구 2단계 — 자동 handoff (새, 2026-11-20)
         * 변경 전 정책: 압축 뒤 재시도도 넘치면 턴이 ContextOverflow 오류로 끝났다. 막힌 세션은 /new 로만 탈출 가능.
         * 변경 후 정책: 새 세션에 handoff 요약(대화 다이제스트·work item·활성 결정·git 상태)을 첫 메시지로 넣고 이어간다.
         * 변경 이유: 브리프 ③④ — 압축으로도 안 되면 새 세션으로 자동 이어가기 (소유자 요청 2026-11-20).
         * 영향 범위: 압축·재시도 뒤에도 넘칠 때만. 양쪽 세션 폴더에 handoff.json 링크, 할 일 agent_session 갱신. */
        let result = match result {
            Err(LoopError::Llm(f)) if f.code == FailureCode::ContextOverflow => {
                let (from, to) = self.handoff(input, had_images, emit).await?;
                handoff = Some((from, to));
                self.agent.steer = Some(self.steer.clone());
                self.agent.run_turn(&mut self.session, None, emit, cancel).await
            }
            other => other,
        };
        // 턴이 끝난 뒤 들어온 steer 는 버린다 (화면이 반영 안 된 말을 다음 턴으로 다시 보낸다)
        self.steer.take();
        /* overflow 진단 정보 (새, 2026-11-20): provider 는 한도 숫자를 안 준다("Prompt is too long" 18자).
         * 에러에 xita 추정 총량과 적용 분모를 같이 남긴다 (핸드오프 §4-6). 복구는 앞에서 이미 시도했다. */
        let result = match result {
            Err(LoopError::Llm(f)) if f.code == FailureCode::ContextOverflow => {
                let ctx = self.context();
                return Err(format!(
                    "{f} (xita 추정 총량 ~{} 토큰 / 적용 창 {})",
                    compact::current_size(&self.session),
                    ctx.window
                )
                .into());
            }
            other => other?,
        };
        if self.cfg.context.auto_compact && compacted.is_none() {
            let ctx = self.context();
            if !ctx.estimated && ctx.used >= ctx.threshold {
                compacted = self.compact_now(false).await?;
            } else if compact::cli_trimmed(&self.session) {
                // 라이브 트리밍 영속화 (핸드오프 §4-3): CLI 가 컨텍스트를 줄였는데 로그가 그대로면
                // resume 가 거대해진다 — 압축으로 로그를 CLI 상태에 맞춘다 (Compaction 기록).
                compacted = self.compact_now(false).await.ok().flatten();
            }
        }
        self.kit
            .fire(
                "turn_end",
                self.session.dir(),
                &self.cwd,
                serde_json::json!({
                    "session": self.session.id,
                    "reason": format!("{:?}", result.reason),
                    "text": result.text.chars().take(2000).collect::<String>(),
                    "usage": result.usage,
                    "provider": self.sel.provider,
                    "model": self.sel.model,
                }),
                &terminal,
            )
            .await;
        self.kit
            .fire(
                "notification",
                self.session.dir(),
                &self.cwd,
                serde_json::json!({
                    "notification_type": "idle_prompt",
                    "message": "xita finished and is waiting for your input",
                    "reason": format!("{:?}", result.reason),
                }),
                &terminal,
            )
            .await;
        Ok(TurnOutcome { result, compacted, handoff })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        let home = config::test_home("h");
        config::load(&config::Layers { home, profile: None, patches: vec![] }).unwrap()
    }

    #[test]
    fn memory_folder_opens_by_default_but_the_rest_of_home_does_not() {
        let home = config::test_home("tool-roots");
        let mut c = cfg();
        c.tools.roots = vec![PathBuf::from("~/docs")];
        let extra = tool_roots(&c, &home);
        assert!(extra.contains(&memory::Store::folder(&home)), "기억 폴더는 기본으로 열린다: {extra:?}");
        assert!(extra.contains(&std::env::temp_dir()), "임시 폴더는 그대로");
        assert!(extra.iter().any(|p| p.ends_with("docs")), "설정에 적은 roots 도 그대로: {extra:?}");
        // 다른 프로젝트의 기억 (memory_write 는 지금 프로젝트·전역만 쓰므로 파일 도구로 고쳐야 한다)
        let note = memory::Store::folder(&home).join("projects/other-app/a.md");
        std::fs::create_dir_all(note.parent().unwrap()).unwrap();
        std::fs::write(&note, "기억\n").unwrap();
        // 임시 폴더 허용과 섞이지 않게 기억 폴더만 주고 판정한다 (픽스처 home 이 임시 폴더 아래라서)
        let r = fs_tools::Roots::new(PathBuf::from("/nonexistent-xita-cwd"), &[memory::Store::folder(&home)]);
        assert!(r.resolve(&note.display().to_string()).is_ok(), "기억을 고칠 수 있다: {}", note.display());
        for f in ["config.toml", "auth.toml", "daemon.token"] {
            assert!(r.resolve(&home.join(f).display().to_string()).is_err(), "{f} 은 기억 폴더 밖이라 그대로 막힌다");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn effort_priority_explicit_then_provider_then_global() {
        let mut c = cfg();
        assert_eq!(select(&c, Some("lite"), None, None).unwrap().effort, Some(Effort::Medium), "기본값 medium");
        c.providers[1].effort = Some("none".into());
        assert_eq!(select(&c, Some("ollama"), None, None).unwrap().effort, Some(Effort::Off), "provider 기본");
        assert_eq!(select(&c, Some("ollama"), None, Some(Effort::Ultra)).unwrap().effort, Some(Effort::Ultra));
        assert!(select(&c, Some("alibaba"), Some("glm-5.3"), Some(Effort::Off)).is_ok(), "지원 여부는 요청 때 판단");
        c.last_effort = Some("high".into());
        assert_eq!(
            select(&c, Some("ollama"), None, None).unwrap().effort,
            Some(Effort::High),
            "마지막에 쓴 값이 provider 기본보다 먼저"
        );
        assert_eq!(
            select(&c, Some("ollama"), None, Some(Effort::Low)).unwrap().effort,
            Some(Effort::Low),
            "명시값이 먼저"
        );
    }

    #[test]
    fn model_arg_takes_provider_slash_model() {
        let c = cfg();
        let sel = select(&c, None, Some("alibaba/glm-5.3"), None).unwrap();
        assert_eq!((sel.provider.as_str(), sel.model.as_str()), ("alibaba", "glm-5.3"), "provider 를 붙여 준 모델");
        // 등록되지 않은 접두어는 모델 이름 그대로 (ollama 의 슬래시 든 id)
        let sel = select(&c, Some("ollama"), Some("hf.co/user/qwen3"), None).unwrap();
        assert_eq!((sel.provider.as_str(), sel.model.as_str()), ("ollama", "hf.co/user/qwen3"));
        // -p 를 함께 주면 나누지 않는다
        let sel = select(&c, Some("ollama"), Some("alibaba/glm-5.3"), None).unwrap();
        assert_eq!(sel.model, "alibaba/glm-5.3", "provider 를 따로 줬으면 모델 이름만 본다");
        // 지금 provider 목록에 이름 전체가 있으면 슬래시가 들어 있어도 그대로
        let mut c = cfg();
        c.default_provider = "ollama".into();
        c.providers[1].models.push("alibaba/glm-5.3".into());
        let sel = select(&c, None, Some("alibaba/glm-5.3"), None).unwrap();
        assert_eq!((sel.provider.as_str(), sel.model.as_str()), ("ollama", "alibaba/glm-5.3"));
    }

    #[test]
    fn new_session_starts_with_last_model_and_effort() {
        let home = std::env::temp_dir().join(format!("xita-last-effort-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let mut c = cfg();
        settings::update(&home, |s| {
            s.provider = Some("ollama".into());
            s.model = Some("m1".into());
            s.effort = Some("xhigh".into());
        })
        .unwrap();
        settings::apply(&mut c, &home);
        let sel = select(&c, None, None, None).unwrap();
        assert_eq!((sel.provider.as_str(), sel.model.as_str(), sel.effort), ("ollama", "m1", Some(Effort::Xhigh)));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn builds_each_api() {
        let mut c = cfg();
        for (i, api) in config::APIS.iter().enumerate() {
            c.providers[1].api = api.to_string();
            let p = build_provider(&c.providers[1], std::path::Path::new("/tmp")).unwrap();
            assert_eq!(p.api(), config::APIS[i]);
        }
    }

    #[test]
    fn no_model_until_one_is_picked() {
        let sel = select(&cfg(), None, None, None).unwrap();
        assert_eq!((sel.provider.as_str(), sel.model.as_str()), ("", ""));

        let home = config::test_home("pick");
        settings::update(&home, |s| {
            s.provider = Some("ollama".into());
            s.model = Some("qwen3".into());
        })
        .unwrap();
        let c = config::load(&config::Layers { home, profile: None, patches: vec![] }).unwrap();
        let sel = select(&c, None, None, None).unwrap();
        assert_eq!((sel.provider.as_str(), sel.model.as_str()), ("ollama", "qwen3"), "고른 모델이 새 세션 기본");
    }

    #[tokio::test]
    async fn no_model_fails_on_request() {
        let err = no_model().complete(&xita_llm::Request::new("", vec![]), &|_| {}).await.expect_err("no model");
        assert_eq!(err.code, FailureCode::Auth);
        assert!(err.message.contains("/models"));
    }

    #[tokio::test]
    async fn missing_key_opens_and_fails_on_request() {
        let mut c = cfg();
        c.providers[1].api_key_env = Some("XITA_TEST_NEVER_SET_KEY".into());
        let section = &c.providers[1];
        assert_eq!(missing_key(section), Some("XITA_TEST_NEVER_SET_KEY"));
        let p = unconnected(section, "XITA_TEST_NEVER_SET_KEY");
        assert_eq!(p.api(), section.api.as_str());
        let req = xita_llm::Request::new("m", vec![]);
        let err = p.complete(&req, &|_| {}).await.expect_err("no key");
        assert_eq!(err.code, FailureCode::Auth);
        assert!(err.message.contains("/models"));
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    #[test]
    fn resumed_session_gets_back_its_model_and_effort() {
        let home = config::test_home("resume-sel");
        let cwd = home.clone();
        let load = || config::load(&config::Layers { home: home.clone(), profile: None, patches: vec![] }).unwrap();
        let first = select(&load(), Some("lite"), None, None).unwrap();
        let mut r = Runner::open(load(), home.clone(), first.clone(), None, cwd.clone()).unwrap();
        r.session.ensure_header("ollama", "qwen3", &[], &serde_json::json!({"effort": "high"})).unwrap();
        let id = r.session.id.clone();

        let mut r = Runner::open(load(), home.clone(), first.clone(), Some(&id), cwd.clone()).unwrap();
        r.restore_selection(None, None, None).unwrap();
        assert_eq!(
            (r.sel.provider.as_str(), r.sel.model.as_str(), r.sel.effort),
            ("ollama", "qwen3", Some(Effort::High))
        );

        // 빈 provider/model(데몬 재시작 후 기본 sel)도 세션 헤더에서 복원해야 한다 — 기본 모델로 바뀌면 안 됨.
        let empty = Selection { provider: String::new(), model: String::new(), effort: None };
        let mut r = Runner::open(load(), home.clone(), empty, Some(&id), cwd.clone()).unwrap();
        r.restore_selection(Some(""), Some(""), None).unwrap();
        assert_eq!(
            (r.sel.provider.as_str(), r.sel.model.as_str(), r.sel.effort),
            ("ollama", "qwen3", Some(Effort::High)),
            "빈 provider는 세션 모델을 복원한다"
        );

        // 명시적으로 고른 모델(switch→저장)은 헤더가 달라도(폴백 등) 저장된 선택으로 복원돼야 한다. (독립 세션)
        {
            let home2 = config::test_home("resume-sel-persist");
            let load2 =
                || config::load(&config::Layers { home: home2.clone(), profile: None, patches: vec![] }).unwrap();
            let mut r = Runner::open(load2(), home2.clone(), first.clone(), None, home2.clone()).unwrap();
            r.session.ensure_header("ollama", "qwen3", &[], &serde_json::json!({"effort": "high"})).unwrap();
            r.switch(first.clone()).unwrap(); // lite 선택을 저장 (헤더는 ollama/qwen3 그대로)
            let id2 = r.session.id.clone();
            let empty2 = Selection { provider: String::new(), model: String::new(), effort: None };
            let mut r = Runner::open(load2(), home2.clone(), empty2, Some(&id2), home2.clone()).unwrap();
            r.restore_selection(None, None, None).unwrap();
            assert_eq!(
                (r.sel.provider.as_str(), r.sel.model.as_str()),
                (first.provider.as_str(), first.model.as_str()),
                "저장된 명시적 선택이 헤더보다 우선"
            );
        }

        let mut r = Runner::open(load(), home.clone(), first.clone(), Some(&id), cwd.clone()).unwrap();
        r.restore_selection(None, Some("llama3"), Some(Effort::Low)).unwrap();
        assert_eq!((r.sel.model.as_str(), r.sel.effort), ("llama3", Some(Effort::Low)), "직접 준 값이 먼저");

        let mut r = Runner::open(load(), home.clone(), first.clone(), Some(&id), cwd.clone()).unwrap();
        r.restore_selection(Some("lite"), None, None).unwrap();
        assert_eq!(
            (r.sel.provider.as_str(), r.sel.model.as_str()),
            ("lite", first.model.as_str()),
            "provider 를 바꾸면 기록 모델은 안 씀"
        );

        // 다른 세션에서 /resume 해도 돌아온다
        let mut r = Runner::open(load(), home.clone(), first.clone(), None, cwd.clone()).unwrap();
        r.resume(&id).unwrap();
        assert_eq!((r.sel.provider.as_str(), r.sel.model.as_str()), ("ollama", "qwen3"));
    }

    #[test]
    fn new_session_lists_memory_after_environment_and_keeps_it() {
        let home = config::test_home("mem-sys");
        let load = || config::load(&config::Layers { home: home.clone(), profile: None, patches: vec![] }).unwrap();
        let sel = select(&load(), Some("lite"), None, None).unwrap();
        let store = memory::Store::new(&home, &home);
        let e = memory::Entry { name: "use-pnpm".into(), kind: "project".into(), description: "pnpm, not npm".into() };
        store.write("project", &e, "body").unwrap();

        let r = Runner::open(load(), home.clone(), sel.clone(), None, home.clone()).unwrap();
        let sys = r.session.messages()[0].content.clone();
        let (env, mem) = (sys.find(ENV_HEADING).unwrap(), sys.find("# Memory").unwrap());
        assert!(env < mem && sys.contains("- use-pnpm (project) — pnpm, not npm"), "{sys}");

        // 세션 중에 바뀐 기억은 이어 열어도 이 세션의 system 을 바꾸지 않는다 (요청은 로그와 같다)
        let id = r.session.id.clone();
        store.delete("project", "use-pnpm").unwrap();
        let r = Runner::open(load(), home.clone(), sel.clone(), Some(&id), home.clone()).unwrap();
        assert_eq!(r.session.messages()[0].content, sys);
        let r = Runner::open(load(), home.clone(), sel, None, home.clone()).unwrap();
        assert!(!r.session.messages()[0].content.contains("# Memory"), "기억이 없으면 목록도 없다");
    }

    #[test]
    fn main_agent_can_ask_the_owner() {
        let home = config::test_home("ask-user");
        let load = || config::load(&config::Layers { home: home.clone(), profile: None, patches: vec![] }).unwrap();
        let sel = select(&load(), Some("lite"), None, None).unwrap();
        let r = Runner::open(load(), home.clone(), sel, None, home.clone()).unwrap();
        assert!(r.agent.tools.get(questions::TOOL).is_some(), "메인 에이전트에는 질문 도구가 있다");
        assert!(r.agent.tools.get("agent").is_some());
    }

    #[tokio::test]
    async fn failed_turn_falls_back_along_the_chain_and_returns_to_the_primary() {
        let home = config::test_home("fallback");
        let dead = |id: &str| {
            format!(
                "[[providers]]\nid = \"{id}\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"m\"]\ntimeout_secs = 5\n"
            )
        };
        let extra = format!(
            "{}{}[[providers]]\nid = \"keyed\"\nbase_url = \"http://127.0.0.1:9/v1\"\napi_key_env = \"XITA_TEST_FALLBACK_NO_KEY\"\nmodels = [\"m\"]\ntimeout_secs = 5\n\n[retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n\n[fallback]\nchain = [\"dead1/m\", \"keyed/m\", \"dead2/m\"]\n",
            dead("dead1"),
            dead("dead2")
        );
        let cfg_file = home.join("config.toml");
        let base = std::fs::read_to_string(&cfg_file).unwrap();
        std::fs::write(&cfg_file, format!("{base}{extra}")).unwrap();
        let load = || config::load(&config::Layers { home: home.clone(), profile: None, patches: vec![] }).unwrap();
        let sel = select(&load(), Some("dead1"), Some("m"), None).unwrap();
        let mut r = Runner::open(load(), home.clone(), sel, None, home.clone()).unwrap();
        let seen = std::sync::Mutex::new(Vec::new());
        let sink = Arc::new(seen);
        let emit: xita_loop::SharedEmit = {
            let sink = sink.clone();
            Arc::new(move |e: xita_loop::AgentEvent| {
                if let xita_loop::AgentEvent::Fallback { from, to, .. } = e {
                    sink.lock().unwrap().push(format!("{from}>{to}"));
                }
            })
        };
        let out = r.turn("hi", vec![], emit, &Cancel::default()).await;
        assert!(out.is_err(), "every model is down");
        // 지금 모델(dead1)과 키 없는 keyed 는 건너뛰고 dead2 로 넘긴다
        assert_eq!(*sink.lock().unwrap(), vec!["dead1/m>dead2/m".to_string()]);
        let headers: Vec<String> = r
            .session
            .records()
            .iter()
            .filter_map(|rec| match &rec.event {
                Event::Header { provider, .. } => Some(provider.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(headers, vec!["dead1", "dead2"], "the switch is in the log");
        assert_eq!(r.sel.provider, "dead1", "next turn starts with the primary model");
        let users = r.session.records().iter().filter(|rec| matches!(rec.event, Event::User { .. })).count();
        assert_eq!(users, 1, "the user message is not repeated");

        // 형식이 틀렸거나 없는 provider 는 설정 오류
        std::fs::write(&cfg_file, format!("{base}[fallback]\nchain = [\"nope/m\"]\n")).unwrap();
        assert!(config::load(&config::Layers { home: home.clone(), profile: None, patches: vec![] }).is_err());
        std::fs::write(&cfg_file, format!("{base}[fallback]\nchain = [\"lite\"]\n")).unwrap();
        assert!(config::load(&config::Layers { home: home.clone(), profile: None, patches: vec![] }).is_err());
    }

    #[tokio::test]
    async fn attended_fallback_asks_and_uses_the_chosen_model() {
        let home = config::test_home("fallback-ask");
        let dead = |id: &str| {
            format!(
                "[[providers]]\nid = \"{id}\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"m\"]\ntimeout_secs = 5\n"
            )
        };
        let extra = format!(
            "{}{}\n[retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n\n[fallback]\nchain = [\"dead2/m\"]\n",
            dead("dead1"),
            dead("dead2")
        );
        let cfg_file = home.join("config.toml");
        let base = std::fs::read_to_string(&cfg_file).unwrap();
        std::fs::write(&cfg_file, format!("{base}{extra}")).unwrap();
        let load = || config::load(&config::Layers { home: home.clone(), profile: None, patches: vec![] }).unwrap();
        let sel = select(&load(), Some("dead1"), Some("m"), None).unwrap();
        let mut r = Runner::open(load(), home.clone(), sel, None, home.clone()).unwrap();
        r.approvals.set_attended(true);
        let approvals = r.approvals.clone();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let emit: xita_loop::SharedEmit = {
            let seen = seen.clone();
            Arc::new(move |e: xita_loop::AgentEvent| match e {
                xita_loop::AgentEvent::Fallback { from, to, .. } => seen.lock().unwrap().push(format!("{from}>{to}")),
                xita_loop::AgentEvent::ToolCall(c) if c.name == crate::questions::TOOL => {
                    seen.lock().unwrap().push("ask".into())
                }
                _ => {}
            })
        };
        let handle = tokio::spawn(async move { r.turn("hi", vec![], emit, &Cancel::default()).await });
        let qid = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(id) = approvals.questions.waiting().first().cloned() {
                    return id;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("폴백 질문 카드가 뜬다");
        approvals.questions.answer(
            &qid,
            crate::questions::Reply::Answers(vec![crate::questions::Answer {
                selected: vec!["dead2/m".into()],
                text: None,
            }]),
        );
        let out = handle.await.unwrap();
        assert!(out.is_err(), "고른 dead2 도 다운이라 턴은 실패");
        let s = seen.lock().unwrap();
        assert!(s.iter().any(|x| x == "ask"), "모델 선택 카드가 뜬다");
        assert!(s.iter().any(|x| x == "dead1/m>dead2/m"), "고른 모델로 폴백한다");
    }

    #[tokio::test]
    async fn attended_fallback_stop_choice_ends_the_turn_without_fallback() {
        let home = config::test_home("fallback-ask-stop");
        let dead = |id: &str| {
            format!(
                "[[providers]]\nid = \"{id}\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"m\"]\ntimeout_secs = 5\n"
            )
        };
        let extra = format!(
            "{}{}\n[retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n\n[fallback]\nchain = [\"dead2/m\"]\n",
            dead("dead1"),
            dead("dead2")
        );
        let cfg_file = home.join("config.toml");
        let base = std::fs::read_to_string(&cfg_file).unwrap();
        std::fs::write(&cfg_file, format!("{base}{extra}")).unwrap();
        let load = || config::load(&config::Layers { home: home.clone(), profile: None, patches: vec![] }).unwrap();
        let sel = select(&load(), Some("dead1"), Some("m"), None).unwrap();
        let mut r = Runner::open(load(), home.clone(), sel, None, home.clone()).unwrap();
        r.approvals.set_attended(true);
        let approvals = r.approvals.clone();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let emit: xita_loop::SharedEmit = {
            let seen = seen.clone();
            Arc::new(move |e: xita_loop::AgentEvent| {
                if let xita_loop::AgentEvent::Fallback { from, to, .. } = e {
                    seen.lock().unwrap().push(format!("{from}>{to}"));
                }
            })
        };
        let handle = tokio::spawn(async move { r.turn("hi", vec![], emit, &Cancel::default()).await });
        let qid = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(id) = approvals.questions.waiting().first().cloned() {
                    return id;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("폴백 질문 카드가 뜬다");
        approvals.questions.answer(
            &qid,
            crate::questions::Reply::Answers(vec![crate::questions::Answer {
                selected: vec!["중단".into()],
                text: None,
            }]),
        );
        let out = handle.await.unwrap();
        assert!(out.is_err(), "중단이면 턴이 실패로 끝난다");
        assert!(seen.lock().unwrap().is_empty(), "중단했으므로 폴백이 없다");
    }

    #[tokio::test]
    async fn attended_fallback_retry_choice_retries_the_same_model() {
        let home = config::test_home("fallback-ask-retry");
        let dead = |id: &str| {
            format!(
                "[[providers]]\nid = \"{id}\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"m\"]\ntimeout_secs = 5\n"
            )
        };
        let extra = format!(
            "{}{}\n[retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n\n[fallback]\nchain = [\"dead2/m\"]\n",
            dead("dead1"),
            dead("dead2")
        );
        let cfg_file = home.join("config.toml");
        let base = std::fs::read_to_string(&cfg_file).unwrap();
        std::fs::write(&cfg_file, format!("{base}{extra}")).unwrap();
        let load = || config::load(&config::Layers { home: home.clone(), profile: None, patches: vec![] }).unwrap();
        let sel = select(&load(), Some("dead1"), Some("m"), None).unwrap();
        let mut r = Runner::open(load(), home.clone(), sel, None, home.clone()).unwrap();
        r.approvals.set_attended(true);
        let approvals = r.approvals.clone();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let emit: xita_loop::SharedEmit = {
            let seen = seen.clone();
            Arc::new(move |e: xita_loop::AgentEvent| {
                if let xita_loop::AgentEvent::Fallback { from, to, .. } = e {
                    seen.lock().unwrap().push(format!("{from}>{to}"));
                }
            })
        };
        let handle = tokio::spawn(async move {
            let out = r.turn("hi", vec![], emit, &Cancel::default()).await;
            // 재시도는 같은 모델이라 헤더가 하나다. 관측은 턴 시작 이벤트 수로 한다.
            let turns = r.session.records().iter().filter(|rec| matches!(rec.event, Event::TurnStart { .. })).count();
            (out, turns)
        });
        let qid = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(id) = approvals.questions.waiting().first().cloned() {
                    return id;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("폴백 질문 카드가 뜬다");
        approvals.questions.answer(
            &qid,
            crate::questions::Reply::Answers(vec![crate::questions::Answer {
                selected: vec!["재시도".into()],
                text: None,
            }]),
        );
        let (out, turns) = handle.await.unwrap();
        assert!(out.is_err(), "재시도한 dead1 도 다운이라 턴은 실패");
        assert!(seen.lock().unwrap().is_empty(), "재시도는 체인 전환이 아니라 새 요청");
        assert_eq!(turns, 2, "막힌 모델로 한 번 더 시도한다");
    }

    #[tokio::test]
    async fn fallback_does_not_overwrite_the_saved_model_selection() {
        let home = config::test_home("fallback-no-persist");
        let dead = |id: &str| {
            format!(
                "[[providers]]\nid = \"{id}\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"m\"]\ntimeout_secs = 5\n"
            )
        };
        let extra = format!(
            "{}{}\n[retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n\n[fallback]\nchain = [\"dead2/m\"]\n",
            dead("dead1"),
            dead("dead2")
        );
        let cfg_file = home.join("config.toml");
        let base = std::fs::read_to_string(&cfg_file).unwrap();
        std::fs::write(&cfg_file, format!("{base}{extra}")).unwrap();
        let load = || config::load(&config::Layers { home: home.clone(), profile: None, patches: vec![] }).unwrap();
        let sel = select(&load(), Some("dead1"), Some("m"), None).unwrap();
        let mut r = Runner::open(load(), home.clone(), sel.clone(), None, home.clone()).unwrap();
        r.switch(sel).unwrap(); // 명시적 선택 저장(dead1)
        let emit: xita_loop::SharedEmit = Arc::new(|_| {});
        let out = r.turn("hi", vec![], emit, &Cancel::default()).await;
        assert!(out.is_err(), "모두 다운이라 턴은 실패");
        let saved = std::fs::read_to_string(home.join("sessions").join(&r.session.id).join("selection.toml")).unwrap();
        assert!(saved.contains("dead1"), "선택은 dead1 그대로여야 한다: {saved}");
        assert!(!saved.contains("dead2"), "폴백 모델이 선택으로 저장되면 안 된다: {saved}");
    }

    #[tokio::test]
    async fn fallback_overflow_compacts_and_retries_the_same_fallback_model() {
        let home = config::test_home("fallback-overflow-compact");
        let (fb_url, server) = mock_provider_msg(
            Arc::new(|body, idx| idx == 0 && !body.contains("<conversation>")),
            "prompt is too long for agy -p: 1500000 bytes (limit 150000); usable conversation ≈ 14000 tokens",
        )
        .await;
        let extra = format!(
            "[[providers]]\nid = \"dead1\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"m\"]\ntimeout_secs = 5\n\n\
             [[providers]]\nid = \"fb\"\nbase_url = \"{fb_url}\"\nmodels = [\"m\"]\ntimeout_secs = 5\n\n\
             [[providers]]\nid = \"dead2\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"m\"]\ntimeout_secs = 5\n\n\
             [retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n\n\
             [fallback]\nchain = [\"fb/m\", \"dead2/m\"]\n"
        );
        let cfg_file = home.join("config.toml");
        let base = std::fs::read_to_string(&cfg_file).unwrap();
        std::fs::write(&cfg_file, format!("{base}{extra}")).unwrap();
        let load = || config::load(&config::Layers { home: home.clone(), profile: None, patches: vec![] }).unwrap();
        let sel = select(&load(), Some("dead1"), Some("m"), None).unwrap();
        let mut r = Runner::open(load(), home.clone(), sel, None, home.clone()).unwrap();
        for q in ["first", "second"] {
            r.session.append(Event::User { text: q.into(), images: vec![] }).unwrap();
            r.session
                .append(Event::Assistant {
                    text: "a".repeat(400),
                    tool_calls: vec![],
                    usage: xita_llm::Usage::default(),
                    reasoning: None,
                    effort: None,
                })
                .unwrap();
        }
        let fallbacks = Arc::new(std::sync::Mutex::new(Vec::new()));
        let notices = Arc::new(std::sync::Mutex::new(0usize));
        let emit: xita_loop::SharedEmit = {
            let fallbacks = fallbacks.clone();
            let notices = notices.clone();
            Arc::new(move |e: xita_loop::AgentEvent| match e {
                xita_loop::AgentEvent::Fallback { to, .. } => fallbacks.lock().unwrap().push(to),
                xita_loop::AgentEvent::Notice { .. } => *notices.lock().unwrap() += 1,
                _ => {}
            })
        };
        let out = r.turn("third", vec![], emit, &Cancel::default()).await.unwrap();
        server.abort();
        assert_eq!(out.result.text, "ok");
        assert!(out.compacted.is_some(), "폴백 중 넘침을 압축으로 복구해야 한다");
        assert!(r.session.records().iter().any(|rec| matches!(rec.event, Event::Compaction { .. })));
        assert_eq!(*fallbacks.lock().unwrap(), vec!["fb/m".to_string()], "압축 뒤 같은 폴백 모델에서 끝나야 한다");
        assert_eq!(*notices.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn fallback_command_sets_the_order_used_by_the_next_failure() {
        let home = config::test_home("fallback-cmd");
        let cfg_file = home.join("config.toml");
        let base = std::fs::read_to_string(&cfg_file).unwrap();
        let mut extra = String::new();
        for id in ["dead1", "dead2"] {
            extra.push_str(&format!(
                "[[providers]]\nid = \"{id}\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"m\"]\ntimeout_secs = 5\n"
            ));
        }
        std::fs::write(&cfg_file, format!("{base}{extra}[retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n")).unwrap();
        let load = || config::load(&config::Layers { home: home.clone(), profile: None, patches: vec![] }).unwrap();
        let sel = select(&load(), Some("dead1"), Some("m"), None).unwrap();
        let mut r = Runner::open(load(), home.clone(), sel, None, home.clone()).unwrap();
        let say = |c: commands::CommandResult| c.lines.join("\n");

        let shown = commands::run_command(&mut r, "/fallback").await;
        let text = shown.lines.join("\n");
        assert!(text.contains("꺼짐") || text.contains("off"), "{text}");
        let pick = shown.pick.expect("picker");
        assert!(pick.items.iter().any(|i| i.value == "add dead2/m"));
        assert!(say(commands::run_command(&mut r, "/fallback add nope/m").await).starts_with('!'));
        assert!(say(commands::run_command(&mut r, "/fallback add dead2").await).starts_with('!'));
        commands::run_command(&mut r, "/fallback add dead2/m").await;
        commands::run_command(&mut r, "/fallback add dead2/m").await;
        assert_eq!(settings::load(&home).fallback, Some(vec!["dead2/m".to_string()]), "no duplicates");

        let seen = std::sync::Mutex::new(Vec::new());
        let sink = Arc::new(seen);
        let emit: xita_loop::SharedEmit = {
            let sink = sink.clone();
            Arc::new(move |e: xita_loop::AgentEvent| {
                if let xita_loop::AgentEvent::Fallback { to, .. } = e {
                    sink.lock().unwrap().push(to);
                }
            })
        };
        let _ = r.turn("hi", vec![], emit.clone(), &Cancel::default()).await;
        assert_eq!(*sink.lock().unwrap(), vec!["dead2/m".to_string()], "the saved order is used without a restart");

        commands::run_command(&mut r, "/fallback clear").await;
        let _ = r.turn("again", vec![], emit, &Cancel::default()).await;
        assert_eq!(sink.lock().unwrap().len(), 1, "cleared: no fallback");
        assert_eq!(settings::load(&home).fallback, Some(vec![]));

        commands::run_command(&mut r, "/fallback set dead2/m dead1/m").await;
        commands::run_command(&mut r, "/fallback remove 2").await;
        assert_eq!(settings::load(&home).fallback, Some(vec!["dead2/m".to_string()]));
        commands::run_command(&mut r, "/fallback default").await;
        assert_eq!(settings::load(&home).fallback, None, "back to config.toml");
        let _ = std::fs::remove_dir_all(&home);
    }

    /* 넘침 복구 흐름 (새, 2026-11-20): Runner 가 감싸는 것과 같은 순서 — 넘침 → 강제 압축 → 입력 없이 이어서 돌기.
     * 압축이 예산화되며 이 흐름이 실제로 성공하는지 고정한다 (전에는 복구 테스트가 없었다). */
    #[tokio::test]
    async fn overflow_recovery_compacts_and_resumes_without_repeating_input() {
        struct OverflowFirst(std::sync::atomic::AtomicU32);
        impl xita_llm::Provider for OverflowFirst {
            fn id(&self) -> &str {
                "of"
            }
            fn api(&self) -> &'static str {
                "test"
            }
            fn complete<'a>(
                &'a self,
                req: &'a xita_llm::Request,
                _sink: xita_llm::StreamSink<'a>,
            ) -> xita_llm::BoxFuture<'a, Result<xita_llm::Completion, xita_llm::LlmFailure>> {
                let summary = req.messages.last().is_some_and(|m| m.content.contains("<conversation>"));
                let n = if summary { 0 } else { self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) };
                Box::pin(async move {
                    if summary {
                        return Ok(xita_llm::Completion { text: "- 요약".into(), ..Default::default() });
                    }
                    if n == 0 {
                        Err(xita_llm::LlmFailure::new(xita_llm::FailureCode::ContextOverflow, "prompt is too long"))
                    } else {
                        Ok(xita_llm::Completion { text: "resumed".into(), ..Default::default() })
                    }
                })
            }
        }
        let dir = config::test_home("ov-recover");
        let mut s = Session::create(&dir.join("s")).unwrap();
        s.append(Event::System { text: "sys".into() }).unwrap();
        for q in ["first", "second"] {
            s.append(Event::User { text: q.into(), images: vec![] }).unwrap();
            s.append(Event::Assistant {
                text: "a".into(),
                tool_calls: vec![],
                usage: xita_llm::Usage::default(),
                reasoning: None,
                effort: None,
            })
            .unwrap();
        }
        let provider: Arc<dyn xita_llm::Provider> = Arc::new(OverflowFirst(std::sync::atomic::AtomicU32::new(0)));
        let agent = xita_loop::Agent {
            provider: provider.clone(),
            tools: xita_tools::Registry::default(),
            hooks: vec![],
            config: xita_loop::LoopConfig::new("m"),
            approver: None,
            steer: None,
            context_guard: None,
        };
        let p = compact::Policy { window: 131_072, reserve_output: 8_192, retain_ratio: 0.0, threshold_ratio: 0.8 };
        let r = match agent.run_turn(&mut s, Some("third"), &|_| {}, &xita_loop::Cancel::default()).await {
            Err(xita_loop::LoopError::Llm(f)) if f.code == xita_llm::FailureCode::ContextOverflow => {
                assert!(compact::compact(provider.as_ref(), "m", &mut s, p).await.unwrap().is_some());
                agent.run_turn(&mut s, None, &|_| {}, &xita_loop::Cancel::default()).await.unwrap()
            }
            other => other.unwrap(),
        };
        assert_eq!(r.text, "resumed");
        assert!(s.records().iter().any(|rec| matches!(rec.event, Event::Compaction { .. })));
        let users = s.records().iter().filter(|rec| matches!(rec.event, Event::User { .. })).count();
        assert_eq!(users, 3, "사용자 메시지는 반복되지 않는다");
    }

    /* 목 HTTP provider (새, 2026-11-20): 실제 openai-chat 경로로 overflow·복구·handoff 를 검증한다.
     * reject(body, request_index) 가 true 면 400 "prompt is too long", 아니면 SSE 정상 응답. */
    type MockReject = Arc<dyn Fn(&str, usize) -> bool + Send + Sync>;
    async fn mock_provider(reject: MockReject) -> (String, tokio::task::JoinHandle<()>) {
        mock_provider_msg(reject, "prompt is too long: maximum context length exceeded").await
    }

    /// 거절 메시지에 예산 표시("usable conversation ≈ N")를 실어 보내는 버전 (agy 형식)
    async fn mock_provider_msg(reject: MockReject, message: &str) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let message = message.to_string();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let reject = reject.clone();
                let count = count.clone();
                let message = message.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 8192];
                    let header_end = loop {
                        let Ok(n) = sock.read(&mut tmp).await else { return };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p + 4;
                        }
                    };
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
                    let len = headers
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    while buf.len() < header_end + len {
                        let Ok(n) = sock.read(&mut tmp).await else { return };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let idx = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
                    let resp = if reject(&body, idx) {
                        let body = format!("{{\"error\":{{\"message\":\"{message}\"}}}}");
                        format!(
                            "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                            body.len()
                        )
                    } else {
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n\
                         data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n\
                         data: {\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\n\
                         data: [DONE]\n\n"
                            .to_string()
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}/v1"), handle)
    }

    fn mock_config(home: &Path, url: &str, window: u64) -> Config {
        let cfg_file = home.join("config.toml");
        let base = std::fs::read_to_string(&cfg_file).unwrap();
        let extra = format!(
            "\n[[providers]]\nid = \"mock\"\nbase_url = \"{url}\"\nmodels = [\"m\"]\ntimeout_secs = 60\ncontext_window = {window}\n\n[retry]\nattempts = 1\nbase_ms = 1\nmax_ms = 1\n"
        );
        std::fs::write(&cfg_file, format!("{base}{extra}")).unwrap();
        config::load(&config::Layers { home: home.to_path_buf(), profile: None, patches: vec![] }).unwrap()
    }

    /* 자동 handoff (새, 2026-11-20): 압축으로도 넘치면 새 세션으로 이어가고 링크·할 일 연결을 남긴다 */
    #[tokio::test]
    async fn overflow_beyond_compaction_hands_off_to_a_linked_new_session() {
        let home = config::test_home("handoff");
        let ws_root = home.join("ws");
        std::fs::create_dir_all(&ws_root).unwrap();
        // 이 테스트 프로세스에서 workspace_root 를 격리한다 (다른 테스트는 이 env 를 읽지 않는다)
        unsafe { std::env::set_var("XITA_WORKSPACE", &ws_root) };
        // 새 세션의 handoff 메시지가 들어간 요청만 받는다 (옛 대화·요약 요청은 전부 거절 → 압축 불가 → handoff)
        let (url, server) = mock_provider(Arc::new(|body: &str, _idx| !body.contains("세션 handoff"))).await;
        let cfg = mock_config(&home, &url, 131_072);
        let sel = select(&cfg, Some("mock"), Some("m"), None).unwrap();
        let mut r = Runner::open(cfg, home.clone(), sel, None, home.clone()).unwrap();
        for i in 0..6 {
            r.session.append(Event::User { text: format!("질문 {i} {}", "가".repeat(400)), images: vec![] }).unwrap();
            r.session
                .append(Event::Assistant {
                    text: format!("답 {i} {}", "나".repeat(400)),
                    tool_calls: vec![],
                    usage: xita_llm::Usage::default(),
                    reasoning: None,
                    effort: None,
                })
                .unwrap();
        }
        let from = r.session.id.clone();
        let ws = xita_domain::Workspace::open(&ws_root);
        let mut d = xita_domain::Doc::default();
        d.set("title", "handoff test item");
        d.set("status", "BUILD");
        d.set("agent_session", from.as_str());
        ws.upsert("change", "c-handoff", d).unwrap();
        let seen: Arc<std::sync::Mutex<Vec<xita_loop::AgentEvent>>> = Arc::new(std::sync::Mutex::new(vec![]));
        let sink = seen.clone();
        let emit: xita_loop::SharedEmit = Arc::new(move |e| {
            if matches!(e, xita_loop::AgentEvent::SessionHandoff { .. }) {
                sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(e);
            }
        });
        let out = r.turn("continue the work", vec![], emit, &Cancel::default()).await.unwrap();
        let (h_from, h_to) = out.handoff.expect("handoff 가 일어나야 한다");
        assert_eq!(h_from, from);
        assert_ne!(h_to, from);
        assert_eq!(r.session.id, h_to, "Runner 는 새 세션으로 이어간다");
        assert_eq!(seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len(), 1, "화면 이벤트");
        // 양쪽 링크
        let old_link: Value = serde_json::from_str(
            &std::fs::read_to_string(home.join("sessions").join(&from).join("handoff.json")).unwrap(),
        )
        .unwrap();
        let new_link: Value =
            serde_json::from_str(&std::fs::read_to_string(r.session.dir().join("handoff.json")).unwrap()).unwrap();
        assert_eq!(old_link["to"], h_to);
        assert_eq!(new_link["from"], from);
        // 새 세션 첫 메시지: handoff 요약 + work item + 이어할 요청
        let first = r
            .session
            .records()
            .iter()
            .find_map(|rec| match &rec.event {
                Event::User { text, .. } => Some(text.clone()),
                _ => None,
            })
            .unwrap();
        assert!(first.contains("세션 handoff") && first.contains(&from), "{first}");
        assert!(first.contains("handoff test item"), "work item 상태가 실린다");
        assert!(first.contains("이어할 요청: continue the work"), "{first}");
        // 할 일의 agent_session 이 새 세션으로
        let changed = ws.read("change", "c-handoff").unwrap().unwrap();
        assert_eq!(changed.get_str("agent_session"), Some(h_to.as_str()));
        // 거절 시점 크기를 실효 창으로 학습했다
        assert!(compact::learned_window(&home, "mock", "m").is_some());
        server.abort();
    }

    /* 큰 기록 resume 안전 (새, 2026-11-20): 한도 넘는 저장 기록도 가드가 먼저 압축해 overflow 없이 열린다 */
    #[tokio::test]
    async fn huge_saved_session_resumes_without_overflow_via_guard() {
        let home = config::test_home("huge-resume");
        // 150KB 넘는 요청은 거절 (실제 거절 기준 모사 — system ~50KB + 압축 후 tail 이 안쪽)
        let (url, server) = mock_provider(Arc::new(|body: &str, _idx| body.len() > 150_000)).await;
        let cfg = mock_config(&home, &url, 131_072);
        let sel = select(&cfg, Some("mock"), Some("m"), None).unwrap();
        let mut r = Runner::open(cfg, home.clone(), sel, None, home.clone()).unwrap();
        for i in 0..300 {
            r.session.append(Event::User { text: format!("q{i} {}", "x".repeat(700)), images: vec![] }).unwrap();
            r.session
                .append(Event::Assistant {
                    text: format!("a{i} {}", "y".repeat(700)),
                    tool_calls: vec![],
                    usage: xita_llm::Usage::default(),
                    reasoning: None,
                    effort: None,
                })
                .unwrap();
        }
        let out = r.turn("resume please", vec![], Arc::new(|_| {}), &Cancel::default()).await.unwrap();
        assert_eq!(out.result.reason, xita_loop::TurnEndReason::Completed);
        assert!(out.handoff.is_none(), "압축으로 충분하면 handoff 하지 않는다");
        assert!(
            r.session.records().iter().any(|rec| matches!(rec.event, Event::Compaction { .. })),
            "요청 전에 압축했다"
        );
        assert!(compact::learned_window(&home, "mock", "m").is_none(), "거절이 없었으니 학습도 없다");
        server.abort();
    }

    fn append_tool_pair(s: &mut Session, i: usize, chars: usize) {
        s.append(Event::Assistant {
            text: String::new(),
            tool_calls: vec![xita_llm::ToolCall { id: format!("c{i}"), name: "grep".into(), arguments: "{}".into() }],
            usage: xita_llm::Usage::default(),
            reasoning: None,
            effort: None,
        })
        .unwrap();
        s.append(Event::ToolResult {
            call_id: format!("c{i}"),
            name: "grep".into(),
            content: "x".repeat(chars),
            outcome: xita_session::Outcome::Ok,
        })
        .unwrap();
    }

    fn append_usage(s: &mut Session, tokens: u64) {
        s.append(Event::Assistant {
            text: "ok".into(),
            tool_calls: vec![],
            usage: xita_llm::Usage { input_tokens: tokens, ..Default::default() },
            reasoning: None,
            effort: None,
        })
        .unwrap();
    }

    /* 라이브 트리밍 영속화 (새, 2026-11-20, 핸드오프 §4-3): 압축 기록 없이 usage 가 급감하면
     * 턴 끝에서 압축으로 로그를 맞춰 resume 가 거대해지지 않게 한다. */
    #[tokio::test]
    async fn trimmed_live_context_is_persisted_by_compaction() {
        let home = config::test_home("trim-persist");
        let (url, server) = mock_provider(Arc::new(|body: &str, _| body.len() > 600_000)).await;
        let cfg = mock_config(&home, &url, 500_000);
        let sel = select(&cfg, Some("mock"), Some("m"), None).unwrap();
        let mut r = Runner::open(cfg, home.clone(), sel, None, home.clone()).unwrap();
        r.session.append(Event::User { text: "start".into(), images: vec![] }).unwrap();
        append_usage(&mut r.session, 165_883);
        for i in 0..70 {
            append_tool_pair(&mut r.session, i, 6_500);
        }
        append_usage(&mut r.session, 45_736);
        let out = r.turn("continue", vec![], Arc::new(|_| {}), &Cancel::default()).await.unwrap();
        assert_eq!(out.result.reason, xita_loop::TurnEndReason::Completed);
        assert!(out.compacted.is_some(), "트리밍 정합 압축이 돌아야 한다");
        assert!(r.session.records().iter().any(|rec| matches!(rec.event, Event::Compaction { .. })));
        server.abort();
    }

    /* 어긋난 로그의 거절 학습 (새, 2026-11-20): CLI 트리밍 뒤 로그가 provider 상태보다 크면
     * 학습은 마지막 usage(45K)가 아니라 실제 요청 크기(전체 추정)를 따라야 한다. */
    #[tokio::test]
    async fn diverged_log_learns_real_request_size_not_last_usage() {
        let home = config::test_home("diverged");
        let (url, server) = mock_provider(Arc::new(|body: &str, _| body.len() > 600_000)).await;
        let cfg = mock_config(&home, &url, 1_000_000);
        let sel = select(&cfg, Some("mock"), Some("m"), None).unwrap();
        let mut r = Runner::open(cfg, home.clone(), sel, None, home.clone()).unwrap();
        r.session.append(Event::User { text: "start".into(), images: vec![] }).unwrap();
        append_usage(&mut r.session, 165_883);
        for i in 0..200 {
            append_tool_pair(&mut r.session, i, 6_500);
        }
        append_usage(&mut r.session, 45_736);
        let out = r.turn("continue", vec![], Arc::new(|_| {}), &Cancel::default()).await.unwrap();
        assert_eq!(out.result.reason, xita_loop::TurnEndReason::Completed);
        let learned = compact::learned_window(&home, "mock", "m").unwrap();
        assert!(learned > 200_000, "실제 요청 크기로 학습해야 한다 (45K 아님): {learned}");
        assert!(r.session.records().iter().any(|rec| matches!(rec.event, Event::Compaction { .. })));
        server.abort();
    }

    /* provider 예산 거절 (새, 2026-12-08): 거절에 "usable conversation ≈ N"이 실리면(agy 형식) 그 값은
     * 그 턴 압축의 목표일 뿐 모델 창으로 저장되면 안 된다 — gemini-4-neon 을 14k 로 고정한 오염 버그. */
    #[tokio::test]
    async fn budget_rejection_compacts_without_learning_a_window() {
        let home = config::test_home("budget-overflow");
        let (url, server) = mock_provider_msg(
            Arc::new(|body: &str, _| body.len() > 600_000),
            "prompt is too long for agy -p: 700000 bytes (limit 150000); usable conversation ≈ 12000 tokens",
        )
        .await;
        let cfg = mock_config(&home, &url, 1_000_000);
        let sel = select(&cfg, Some("mock"), Some("m"), None).unwrap();
        let mut r = Runner::open(cfg, home.clone(), sel, None, home.clone()).unwrap();
        r.session.append(Event::User { text: "start".into(), images: vec![] }).unwrap();
        append_usage(&mut r.session, 165_883);
        for i in 0..200 {
            append_tool_pair(&mut r.session, i, 6_500);
        }
        let out = r.turn("continue", vec![], Arc::new(|_| {}), &Cancel::default()).await.unwrap();
        assert_eq!(out.result.reason, xita_loop::TurnEndReason::Completed);
        assert!(
            compact::learned_window(&home, "mock", "m").is_none(),
            "예산은 창으로 저장하면 안 된다 — gemini-4-neon 을 14k 에 고정한 것이 그 버그"
        );
        assert!(r.session.records().iter().any(|rec| matches!(rec.event, Event::Compaction { .. })));
        server.abort();
    }

    /* 핸드오프 형상 대용량 로그 resume (새, 2026-11-20, §2.4): 압축 후 큰 tool result 1,100건(7M자)이
     * 쌓인 세션 — 가드가 첫 요청 전에 압축해 overflow 없이 이어진다. */
    #[tokio::test]
    async fn handoff_shaped_huge_log_resumes_without_overflow() {
        let home = config::test_home("handoff-shape");
        let (url, server) = mock_provider(Arc::new(|body: &str, _| body.len() > 1_000_000)).await;
        let cfg = mock_config(&home, &url, 1_000_000);
        let sel = select(&cfg, Some("mock"), Some("m"), None).unwrap();
        let mut r = Runner::open(cfg, home.clone(), sel, None, home.clone()).unwrap();
        for i in 0..30 {
            r.session.append(Event::User { text: format!("q{i} {}", "x".repeat(200)), images: vec![] }).unwrap();
            append_usage(&mut r.session, 0);
        }
        let keep = r.session.append(Event::User { text: "after compaction".into(), images: vec![] }).unwrap().seq;
        r.session.append(Event::Compaction { summary: "earlier summary".into(), retained_from_seq: keep }).unwrap();
        for i in 0..1100 {
            if i % 100 == 0 {
                r.session.append(Event::User { text: format!("checkpoint {i}"), images: vec![] }).unwrap();
            }
            append_tool_pair(&mut r.session, i, 6_500);
        }
        let out = r.turn("resume please", vec![], Arc::new(|_| {}), &Cancel::default()).await.unwrap();
        assert_eq!(out.result.reason, xita_loop::TurnEndReason::Completed);
        assert!(out.handoff.is_none(), "압축으로 충분하면 handoff 하지 않는다");
        assert!(
            !r.session.records().iter().any(|rec| matches!(rec.event, Event::Attempt { .. })),
            "resume 첫 요청이 거절되지 않았다"
        );
        server.abort();
    }

    /* overflow 에러 진단 (새, 2026-11-20, 핸드오프 §4-6): provider 가 숫자를 안 주니 추정 총량·창을 에러에 남긴다 */
    #[tokio::test]
    async fn overflow_error_carries_estimate_and_window() {
        let home = config::test_home("ov-error");
        let (url, server) = mock_provider(Arc::new(|_, _| true)).await;
        let cfg = mock_config(&home, &url, 131_072);
        let sel = select(&cfg, Some("mock"), Some("m"), None).unwrap();
        let mut r = Runner::open(cfg, home.clone(), sel, None, home.clone()).unwrap();
        for q in ["first", "second"] {
            r.session.append(Event::User { text: q.into(), images: vec![] }).unwrap();
            append_usage(&mut r.session, 0);
        }
        let err = match r.turn("go", vec![], Arc::new(|_| {}), &Cancel::default()).await {
            Err(e) => e,
            Ok(_) => panic!("overflow 오류가 나야 한다"),
        };
        let msg = err.to_string();
        assert!(msg.contains("xita 추정 총량") && msg.contains("적용 창"), "{msg}");
        server.abort();
    }

    /* 실제 대용량 세션 resume 회귀 (새, 2026-11-20) — 세션이 있는 머신에서 `--ignored` 로 실행.
     * 원본은 읽기만 하고 격리 홈으로 사본을 뜬다. 핸드오프 §6 의 fable 실패 세션(다른 머신) 또는
     * 이 머신의 opus 대용량 세션(1a1a90ad7a1-85690a, 846K usage)으로 검증한다. */
    #[tokio::test]
    #[ignore]
    async fn real_huge_session_resumes_bounded() {
        let real = PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".xita/sessions");
        let id = ["1a1ed346278-6ed704", "1a1a90ad7a1-85690a"]
            .into_iter()
            .find(|id| real.join(id).join("session.v1.jsonl").is_file());
        let Some(id) = id else {
            eprintln!("real huge session not found — skip");
            return;
        };
        let home = config::test_home("real-resume");
        let dst = home.join("sessions").join(id);
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::copy(real.join(id).join("session.v1.jsonl"), dst.join("session.v1.jsonl")).unwrap();
        let (url, server) = mock_provider(Arc::new(|body: &str, _| body.len() > 1_000_000)).await;
        let cfg = mock_config(&home, &url, 1_000_000);
        let sel = select(&cfg, Some("mock"), Some("m"), None).unwrap();
        let mut r = Runner::open(cfg, home.clone(), sel, Some(id), home.clone()).unwrap();
        let out = r.turn("resume please", vec![], Arc::new(|_| {}), &Cancel::default()).await.unwrap();
        assert_eq!(out.result.reason, xita_loop::TurnEndReason::Completed);
        assert!(r.session.records().iter().any(|rec| matches!(rec.event, Event::Compaction { .. })));
        server.abort();
    }

    #[test]
    fn rewind_chat_continues_from_before_the_turn() {
        let home = config::test_home("rewind-chat");
        let load = || config::load(&config::Layers { home: home.clone(), profile: None, patches: vec![] }).unwrap();
        let sel = select(&load(), Some("lite"), None, None).unwrap();
        let mut r = Runner::open(load(), home.clone(), sel, None, home.clone()).unwrap();
        for (turn, text) in [(1, "first"), (2, "[xita note]\nPlan mode is on\n[/xita note]\n\nsecond")] {
            r.session.append(Event::TurnStart { turn }).unwrap();
            r.session.append(Event::User { text: text.into(), images: vec![] }).unwrap();
            r.session.append(Event::TurnEnd { turn, reason: "Completed".into() }).unwrap();
        }
        let old = r.session.id.clone();
        let (from, prompt) = r.rewind_chat(2).unwrap();
        assert_eq!((from.as_str(), prompt.as_str()), (old.as_str(), "second"), "표식 뺀 그 턴의 메시지");
        assert_ne!(r.session.id, old);
        assert_eq!(r.session.turns(), 1, "그 턴 앞까지만");
        let users = r.session.records().iter().filter(|x| matches!(x.event, Event::User { .. })).count();
        assert_eq!(users, 1);
        assert!(r.rewind_chat(9).is_err());
    }

    #[test]
    fn remembered_allows_survive_new_runners() {
        use permissions::Decision;
        let home = config::test_home("remember");
        let a = permissions::Approvals::new(permissions::Mode::Ask);
        a.load_remembered(&home);
        a.set_attended(true);
        let call = xita_llm::ToolCall {
            id: "c1".into(),
            name: "shell".into(),
            arguments: r#"{"command":"cargo test"}"#.into(),
        };
        let hook = permissions::PermissionHook(Arc::new(a));
        let first = futures_lite_block(hook.pre_tool(&call));
        assert!(matches!(first, xita_loop::PreTool::Ask(_)));
        assert!(hook.0.answer("c1", Decision::Remember));
        assert_eq!(settings::load(&home).allow, ["shell:cargo"]);

        let b = permissions::Approvals::new(permissions::Mode::Ask);
        b.load_remembered(&home);
        let hook = permissions::PermissionHook(Arc::new(b));
        let call = xita_llm::ToolCall {
            id: "c2".into(),
            name: "shell".into(),
            arguments: r#"{"command":"cargo build"}"#.into(),
        };
        assert!(
            matches!(futures_lite_block(hook.pre_tool(&call)), xita_loop::PreTool::Allow),
            "다른 세션에서도 묻지 않는다"
        );
        assert_eq!(hook.0.forget(None).unwrap(), 1);
        assert!(settings::load(&home).allow.is_empty());
    }

    fn futures_lite_block<T>(f: xita_llm::BoxFuture<'_, T>) -> T {
        tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(f)
    }

    #[test]
    fn resumed_session_keeps_its_mode() {
        use permissions::Mode;
        let home = config::test_home("resume-mode");
        let load = || config::load(&config::Layers { home: home.clone(), profile: None, patches: vec![] }).unwrap();
        let sel = select(&load(), Some("lite"), None, None).unwrap();
        let r = Runner::open(load(), home.clone(), sel.clone(), None, home.clone()).unwrap();
        r.set_mode(Mode::Plan);
        let id = r.session.id.clone();

        let r = Runner::open(load(), home.clone(), sel.clone(), Some(&id), home.clone()).unwrap();
        assert_eq!(r.approvals.mode(), Mode::Plan, "xita -s");

        let mut r = Runner::open(load(), home.clone(), sel.clone(), None, home.clone()).unwrap();
        assert_eq!(r.approvals.mode(), Mode::Auto, "새 세션은 설정 기본");
        r.resume(&id).unwrap();
        assert_eq!(r.approvals.mode(), Mode::Plan, "/resume");
        r.new_session().unwrap();
        r.set_mode(Mode::Ask);
        r.resume(&id).unwrap();
        assert_eq!(r.approvals.mode(), Mode::Plan, "다른 세션에서 바꾼 모드가 섞이지 않는다");
    }
}

#[cfg(test)]
mod head_tests {
    use super::*;

    #[test]
    fn base_harness_sits_between_persona_and_owner_layers() {
        let head = system_head(Some("persona"), true).unwrap();
        assert!(head.starts_with("persona\n\n# How you work\n"), "{head}");
        assert!(head.contains("follow the owner") && !head.contains(ENV_HEADING), "실행 환경은 맨 끝에 따로");
        assert_eq!(system_head(Some("persona"), false).as_deref(), Some("persona"));
        assert_eq!(system_head(None, false), None);
    }

    #[test]
    fn project_instructions_walk_from_repo_root_to_cwd() {
        let root = std::env::temp_dir().join(format!("xita-proj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sub = root.join("app/web");
        std::fs::create_dir_all(&sub).unwrap();
        let git = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&root).args(args).output().unwrap();
        git(&["init", "-q"]);
        std::fs::write(root.join("AGENTS.md"), "root rules").unwrap();
        std::fs::write(root.join("CLAUDE.md"), "root rules").unwrap();
        std::fs::write(sub.join("CLAUDE.md"), "web rules").unwrap();
        std::fs::write(root.join("app/AGENTS.md"), "owner rule").unwrap();
        std::fs::write(root.join("DESIGN.md"), "design tokens").unwrap();
        let files: Vec<String> = ["AGENTS.md", "CLAUDE.md", "DESIGN.md"].map(String::from).to_vec();
        let text = project_instructions(&sub, &files, &["owner rule".into()]).unwrap();
        assert!(text.contains("DESIGN.md\ndesign tokens"), "DESIGN.md 도 읽는다: {text}");
        let only_agents = project_instructions(&sub, &["AGENTS.md".to_string()], &[]).unwrap();
        assert!(!only_agents.contains("design tokens") && !only_agents.contains("web rules"), "설정한 파일만");
        assert!(text.starts_with("# Project instructions\n"), "{text}");
        let (a, b) = (text.find("root rules").unwrap(), text.find("web rules").unwrap());
        assert!(a < b, "위 폴더부터");
        assert_eq!(text.matches("root rules").count(), 1, "같은 내용은 한 번만");
        assert!(!text.contains("owner rule"), "하네스에서 이미 읽은 내용은 빼기");
        let lone = std::env::temp_dir().join(format!("xita-proj-lone-{}", std::process::id()));
        std::fs::create_dir_all(&lone).unwrap();
        assert_eq!(project_instructions(&lone, &files, &[]), None);
    }

    #[test]
    fn project_instructions_reads_sub_repos_in_a_non_git_wrapper() {
        let root = std::env::temp_dir().join(format!("xita-wrap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let core = root.join("core");
        let desk = root.join("desktop");
        std::fs::create_dir_all(&core).unwrap();
        std::fs::create_dir_all(&desk).unwrap();
        let git = |p: &std::path::Path| {
            std::process::Command::new("git").arg("-C").arg(p).args(["init", "-q"]).output().unwrap()
        };
        git(&core);
        git(&desk);
        std::fs::write(root.join("AGENTS.md"), "wrapper rules").unwrap();
        std::fs::write(core.join("AGENTS.md"), "core rules").unwrap();
        std::fs::write(desk.join("DESIGN.md"), "desktop design").unwrap();
        let files: Vec<String> = ["AGENTS.md", "CLAUDE.md", "DESIGN.md"].map(String::from).to_vec();
        let text = project_instructions(&root, &files, &[]).unwrap();
        assert!(
            text.contains("wrapper rules") && text.contains("core rules") && text.contains("desktop design"),
            "{text}"
        );
        let (a, b, c) = (
            text.find("wrapper rules").unwrap(),
            text.find("core rules").unwrap(),
            text.find("desktop design").unwrap(),
        );
        assert!(a < b && b < c, "작업 폴더 → 하위 저장소(이름순) 순서");
        assert!(text.contains("core/AGENTS.md"), "하위 저장소 경로가 보인다: {text}");
    }

    #[test]
    fn environment_goes_last_without_a_clock_time() {
        let sys = with_environment(Some("persona\n\nrules".into()), true, Path::new("/tmp")).unwrap();
        let (shared, env) = sys.split_at(sys.find(ENV_HEADING).unwrap());
        assert_eq!(shared, "persona\n\nrules\n\n", "앞부분은 세션마다 같다");
        assert!(env.contains("- Working folder: /tmp") && !env.contains("UTC"), "{env}");
        assert_eq!(with_environment(Some("p".into()), false, Path::new("/tmp")).as_deref(), Some("p"));
    }
}
