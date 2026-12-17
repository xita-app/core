//! xita-llm — 모델 호출 seam (LLM adapter 커널).
//!
//! 커널은 [`Provider`] trait 과 메시지·스트림 어휘만 안다. 실제 연결은 wire 형식별 adapter 가 맡는다.
//! - [`openai_chat::OpenAiChat`] — OpenAI Chat Completions (`/chat/completions`)
//! - [`openai_responses::OpenAiResponses`] — OpenAI Responses (`/responses`)
//! - [`anthropic::Anthropic`] — Anthropic Messages (`/v1/messages`)
//!
//! 어떤 provider 에 어떤 adapter 를 쓸지는 하네스 설정이 정한다.
//!
//! ## Model Experience
//! - What the model sees: `messages` + `tools` 를 각 wire 형식으로 옮긴 것. 내용은 바꾸지 않는다.
//!   추론(reasoning)은 **그 추론을 만든 provider·형식으로만** 돌려보낸다 ([`Reasoning::source`]).
//! - Token effect: effort 와 `extra` 필드만 더해진다.
//! - KV Cache effect: 직렬화가 결정적이라 같은 history 는 같은 prefix 를 만든다. Anthropic 형식은
//!   도구·system·마지막 메시지에 cache breakpoint 를 둔다.
//! - 응답 머리의 호출·토큰 한도([`Completion::rate_limits`])는 읽기만 해서 하네스에 넘긴다. 모델에게 보이지 않고
//!   요청·세션 로그도 바꾸지 않는다 (Token·KV Cache effect 없음).

pub mod agy_cli;
pub mod anthropic;
pub mod claude_cli;
mod http;
pub mod openai_chat;
pub mod openai_responses;
pub mod opencode_cli;
mod sse;

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// 모델이 보낸 JSON 문자열 그대로. 파싱은 도구가 한다.
    pub arguments: String,
}

/// 모델의 추론. 사람이 읽을 `text` 와, 같은 provider 에 돌려줄 때 필요한 형식별 원본 `opaque`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reasoning {
    #[serde(default)]
    pub text: String,
    /// 만든 곳 `"<provider id>/<api>"`. 다른 곳으로는 돌려보내지 않는다 (서명·암호문이 무효).
    pub source: String,
    /// Anthropic: `{"signature": ...}`, Responses: reasoning item 원본
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opaque: Option<Value>,
}

/// 사용자 메시지에 붙은 그림 (base64). 세션 로그에 그대로 남는다.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Image {
    /// `image/png`·`image/jpeg`·`image/gif`·`image/webp`
    pub media_type: String,
    pub data: String,
}

impl Image {
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.data)
    }

    /// 파일 확장자 (CLI provider 가 파일로 넘길 때)
    pub fn extension(&self) -> &'static str {
        match self.media_type.as_str() {
            "image/jpeg" => "jpg",
            "image/gif" => "gif",
            "image/webp" => "webp",
            _ => "png",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    #[serde(default)]
    pub content: String,
    /// 사용자 메시지의 그림 (붙인 순서)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Reasoning>,
}

