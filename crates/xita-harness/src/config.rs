//! 층 구성: 내장 기본값 → `$XITA_HOME/config.toml` → `profiles/<name>.toml` → `--patch` 파일들.
//!
//! 합치는 규칙:
//! - 표(table)는 key 단위로 재귀 병합
//! - `id` 를 가진 표들의 배열은 row 단위: 같은 id 는 통째로 교체, 없는 id 는 뒤에 추가
//! - 나머지 값은 덮어쓴다
//!
//! 잘못된 설정은 조용히 넘기지 않고 바로 실패한다 (unknown key 거부, 참조 검사).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use toml::Value;

/*
 * 변경 전 정책: [loop] max_steps 기본 24(0 은 설정 오류). 한 턴에서 모델 요청(도구 왕복)이 24번을 넘으면 MaxSteps 로 끝냈다.
 * 변경 후 정책: 기본 0 = 무제한. 모델이 스스로 끝내거나 사용자가 멈출 때까지 돈다. 1 이상을 적으면 그 횟수에서 끊고
 *   "계속" 으로 이어 가라고 알린다.
 * 변경 이유: 코딩 작업은 파일 읽기·수정·검증만으로 24번을 쉽게 넘어 작업 중간에 멈췄다 (claude-sub 실사용).
 *   하네스 목표가 "추가 요청 없이 끝까지" 이므로 기본 스텝 상한을 두지 않는다.
 * 영향 범위: config.toml 에 max_steps 를 직접 적지 않은 모든 세션 (CLI·데몬·앱). 적어 둔 값은 그대로 따른다.
 */
pub const DEFAULT_TOML: &str = r#"
# 비워 두면 고른 모델 없이 시작한다. /models 로 고르면 settings.toml 에 남아 다음 세션의 기본이 된다
default_provider = ""
# 내장 기본 하네스(일하는 방식·안전·검증·보고)와 실행 환경 줄을 system 에 넣는다. 사용자 하네스가 뒤에 붙어 우선한다.
base_harness = true
# 작업 폴더(git 저장소면 맨 위부터, 비-git이면 바로 아래 하위 저장소까지)에서 찾아 system 에 붙이는 프로젝트 지침 파일 (앞에 적은 것부터)
instruction_files = ["AGENTS.md", "CLAUDE.md", "DESIGN.md"]
# 작업 폴더(git 저장소면 맨 위부터, 비-git이면 바로 아래 하위 저장소까지)에서 스캔할 프로젝트 스킬 폴더 (앞에 적은 것부터, 뒤가 같은 이름을 덮어씀). 비우면 끔
project_skill_dirs = [".agents/skills", ".claude/skills"]
# 기본 추론 강도. 지원하지 않으면 provider 응답을 보고 한 단계씩 낮춘다.
effort = "medium"
persona = "You are xita, the operator agent for the owner's app portfolio. Reply in the user's language. Look things up with tools instead of guessing, and say plainly when you cannot. The owner only talks; you keep the records: when they mention an idea, a to-do, progress, or a decision about a project, record it with the xita_work tools right away, then confirm in one line what you recorded. If the project is unclear, ask once instead of guessing."

[loop]
# 한 턴에서 모델 요청(도구 왕복) 최대 횟수. 0 = 무제한 (모델이 끝내거나 Esc 로 멈출 때까지). 걸리면 "계속" 으로 이어 간다
max_steps = 0
max_parallel = 10

[retry]
attempts = 2
base_ms = 500
max_ms = 10000
jitter = 0.1

[approval]
# 정책표: 에이전트가 하려면 소유자 승인이 필요한 일. 요청은 xita 데스크탑·xita 웹에서 승인·거절한다.
# work.ship = 할 일 출시(SHIPPED), release.complete = 출시 완료(RELEASED), deploy = 빌드·스토어 업로드.
# 기본은 비어 있다: xita 는 1인 개발자 도구라 요청한 사람이 곧 개발자이자 소유자다 — 시키면 바로 하고 xita_undo 로 되돌린다
#   (예전에는 셋 다 승인이 필요했다). 팀에서 쓰거나 승인을 받고 싶으면 여기에 적는다
require = []
# 답이 없으면 이 시간 뒤 만료 (다시 요청해야 한다)
expire_hours = 24

[fallback]
# 재시도까지 실패한 턴을 이어서 돌릴 모델 ("provider/model", 앞에 적은 것부터). 비면 넘기지 않는다.
# 넘어간 모델은 그 턴에만 쓰고, 다음 턴은 원래 모델로 다시 시작한다.
# /fallback·xita 데스크탑 설정·xita 웹 설정에서 정하면 settings.toml 의 값이 이 목록 대신 쓰인다
chain = []

[models]
# providers 에 적은 provider 의 받아 온 모델 목록은 출시 시각(created) 최신순으로 보이고,
# max_age_days 보다 오래된 모델은 붙이지 않는다. 0 = 거르지 않음(정렬은 한다). 설정 파일에 직접 적은 모델은 오래돼도 남는다.
# 목록에 없는 provider, 날짜가 없거나 모든 항목이 같은 날짜(자리 채움 값)인 목록은 거르지도 정렬하지도 않는다.
max_age_days = 365
providers = ["zai", "alibaba"]

[spill]
max_inline_chars = 50000

[context]
auto_compact = true
retain_ratio = 0.16
reserve_output = 8192
# 자동 압축 임계치 비율 (창 대비). 실제 임계값은 min(비율×창, 창−출력예약−65536), 바닥은 창/2
threshold_ratio = 0.8
# 자동 압축 직전 LLM 요약 없이 로컬 2단계 프루닝(중복 읽기 제거 + 오래된 대형 출력 아카이브)을 먼저 시도
local_prune = true
prune_keep_recent_calls = 12
prune_offload_min_bytes = 4096
prune_min_savings_ratio = 0.30
prune_target_ratio = 0.85

[language]
# 응답 언어 일관성 가드. 사용자 프롬프트 언어와 다른 언어로 새는 답을 막고 그 언어로 다시 쓰게 한다
guard = true
# 이탈 후보: 코드 면제 밖 산문에서 프롬프트와 다른 문자가 이 수 이상 (절대 개수 바닥)
min_foreign_chars = 2
# 이탈 확정: 다른 문자가 산문 전체에서 이 비율 이상이어야 한다. 긴 한국어 답의 stray 한자(비율≈0)는 통과시켜
# 같은 답이 두 번 출력되는 것을 막는다. 0이면 옛 절대 개수 동작(엄격)
min_foreign_ratio = 0.3

[integrity]
# 작업 능력 보전 가드. 몰래 테스트·검증을 약화/삭제하거나 가드를 끄는 호출을 보류하고 소유자 승인 카드로 보고한다
# (거절=중단, 승인=계속. 무인 실행은 거절+보고 지시). 항상-허용 기억으로 우회할 수 없다
guard = true

[leak]
# 비밀값 유출·외부 반출 가드. 도구 결과의 비밀값(API 키·토큰·비밀번호·개인 키)을 모델·세션 로그에 넘기기 전에 가리고,
# 비밀값을 실은 바깥 도구(web·mcp·기억·기록) 호출은 거절, 외부 반출은 어느 모드에서든 묻는다 (무인 실행·
# 서브에이전트는 거절): 비밀 파일 내용·DNS 반출은 매번, 토큰 API 호출·로컬 데이터 업로드는 처음 보는 주소일 때만. 허용한 주소는
# /permissions 로 보고 지운다
guard = true

[work]
# 작업 완주 가드. 이 세션에 연결된 할 일이 아직 BUILD 인데 작업 턴이 중간에 끝나려 하면 한 번 막고 끝까지 진행하게 한다
# (ask_user 질문 대기·도구 없는 순수 질답은 막지 않음). 끄려면 false
continue_guard = true

