//! 섹션별 모델 — 자가 관리의 각 일(코드 리뷰·경쟁 앱 조사·새 제품 발굴 …)에 쓸 모델과 웹 조사용 Aside.
//!
//! /* 섹션별 모델 (새)
//!  * 변경 전 정책: 자가 관리의 모든 AI 일(할 일 정리·리뷰·코드 리뷰·경쟁 앱·새 제품)과 기획 위저드가 분석 모델 하나
//!  *   (`[portfolio] advice_provider/model`)를 썼다. 웹 조사는 Play 페이지·GitHub·HN 을 직접 읽는 것뿐이었다.
//!  * 변경 후 정책: `[portfolio.models]` 에 섹션마다 `provider/model` 을 정할 수 있다. 정한 섹션은 그 모델 → 분석 모델 → 모델 대체 순서,
//!  *   안 정한 섹션은 분석 모델 → 대체 순서. 웹 조사(경쟁 앱·새 제품)는 `[portfolio.aside]` 가 켜져 있고 `aside` CLI 가 있으면
//!  *   Aside 브라우저 에이전트에게 맡긴다 (모델·생각 깊이 지정 가능, 기본은 설치돼 있으면 켬).
//!  * 변경 이유: 코드 리뷰·검색·제안은 맞는 모델이 다르다 (소유자 요청 2026-11-03).
//!  * 영향 범위: 자가 관리와 기획 위저드가 고르는 모델. 정하지 않으면 지금과 같다. */

use std::path::{Path, PathBuf};

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use xita_harness::config;
use xita_harness::settings;

use super::{ask_effort, fail, layers};
use crate::Shared;

/// (id, 이름, 설명)
pub const SECTIONS: &[(&str, &str, &str)] = &[
    ("judge", "할 일 정리", "열린 할 일이 이미 끝났거나 필요 없어졌는지 커밋·스토어 기록으로 판정"),
    ("reviews", "리뷰 → 할 일", "낮은 별점 리뷰를 개선 할 일로"),
    ("code_review", "코드 리뷰", "새 커밋 변경분에서 결함 찾기 — 코드를 잘 읽는 모델"),
    (
        "issues",
        "이슈 정리",
        "GitHub·Linear 의 열린 이슈에서 중복·오래된 것·우선순위를 정리하고 중요한 것을 할 일로 (이슈는 읽기만)",
    ),
    ("research", "경쟁 앱 조사", "제품 문서로 성격을 파악하고, 찾은 경쟁 제품과 비교해 할 일 제안"),
    ("growth", "성장 담당", "유입·전환·판매 수치로 병목을 진단하고 마케팅·스토어 문구·가격 제안을 바로 쓸 초안과 함께"),
    ("discover", "새 제품 발굴", "트렌드·스토어·경쟁 조사에서 새 제품 아이디어"),
    ("planning", "기획 위저드", "새 제품 기획 대화"),
    ("marketing", "마케팅 콘텐츠", "제품 마케팅 탭의 콘텐츠 만들기 — 채널별 글·이미지·영상 초안"),
    (
        "review",
        "검수",
        "보고함에서 맡긴 작업이 코드를 바꾸면, 새 세션이 요청과 변경만 보고 확인하고 재현되는 문제를 되돌려 보냅니다",
    ),
    ("triage", "정리 담당", "조사원들의 제안을 모아 겹치는 것을 합치고, 이미 있는 할 일과 겹치면 뺀다"),
];

/* 섹션별 추천 모델 (새)
 * 변경 전 정책: 섹션별 모델 칸은 고르지 않으면 '분석 모델 따라가기'만 보였고, 어떤 모델이 맞는지 알려 주지 않았다.
 * 변경 후 정책: 섹션마다 선호 순서(모델 이름)와 이유를 둔다. 연결된 provider 중 처음 맞는 모델을 추천으로 보여 주고,
 *   메뉴 맨 위에서 바로 고를 수 있다. 맞는 모델이 없으면 이유만 보인다. 추천은 보여 주기만 하고 저절로 정하지는 않는다.
 * 변경 이유: 소유자 요청 (2026-11-03) — 섹션 성격에 맞는 모델을 바로 알 수 있게.
 * 영향 범위: `GET /v1/portfolio/models` 응답의 `recommended`·`why`. 저장되는 값과 모델 선택 순서는 그대로. */
/* 추천은 계열로 적고 최신을 고른다 (변경, 2026-12-28)
 * 변경 전 정책: 추천을 모델 이름(claude-opus-5-5 등)으로 적어, 새 버전이 연결돼 있어도 옛 버전을 추천했다.
 * 변경 후 정책: 계열(`claude-opus`, `qwen-max`)로 적고 연결된 provider 전체에서 그 계열의 가장 높은 버전을 고른다. 버전이 같으면
 *   provider 순서, 그 안에서는 목록 순서(새 모델부터)다. `-preview`·`-flash` 처럼 이름이 다른 것은 다른 계열이다.
 * 변경 이유: 모델이 새로 나올 때마다 추천이 뒤처졌다 (사용자 요청 2026-12-28).
 * 영향 범위: 설정 화면의 추천 표시와, 모델을 안 고른 검수가 쓰는 모델. 직접 고른 섹션 모델은 그대로. */