impl Message {
    fn base(role: Role, content: String) -> Self {
        Self { role, content, images: vec![], tool_calls: vec![], tool_call_id: None, reasoning: None }
    }
    pub fn system(text: impl Into<String>) -> Self {
        Self::base(Role::System, text.into())
    }
    pub fn user(text: impl Into<String>) -> Self {
        Self::base(Role::User, text.into())
    }
    pub fn assistant(text: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self { tool_calls, ..Self::base(Role::Assistant, text.into()) }
    }
    pub fn tool(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self { tool_call_id: Some(call_id.into()), ..Self::base(Role::Tool, content.into()) }
    }
    pub fn with_images(mut self, images: Vec<Image>) -> Self {
        self.images = images;
        self
    }
    pub fn with_reasoning(mut self, reasoning: Option<Reasoning>) -> Self {
        self.reasoning = reasoning;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema (object)
    pub parameters: Value,
}

/// 하네스가 system 맨 끝에 붙이는 세션별 실행 환경의 첫 줄. provider 는 이 앞까지(모든 세션이 같은 부분)를
/// 따로 캐시할 수 있다 (Anthropic: system 블록을 둘로 나누고 앞 블록에 cache_control).
pub const ENV_HEADING: &str = "# Environment (this session)";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    /// 이번 요청의 전체 입력 토큰 (캐시 적중분 포함). 컨텍스트 사용량 계산에 쓴다.
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// provider 가 알려준 prefix cache 적중 토큰. 모르면 0.
    pub cache_read_tokens: u64,
    /// 이번 요청에서 새로 캐시에 쓴 토큰 (Anthropic `cache_creation_input_tokens`, opencode `cache.write`). 모르면 0.
    /// 옛 세션 로그에는 없다.
    #[serde(default)]
    pub cache_write_tokens: u64,
    /// 이 요청의 비용(USD). provider 가 알려 줬거나(OpenRouter `usage.cost`, Claude Code `total_cost_usd`,
    /// opencode `cost`) 설정의 단가로 계산했을 때만. 구독(Claude Code·opencode)은 API 기준 환산값이다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

impl Usage {
    /// 비용을 더한다 (한쪽만 알면 그 값)
    pub fn add_cost(&mut self, c: Option<f64>) {
        if let Some(c) = c {
            self.cost_usd = Some(self.cost_usd.unwrap_or(0.0) + c);
        }
    }
}

/// 추론 강도. 약한 것부터 강한 순서. 이름(`none`·`low`·…·`ultra`)을 그대로 wire 에 보내고,
/// provider 가 거부하면 하네스가 한 단계씩 낮춰 다시 보낸다 (모델별 표를 코드에 두지 않는다).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    /// 추론 끔. CLI·설정에서는 `none` (`off` 도 받는다)
    #[serde(rename = "none", alias = "off")]
    Off,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    Ultra,
}