[verification]
# 지문+영수증 기반 완료 게이트. gate = "off" | "changed" | "required" (기본 off)
# checks 가 비어 있으면 auto_detect = true 일 때 저장소 유형(Rust·Swift·Gradle·Node·Go·Python 등)에서 표준 검증 명령을 자동 감지한다
# 저장소별로 다르게 지정하려면 [[verification.projects]] 에 id·path·gate·checks 를 적는다
gate = "off"
auto_detect = true
checks = {}
ignore_paths = ["*.md", "docs/**", ".agents/**", "LICENSE"]
projects = []

[subagent]
# explore 자식(agent 도구의 읽기·검색만 하는 종류)의 추론 강도를 낮은 단계로 시작했다가 도구 실패·같은 호출 반복·
# 찾기 실패·예산 초과가 나면 한 단계씩 올린다. 올린 뒤 신호 없이 깨끗한 스텝이 이어지면 한 단계씩 내린다.
# 상한은 세션의 effort 다. 주 세션은 세션 effort 를 그대로 쓴다 (general 자식은 아래 general_step_down)
adaptive_effort = true
# explore 자식의 시작 단계. 세션 effort 가 이보다 낮거나 없으면 조절하지 않는다
effort_floor = "low"
# 올린 뒤 이 스텝 수만큼 신호가 없으면 한 단계 내린다
settle_steps = 3
# explore 자식이 이 스텝 수를 넘기면 한 번 올린다 (0 = 끔)
budget_steps = 30
# agent 도구의 weight 가 light·normal 인 explore 자식의 모델을 측정 속도로 자동 고른다. 이름(flash)이나 출시일로 고르지 않는다 —
# 세션 provider 의 다른 모델 중 models.dev 에서 폐기되지 않았고 도구 호출을 지원하는 것 가운데, 이 사용자의 세션 로그(최신 40개)에서 잰
# "모델 스텝당 초" 중앙값이 세션 모델의 model_speed_ratio 배 이하인 가장 빠른 것. 속도표는 $XITA_HOME/cache/model-speed.json
# (1시간마다 다시 잰다). 표본이 모자라거나 그런 모델이 없으면 세션 모델을 쓴다. 기본은 false 다 — 속도만으로 고르면 에러 없이 틀린 보고를
# 내는 모델로 갈 수 있다 (2026-11-25 실험: glm-5.3-flash 는 어려운 8문항에서 0/8). false 면 explore 자식은 언제나 세션 모델이고,
# 아래 explore_model 로 적은 고정값은 이 값과 상관없이 쓴다. weight 가 heavy 인 explore 자식과 general 자식은 언제나 세션 모델이다
model_routing = false
# 속도를 비교하는 데 필요한 최소 표본 수 (모델 스텝 수). 세션 모델과 후보 둘 다 이만큼 있어야 비교한다
model_min_samples = 30
# 후보의 중앙값이 세션 모델 중앙값의 이 배율 이하여야 모델을 바꾼다 (0 보다 크고 1 이하)
model_speed_ratio = 0.85
# explore 자식이 쓸 모델을 세션 provider 의 모델 하나로 고정한다 (실험·명시 지정용 — 속도표·후보 검사 없이 그대로 쓴다, model_routing 과 무관).
# 비워 두면 model_routing 이 켜져 있을 때만 자동으로 고른다
explore_model = ""
# general 자식(weight light·normal)을 세션 effort 보다 한 단계 낮게 시작하게 한다. 도구 실패 등의 신호가 나면 한 단계씩 올리고
# (상한은 세션 effort) 깨끗하면 내린다. 마무리 검사(빈 보고·도구 0회·근거 없음·ESCALATE 로 이어서 돌기)는 하지 않는다 —
# general 은 도구 없이 답하는 일이 정상일 수 있다. 모델은 언제나 세션 모델이다. 기본은 켜짐이다 — 2026-11-25 A/B(glm-5.3, 세션 max):
# 세션 값 그대로 3회·한 단계 아래 3회가 모두 통과했고 자식 모델 시간은 64초→54초 였다(과제 1개·작은 표본). heavy 는 세션 effort 그대로
general_step_down = true

[tools]
# files (read_file·grep·glob·write_file·edit_file). ask·plan 모드: 읽기는 어디든 (인증 정보 파일만 빼고), 쓰기는 작업 폴더(xita 를 실행한
# 폴더, xitad 는 workspace)와 roots 안만. auto 모드는 이 경계와 인증 파일 제한을 묻지 않고 통과한다 (묻는 건 시스템·홈 파국뿐)
files = true
# shell: 작업 폴더에서 bash. 시스템·홈 파국(sudo·디스크 지우기·끄기·인터넷 스크립트 바로 실행·홈 전체 삭제)은 모드와 상관없이 다시 묻는다
shell = true
# xita 데스크탑·xita 웹·밖에서 연 xitad 세션의 shell. 심각한 명령은 모드와 상관없이 다시 묻는다.
# 기본으로 켠다 (예전에는 꺼져 있어 데스크탑·웹 세션에 shell 이 없었다)
daemon_shell = true
# ask·plan 모드에서 작업 폴더 밖으로 파일 도구가 쓸 수 있는 폴더 (`~/` 허용). auto 모드는 이 경계를 묻지 않고 넘어간다
roots = []
# web_fetch·web_search (검색은 키 없이 DuckDuckGo)
web = true
# web_search 대신 쓸 명령. 질의를 마지막 인자로 받아 결과를 stdout 으로 낸다 (예: ["my-search", "--json"])
search_command = []
# agent 도구의 research 서브에이전트로 쓸 외부 리서치 에이전트. 과제를 마지막 인자로 받아 보고를 stdout 으로 낸다
# (예: ["aside"] — 로그인된 브라우저로 조사하는 Aside, ["aside", "--effort", "ultrabrowse"]). 비면 research 종류가 없다
research_command = []
# 도구 실행 권한: auto = full access (시스템·홈 파국만 묻고, 허용 폴더 밖 쓰기와 인증 파일도 통과), ask = 파일 수정·셸 전에 묻기,
# plan = 읽기만 (계획 세우기). /mode 로 바꾼다
mode = "auto"

[product]
# 작업 폴더가 workspace 제품의 repo_path 안이면 그 제품에 연결한다: 새 세션 system 끝에 제품 요약을 붙이고,
# xita_* 도구의 product 를 생략하면 그 제품을 쓴다
link = true
# 제품 요약에 넣을 진행 중 할 일·마일스톤·결정 수 (종류마다)
brief_items = 15

[memory]
# 세션을 넘어 남는 기억 (memory_write·memory_read·memory_delete, $XITA_HOME/memory). 끄면 도구와 목록이 모두 빠진다
enabled = true
# 새 세션 system 끝에 붙이는 기억 목록의 최대 글자 수 (넘으면 자른다)
index_max_chars = 25000

[portfolio]
# 데몬이 스토어 버전·리뷰·바이탈·광고 수익을 모으는 주기(시간). 0 = 끔 (화면의 "새로고침"으로만)
refresh_hours = 6
# 규칙 신호가 그대로면 AI 조언을 다시 받지 않는 시간
advice_hours = 24
# 미배포 커밋을 제품마다 최대 몇 개까지 보여 주나
recent_commits = 30
# 수집 뒤 자가 관리: 스토어 기준 출시·버전 동기화, AI 판정으로 끝난·불필요한 할 일 정리, 리뷰·조언을 할 일로 제안.
# 모든 변경은 되돌릴 수 있다 (xita 웹·데스크탑 '자동 정리'). false 면 끈다
autopilot = true
# 할 일 정리에서 AI 판정을 받아들이는 최소 확신 (0~1). 불필요(CANCELLED)는 여기에 0.05 를 더한다
autopilot_confidence = 0.8
# 작업을 마친 할 일(작업 결과 기록이 있는 검토·출시 준비)을 규칙으로 닫는 주기(시간). AI 를 쓰지 않는다. 0 = 끔 (수집 뒤 한 바퀴에서만)
close_hours = 1