/// (섹션 id, 선호 계열 순서, 이유)
const RECOMMEND: &[(&str, &[&str], &str)] = &[
    ("judge", &["claude-haiku", "claude-sonnet", "glm", "qwen-flash"], "끝남·불필요 판정만 해서 빠르고 싼 모델로 충분"),
    ("reviews", &["claude-sonnet", "glm", "qwen-plus", "claude-haiku"], "리뷰를 읽고 할 일로 옮기는 중간 난도"),
    (
        "code_review",
        // 정답을 아는 변경 3개로 잰 순서 (2026-12-28, medium): 결함은 다 찾았고, 문제없는 변경에 낸 사소한 지적은
        // opus·sonnet 5.6 이 0건, 다른 계열은 1~4건이었다. deepseek-pro 는 느려서 뒤에 둔다. fable 은 재지 않았다
        &["claude-opus", "claude-sonnet", "claude-fable", "glm", "deepseek-pro"],
        "변경분을 깊게 읽되 사소한 지적으로 할 일을 늘리지 않아야 해서 최상위급",
    ),
    (
        "issues",
        &["claude-sonnet", "glm", "qwen-plus", "claude-opus"],
        "이슈가 많아도 묶고 순위 매기는 일이라 중간급이면 충분",
    ),
    (
        "research",
        &["claude-opus", "claude-sonnet", "qwen-max", "glm"],
        "문서로 제품 성격을 파악하고 후보를 가려야 해서 상위급",
    ),
    (
        "growth",
        &["claude-opus", "claude-sonnet", "qwen-max", "glm"],
        "매출 제안과 스토어 문구의 질이 결과를 좌우해서 상위급",
    ),
    ("discover", &["claude-opus", "claude-sonnet", "qwen-max", "glm"], "아이디어 품질이 모델 따라 크게 갈려서 상위급"),
    ("planning", &["claude-opus", "claude-sonnet", "qwen-max", "glm"], "기획 대화는 긴 맥락을 다뤄서 상위급"),
    (
        "marketing",
        &["claude-sonnet", "claude-opus", "glm", "qwen-max"],
        "문장의 질과 사실 확인이 결과를 좌우하고 렌더 도구를 여러 번 부르는 긴 작업이라 상위급, 비용을 생각해 중상위부터",
    ),
    (
        "review",
        &["claude-opus", "glm", "qwen-max", "deepseek-pro", "claude-sonnet"],
        "가벼운 모델은 틀린 것도 확인했다고 하기 쉬워 최상위급. 만든 모델과 다른 계열이 좋다",
    ),
    (
        "triage",
        &["claude-opus", "claude-sonnet", "qwen-max", "glm"],
        "한 바퀴에 한 번, 합치기·빼기 판단이 결과를 좌우해서 상위급",
    ),
];

/// 모델 이름 → (계열, 버전). `claude-opus-5-6` → (`claude-opus`, [5, 6]), `deepseek-v4.1-flash-1214` → (`deepseek-flash`, [4, 1]).
/// 네 자리 이상 숫자는 날짜라 버전으로 보지 않는다
fn line_of(model: &str) -> (String, Vec<u32>) {
    let name = model.rsplit('/').next().unwrap_or(model).to_ascii_lowercase();
    let (mut words, mut version): (Vec<&str>, Vec<u32>) = (Vec::new(), Vec::new());
    for part in name.split('-') {
        let at = part.find(|c: char| c.is_ascii_digit()).unwrap_or(part.len());
        let (word, digits) = part.split_at(at);
        let nums: Option<Vec<u32>> = digits.split('.').map(|n| n.parse().ok()).collect();
        match nums {
            Some(n) => {
                if !word.is_empty() && word != "v" {
                    words.push(word);
                }
                if digits.len() < 4 || digits.contains('.') {
                    version.extend(n);
                }
            }
            None => words.push(part),
        }
    }
    (words.join("-"), version)
}

/// 연결된 provider 에서 그 계열의 최신 모델 (provider, model)
fn newest(cfg: &config::Config, line: &str) -> Option<(String, String)> {
    let mut best: Option<(Vec<u32>, String, String)> = None;
    for p in &cfg.providers {
        for m in &p.models {
            let (l, v) = line_of(m);
            if l == line && best.as_ref().is_none_or(|(b, ..)| v > *b) {
                best = Some((v, p.id.clone(), m.clone()));
            }
        }
    }
    best.map(|(_, p, m)| (p, m))
}

/* Aside 모델 목록 (새)
 * 변경 전 정책: Aside 모델은 글자로 직접 적어야 했다.
 * 변경 후 정책: Aside 가 주는 모델(`aside/<id>`, 2026-11-03 이 계정에서 확인) 중에서 고른다. 목록에 없는 값이 저장돼 있으면 그 값도 보인다.
 * 변경 이유: 소유자 요청 — Aside 모델도 고를 수 있게. aside CLI 에는 모델 목록 명령이 없어 데몬이 목록을 든다.
 * 영향 범위: 설정 화면의 Aside 모델 칸. `aside exec --model` 에 넘기는 값의 형식은 그대로. */