impl Effort {
    pub const ALL: [Effort; 7] =
        [Effort::Off, Effort::Low, Effort::Medium, Effort::High, Effort::Xhigh, Effort::Max, Effort::Ultra];

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase();
        if s == "off" {
            return Some(Self::Off);
        }
        Self::ALL.into_iter().find(|e| e.as_str() == s)
    }

    /// wire 와 화면 표기가 같다
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
        }
    }

    /// 한 단계 아래. `none` 아래는 없다.
    pub fn lower(self) -> Option<Self> {
        let i = Self::ALL.iter().position(|e| *e == self)?;
        i.checked_sub(1).map(|j| Self::ALL[j])
    }

    /// 토큰 예산형 표현(구형 Anthropic thinking, Qwen thinking_budget)에 쓰는 값
    pub fn budget_tokens(self) -> Option<u32> {
        match self {
            Self::Off => None,
            Self::Low => Some(2_048),
            Self::Medium => Some(8_192),
            Self::High => Some(16_384),
            Self::Xhigh => Some(24_576),
            Self::Max => Some(32_768),
            Self::Ultra => Some(65_536),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Request {
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    /// None 이면 effort 관련 필드를 아예 보내지 않는다 (provider 기본값)
    pub effort: Option<Effort>,
    /// 모델별로 body 에 더할 필드 (provider 공통 `extra` 다음에 합친다)
    pub extra: Map<String, Value>,
    /// 모델별 beta 헤더 (anthropic-messages 의 `anthropic-beta`)
    pub betas: Vec<String>,
}

impl Request {
    pub fn new(model: impl Into<String>, messages: Vec<Message>) -> Self {
        Self {
            model: model.into(),
            messages,
            tools: vec![],
            max_tokens: None,
            temperature: None,
            effort: None,
            extra: Map::new(),
            betas: vec![],
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    Text(String),
    Reasoning(String),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Completion {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub reasoning: Option<Reasoning>,
    pub usage: Usage,
    pub finish_reason: Option<String>,
    /// 실제로 보낸 effort (`none`·`low`…, 생략했으면 `default`). 하네스가 낮춰 보냈을 때 기록용.
    pub effort_sent: Option<String>,
    /// 응답 머리가 알려 준 호출·토큰 한도 (HTTP provider 만, 머리가 없으면 비어 있다). 모델에게 보이지 않고 세션 로그에도 남기지 않는다
    pub rate_limits: Vec<RateLimit>,
}

/// 응답 머리의 한도 하나: EXAONE 꼴 `x-{second|minute|hour|day}-rate-limit[-remaining]`(호출 수),
/// OpenAI 꼴 `x-ratelimit-{limit|remaining|reset}-{requests|tokens}`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimit {
    /// `second`·`minute`·`hour`·`day` (호출 수 창) 또는 `requests`·`tokens` (OpenAI 꼴)
    pub window: String,
    pub limit: u64,
    pub remaining: u64,
    /// 초기화까지 남은 초 (머리가 알려 줄 때만)
    pub reset_secs: Option<u64>,
}

/// 실패 분류. 재시도 여부는 하네스 정책이 정하고, 커널은 코드만 전달한다.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FailureCode {
    RateLimit,
    Server,
    Timeout,
    Transport,
    EmptyResponse,
    Auth,
    BadRequest,
    ContextOverflow,
    /// 모델이 안전 정책으로 응답을 거절함 (재시도 대상 아님)
    Refusal,
    Cancelled,
}

impl FailureCode {
    /// 일시적 오류 5종만 재시도 후보다.
    pub fn is_transient(self) -> bool {
        matches!(self, Self::RateLimit | Self::Server | Self::Timeout | Self::Transport | Self::EmptyResponse)
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct LlmFailure {
    pub code: FailureCode,
    pub message: String,
    /// 서버가 `Retry-After` 를 줬으면 그 값(ms)
    pub retry_after_ms: Option<u64>,
}

impl LlmFailure {
    pub fn new(code: FailureCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), retry_after_ms: None }
    }
}

pub type StreamSink<'a> = &'a (dyn Fn(StreamEvent) + Send + Sync);

pub trait Provider: Send + Sync {
    /// 설정의 provider id
    fn id(&self) -> &str;
    /// wire 형식 이름 (`openai-chat` | `openai-responses` | `anthropic-messages`)
    fn api(&self) -> &'static str;
    fn complete<'a>(&'a self, req: &'a Request, sink: StreamSink<'a>) -> BoxFuture<'a, Result<Completion, LlmFailure>>;

    /// 추론 출처 표기. 같은 출처의 추론만 다시 보낸다.
    fn source(&self) -> String {
        format!("{}/{}", self.id(), self.api())
    }
}

/// 모든 adapter 가 공유하는 연결 정보.
#[derive(Debug, Clone)]
pub struct Endpoint {
    pub id: String,
    pub base_url: String,
    pub api_key: Option<String>,
    /// 요청 body 에 마지막으로 합칠 필드
    pub extra: Map<String, Value>,
    pub timeout: Duration,
    pub(crate) client: reqwest::Client,
}

impl Endpoint {
    pub fn new(id: impl Into<String>, base_url: impl Into<String>, api_key: Option<String>, timeout: Duration) -> Self {
        let client =
            reqwest::Client::builder().connect_timeout(Duration::from_secs(10)).build().expect("reqwest client");
        Self {
            id: id.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key,
            extra: Map::new(),
            timeout,
            client,
        }
    }

    pub fn with_extra(mut self, extra: Map<String, Value>) -> Self {
        self.extra = extra;
        self
    }

    /// provider 공통 extra → 요청(모델)별 extra 순으로 덮어쓴다
    pub(crate) fn merge_extra(&self, body: &mut Map<String, Value>, req: &Request) {
        for (k, v) in self.extra.iter().chain(req.extra.iter()) {
            body.insert(k.clone(), v.clone());
        }
    }
}

/// 같은 출처에서 온 추론만 돌려준다.
pub(crate) fn own_reasoning<'a>(m: &'a Message, source: &str) -> Option<&'a Reasoning> {
    m.reasoning.as_ref().filter(|r| r.source == source)
}

/*
 * CLI 실행 경로·PATH 보강 (새, 2026-12-14)
 * 변경 전 정책: agy·claude·opencode 실행 시 프로세스의 현재 PATH 만 사용해 `Command::new(command)` 를 불렀다.
 * 변경 후 정책: 기존 PATH 우선순위를 유지하면서 뒤에 `$HOME/.local/bin`·`/opt/homebrew/bin`·`/usr/local/bin` 중
 *   빠진 경로를 덧붙이고, 경로 구분자가 없는 명령 이름은 보강된 PATH 에서 실행 파일을 직접 찾아 넘긴다.
 * 변경 이유: launchd·데몬·비대화형 환경의 좁은 PATH 에는 `~/.local/bin`(agy 공식 설치 위치)이 없어
 *   `cannot run `agy`: No such file or directory` 오류가 발생했다.
 * 영향 범위: `xita-llm` CLI provider(`agy-cli`·`claude-cli`·`opencode-cli`)와 `xitad` 데몬 시작 시 PATH.
 */