# MCP 서버 (첫 턴 전에 띄운다, /mcp 로 상태 확인). 예:
# [[mcp]]   # 라이브러리 최신 문서 (Context7). 키 없이도 되고, 있으면 호출 한도가 늘어난다
# id = "context7"
# url = "https://mcp.context7.com/mcp"
# headers = { CONTEXT7_API_KEY = "${CONTEXT7_API_KEY}" }
# [[mcp]]
# id = "fs"
# command = ["npx", "-y", "@modelcontextprotocol/server-filesystem", "/path/to/docs"]
# [[mcp]]
# id = "linear"
# url = "https://mcp.example.com/mcp"
# headers = { Authorization = "Bearer ${LINEAR_API_KEY}" }   # ${이름} 은 auth.toml·환경변수의 키

"#;

/*
 * 변경 전 정책: 내장 기본 설정에 provider 행(lite = 특정 LiteLLM 서버, ollama 특정 모델, alibaba·claude·claude-sub·
 *   opencode-free·zai)이 들어 있어, 설치만 해도 이 provider 들이 목록에 있었고 기본은 lite 였다.
 * 변경 후 정책: 내장 기본에는 provider 가 없다. 아래 행은 `xita connect`·`/connect` 프리셋이 새 프로필을 만들 때
 *   가져가는 템플릿(창 크기·thinking 방식·기본 모델 등)일 뿐이고 설정에는 합쳐지지 않는다. 특정 서버 행(lite)은 뺐다.
 * 변경 이유: 범용 CLI 여야 한다. 쓸 provider 는 사용자가 연결한 것만 보인다.
 * 영향 범위: 새 설치·기존 설치 모두 providers.toml·config.toml 에 없는 provider 는 사라진다 (다시 connect 해야 한다).
 */