pub const ASIDE_MODELS: &[&str] = &[
    "aside/claude-sonnet-5-6",
    "aside/claude-opus-5-6",
    "aside/claude-sonnet-5",
    "aside/claude-opus-5-5",
    "aside/claude-fable-5-1",
    "aside/claude-haiku-5-5",
    "aside/gpt-6.1-sol",
    "aside/gpt-6-luna",
    "aside/gemini-4-argon",
    "aside/gemini-3.8-flash",
    "aside/grok-4.7",
    "aside/glm-5.3",
    "aside/kimi-k2.7-code",
];
/* 웹 조사 추천 (변경, 2026-12-29)
 * 변경 전 정책: Sonnet 5 를 추천했다.
 * 변경 후 정책: Sonnet 5.6 을 추천하고, 목록에 Sonnet·Opus 5.6 을 더했다. 전에 고를 수 있던 모델은 그대로 남는다.
 * 변경 이유: Aside 가 5.6 을 준다 (사용자 요청 2026-12-29). Aside 는 모르는 모델 이름에도 오류 없이 답하므로, 새 이름은 Aside 의 제공 목록에서 확인하고 넣는다.
 * 영향 범위: 설정 화면의 Aside 추천 표시와 모델 칸. 저장된 값은 바꾸지 않는다. */
/// 웹 조사 추천 — 페이지를 여러 번 오가는 긴 조사라 속도와 품질의 균형
pub const ASIDE_RECOMMENDED: &str = "aside/claude-sonnet-5-6";

/// 직접 입력 안내 (예시는 `aside exec --help` 의 공식 예시 형식)
pub const ASIDE_MODEL_HINT: &str =
    "Aside 에 연결한 provider 이름/모델 id 로 적습니다. 예: openai/gpt-5.6-sol · aside/claude-sonnet-5 (공백 없이)";

/* Aside 모델 직접 입력 검사 (새, 2026-12-09)
 * 변경 전 정책: Aside 모델 값은 검사 없이 저장했다 — 잘못 적으면 저장은 되고, 나중에 웹 조사가 돌 때 aside 가 실패했다.
 * 변경 후 정책: 빈 값(Aside 기본) · `모델 id` · `provider/모델 id` 만 받는다. 각 부분은 영문·숫자·`.`·`_`·`-`·`:`·`@`·`+` 이고
 *   공백·빈 부분(`openai/`·`/gpt`·`a//b`)은 거절하며, 거절 메시지에 올바른 예시를 싣는다.
 * 변경 이유: 고정 목록 밖의 모델(Aside 에 연결한 다른 provider)을 앱·웹에서 직접 입력하게 하면서 (사용자 2026-12-09).
 * 영향 범위: PUT /v1/portfolio/models 의 aside.model. 목록의 기존 값·빈 값은 그대로 통과한다. */
pub fn aside_model_ok(m: &str) -> bool {
    if m.is_empty() {
        return true;
    }
    let part = |p: &str| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || ".-_:@+".contains(c));
    // 모델 id 안에 / 가 들어가는 provider(openrouter/anthropic/…)가 있어 개수는 막지 않는다
    m.split('/').all(part)
}

/// 섹션 추천 (연결된 provider 중 처음 맞는 provider/model, 이유)
fn recommend(cfg: Option<&config::Config>, section: &str) -> (Option<String>, &'static str) {
    let Some((_, prefs, why)) = RECOMMEND.iter().find(|(id, ..)| *id == section) else {
        return (None, "");
    };
    let pick = cfg.and_then(|cfg| prefs.iter().find_map(|l| newest(cfg, l)));
    (pick.map(|(p, m)| format!("{p}/{m}")), why)
}

/// 만든 회사가 같은 묶음 (`claude-opus-5-5` → `claude`, `qwen3.8-max` → `qwen`)
fn family(model: &str) -> String {
    let name = model.rsplit('/').next().unwrap_or(model);
    name.chars().take_while(|c| c.is_ascii_alphabetic()).collect::<String>().to_ascii_lowercase()
}

/// 섹션 선호 순서에서 `made` 와 계열이 다른 연결된 모델
pub fn other_family(cfg: &config::Config, section: &str, made: &str) -> Option<(String, String)> {
    let (_, prefs, _) = RECOMMEND.iter().find(|(id, ..)| *id == section)?;
    prefs.iter().filter(|l| family(l) != family(made)).find_map(|l| newest(cfg, l))
}

/// 자동 조사와 상관없이 도는 섹션 — 자동 조사를 꺼도 켜져 있고, 스위치로 따로 끈다. (id, 모델을 안 골랐을 때의 말)
const STANDALONE: &[(&str, &str)] = &[("review", "자동 (만든 모델과 다른 계열)")];