pub fn augment_path(current: Option<&std::ffi::OsStr>, home: Option<&std::path::Path>) -> std::ffi::OsString {
    let mut dirs: Vec<std::path::PathBuf> =
        current.map(|p| std::env::split_paths(p).filter(|d| !d.as_os_str().is_empty()).collect()).unwrap_or_default();
    let mut push_unique = |dir: std::path::PathBuf| {
        if !dirs.iter().any(|d| d == &dir) {
            dirs.push(dir);
        }
    };
    if let Some(h) = home.filter(|h| !h.as_os_str().is_empty()) {
        push_unique(h.join(".local").join("bin"));
    }
    push_unique(std::path::PathBuf::from("/opt/homebrew/bin"));
    push_unique(std::path::PathBuf::from("/usr/local/bin"));
    std::env::join_paths(&dirs).unwrap_or_else(|_| current.unwrap_or_default().to_os_string())
}

fn is_executable_file(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else { return false };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn resolve_cli_in(program: &str, path: &std::ffi::OsStr) -> std::path::PathBuf {
    if program.contains('/') || program.contains(std::path::MAIN_SEPARATOR) {
        return std::path::PathBuf::from(program);
    }
    for dir in std::env::split_paths(path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let cand = dir.join(program);
        if is_executable_file(&cand) {
            return cand;
        }
    }
    std::path::PathBuf::from(program)
}

/// CLI provider 실행용 Command. PATH 에 `~/.local/bin` 등 공용 경로를 보강하고 명령 경로를 찾는다.
pub(crate) fn cli_command(program: &str) -> tokio::process::Command {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(std::path::PathBuf::from);
    let path = augment_path(std::env::var_os("PATH").as_deref(), home.as_deref());
    let resolved = resolve_cli_in(program, &path);
    let mut cmd = tokio::process::Command::new(resolved);
    cmd.env("PATH", path);
    cmd
}

#[cfg(test)]
mod path_tests {
    use super::*;
    use std::ffi::OsStr;
    use std::path::Path;

    #[test]
    fn augment_path_appends_missing_dirs_without_reordering_existing() {
        let out = augment_path(Some(OsStr::new("/usr/bin:/bin")), Some(Path::new("/Users/tester")));
        let dirs: Vec<_> = std::env::split_paths(&out).collect();
        assert_eq!(
            dirs,
            vec![
                std::path::PathBuf::from("/usr/bin"),
                std::path::PathBuf::from("/bin"),
                std::path::PathBuf::from("/Users/tester/.local/bin"),
                std::path::PathBuf::from("/opt/homebrew/bin"),
                std::path::PathBuf::from("/usr/local/bin"),
            ]
        );
    }

    #[test]
    fn augment_path_does_not_duplicate_existing_entries() {
        let out = augment_path(
            Some(OsStr::new("/Users/tester/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin")),
            Some(Path::new("/Users/tester")),
        );
        let dirs: Vec<_> = std::env::split_paths(&out).collect();
        assert_eq!(
            dirs,
            vec![
                std::path::PathBuf::from("/Users/tester/.local/bin"),
                std::path::PathBuf::from("/opt/homebrew/bin"),
                std::path::PathBuf::from("/usr/local/bin"),
                std::path::PathBuf::from("/usr/bin"),
            ]
        );
    }

    #[test]
    fn augment_path_ignores_empty_home() {
        let out = augment_path(Some(OsStr::new("/usr/bin")), Some(Path::new("")));
        let dirs: Vec<_> = std::env::split_paths(&out).collect();
        assert_eq!(
            dirs,
            vec![
                std::path::PathBuf::from("/usr/bin"),
                std::path::PathBuf::from("/opt/homebrew/bin"),
                std::path::PathBuf::from("/usr/local/bin"),
            ]
        );
    }

    #[test]
    fn resolve_cli_in_finds_executable_in_augmented_local_bin() {
        let root = std::env::temp_dir().join(format!("xita-llm-resolve-{}", std::process::id()));
        let local_bin = root.join(".local/bin");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&local_bin).unwrap();
        let bin = local_bin.join("fake-agy");
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let path = augment_path(Some(OsStr::new("/usr/bin:/bin")), Some(&root));
        assert_eq!(resolve_cli_in("fake-agy", &path), bin);
        assert_eq!(resolve_cli_in("/explicit/path/agy", &path), std::path::PathBuf::from("/explicit/path/agy"));
        assert_eq!(
            resolve_cli_in("definitely-missing-cli-bin", &path),
            std::path::PathBuf::from("definitely-missing-cli-bin")
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