/// 테스트용 `$XITA_HOME`: 프리셋 행 전부 + 예전 특정 서버 행 모양(lite)을 config.toml 로 둔다.
#[cfg(test)]
pub(crate) fn test_home(tag: &str) -> PathBuf {
    // 테스트가 병렬로 돌아 같은 tag 를 여러 번 불러도 서로 지우지 않게 번호를 붙인다
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let home = std::env::temp_dir().join(format!("xita-fixture-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let rows = PRESET_ROWS.replace(
        "base_url = \"http://127.0.0.1:11434/v1\"\n",
        "base_url = \"http://127.0.0.1:11434/v1\"\nmodels = [\"qwen3\"]\n",
    );
    let lite = "[[providers]]\nid = \"lite\"\nbase_url = \"http://lite:4000/v1\"\napi_key_env = \"LITELLM_API_KEY\"\nmodels = [\"q\"]\ntimeout_secs = 180\n";
    std::fs::write(home.join("config.toml"), format!("{lite}{rows}")).unwrap();
    home
}

/// `xita connect` 프리셋이 바탕으로 쓰는 provider 행 (설정에 합쳐지지 않는다)
pub const PRESET_ROWS: &str = r#"
[[providers]]
id = "ollama"
base_url = "http://127.0.0.1:11434/v1"
timeout_secs = 180

[[providers]]
id = "alibaba"
base_url = "https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1"
api_key_env = "ALIBABA_TOKEN_PLAN_API_KEY"
models = ["qwen3.8-flash", "glm-5.4", "deepseek-v4.1-flash"]
timeout_secs = 90
# models.dev 에 없는 모델에만 쓰는 공통값. 목록에 있는 모델은 그 모델의 최대 컨텍스트를 쓴다 (model_limits)
context_window = 262144

[[providers]]
id = "claude"
api = "anthropic-messages"
base_url = "https://api.anthropic.com"
api_key_env = "ANTHROPIC_API_KEY"
# 최신 Claude (2026-12-28 공식 Models overview). 키가 있으면 /models refresh 로 계정에서 쓸 수 있는 목록 전부가 뒤에 붙는다
models = ["claude-opus-5-6", "claude-fable-5-2", "claude-sonnet-5-6", "claude-haiku-5-5", "claude-opus-5-5", "claude-sonnet-5-5", "claude-fable-5-1"]
timeout_secs = 600
context_window = 1000000
thinking_style = "adaptive"
eager_tool_streaming = true
auth = "api_key"
default_max_tokens = 64000
model_extra."claude-opus-5-6" = { fallbacks = "default" }
model_extra."claude-sonnet-5-6" = { fallbacks = "default" }
model_extra."claude-opus-5-5" = { fallbacks = "default" }
model_extra."claude-sonnet-5-5" = { fallbacks = "default" }
model_extra."claude-fable-5-2" = { fallbacks = "default" }
model_extra."claude-fable-5-1" = { fallbacks = "default" }
model_betas."claude-opus-5-6" = ["server-side-fallback-2026-07-01"]
model_betas."claude-sonnet-5-6" = ["server-side-fallback-2026-07-01"]
model_betas."claude-opus-5-5" = ["server-side-fallback-2026-07-01"]
model_betas."claude-sonnet-5-5" = ["server-side-fallback-2026-07-01"]
model_betas."claude-fable-5-2" = ["server-side-fallback-2026-07-01"]
model_betas."claude-fable-5-1" = ["server-side-fallback-2026-07-01"]

# Claude 구독 (Claude Code 로그인). `claude -p` 로 실행한다. 목록 API 가 없어, 읽을 때 Claude 목록 전부를 뒤에 붙인다
# (model_limits::claude_models — models.dev + 내장 목록). 아래는 앞에 둘 기본 순서다.
[[providers]]
id = "claude-sub"
api = "claude-cli"
models = ["claude-sonnet-5-6", "claude-opus-5-6", "claude-haiku-5-5", "claude-fable-5-2"]
timeout_secs = 600
context_window = 200000

# Gemini 구독 (Google Antigravity CLI `agy` 로그인). `agy -p` 로 실행한다. 모델은 강도 접미사를 떼고 나열한다
# (gemini-4-neon-low·medium·high·xhigh → gemini-4-neon 하나) — 강도는 xita 추론 설정으로 고르고,
# 모델이 받지 못하는 강도는 agy 가 거절하면 한 단계씩 낮춘다. 창 크기는 실측 1M (models.dev 2026-12-06;
# 창이 확인되지 않는 orchestrator 도 agy 쪽 대화 관리와 xita 의 150KB 프롬프트 한도가 있어 같이 둔다).
# 같은 구독의 Claude·GPT 모델도 쓸 수 있고, `/models refresh` 로 `agy models` 목록 전부를 설정 목록 뒤에 붙인다.
[[providers]]
id = "gemini-sub"
api = "agy-cli"
models = ["gemini-4-neon", "gemini-4-carbon", "gemini-4-hydrogen", "gemini-pro-orchestrator", "claude-opus-5-5", "claude-sonnet-5-5"]
timeout_secs = 600
context_window = 1000000

# OpenCode Zen 무료 모델. 공식 `opencode run` 으로 실행한다 (무료 등급은 공식 클라이언트 전용).
# 모델 목록은 Zen 카탈로그 + models.dev 에서 받아 바꾼다. 아래는 받기 전 기본값.
[[providers]]
id = "opencode-free"
api = "opencode-cli"
catalog = "opencode-free"
models = ["deepseek-v4.1-flash-free", "glm-5.3-flash-free", "mimo-v2.6-flash-free", "big-pickle", "nemotron-3-ultra-free", "nemotron-3.5-lightning-free"]
timeout_secs = 600
context_window = 131072
context_windows = { "deepseek-v4.1-flash-free" = 200000, "glm-5.3-flash-free" = 200000, "mimo-v2.6-flash-free" = 200000, "big-pickle" = 200000, "nemotron-3-ultra-free" = 262144, "nemotron-3.5-lightning-free" = 256000 }

[[providers]]
id = "zai"
base_url = "https://api.z.ai/api/coding/paas/v4"
api_key_env = "ZAI_API_KEY"
models = ["glm-5.4", "glm-5.3", "glm-5.2", "glm-5.1"]
timeout_secs = 180
# Z.ai 코딩 플랜 컨텍스트 창: glm-5.4·5.3·5.2 1M, glm-5.1 이하 200K
context_window = 1000000
context_windows = { "glm-5.1" = 200000 }

# LG EXAONE API Platform (docs.exaone.ai). OpenAI 호환 /v1/chat/completions, 추론은 reasoning_content 로 분리되어 온다.
# K-EXAONE(2026-12-07 'K-EXAONE 2.5' 에서 이름 통합, 모델 id `k-exaone` — 옛 id 도 아직 받는다)은 항상 추론을 거쳐
# reasoning_effort(low/high/max, 기본 max)로 강도만 조절한다 — 지원하지 않는 강도는 effort 협상(effort.rs)이 자동으로 한 단계씩 낮춘다.
# 입력 토큰 + max_tokens ≤ 1,048,576. 에이전트·멀티턴은 이전 추론을 남기는 preserve_thinking 을 권장한다(문서).
# 계정 호출 한도(일·분·초)는 응답 머리(x-day-rate-limit 등)로만 온다 — AI 사용량이 그 값을 보여 준다.
[[providers]]
id = "exaone"
base_url = "https://api.exaone.ai/v1"
api_key_env = "EXAONE_API_KEY"
models = ["k-exaone"]
timeout_secs = 600
context_window = 1048576
extra = { chat_template_kwargs = { preserve_thinking = true } }
"#;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub default_provider: String,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub persona: Option<String>,
    /// `$XITA_HOME` 기준 상대 경로 허용. persona 보다 우선.
    #[serde(default)]
    pub persona_file: Option<PathBuf>,
    /// 내장 기본 하네스(`base.md`)와 실행 환경 줄을 넣을지
    pub base_harness: bool,
    /// 프로젝트 지침으로 읽을 파일 이름 (폴더마다 이 순서로)
    pub instruction_files: Vec<String>,
    /// 프로젝트에서 스캔할 스킬 폴더 이름 (git 루트→작업 폴더 순서, 뒤가 같은 이름을 덮어씀). 비우면 끔.
    #[serde(default = "default_project_skill_dirs")]
    pub project_skill_dirs: Vec<String>,
    /// 하네스 폴더 (규칙·스킬·훅·정책). 뒤에 오는 폴더가 같은 이름을 덮어쓴다. `~/` 와 `$XITA_HOME` 기준 상대 경로.
    #[serde(default = "default_harness_dirs")]
    pub harness_dirs: Vec<PathBuf>,
    #[serde(rename = "loop")]
    pub loop_: LoopSection,
    pub retry: RetrySection,
    pub fallback: FallbackSection,
    /// 받아 온 모델 목록 거르기·정렬
    pub models: ModelsSection,
    pub approval: ApprovalSection,
    pub spill: SpillSection,
    pub context: ContextSection,
    pub subagent: SubagentSection,
    pub tools: ToolsSection,
    pub memory: MemorySection,
    /// 응답 언어 일관성 가드 (없으면 기본 켬)
    #[serde(default)]
    pub language: LanguageSection,
    /// 작업 능력 보전 가드 (없으면 기본 켬)
    #[serde(default)]
    pub integrity: IntegritySection,
    /// 비밀값 유출·외부 반출 가드 (없으면 기본 켬)
    #[serde(default)]
    pub leak: LeakSection,
    /// 작업 완주 가드 (없으면 기본 켬)
    #[serde(default)]
    pub work: WorkSection,
    /// 지문+영수증 기반 완료 게이트 (없으면 기본 끔)
    #[serde(default)]
    pub verification: VerificationSection,
    /// 턴 실행 방식 (없으면 기본: 데몬 내부 하네스)
    #[serde(default)]
    pub turn: TurnSection,
    pub product: ProductSection,
    pub portfolio: PortfolioSection,
    /// 기본 추론 강도 (none|low|medium|high|xhigh|max|ultra). 없으면 provider 기본값.
    #[serde(default)]
    pub effort: Option<String>,
    /// 마지막에 쓴 추론 강도 (settings.toml `effort`, `settings::apply` 가 채운다). 파일에는 적지 않는다
    #[serde(skip)]
    pub last_effort: Option<String>,
    #[serde(default)]
    pub providers: Vec<ProviderSection>,
    /// MCP 서버 (stdio `command` 또는 HTTP `url`)
    #[serde(default)]
    pub mcp: Vec<crate::mcp::McpServer>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolsSection {
    pub files: bool,
    pub shell: bool,
    pub daemon_shell: bool,
    pub roots: Vec<PathBuf>,
    /// web_fetch·web_search
    #[serde(default = "yes")]
    pub web: bool,
    /// web_search 대신 쓸 명령 (질의가 마지막 인자, 결과는 stdout). 비면 DuckDuckGo
    #[serde(default)]
    pub search_command: Vec<String>,
    /// `agent` 의 research 서브에이전트로 쓸 외부 리서치 에이전트 명령 (과제가 마지막 인자, 보고는 stdout).
    /// 예: `["aside"]`(Aside 브라우저 에이전트). 비면 research 종류가 없다
    #[serde(default)]
    pub research_command: Vec<String>,
    /// 도구 실행 권한: auto(묻지 않음) · ask(파일 수정·셸 전에 묻기) · plan(읽기만)
    #[serde(default = "default_mode")]
    pub mode: String,
}

fn yes() -> bool {
    true
}

fn default_mode() -> String {
    "auto".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextSection {
    /// 임계값을 넘으면 턴이 끝난 뒤 자동 압축
    pub auto_compact: bool,
    /// 압축 후 원문 그대로 남길 비율 (컨텍스트 창 대비)
    pub retain_ratio: f64,
    /// 출력용으로 비워 둘 토큰
    pub reserve_output: u64,
    /// 자동 압축 임계치 비율 (창 대비, 기본 0.8)
    #[serde(default = "default_threshold_ratio")]
    pub threshold_ratio: f64,
    /// 자동 압축 전 무비용 로컬 2단계 프루닝 활성화 (기본 true)
    #[serde(default = "yes")]
    pub local_prune: bool,
    /// 오프로드에서 보호할 최근 도구 호출 수 (기본 12)
    #[serde(default = "default_prune_keep_recent_calls")]
    pub prune_keep_recent_calls: usize,
    /// 오프로드 대상 최소 바이트 크기 (기본 4096)
    #[serde(default = "default_prune_offload_min_bytes")]
    pub prune_offload_min_bytes: usize,
    /// 로컬 프루닝 채택 최소 절감 비율 (기본 0.30)
    #[serde(default = "default_prune_min_savings_ratio")]
    pub prune_min_savings_ratio: f64,
    /// 로컬 프루닝 후 임계치 대비 목표 상한 비율 (기본 0.85)
    #[serde(default = "default_prune_target_ratio")]
    pub prune_target_ratio: f64,
}

impl ContextSection {
    pub fn prune_policy(&self) -> crate::prune::PrunePolicy {
        crate::prune::PrunePolicy {
            enabled: self.local_prune,
            keep_recent_calls: self.prune_keep_recent_calls,
            offload_min_bytes: self.prune_offload_min_bytes,
            min_savings_ratio: self.prune_min_savings_ratio,
            target_threshold_ratio: self.prune_target_ratio,
            ..crate::prune::PrunePolicy::default()
        }
    }
}

fn default_threshold_ratio() -> f64 {
    0.8
}

fn default_prune_keep_recent_calls() -> usize {
    12
}

fn default_prune_offload_min_bytes() -> usize {
    4096
}

fn default_prune_min_savings_ratio() -> f64 {
    0.30
}

fn default_prune_target_ratio() -> f64 {
    0.85
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoopSection {
    pub max_steps: u64,
    pub max_parallel: usize,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f32>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetrySection {
    pub attempts: u32,
    pub base_ms: u64,
    pub max_ms: u64,
    pub jitter: f64,
}

/// 정책표: 승인이 필요한 동작 (`xita_domain::approvals::ACTIONS` 중에서)과 만료 시간
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalSection {
    pub require: Vec<String>,
    pub expire_hours: u64,
}

impl ApprovalSection {
    pub fn policy(&self) -> xita_domain::approvals::Policy {
        xita_domain::approvals::Policy { require: self.require.clone(), expire_hours: self.expire_hours }
    }
}

/// 재시도까지 실패한 턴을 넘길 모델 목록 (`provider/model`)
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FallbackSection {
    pub chain: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelsSection {
    /// 받아 온 목록에서 출시 시각이 이 일수보다 오래된 모델은 붙이지 않는다. 0 = 거르지 않음
    pub max_age_days: u64,
    /// 출시 시각으로 거르고 최신순으로 정렬할 provider id
    pub providers: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProductSection {
    pub link: bool,
    pub brief_items: usize,
}

fn default_confidence() -> f64 {
    0.8
}

/// 앱 현황 자동 수집 (`docs/PORTFOLIO.md`). 키 파일 경로·분석 모델은 settings.toml `[portfolio]` 가 갖는다
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortfolioSection {
    pub refresh_hours: u64,
    pub advice_hours: u64,
    pub recent_commits: usize,
    #[serde(default = "yes")]
    pub autopilot: bool,
    #[serde(default = "default_confidence")]
    pub autopilot_confidence: f64,
    /// 끝난 할 일 규칙 정리 주기(시간). 0 이면 별도 주기 없이 수집 뒤 한 바퀴에서만
    #[serde(default = "default_close_hours")]
    pub close_hours: u64,
}

fn default_close_hours() -> u64 {
    1
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemorySection {
    pub enabled: bool,
    pub index_max_chars: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentSection {
    /// explore 자식(읽기·검색만)을 낮은 단계로 시작해 실패·반복·정체 신호가 나면 한 단계씩 올린다 (`adaptive`)
    pub adaptive_effort: bool,
    /// explore 자식의 시작 단계. 세션 effort 가 이보다 낮거나 없으면 조절하지 않는다
    pub effort_floor: String,
    /// 올린 뒤 이 스텝 수만큼 신호가 없으면 한 단계 내린다 (1 이상)
    pub settle_steps: u32,
    /// explore 자식이 이 스텝 수를 넘기면 한 번 올린다 (0 = 끔)
    pub budget_steps: u64,
    /// weight light·normal 인 explore 자식의 모델을 측정 속도로 자동 고른다 (`model_speed`). 꺼져 있으면 언제나 세션 모델
    pub model_routing: bool,
    /// 속도를 비교하는 데 필요한 최소 표본 수 (1 이상)
    pub model_min_samples: u32,
    /// 후보 중앙값이 세션 모델 중앙값의 이 배율 이하여야 바꾼다 (0 보다 크고 1 이하)
    pub model_speed_ratio: f64,
    /// 비어 있지 않으면 explore light·normal 자식은 이 세션 provider 모델로 고정된다 (후보 검사 없이)
    pub explore_model: String,
    /// general 자식(light·normal)을 세션 effort 한 단계 아래에서 시작하게 한다 (`adaptive`)
    pub general_step_down: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpillSection {
    pub max_inline_chars: usize,
}

/// 응답 언어 일관성 가드 (`language.rs`). 사용자 프롬프트 언어와 다른 언어로 새는 답을 고쳐 쓰게 한다.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LanguageSection {
    /// 가드 켜기/끄기. 기본 켬.
    #[serde(default = "yes")]
    pub guard: bool,
    /// 코드 면제 밖 산문에서 프롬프트와 다른 문자가 이 수 이상이면 이탈 후보. 기본 2 (절대 개수 바닥).
    #[serde(default = "default_min_foreign")]
    pub min_foreign_chars: usize,
    /// 이탈로 보려면 다른 문자가 산문 전체 문자에서 이 비율 이상이어야 한다. 기본 0.3.
    /// 긴 한국어 답에 한자 두어 자 섞인 것(비율 ≈ 0)은 통과시켜 같은 답의 재작성·중복 출력을 막는다.
    /// 0이면 옛 절대 개수 동작(엄격). `min_foreign_chars` 바닥도 같이 넘겨야 이탈.
    #[serde(default = "default_min_foreign_ratio")]
    pub min_foreign_ratio: f64,
}

impl Default for LanguageSection {
    fn default() -> Self {
        Self { guard: true, min_foreign_chars: default_min_foreign(), min_foreign_ratio: default_min_foreign_ratio() }
    }
}

/// 작업 능력 보전 가드 (`integrity.rs`). 몰래 테스트·검증을 약화/삭제하거나 가드를 끄는 호출을 보류하고 소유자 카드로 보고한다.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntegritySection {
    /// 가드 켜기/끄기. 기본 켬.
    #[serde(default = "yes")]
    pub guard: bool,
}

impl Default for IntegritySection {
    fn default() -> Self {
        Self { guard: true }
    }
}

/// 비밀값 유출·외부 반출 가드 (`leak.rs`). 도구 결과의 비밀값을 가리고, 비밀값을 실은 바깥 호출은 거절, 외부 반출은 다시 묻는다.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeakSection {
    /// 켜기/끄기. 기본 켬.
    #[serde(default = "yes")]
    pub guard: bool,
}

impl Default for LeakSection {
    fn default() -> Self {
        Self { guard: true }
    }
}

/// 작업 완주 가드 (`work_tools.rs` WorkContinueHook). 연결된 할 일이 BUILD 인 작업 턴의 중간 종료를 한 번 막는다.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkSection {
    /// 가드 켜기/끄기. 기본 켬.
    #[serde(default = "yes")]
    pub continue_guard: bool,
}

impl Default for WorkSection {
    fn default() -> Self {
        Self { continue_guard: true }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VerificationGate {
    #[default]
    Off,
    Changed,
    Required,
}

/// 저장소 경로별 검증 게이트 설정 (`[[verification.projects]]`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerificationProject {
    pub id: String,
    pub path: String,
    #[serde(default)]
    pub gate: Option<VerificationGate>,
    #[serde(default)]
    pub checks: BTreeMap<String, String>,
    #[serde(default)]
    pub ignore_paths: Option<Vec<String>>,
}

/// 지문+영수증 기반 완료 게이트 설정 (`[verification]`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerificationSection {
    #[serde(default)]
    pub gate: VerificationGate,
    /// checks 가 비어 있을 때 저장소 유형에서 표준 검증 명령을 자동 감지 (기본 true)
    #[serde(default = "yes")]
    pub auto_detect: bool,
    #[serde(default)]
    pub checks: BTreeMap<String, String>,
    #[serde(default = "default_verification_ignore_paths")]
    pub ignore_paths: Vec<String>,
    #[serde(default)]
    pub projects: Vec<VerificationProject>,
}

impl Default for VerificationSection {
    fn default() -> Self {
        Self {
            gate: VerificationGate::Off,
            auto_detect: true,
            checks: BTreeMap::new(),
            ignore_paths: default_verification_ignore_paths(),
            projects: Vec::new(),
        }
    }
}

fn default_verification_ignore_paths() -> Vec<String> {
    vec!["*.md".into(), "docs/**".into(), ".agents/**".into(), "LICENSE".into()]
}

fn validate_verification(v: &VerificationSection) -> Result<(), ConfigError> {
    validate_checks("verification.checks", v.gate, &v.checks)?;
    let mut seen_ids = std::collections::BTreeSet::new();
    for p in &v.projects {
        if p.id.trim().is_empty() {
            return Err(ConfigError::Invalid("verification.projects entry id must not be empty".into()));
        }
        if !seen_ids.insert(&p.id) {
            return Err(ConfigError::Invalid(format!("duplicate verification.projects id: {}", p.id)));
        }
        if p.path.trim().is_empty() {
            return Err(ConfigError::Invalid(format!("verification.projects {} path must not be empty", p.id)));
        }
        validate_checks(&format!("verification.projects.{}.checks", p.id), p.gate.unwrap_or(v.gate), &p.checks)?;
    }
    Ok(())
}

fn validate_checks(scope: &str, gate: VerificationGate, checks: &BTreeMap<String, String>) -> Result<(), ConfigError> {
    if gate == VerificationGate::Required && checks.is_empty() {
        return Err(ConfigError::Invalid(format!("{scope}: gate=required requires at least one check")));
    }
    let mut seen_cmds = std::collections::BTreeSet::new();
    for (name, cmd) in checks {
        let valid_name = name.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
            && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
        if !valid_name {
            return Err(ConfigError::Invalid(format!(
                "{scope}: invalid check name '{name}' (lowercase letters, digits, '-' or '_')"
            )));
        }
        let norm = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
        if norm.is_empty() {
            return Err(ConfigError::Invalid(format!("{scope}.{name}: command must not be empty")));
        }
        if !seen_cmds.insert(norm) {
            return Err(ConfigError::Invalid(format!("{scope}.{name}: duplicate check command")));
        }
    }
    Ok(())
}

/// 턴 실행 방식 (`turn-cli-worker` 계획). worker=true 면 채팅 턴을 별도 CLI 워커 프로세스로 돌린다
/// (데몬 재시작에 턴이 죽지 않음). 기본 false = 데몬 내부 하네스(현행).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnSection {
    #[serde(default = "yes")]
    pub worker: bool,
}

impl Default for TurnSection {
    fn default() -> Self {
        Self { worker: true }
    }
}

fn default_min_foreign() -> usize {
    2
}

fn default_min_foreign_ratio() -> f64 {
    0.3
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderSection {
    pub id: String,
    /// 모델별 단가 (USD / 100만 토큰): `[입력, 출력, 캐시 읽기, 캐시 쓰기]`. `"*"` 는 나머지 모델.
    /// provider 가 비용을 알려 주면 그 값이 먼저다.
    #[serde(default)]
    pub prices: std::collections::BTreeMap<String, [f64; 4]>,
    /// http 형식에서 필수. CLI 형식(`claude-cli`·`opencode-cli`)은 쓰지 않는다.
    #[serde(default)]
    pub base_url: String,
    /// 키 값이 아니라 키가 든 환경변수 이름만 적는다.
    #[serde(default)]
    pub api_key_env: Option<String>,
    pub models: Vec<String>,
    pub timeout_secs: u64,
    #[serde(default)]
    pub max_tokens_field: Option<String>,
    #[serde(default)]
    pub stream_usage: Option<bool>,
    #[serde(default)]
    pub extra: Option<toml::Table>,
    /// wire 형식: `openai-chat`(기본) | `openai-responses` | `anthropic-messages`
    #[serde(default = "default_api")]
    pub api: String,
    #[serde(default = "default_window")]
    pub context_window: u64,
    /// 모델별 컨텍스트 창
    #[serde(default)]
    pub context_windows: std::collections::BTreeMap<String, u64>,
    /// 받아 온 목록에서 붙인 모델·창 (다시 받으면 이것만 바꾼다). 설정 파일에는 없다.
    #[serde(skip)]
    pub remote: (Vec<String>, Vec<String>),
    /// 받아 온 목록이 알려 준 모델별 출시 시각(epoch 초). 날짜를 믿을 수 있는 목록만 채운다. 설정 파일에는 없다.
    #[serde(skip)]
    pub created: std::collections::BTreeMap<String, u64>,
    /// 정렬하기 전 설정 목록 (순서 그대로, 첫 모델이 기본 모델). 설정 파일에는 없다.
    #[serde(skip)]
    pub configured: Vec<String>,
    /// 이 provider 의 기본 추론 강도
    #[serde(default)]
    pub effort: Option<String>,
    /// openai-chat 전용: `reasoning_effort` | `enable_thinking` | `ignore`
    #[serde(default)]
    pub effort_style: Option<String>,
    /// openai-chat 전용: `always`(기본, 모든 assistant 메시지에 reasoning_content) | `own` | `off`
    #[serde(default)]
    pub reasoning_passback: Option<String>,
    /// openai-responses 전용: 암호화된 추론을 받아 돌려줄지 (기본 true)
    #[serde(default)]
    pub encrypted_reasoning: Option<bool>,
    /// anthropic-messages 전용: max_tokens 기본값
    #[serde(default)]
    pub default_max_tokens: Option<u32>,
    /// anthropic-messages 전용: `budget`(기본, 호환 서버) | `adaptive`(Claude 4.6+)
    #[serde(default)]
    pub thinking_style: Option<String>,
    /// anthropic-messages 전용: 도구 입력 스트리밍 (`eager_input_streaming`)
    #[serde(default)]
    pub eager_tool_streaming: Option<bool>,
    /// anthropic-messages 전용: `both`(기본, x-api-key + Bearer) | `api_key`(x-api-key 만)
    #[serde(default)]
    pub auth: Option<String>,
    /// anthropic-messages 전용: 캐시 수명 `5m`(기본) | `1h`. 1h 는 쓰기가 기본 입력의 2배(5m 은 1.25배),
    /// 읽기는 같다. 5분 넘게 쉬었다 이어 쓰는 일이 잦으면 1h 가 싸다.
    #[serde(default)]
    pub cache_ttl: Option<String>,
    /// openai-chat·openai-responses: `prompt_cache_key` 값. chat 은 없으면 보내지 않고(호환 서버 보호),
    /// responses 는 없으면 `xita`. 빈 문자열이면 보내지 않는다.
    #[serde(default)]
    pub prompt_cache_key: Option<String>,
    /// 모델별로 body 에 더할 필드
    #[serde(default)]
    pub model_extra: std::collections::BTreeMap<String, toml::Table>,
    /// 모델별 beta 헤더
    #[serde(default)]
    pub model_betas: std::collections::BTreeMap<String, Vec<String>>,
    /// CLI 형식 전용: 실행 파일 (기본 `claude`·`opencode`)
    #[serde(default)]
    pub command: Option<String>,
    /// claude-cli·opencode-cli·agy-cli 전용: 덧붙일 인자
    #[serde(default)]
    pub cli_args: Vec<String>,
    /// opencode-cli 전용: opencode 쪽 provider id (기본 `opencode` = Zen)
    #[serde(default)]
    pub cli_provider: Option<String>,
    /// 모델 목록을 실행 중에 받아오는 카탈로그 (`opencode-free`). 받아오기 전에는 `models` 를 쓴다.
    #[serde(default)]
    pub catalog: Option<String>,
    /// `/connect` 로 만든 프로필의 종류 (프리셋 id). 손으로 쓴 행에는 없다.
    #[serde(default)]
    pub preset: Option<String>,
}

pub const APIS: [&str; 6] =
    ["openai-chat", "openai-responses", "anthropic-messages", "claude-cli", "opencode-cli", "agy-cli"];

/// 로컬 CLI 를 실행하는 형식 (base_url·API 키가 없다)
pub fn is_cli_api(api: &str) -> bool {
    api == "claude-cli" || api == "opencode-cli" || api == "agy-cli"
}

fn default_harness_dirs() -> Vec<PathBuf> {
    vec![PathBuf::from("harness")]
}

fn default_project_skill_dirs() -> Vec<String> {
    vec![".agents/skills".into(), ".claude/skills".into()]
}

fn default_api() -> String {
    APIS[0].into()
}

fn default_window() -> u64 {
    131_072
}

impl ProviderSection {
    /// 모델을 따로 고르지 않았을 때 쓰는 기본 모델: 설정 목록의 첫 모델 (목록을 최신순으로 정렬해도 그대로)
    pub fn default_model(&self) -> Option<&str> {
        self.configured.first().or_else(|| self.models.first()).map(String::as_str)
    }

    pub fn window_for(&self, model: &str) -> u64 {
        self.context_windows.get(model).copied().unwrap_or(self.context_window)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{path}: {message}")]
    Parse { path: String, message: String },
    #[error("{0}")]
    Invalid(String),
    #[error("{path}: {source}")]
    Io { path: String, source: std::io::Error },
}

#[derive(Debug, Clone)]
pub struct Layers {
    pub home: PathBuf,
    pub profile: Option<String>,
    pub patches: Vec<PathBuf>,
}

pub fn home() -> PathBuf {
    std::env::var_os("XITA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".xita"))
}

/// 합친 원본 TOML (`xita config` 로 그대로 보여준다).
pub fn merged(layers: &Layers) -> Result<Value, ConfigError> {
    let mut v: Value = DEFAULT_TOML
        .parse::<toml::Table>()
        .map(Value::Table)
        .map_err(|e| ConfigError::Parse { path: "<builtin>".into(), message: e.to_string() })?;
    // providers.toml: `xita connect` 가 관리하는 층. 손으로 쓴 config.toml 위, 프로필·패치 아래.
    let mut files = vec![layers.home.join("config.toml"), layers.home.join(crate::connect::FILE)];
    if let Some(p) = &layers.profile {
        let f = layers.home.join("profiles").join(format!("{p}.toml"));
        if !f.exists() {
            return Err(ConfigError::Invalid(format!("profile not found: {}", f.display())));
        }
        files.push(f);
    }
    for p in &layers.patches {
        if !p.exists() {
            return Err(ConfigError::Invalid(format!("patch not found: {}", p.display())));
        }
        files.push(p.clone());
    }
    for f in files {
        if !f.exists() {
            continue;
        }
        let text =
            std::fs::read_to_string(&f).map_err(|source| ConfigError::Io { path: f.display().to_string(), source })?;
        let layer = text
            .parse::<toml::Table>()
            .map_err(|e| ConfigError::Parse { path: f.display().to_string(), message: e.to_string() })?;
        merge(&mut v, Value::Table(layer));
    }
    Ok(v)
}

pub fn load(layers: &Layers) -> Result<Config, ConfigError> {
    let v = merged(layers)?;
    let mut cfg: Config = v
        .try_into()
        .map_err(|e: toml::de::Error| ConfigError::Parse { path: "<merged>".into(), message: e.to_string() })?;
    validate(&cfg)?;
    // 실행 중에 받아 둔 모델 목록 (opencode 무료 모델, HTTP provider 의 /models)
    crate::opencode_free::apply(&mut cfg, &layers.home);
    crate::remote_models::apply(&mut cfg, &layers.home);
    Ok(cfg)
}

fn validate(cfg: &Config) -> Result<(), ConfigError> {
    for a in &cfg.approval.require {
        if !xita_domain::approvals::ACTIONS.contains(&a.as_str()) {
            return Err(ConfigError::Invalid(format!(
                "approval.require: unknown action {a} (known: {})",
                xita_domain::approvals::ACTIONS.join(", ")
            )));
        }
    }
    if cfg.approval.expire_hours == 0 {
        return Err(ConfigError::Invalid("approval.expire_hours must be at least 1".into()));
    }
    validate_verification(&cfg.verification)?;
    if xita_llm::Effort::parse(&cfg.subagent.effort_floor).is_none() {
        return Err(ConfigError::Invalid("subagent.effort_floor must be none|low|medium|high|xhigh|max|ultra".into()));
    }
    if cfg.subagent.settle_steps == 0 {
        return Err(ConfigError::Invalid("subagent.settle_steps must be at least 1".into()));
    }
    if cfg.subagent.model_min_samples == 0 {
        return Err(ConfigError::Invalid("subagent.model_min_samples must be at least 1".into()));
    }
    if !(cfg.subagent.model_speed_ratio > 0.0 && cfg.subagent.model_speed_ratio <= 1.0) {
        return Err(ConfigError::Invalid("subagent.model_speed_ratio must be greater than 0 and at most 1".into()));
    }
    for e in &cfg.fallback.chain {
        let Some((p, m)) = e.split_once('/').filter(|(p, m)| !p.is_empty() && !m.is_empty()) else {
            return Err(ConfigError::Invalid(format!("fallback.chain entry must be provider/model: {e}")));
        };
        // 모델 목록은 불러온 뒤 붙는 provider(opencode 무료·/models)가 있어 provider 만 검사한다
        if !cfg.providers.iter().any(|x| x.id == p) {
            return Err(ConfigError::Invalid(format!("fallback.chain provider {p} is not defined ({p}/{m})")));
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    for p in &cfg.providers {
        if !seen.insert(&p.id) {
            return Err(ConfigError::Invalid(format!("duplicate provider id: {}", p.id)));
        }
        if p.models.is_empty() {
            return Err(ConfigError::Invalid(format!("provider {} has no models", p.id)));
        }
        if !(is_cli_api(&p.api) || p.base_url.starts_with("http://") || p.base_url.starts_with("https://")) {
            return Err(ConfigError::Invalid(format!("provider {} base_url must be http(s)", p.id)));
        }
        if let Some(c) = &p.catalog
            && c != crate::opencode_free::CATALOG
        {
            return Err(ConfigError::Invalid(format!("provider {} catalog must be opencode-free", p.id)));
        }
        if let Some(s) = &p.reasoning_passback
            && !["always", "own", "off"].contains(&s.as_str())
        {
            return Err(ConfigError::Invalid(format!("provider {} reasoning_passback must be always|own|off", p.id)));
        }
        if let Some(s) = &p.thinking_style
            && !["budget", "adaptive"].contains(&s.as_str())
        {
            return Err(ConfigError::Invalid(format!("provider {} thinking_style must be budget|adaptive", p.id)));
        }
        if let Some(s) = &p.auth
            && !["both", "api_key"].contains(&s.as_str())
        {
            return Err(ConfigError::Invalid(format!("provider {} auth must be both|api_key", p.id)));
        }
        if let Some(s) = &p.cache_ttl
            && !["5m", "1h"].contains(&s.as_str())
        {
            return Err(ConfigError::Invalid(format!("provider {} cache_ttl must be 5m|1h", p.id)));
        }
        if !APIS.contains(&p.api.as_str()) {
            return Err(ConfigError::Invalid(format!("provider {} api must be one of {}", p.id, APIS.join(", "))));
        }
        if let Some(e) = &p.effort
            && xita_llm::Effort::parse(e).is_none()
        {
            return Err(ConfigError::Invalid(format!(
                "provider {} effort must be none|low|medium|high|xhigh|max|ultra",
                p.id
            )));
        }
        if let Some(s) = &p.effort_style
            && !["reasoning_effort", "enable_thinking", "ignore"].contains(&s.as_str())
        {
            return Err(ConfigError::Invalid(format!("provider {} effort_style is invalid: {s}", p.id)));
        }
        if p.context_window == 0 || p.context_windows.values().any(|&w| w == 0) {
            return Err(ConfigError::Invalid(format!("provider {} context window must be > 0", p.id)));
        }
    }
    if !cfg.default_provider.is_empty() && !seen.contains(&cfg.default_provider) {
        return Err(ConfigError::Invalid(format!("default_provider {} is not defined", cfg.default_provider)));
    }
    let mut mcp_ids = std::collections::HashSet::new();
    for m in &cfg.mcp {
        if !mcp_ids.insert(m.id.as_str()) {
            return Err(ConfigError::Invalid(format!("duplicate mcp id: {}", m.id)));
        }
        if m.command.is_empty() == m.url.is_none() {
            return Err(ConfigError::Invalid(format!("mcp {}: set either command (stdio) or url (http)", m.id)));
        }
    }
    if crate::permissions::Mode::parse(&cfg.tools.mode).is_none() {
        return Err(ConfigError::Invalid(format!("tools.mode must be auto, ask or plan (got {})", cfg.tools.mode)));
    }
    if cfg.portfolio.recent_commits == 0 {
        return Err(ConfigError::Invalid("portfolio.recent_commits must be > 0".into()));
    }
    if cfg.loop_.max_parallel == 0 {
        return Err(ConfigError::Invalid("loop.max_parallel must be > 0".into()));
    }
    if let Some(e) = &cfg.effort
        && xita_llm::Effort::parse(e).is_none()
    {
        return Err(ConfigError::Invalid("effort must be none|low|medium|high|xhigh|max|ultra".into()));
    }
    if !(0.0..0.9).contains(&cfg.context.retain_ratio) {
        return Err(ConfigError::Invalid("context.retain_ratio must be within 0..0.9".into()));
    }
    if !(0.5..=0.95).contains(&cfg.context.threshold_ratio) {
        return Err(ConfigError::Invalid("context.threshold_ratio must be within 0.5..=0.95".into()));
    }
    if !(0.0..=1.0).contains(&cfg.retry.jitter) {
        return Err(ConfigError::Invalid("retry.jitter must be within 0..=1".into()));
    }
    if cfg.language.min_foreign_chars < 1 {
        return Err(ConfigError::Invalid("language.min_foreign_chars must be at least 1".into()));
    }
    if !(0.0..=1.0).contains(&cfg.language.min_foreign_ratio) {
        return Err(ConfigError::Invalid("language.min_foreign_ratio must be within 0..=1".into()));
    }
    Ok(())
}

pub fn merge(base: &mut Value, overlay: Value) {
    match (base, overlay) {
        (Value::Table(b), Value::Table(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(existing) => merge(existing, v),
                    None => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (Value::Array(b), Value::Array(o)) if is_rows(b) && is_rows(&o) => {
            for row in o {
                let id = row.get("id").cloned();
                match b.iter_mut().find(|r| r.get("id") == id.as_ref()) {
                    Some(slot) => *slot = row,
                    None => b.push(row),
                }
            }
        }
        (b, o) => *b = o,
    }
}

fn is_rows(a: &[Value]) -> bool {
    !a.is_empty() && a.iter().all(|r| r.get("id").and_then(Value::as_str).is_some())
}

pub fn resolve_path(home: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() { p.to_path_buf() } else { home.join(p) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("xita-cfg-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(p.join("profiles")).unwrap();
        p
    }

    #[test]
    fn builtin_defaults_are_valid() {
        let cfg = load(&Layers { home: tmp(), profile: None, patches: vec![] }).unwrap();
        assert_eq!(cfg.default_provider, "", "새로 설치하면 고른 모델 없음");
        assert!(cfg.providers.is_empty(), "내장 provider 없음 (connect 한 것만)");
        let presets: toml::Table = PRESET_ROWS.parse().unwrap();
        let rows = presets["providers"].as_array().unwrap();
        assert!(rows.iter().all(|r| r["id"].as_str() != Some("lite")), "특정 서버 행 없음");
    }

    #[test]
    fn rows_replace_by_id_and_append_new() {
        let home = tmp();
        std::fs::write(
            home.join("config.toml"),
            "[[providers]]\nid = \"lite\"\nbase_url = \"http://lite:4000/v1\"\napi_key_env = \"LITELLM_API_KEY\"\nmodels = [\"q\"]\ntimeout_secs = 180\n",
        )
        .unwrap();
        std::fs::write(
            home.join("profiles/fast.toml"),
            "default_provider = \"local\"\n[loop]\nmax_steps = 4\n\n[[providers]]\nid = \"lite\"\nbase_url = \"http://other:4000/v1\"\nmodels = [\"x\"]\ntimeout_secs = 5\n\n[[providers]]\nid = \"local\"\nbase_url = \"http://127.0.0.1:1/v1\"\nmodels = [\"y\"]\ntimeout_secs = 5\n",
        )
        .unwrap();
        let cfg = load(&Layers { home, profile: Some("fast".into()), patches: vec![] }).unwrap();
        assert_eq!(cfg.loop_.max_steps, 4);
        assert_eq!(cfg.loop_.max_parallel, 10, "다른 key 는 유지");
        let lite = cfg.providers.iter().find(|p| p.id == "lite").unwrap();
        assert_eq!(lite.base_url, "http://other:4000/v1");
        assert_eq!(lite.api_key_env, None, "row 는 통째로 교체");
        assert_eq!(cfg.providers.last().unwrap().id, "local");
    }

    #[test]
    fn misconfiguration_fails_loud() {
        let home = tmp();
        std::fs::write(home.join("config.toml"), "default_provider = \"nope\"\n").unwrap();
        assert!(matches!(load(&Layers { home, profile: None, patches: vec![] }), Err(ConfigError::Invalid(_))));

        let home = tmp();
        std::fs::write(home.join("config.toml"), "typo_key = 1\n").unwrap();
        assert!(matches!(load(&Layers { home, profile: None, patches: vec![] }), Err(ConfigError::Parse { .. })));

        let home = tmp();
        assert!(load(&Layers { home, profile: Some("missing".into()), patches: vec![] }).is_err());
    }

    /// `[subagent]` 의 모델 라우팅 키: 기본값과 검증 (2026-11-25)
    #[test]
    fn subagent_model_routing_keys_have_defaults_and_fail_loud() {
        let layers = |home: PathBuf| Layers { home, profile: None, patches: vec![] };
        let s = &load(&layers(tmp())).unwrap().subagent;
        assert!(!s.model_routing && s.general_step_down, "기본: 자동 선택 꺼짐 · general 한 단계 아래는 켜짐");
        assert_eq!((s.model_min_samples, s.model_speed_ratio, s.explore_model.as_str()), (30, 0.85, ""));
        for (body, want) in [
            ("model_min_samples = 0\n", "subagent.model_min_samples must be at least 1"),
            ("model_speed_ratio = 0\n", "subagent.model_speed_ratio must be greater than 0 and at most 1"),
            ("model_speed_ratio = 1.5\n", "subagent.model_speed_ratio must be greater than 0 and at most 1"),
            ("model_speed_ratio = nan\n", "subagent.model_speed_ratio must be greater than 0 and at most 1"),
        ] {
            let home = tmp();
            std::fs::write(home.join("config.toml"), format!("[subagent]\n{body}")).unwrap();
            let err = load(&layers(home)).unwrap_err().to_string();
            assert!(err.contains(want), "{body} -> {err}");
        }
        // 모르는 키와 다른 형은 parse 단계에서 거절된다
        for body in [
            "[subagent]\nmodel_route = true\n",
            "[subagent]\ngeneral_step_down = \"yes\"\n",
            "[subagent]\nmodel_min_samples = -1\n",
        ] {
            let home = tmp();
            std::fs::write(home.join("config.toml"), body).unwrap();
            assert!(matches!(load(&layers(home)), Err(ConfigError::Parse { .. })), "{body}");
        }
        // 적힌 값만 바뀌고 나머지는 기본값 그대로다
        let home = tmp();
        std::fs::write(
            home.join("config.toml"),
            "[subagent]\nmodel_routing = false\nmodel_min_samples = 5\nmodel_speed_ratio = 1.0\nexplore_model = \"haiku\"\
             \ngeneral_step_down = true\n",
        )
        .unwrap();
        let s = load(&layers(home)).unwrap().subagent;
        assert!(!s.model_routing && s.general_step_down && s.adaptive_effort);
        assert_eq!((s.model_min_samples, s.model_speed_ratio, s.explore_model.as_str()), (5, 1.0, "haiku"));
        assert_eq!(s.effort_floor, "low", "같은 표의 다른 키는 기본값");
    }
}