/* 섹션 켜기·끄기, 자동 조사 전체 끄기 (새)
 * 변경 전 정책: 자가 관리의 섹션은 모두 늘 돌았다. 전체를 끄려면 config.toml `[portfolio] autopilot = false` 를 직접 고쳐야 했고,
 *   그러면 스토어 기준 출시·버전 맞추기까지 멈췄다.
 * 변경 후 정책: settings.toml `[portfolio] sections_off` 에 든 섹션은 돌지 않는다 (정리 담당을 끄면 AI 합치기 없이 같은 열쇠·출처별 상한만).
 *   `auto_research = false` 면 섹션 전부(크래시·조언 제안 포함)를 건너뛰고 출시·버전 맞추기만 한다. 기획 위저드는 직접 여는 것이라 끄는 대상이 아니다.
 * 변경 이유: 소유자 요청 (2026-11-03) — 안 쓰는 섹션을 끄고, 자동 조사를 아예 끌 수 있게.
 * 영향 범위: 자가 관리 한 바퀴가 돌리는 섹션. 기본(값 없음)은 모두 켬이라 지금과 같다. */
/// 끄고 켤 수 없는 섹션 (직접 여는 것). 마케팅 콘텐츠는 화면에서 만들 때만 돈다 (2026-12-24)
const ALWAYS_ON: &[&str] = &["planning", "marketing"];

/// 이 섹션을 이번 바퀴에 돌리나 (자동 조사 전체 + 섹션 스위치)
pub fn section_on(s: &settings::PortfolioSettings, section: &str) -> bool {
    ALWAYS_ON.contains(&section) || (s.auto_research != Some(false) && !s.sections_off.iter().any(|x| x == section))
}

pub const EFFORTS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max", "ultrabrowse"];

/// 섹션에 고를 수 있는 생각 깊이 (모델이 지원하지 않으면 하네스가 한 단계씩 낮춘다)
pub const SECTION_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

pub fn routes() -> Router<Shared> {
    Router::new().route("/v1/portfolio/models", get(models_get).put(models_put))
}

fn split(v: &str) -> Option<(String, String)> {
    let (p, m) = v.trim().split_once('/')?;
    (!p.is_empty() && !m.is_empty()).then(|| (p.to_string(), m.to_string()))
}

/// 섹션에 정한 모델 (없으면 None — 분석 모델을 따른다)
pub fn section_model(home: &Path, section: &str) -> Option<(String, String)> {
    settings::load(home).portfolio.models.get(section).and_then(|v| split(v))
}

/* 섹션별 생각 깊이 (새, 2026-12-23)
 * 변경 전 정책: 섹션마다 모델만 정할 수 있고, 생각 깊이는 늘 마지막에 쓴 값(→ provider 기본)을 따랐다. 채팅에서 바꾼 값이 자동 조사까지 바꿨다.
 * 변경 후 정책: `[portfolio.efforts]` 에 섹션마다 생각 깊이를 정할 수 있다. 정한 섹션은 섹션 모델·분석 모델·대체 모델 모두 그 값으로 묻는다.
 *   호출자가 모델이나 effort 를 직접 고르면 그쪽이 먼저다.
 * 변경 이유: 일마다 알맞은 깊이가 다르고, 상위 모델을 필요한 만큼만 쓰게 (사용자 요청 2026-12-23).
 * 영향 범위: 값을 정한 섹션만. 없으면 전과 같다. */
/* 섹션 기본 생각 깊이 (변경, 2026-12-28)
 * 변경 전 정책: 정하지 않은 섹션은 채팅에서 마지막에 쓴 값을 따랐다. 채팅을 high 로 쓰면 단순 판정까지 high 로 돌았다.
 * 변경 후 정책: 정하지 않은 섹션은 섹션 기본값을 쓴다 — 할 일 정리는 low, 나머지는 medium. 직접 정한 값이 먼저다. 기획 위저드도
 *   이 값을 쓴다(전에는 설정에서 정해도 쓰지 않았다). 그 기획에서 따로 고른 값이 있으면 그것이 먼저다.
 * 변경 이유: 정답을 아는 문제로 재니 low·medium·high 가 결함을 똑같이 찾았다. 최신 Claude 의
 *   공식 권장값도 medium 이다 (사용자 요청 2026-12-28).
 * 영향 범위: 자가 관리·기획·마케팅·검수·조언의 생각 깊이. 채팅과 작업 터미널은 그대로. */
pub const DEFAULT_EFFORT: &str = "medium";

/// 섹션 기본값
pub fn default_effort(section: &str) -> &'static str {
    match section {
        "judge" => "low",
        _ => DEFAULT_EFFORT,
    }
}

/// 섹션에 쓸 생각 깊이 (정한 값 → 섹션 기본값)
pub fn effort_name(home: &Path, section: &str) -> String {
    let set = settings::load(home).portfolio.efforts.get(section).cloned();
    set.filter(|e| xita_llm::Effort::parse(e).is_some()).unwrap_or_else(|| default_effort(section).to_string())
}

pub fn section_effort(home: &Path, section: &str) -> Option<xita_llm::Effort> {
    xita_llm::Effort::parse(&effort_name(home, section))
}

/// 섹션 모델 → 분석 모델(기본) → 모델 대체 순서. 같은 모델은 한 번만 묻는다
pub async fn ask_section(home: &Path, section: &str, system: &str, user: String) -> Result<String, String> {
    ask_section_with(home, section, system, user, "", "", "").await
}

/* 고른 모델·effort 로 묻기 (새, 2026-11-19)
 * 변경 전 정책: 섹션 모델 → 분석 모델 → 대체 순서만 있고, 호출자가 모델·effort 를 정할 수 없었다.
 * 변경 후 정책: provider·model 을 주면 그것만 쓴다(실패하면 다른 모델로 몰래 바꾸지 않고 오류를 돌려준다).
 *   effort 는 주면 그대로, 모델만 고르고 비우면 섹션 값(→ 섹션 기본값, 2026-12-28). 안 주면 전과 같은 체인.
 * 변경 이유: 할 일 자동정리에서 모델·effort 를 골라 시킬 수 있게 (사용자 처리메모 1, 2026-11-19).
 * 영향 범위: 값을 넘기는 호출만. ask_section 은 빈 값이라 전과 같다. */
pub async fn ask_section_with(
    home: &Path,
    section: &str,
    system: &str,
    user: String,
    provider: &str,
    model: &str,
    effort: &str,
) -> Result<String, String> {
    let e = xita_llm::Effort::parse(effort.trim()).or_else(|| section_effort(home, section));
    let picked = (!provider.trim().is_empty() || !model.trim().is_empty())
        .then(|| (provider.trim().to_string(), model.trim().to_string()));
    if let Some((p, m)) = picked {
        return ask_effort(home, Some(p), Some(m), e, system, user).await;
    }
    let cfg = config::load(&layers(home)).map_err(|e| e.to_string())?;
    let mut targets: Vec<Option<(String, String)>> = Vec::new();
    if let Some(m) = section_model(home, section) {
        targets.push(Some(m));
    }
    targets.push(None);
    targets.extend(settings::fallback_chain(&cfg, home).into_iter().map(Some));
    let mut tried: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for t in targets {
        let (p, m) = t.clone().unzip();
        let key = t.as_ref().map_or_else(|| "기본".to_string(), |(p, m)| format!("{p}/{m}"));
        if tried.contains(&key) {
            continue;
        }
        tried.push(key.clone());
        match ask_effort(home, p, m, e, system, user.clone()).await {
            Ok(r) => return Ok(r),
            Err(err) => errors.push(format!("{key}: {err}")),
        }
    }
    Err(errors.join(" · "))
}

// ---- Aside ----------------------------------------------------------------------

/// `aside` CLI 위치 (데몬 PATH 에 ~/.local/bin 이 없을 수 있다)
pub fn aside_bin() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("XITA_ASIDE_BIN").map(PathBuf::from) {
        return p.is_file().then_some(p);
    }
    let mut dirs: Vec<PathBuf> =
        std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if let Some(h) = std::env::var_os("HOME").map(PathBuf::from) {
        dirs.push(h.join(".local/bin"));
    }
    dirs.push("/opt/homebrew/bin".into());
    dirs.push("/usr/local/bin".into());
    dirs.into_iter().map(|d| d.join("aside")).find(|p| p.is_file())
}

/// 웹 조사에 Aside 를 쓰는가 (켜져 있고 설치돼 있으면)
pub fn aside_enabled(home: &Path) -> bool {
    settings::load(home).portfolio.aside.enabled != Some(false) && aside_bin().is_some()
}

/// 터미널 색 코드 지우기
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\u{1b}' {
            if it.peek() == Some(&'[') {
                it.next();
                for d in it.by_ref() {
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

/// Aside 답의 마지막 JSON (```json 블록이 있으면 그것, 없으면 맨 끝의 {…})
pub fn last_json(text: &str) -> Option<Value> {
    if let Some(i) = text.rfind("```json") {
        let body = &text[i + 7..];
        let body = body.split("```").next().unwrap_or(body);
        if let Ok(v) = serde_json::from_str::<Value>(body.trim()) {
            return Some(v);
        }
    }
    let end = text.rfind('}')?;
    let mut start = end;
    // 끝에서부터 여는 괄호를 거슬러 가며 처음으로 통째 읽히는 덩어리
    while let Some(i) = text[..start].rfind('{') {
        if let Ok(v) = serde_json::from_str::<Value>(&text[i..=end]) {
            return Some(v);
        }
        start = i;
    }
    None
}

/// Aside 에 읽기 전용 조사를 맡기고 마지막 JSON 을 받는다. (답, 세션 id)
pub async fn browse(home: &Path, task: &str, timeout_secs: u64) -> Result<(Value, String), String> {
    let bin = aside_bin().ok_or("aside 가 설치돼 있지 않습니다")?;
    let a = settings::load(home).portfolio.aside;
    let prompt = format!(
        "{task}\n\nRules: research only. Do not sign in, buy, download, post, message or change anything. \
         Use several sources and open the actual pages (store listings, product sites, reviews) instead of guessing. \
         Finish with exactly one ```json fenced block that matches the requested shape."
    );
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.arg("exec");
    if !a.model.trim().is_empty() {
        cmd.args(["--model", a.model.trim()]);
    }
    if EFFORTS.contains(&a.effort.trim()) {
        cmd.args(["--effort", a.effort.trim()]);
    }
    cmd.arg(prompt).stdin(std::process::Stdio::null()).kill_on_drop(true);
    let out = tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), cmd.output())
        .await
        .map_err(|_| format!("Aside 조사가 {}분 안에 끝나지 않았습니다", timeout_secs / 60))?
        .map_err(|e| format!("aside 실행 실패: {e}"))?;
    let stdout = strip_ansi(&String::from_utf8_lossy(&out.stdout));
    let stderr = strip_ansi(&String::from_utf8_lossy(&out.stderr));
    let session = stderr
        .lines()
        .find_map(|l| l.trim().strip_prefix("created new session:").map(|s| s.trim().to_string()))
        .unwrap_or_default();
    if !out.status.success() {
        let tail: String = stderr.trim().chars().rev().take(200).collect::<Vec<_>>().into_iter().rev().collect();
        return Err(format!("aside 가 실패했습니다: {tail}"));
    }
    if let Some(v) = last_json(&stdout) {
        return Ok((v, session));
    }
    // 조사는 했는데 형식만 어긴 답은 버리지 않고 글 그대로 시장 메모로 넘긴다
    let text = stdout.trim();
    let n = text.chars().count();
    if n < 200 {
        return Err("Aside 답에서 JSON 을 찾지 못했습니다".into());
    }
    let tail: String = text.chars().skip(n.saturating_sub(6_000)).collect();
    Ok((json!({"market_notes": tail}), session))
}

// ---- 화면 ------------------------------------------------------------------------

fn models_json(home: &Path) -> Value {
    let s = settings::load(home).portfolio;
    let base = (!s.advice_provider.is_empty() && !s.advice_model.is_empty())
        .then(|| format!("{}/{}", s.advice_provider, s.advice_model));
    let cfg = config::load(&layers(home)).ok();
    let sections: Vec<Value> = SECTIONS
        .iter()
        .map(|(id, label, hint)| {
            let (recommended, why) = recommend(cfg.as_ref(), id);
            json!({"id": id, "label": label, "hint": hint, "value": s.models.get(*id).cloned().unwrap_or_default(),
                   "recommended": recommended, "why": why, "toggle": !ALWAYS_ON.contains(id),
                   "follow": STANDALONE.iter().find(|(i, _)| i == id).map(|(_, f)| *f),
                   "effort": s.efforts.get(*id).cloned().unwrap_or_default(), "default_effort": default_effort(id),
                   "enabled": !s.sections_off.iter().any(|x| x == id)})
        })
        .collect();
    json!({
        "ok": true,
        "efforts": SECTION_EFFORTS,
        "base": base,
        "auto_research": s.auto_research != Some(false),
        "sections": sections,
        "aside": {"installed": aside_bin().is_some(), "enabled": s.aside.enabled != Some(false),
                  "model": s.aside.model, "effort": s.aside.effort, "efforts": EFFORTS,
                  "models": ASIDE_MODELS, "recommended": ASIDE_RECOMMENDED, "model_hint": ASIDE_MODEL_HINT},
    })
}

async fn models_get(State(st): State<Shared>) -> Json<Value> {
    Json(models_json(&st.home))
}

/// `{section, value}` (빈 값은 분석 모델 따름), `{section, effort}` (빈 값은 섹션 기본값), `{section, enabled}`, `{auto_research}` 또는 `{aside: {enabled?, model?, effort?}}`
pub fn apply(home: &Path, body: &Value) -> Result<(), String> {
    if let Some(on) = body["auto_research"].as_bool() {
        return settings::update(home, |s| s.portfolio.auto_research = (!on).then_some(false)).map(|_| ());
    }
    if let Some(section) = body["section"].as_str() {
        if !SECTIONS.iter().any(|(id, ..)| *id == section) {
            return Err(format!("unknown section: {section}"));
        }
        if let Some(on) = body["enabled"].as_bool() {
            if ALWAYS_ON.contains(&section) {
                return Err(format!("{section} 는 끌 수 없습니다"));
            }
            return settings::update(home, |s| {
                let off = &mut s.portfolio.sections_off;
                off.retain(|x| x != section);
                if !on {
                    off.push(section.to_string());
                }
            })
            .map(|_| ());
        }
        if let Some(e) = body["effort"].as_str().map(str::trim) {
            if !e.is_empty() && !SECTION_EFFORTS.contains(&e) {
                return Err(format!("unknown effort: {e}"));
            }
            return settings::update(home, |s| {
                if e.is_empty() {
                    s.portfolio.efforts.remove(section);
                } else {
                    s.portfolio.efforts.insert(section.to_string(), e.to_string());
                }
            })
            .map(|_| ());
        }
        let value = body["value"].as_str().ok_or("value 는 문자열이어야 합니다")?.trim().to_string();
        if !value.is_empty() {
            let (p, m) = split(&value).ok_or("value 는 provider/model 형식이어야 합니다")?;
            let cfg = config::load(&layers(home)).map_err(|e| e.to_string())?;
            let ps = xita_harness::provider_section(&cfg, &p).map_err(|e| e.to_string())?;
            if !ps.models.iter().any(|x| x == &m) {
                return Err(format!("{p} has no model {m}"));
            }
        }
        return settings::update(home, |s| {
            if value.is_empty() {
                s.portfolio.models.remove(section);
            } else {
                s.portfolio.models.insert(section.to_string(), value.clone());
            }
        })
        .map(|_| ());
    }
    let a = body["aside"].as_object().ok_or("section 또는 aside 가 필요합니다")?;
    if let Some(m) = a.get("model").and_then(Value::as_str)
        && !aside_model_ok(m.trim())
    {
        return Err(format!("Aside 모델 형식이 맞지 않습니다: '{}' — {ASIDE_MODEL_HINT}", m.trim()));
    }
    if let Some(e) = a.get("effort").and_then(Value::as_str)
        && !e.is_empty()
        && !EFFORTS.contains(&e)
    {
        return Err(format!("unknown effort: {e}"));
    }
    settings::update(home, |s| {
        let t = &mut s.portfolio.aside;
        if let Some(b) = a.get("enabled").and_then(Value::as_bool) {
            t.enabled = (!b).then_some(false);
        }
        if let Some(m) = a.get("model").and_then(Value::as_str) {
            t.model = m.trim().to_string();
        }
        if let Some(e) = a.get("effort").and_then(Value::as_str) {
            t.effort = e.trim().to_string();
        }
    })
    .map(|_| ())
}

async fn models_put(State(st): State<Shared>, Json(body): Json<Value>) -> Json<Value> {
    match apply(&st.home, &body) {
        Ok(()) => Json(models_json(&st.home)),
        Err(e) => fail("SETTINGS", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aside_output_json() {
        let out = "\u{1b}[2mThinking: x\u{1b}[0m\n- link \"a\" {ref}\n```json\n{\"competitors\":[{\"name\":\"A\"}]}\n```\u{1b}[0m";
        let v = last_json(&strip_ansi(out)).unwrap();
        assert_eq!(v["competitors"][0]["name"], "A");
        let bare = "text {not json} then {\"a\": {\"b\": 1}} end";
        assert_eq!(last_json(bare).unwrap()["a"]["b"], 1);
        assert!(last_json("nothing here").is_none());
    }

    #[test]
    fn model_names_split_into_line_and_version() {
        for (name, line, version) in [
            ("claude-opus-5-6", "claude-opus", vec![5, 6]),
            ("claude-opus-4-5-20251101", "claude-opus", vec![4, 5]),
            ("glm-5.4", "glm", vec![5, 4]),
            ("glm-5.3-flash", "glm-flash", vec![5, 3]),
            ("qwen4-max", "qwen-max", vec![4]),
            ("qwen4-max-preview", "qwen-max-preview", vec![4]),
            ("deepseek-v4.1-flash-1214", "deepseek-flash", vec![4, 1]),
            ("deepseek-v4-pro-0813", "deepseek-pro", vec![4]),
            ("z-ai/glm-5.3", "glm", vec![5, 3]),
            ("qwen4-35b-a3b-agent", "qwen-35b-a3b-agent", vec![4]),
            ("big-pickle", "big-pickle", vec![]),
        ] {
            assert_eq!(line_of(name), (line.to_string(), version), "{name}");
        }
    }

    #[test]
    fn sections_and_aside_settings() {
        let home = std::env::temp_dir().join(format!("xita-pf-models-{}", xita_domain::store::uniq_suffix()));
        assert!(apply(&home, &json!({"section": "nope", "value": ""})).is_err());
        assert!(apply(&home, &json!({"section": "code_review", "value": "no-such/x"})).is_err());
        assert!(apply(&home, &json!({"section": "code_review", "value": "bad"})).is_err());
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            "[[providers]]\nid = \"mine\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"a\", \"b\"]\ntimeout_secs = 5\n",
        )
        .unwrap();
        let (p, m) = ("mine".to_string(), "b".to_string());
        assert!(apply(&home, &json!({"section": "code_review", "value": "mine/zz"})).is_err(), "없는 모델");
        apply(&home, &json!({"section": "code_review", "value": format!("{p}/{m}")})).unwrap();
        assert_eq!(section_model(&home, "code_review"), Some((p.clone(), m.clone())));
        assert_eq!(section_model(&home, "research"), None, "안 정한 섹션은 분석 모델");
        apply(&home, &json!({"section": "code_review", "value": ""})).unwrap();
        assert_eq!(section_model(&home, "code_review"), None);
        // 섹션별 생각 깊이: 모델과 따로 정하고 지운다
        assert!(apply(&home, &json!({"section": "growth", "effort": "turbo"})).is_err());
        apply(&home, &json!({"section": "growth", "effort": "medium"})).unwrap();
        assert_eq!(section_effort(&home, "growth"), Some(xita_llm::Effort::Medium));
        assert_eq!(section_model(&home, "growth"), None);
        let growth = models_json(&home)["sections"].as_array().unwrap().iter().find(|s| s["id"] == "growth").cloned();
        let growth = growth.unwrap();
        assert_eq!((growth["effort"].as_str(), growth["default_effort"].as_str()), (Some("medium"), Some("medium")));
        apply(&home, &json!({"section": "growth", "effort": ""})).unwrap();
        // 안 정하면 채팅에서 마지막에 쓴 값이 아니라 섹션 기본값 (2026-12-28)
        settings::update(&home, |s| s.effort = Some("max".into())).unwrap();
        assert_eq!(section_effort(&home, "growth"), Some(xita_llm::Effort::Medium));
        assert_eq!(section_effort(&home, "judge"), Some(xita_llm::Effort::Low));
        assert!(SECTION_EFFORTS.iter().all(|e| xita_llm::Effort::parse(e).is_some()));
        assert!(apply(&home, &json!({"aside": {"effort": "turbo"}})).is_err());
        // 직접 입력: 모델 id · provider/모델 id 만, 틀리면 예시와 함께 거절 (2026-12-09)
        for ok in [
            "",
            "gpt-6-luna",
            "openai/gpt-5.6-sol",
            "aside/claude-sonnet-5",
            "my-llm/qwen3:32b",
            "openrouter/anthropic/claude-sonnet-5",
        ] {
            assert!(aside_model_ok(ok), "{ok}");
        }
        for bad in ["openai/", "/gpt", "a//b", "openai gpt", "openai/gpt 5", "모델"] {
            assert!(!aside_model_ok(bad), "{bad}");
        }
        let e = apply(&home, &json!({"aside": {"model": "openai gpt"}})).unwrap_err();
        assert!(e.contains("예: openai/gpt-5.6-sol"), "{e}");
        apply(&home, &json!({"aside": {"enabled": false, "model": "openai/gpt-5.6-sol", "effort": "high"}})).unwrap();
        let a = settings::load(&home).portfolio.aside;
        assert_eq!((a.enabled, a.model.as_str(), a.effort.as_str()), (Some(false), "openai/gpt-5.6-sol", "high"));
        assert!(!aside_enabled(&home), "끄면 쓰지 않는다");
        apply(&home, &json!({"aside": {"enabled": true}})).unwrap();
        assert_eq!(settings::load(&home).portfolio.aside.enabled, None, "켬은 기본값으로");
        let v = models_json(&home);
        assert_eq!(v["sections"].as_array().unwrap().len(), SECTIONS.len());
        // 섹션 켜기·끄기와 자동 조사 전체
        apply(&home, &json!({"section": "issues", "enabled": false})).unwrap();
        apply(&home, &json!({"section": "issues", "enabled": false})).unwrap();
        assert!(apply(&home, &json!({"section": "planning", "enabled": false})).is_err(), "기획 위저드는 끄지 않는다");
        let ps = settings::load(&home).portfolio;
        assert_eq!(ps.sections_off, vec!["issues".to_string()], "두 번 꺼도 한 번");
        assert!(!section_on(&ps, "issues") && section_on(&ps, "code_review") && section_on(&ps, "planning"));
        apply(&home, &json!({"auto_research": false})).unwrap();
        let ps = settings::load(&home).portfolio;
        assert!(!section_on(&ps, "code_review") && section_on(&ps, "planning"), "전체를 끄면 섹션 모두 쉼");
        assert_eq!(models_json(&home)["auto_research"], false);
        apply(&home, &json!({"auto_research": true, "section": "x"})).unwrap();
        apply(&home, &json!({"section": "issues", "enabled": true})).unwrap();
        let ps = settings::load(&home).portfolio;
        assert!(ps.auto_research.is_none() && ps.sections_off.is_empty(), "켜면 기본값으로");
        assert!(SECTIONS.iter().all(|(id, ..)| RECOMMEND.iter().any(|(r, ..)| r == id)), "모든 섹션에 추천");
        assert!(
            v["sections"].as_array().unwrap().iter().all(|s| s["recommended"].is_null()),
            "맞는 모델이 없으면 추천 없음"
        );
        std::fs::write(
            home.join("config.toml"),
            "[[providers]]\nid = \"mine\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"claude-haiku-5-5\", \"claude-opus-5-5\"]\ntimeout_secs = 5\n",
        )
        .unwrap();
        let v = models_json(&home);
        let rec =
            |id: &str| v["sections"].as_array().unwrap().iter().find(|s| s["id"] == id).unwrap()["recommended"].clone();
        assert_eq!(rec("code_review"), "mine/claude-opus-5-5");
        assert_eq!(rec("judge"), "mine/claude-haiku-5-5");
        // 새 버전이 어느 provider 에 있든 그것을 추천한다. 미리보기·다른 등급은 섞지 않는다 (2026-12-28)
        std::fs::write(
            home.join("config.toml"),
            "[[providers]]\nid = \"old\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"claude-opus-5-5\", \"claude-opus-5\", \"glm-5.4-flash\"]\ntimeout_secs = 5\n\n[[providers]]\nid = \"new\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"claude-opus-4-8\", \"claude-opus-5-6\", \"claude-opus-6-preview\", \"glm-5.3\"]\ntimeout_secs = 5\n",
        )
        .unwrap();
        let v = models_json(&home);
        let rec =
            |id: &str| v["sections"].as_array().unwrap().iter().find(|s| s["id"] == id).unwrap()["recommended"].clone();
        assert_eq!(rec("code_review"), "new/claude-opus-5-6");
        assert_eq!(rec("judge"), "new/glm-5.3");
        assert_eq!(v["aside"]["recommended"], ASIDE_RECOMMENDED);
        assert!(ASIDE_MODELS.contains(&ASIDE_RECOMMENDED));
        let _ = std::fs::remove_dir_all(&home);
    }
}
