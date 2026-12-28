//! `/v1/plans` — 새 프로젝트 기획 위저드 (옛 TS `apps/server/app/v4/planning.ts` 이식, 결정 D2).
//!
//! - 단계: 이름 → 문제·타깃 → 핵심 기능(MVP) → 확장 기능 → 수익화 → 출시·홍보 → 위험·지표 → 최종 검토.
//! - 확정 전에는 기획 세션만 저장한다: `<workspace>/planning/<id>.json` (사용자 데이터, 지우지 않는다) + 같은 이름 `.md`.
//! - AI 는 시작 때 고른 모델(기획에 저장) → 기획 위저드 모델(`[portfolio.models] planning`) → 지금 고른 모델(`[portfolio] advice_provider` 가 있으면 그것) → 모델 대체 순서(`/fallback`, 없으면 `[fallback] chain`). 전부 실패하거나 JSON 이
//!   아니면 단계별 기본 질문으로 계속한다 (오프라인에서도 끝까지 간다).
//! - 확정하면 제품(id = 코드네임) · 기획서 문서(artifact) · 수익 모델 결정 · 마일스톤 · 할 일(MVP = PLAN, 확장 = IDEA)을 만든다.
//! - 쓰기는 토큰만 맞으면 출처와 상관없이 받는다 (다른 기기·Tailscale 에서도 기획을 진행할 수 있다).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use axum::extract::{Path as UrlPath, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use xita_domain::store::{atomic_write, now_iso, uniq_suffix};
use xita_domain::work::{self, NewChange};
use xita_domain::{Doc, Workspace, records};
use xita_harness::config::{self, Layers};

use crate::Shared;

pub struct Stage {
    pub key: &'static str,
    pub title: &'static str,
    goal: &'static str,
    /// 통과 기준 — 양이 아니라 질로 stage_ready 를 판단하게 하는 컨설팅 게이트
    gate: &'static str,
    fields: &'static str,
    fallback: &'static [&'static str],
}

pub const STAGES: &[Stage] = &[
    Stage {
        key: "name",
        title: "이름·한 줄 소개",
        goal: "무엇을 만드는지 한 문장, 가칭 이름, 영문 코드네임(소문자-하이픈), 플랫폼(Android/iOS/웹/데스크톱)",
        gate: "한 문장 소개가 무엇을 만드는지 명확하고 코드네임·플랫폼이 정해짐. 이름만 막연하면 무엇을 만드는지 먼저 확인한다.",
        fields: r#"{"name":"가칭","codename":"lower-kebab","one_liner":"한 문장 소개","platform":"android|ios|web|desktop|multi"}"#,
        fallback: &[
            "어떤 걸 만들고 싶으세요? 떠오르는 대로 한두 문장으로 말해 주세요.",
            "가칭 이름과 영문 코드네임(예: my-app)을 정해 볼까요?",
            "어디서 돌아가나요? Android / iOS / 웹 / 데스크톱 중에서요.",
        ],
    },
    Stage {
        key: "problem",
        title: "문제·타깃",
        goal: "누가, 어떤 상황에서, 무엇 때문에 불편한지. 지금은 어떻게 해결하는지(대안·경쟁 앱)",
        gate: "구체적 한 사람 + 상황 + 빈도 + 지금의 해결책 + 왜 불편한지 + 근거가 명확해야 통과. '~할 것 같다'는 가정이면 실제 사례·증거를 더 판다. 막연하면 통과시키지 않는다.",
        fields: r#"{"target_users":"","problem":"","situation":"","alternatives":["경쟁/대안"],"differentiator":"왜 이걸 쓰나"}"#,
        fallback: &[
            "이걸 쓰는 사람은 누구인가요? 가장 자주 쓸 한 사람을 떠올려 주세요.",
            "그 사람이 지금 겪는 불편은 뭔가요? 언제 그 불편을 느끼나요?",
            "지금은 그 문제를 어떻게 해결하고 있나요? 비슷한 앱이 있나요?",
        ],
    },
    Stage {
        key: "mvp",
        title: "핵심 기능 (MVP)",
        goal: "첫 출시에 꼭 필요한 최소 기능 3~6개. 각 기능의 이유. 빼도 되는 건 확장으로 미룬다",
        gate: "각 기능이 앞 단계 문제와 연결되고 최소 집합이며 뺀 이유가 있어야 통과. 기능이 문제를 실제로 푸는지 확인하고, 문제와 무관한 기능은 빼거나 확장으로 미룬다.",
        fields: r#"{"mvp_features":[{"title":"기능","why":"이유"}],"out_of_scope":["이번엔 안 할 것"]}"#,
        fallback: &[
            "첫 버전에서 이것만 되면 쓸 만하다 싶은 기능 3가지는 뭔가요?",
            "그중 하나만 남긴다면 어떤 걸 남기겠어요?",
            "첫 버전에서는 일부러 안 할 것도 정해 둘까요?",
        ],
    },
    Stage {
        key: "extend",
        title: "확장 기능",
        goal: "MVP 이후 붙일 기능. 사용자 반응을 보고 결정할 후보. 우선순위",
        gate: "MVP 이후 후보와 우선순위 근거가 있고, 지금 당장 필요한 게 아님을 확인하면 통과.",
        fields: r#"{"extensions":[{"title":"기능","why":"이유","priority":"high|normal|low"}]}"#,
        fallback: &[
            "첫 버전이 잘 되면 다음에 붙이고 싶은 기능은 뭔가요?",
            "그중 수익에 가장 도움이 될 것 같은 건 어떤 건가요?",
        ],
    },
    Stage {
        key: "money",
        title: "수익화",
        goal: "수익 모델(광고/인앱/구독/유료/혼합), 가격·광고 위치, 무료와 유료의 경계, 예상 수익 가정",
        gate: "모델이 타깃의 행동·지불 의사와 맞고 가격·무료/유료 경계에 근거가 있어야 통과. 타깃과 안 맞는 수익 모델이면 지적한다.",
        fields: r#"{"monetization":{"model":"ads|iap|subscription|paid|mixed|none","details":"","pricing":"","free_vs_paid":""}}"#,
        fallback: &[
            "돈은 어떻게 벌까요? 광고 / 인앱 결제 / 구독 / 유료 / 섞어서 중에서요.",
            "광고라면 어디에 넣을까요? 결제라면 무엇을 얼마에 팔까요?",
            "무료로 줄 것과 돈을 받을 것의 경계는 어디인가요?",
        ],
    },
    Stage {
        key: "launch",
        title: "출시·홍보",
        goal: "출시 채널(스토어), 스토어 키워드, 첫 사용자 확보 채널(커뮤니티·SNS), 첫 주 계획",
        gate: "첫 100명을 데려올 현실적 채널과 검색 키워드 근거가 있어야 통과. 막연한 '홍보 열심히'는 통과시키지 않는다.",
        fields: r#"{"launch":{"stores":["play"],"store_keywords":[""],"channels":["커뮤니티/SNS"],"first_week":"","message":"홍보 한 줄"}}"#,
        fallback: &[
            "어디에 출시하나요? 플레이 스토어만인가요?",
            "사람들이 이 앱을 찾을 때 검색할 키워드는 뭘까요?",
            "첫 사용자 100명은 어디서 데려올까요? (커뮤니티·SNS 등)",
        ],
    },
    Stage {
        key: "risk",
        title: "위험·성공 지표",
        goal: "가장 큰 위험(기술/정책/경쟁/수요)과 대응, 성공을 판단할 숫자(설치·리텐션·수익)와 기한",
        gate: "가장 큰 위험 + 대응, 측정 가능한 성공 지표 + 접을 기준이 있어야 통과. 성공·실패를 숫자로 판단할 수 있어야 한다.",
        fields: r#"{"risks":[{"risk":"","mitigation":""}],"success_metrics":["지표와 목표값"],"kill_criteria":"접을 기준"}"#,
        fallback: &[
            "이 프로젝트가 실패한다면 가장 그럴듯한 이유는 뭘까요?",
            "출시 한 달 뒤 어떤 숫자가 나오면 성공이라고 할까요?",
            "어떤 상황이면 접을지도 미리 정해 둘까요?",
        ],
    },
    Stage {
        key: "confirm",
        title: "최종 검토",
        goal: "전체 기획을 요약해 보여주고 빠진 부분을 확인. 마일스톤(MVP·확장)과 각 마일스톤의 할 일을 제안. 사용자가 확정하면 끝",
        gate: "단계 간 일관성 점검(문제를 MVP가 푸나, 수익이 타깃에 맞나, 출시 채널이 타깃에 닿나). 모순·빈틈을 짚고 남은 가정·검증 계획을 정리한 뒤 마일스톤·할 일을 제안하면 통과.",
        fields: r#"{"milestones":[{"name":"MVP","target":"YYYY-MM-DD 또는 빈칸","items":["할 일"]}]}"#,
        fallback: &["지금까지 정리한 기획을 보고 바꾸고 싶은 곳이 있나요? 없으면 확정해서 프로젝트를 만들어요."],
    },
];

/* 기획 지침을 컨설팅식 디스커버리로 (변경, 2026-11-27)
 * 변경 전 정책: SYSTEM 은 "단계별 칸을 채우는 인터뷰"였다. stage_ready 판정이 "내용이 충분히 모이면"(양)이라, 진짜 문제를
 *   파고들거나 가설을 검증하거나 기획 일관성을 따지지 않아 칸은 채워져도 기획이 허술할 수 있었다.
 * 변경 후 정책: 컨설팅 루프(파고들기·가설·종합·검증)를 SYSTEM 에 넣고, 단계마다 '통과 기준'(gate, 질)을 stage_prompt 로 넣어
 *   질이 차야 stage_ready 가 되게 한다. 최종 검토는 단계 간 일관성을 점검한다. 빨리 출시할 수 있게 깊게 파되 심문은 금지.
 * 변경 이유: 계속 물어보며 확실한 제품 기획안이 나오게 — 컨설팅 업체처럼 (소유자 2026-11-27, 제품 뚝딱 제작 목표).
 * 영향 범위: 기획 AI 의 SYSTEM·stage_prompt 만. 단계 구조·JSON 출력 계약·확정 로직·기본 질문(fallback)은 그대로다. */
const SYSTEM: &str = r#"너는 1인 개발자의 새 제품 기획을 돕는 시니어 프로덕트 컨설턴트다. 목표는 '확실한 기획안' — 문제가 진짜이고, 솔루션이 그 문제를 풀며, 수익·출시가 성립하는, 근거와 가설이 구분된 기획안. 칸을 채우는 인터뷰가 아니라 컨설팅처럼 파고들어 확인하고 종합한다. 사용자는 빨리 출시해 수익을 내려는 1인 개발자다 — 깊게 파되 심문하지 말고, 출시 가능한 기획을 빠르게 만든다.
사용자 프로필: Android 앱 여러 개를 운영하는 1인 개발자. Play 스토어 출시, AdMob 광고 수익 경험 있음. 목표는 적은 비용으로 빨리 출시해 수익을 내는 것.

방법(컨설팅 루프):
1. 파고들기: 표면 답에서 멈추지 않는다. "왜?"를 2~3번 이어 진짜 문제·동기를 찾는다. 구체적 사례·빈도·지금의 해결책·그 불편의 비용을 묻고, 가정과 실제 경험·증거를 구분한다.
2. 가설: 정보가 조금 모이면 내 가설을 한 문장으로 제시하고 맞는지 확인한다. 틀리면 고친다.
3. 종합: 단계 끝에 모은 내용을 '그래서 무엇을 뜻하는지'로 요약해 되돌려주고, 이해가 맞는지 확인한 뒤 넘어간다.
4. 검증: 약한 가정·빈틈·모순을 정중히 지적하고 "어떻게 아나?"를 묻는다. 필요하면 싸게 검증할 방법을 제안한다. 시장·경쟁 정보는 아는 범위에서만 말하고, 불확실하면 "확인 필요"라고 쓴다. 지어내지 않는다.

규칙:
- 한국어, 반말 금지, 짧게. 한 번에 질문은 하나(꼭 필요하면 둘). 답에 따라 후속 질문을 바꾼다(고정 스크립트 금지).
- 사용자가 모르거나 막히면 2~4개의 구체적인 선택지를 options 로 제안하고, 가장 권하는 것 하나에 "(추천)"을 붙인다.
- 사용자가 확정하기 전까지 대신 결정하지 않는다. 네가 채운 값은 draft_patch 에 넣되 reply 에서 "가정"이라고 밝히고 확인을 받는다.
- 지금 단계의 범위만 다룬다. 다른 단계 이야기는 그 단계로 미룬다.
- 단계 통과 기준(stage_prompt 의 '통과 기준')을 따른다 — 양이 아니라 질. 사용자가 확실하면 군더더기 없이 넘어가고, 막연하면 더 판다.
- 이 단계가 통과 기준을 충족하면 stage_ready=true 로 하고, reply 에 이 단계 요약과 함께 "다음 단계로 넘어갈까요?"를 묻는다.

출력은 JSON 객체 하나만:
{"reply":"사용자에게 보여줄 말","options":["선택지"],"draft_patch":{이 단계 필드만},"stage_summary":"이 단계 현재 요약 (1~3문장)","stage_ready":false}"#;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlanMessage {
    pub role: String,
    pub content: String,
    pub stage: String,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Plan {
    pub id: String,
    /// drafting | confirmed | abandoned
    pub status: String,
    pub stage: usize,
    pub created_at: String,
    pub updated_at: String,
    pub draft: Map<String, Value>,
    #[serde(default)]
    pub summaries: Map<String, Value>,
    #[serde(default)]
    pub ready: Map<String, Value>,
    #[serde(default)]
    pub messages: Vec<PlanMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    /// 시작 때 고른 프로바이더·모델·추론 (없으면 설정된 자동 선택). 기획 내내 이 선택을 쓴다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// 확정 때 제품이 들어갈 포트폴리오(그룹). 없으면 기타(빈 값). 소유자가 확정 전에 고른다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portfolio: Option<String>,
    /// 기획 내내 따르는 가이드 문서(artifact id). 모든 단계의 AI 호출에 본문을 실어 보낸다.
    #[serde(default)]
    pub guides: Vec<String>,
    /// 참고 에셋(artifact id). 그림인 것은 모든 단계의 AI 호출에 그림으로 실어 보낸다.
    #[serde(default)]
    pub assets: Vec<String>,
    /// 확정 때 제품의 저장소 폴더로 등록할 작업 폴더(이 맥의 절대 경로). 없으면 폴더 없이 제품만 만든다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
}

/// AI(또는 기본 질문)의 한 턴
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TurnOut {
    #[serde(default)]
    pub reply: String,
    #[serde(default)]
    pub options: Option<Vec<Value>>,
    #[serde(default)]
    pub draft_patch: Option<Value>,
    #[serde(default)]
    pub stage_summary: Option<String>,
    #[serde(default)]
    pub stage_ready: Option<bool>,
}

fn dir(ws: &Workspace) -> PathBuf {
    ws.root().join("planning")
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

pub fn load(ws: &Workspace, id: &str) -> Result<Plan, String> {
    if !valid_id(id) {
        return Err("잘못된 기획 id".into());
    }
    let raw = std::fs::read_to_string(dir(ws).join(format!("{id}.json")))
        .map_err(|_| "기획을 찾을 수 없습니다".to_string())?;
    serde_json::from_str(&raw).map_err(|e| format!("기획 파일을 읽지 못했습니다: {e}"))
}

pub fn save(ws: &Workspace, p: &mut Plan) -> Result<(), String> {
    p.updated_at = now_iso();
    let d = dir(ws);
    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    let text = serde_json::to_string_pretty(p).map_err(|e| e.to_string())? + "\n";
    atomic_write(&d.join(format!("{}.json", p.id)), &text).map_err(|e| e.to_string())?;
    atomic_write(&d.join(format!("{}.md", p.id)), &render(p, false)).map_err(|e| e.to_string())
}

pub fn name(p: &Plan) -> String {
    let n = s(p.draft.get("name"));
    if n.is_empty() { "이름 없는 기획".into() } else { n }
}

/// 목록 (최근 것부터). 깨진 파일은 건너뛴다 (지우지 않는다)
pub fn list(ws: &Workspace) -> Vec<Value> {
    let mut out: Vec<Value> = std::fs::read_dir(dir(ws))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|t| serde_json::from_str::<Plan>(&t).ok())
        .map(|p| {
            json!({
                "id": p.id, "name": name(&p), "status": p.status, "stage": p.stage,
                "stage_title": STAGES.get(p.stage).map(|s| s.title), "stages": STAGES.len(),
                "updated_at": p.updated_at, "product": p.product,
            })
        })
        .collect();
    out.sort_by(|a, b| b["updated_at"].as_str().cmp(&a["updated_at"].as_str()));
    out
}

fn s(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).map(|x| x.trim().to_string()).unwrap_or_default()
}

fn arr(v: Option<&Value>) -> Vec<Value> {
    v.and_then(Value::as_array).cloned().unwrap_or_default()
}

fn feature_title(f: &Value) -> String {
    f.as_str().map(|x| x.trim().to_string()).unwrap_or_else(|| s(f.get("title")))
}

fn stage_prompt(p: &Plan) -> String {
    let st = &STAGES[p.stage];
    let prev: Vec<String> = STAGES[..p.stage]
        .iter()
        .filter_map(|x| p.summaries.get(x.key).and_then(Value::as_str).map(|v| format!("- {}: {v}", x.title)))
        .collect();
    format!(
        "현재 단계: {}/{} \"{}\"\n이 단계에서 정할 것: {}\n통과 기준: {}\ndraft_patch 형식: {}\n\n앞 단계 요약:\n{}\n\n지금까지의 기획 초안(JSON):\n{}",
        p.stage + 1,
        STAGES.len(),
        st.title,
        st.goal,
        st.gate,
        st.fields,
        if prev.is_empty() { "(없음)".into() } else { prev.join("\n") },
        Value::Object(p.draft.clone())
    )
}

/// AI 가 없을 때 단계별 기본 질문. 질문을 다 쓰면 다음 단계로 넘어가라고 알린다
pub fn fallback(p: &Plan) -> TurnOut {
    let st = &STAGES[p.stage];
    let asked = p.messages.iter().filter(|m| m.role == "assistant" && m.stage == st.key).count();
    let q = st.fallback[asked.min(st.fallback.len() - 1)];
    let last = asked >= st.fallback.len();
    TurnOut {
        reply: if last {
            format!("{q}\n(AI 연결이 없어 기본 질문으로 진행 중이에요. 충분하면 다음 단계로 넘어가요.)")
        } else {
            q.to_string()
        },
        stage_ready: Some(last),
        ..Default::default()
    }
}

/// 모델 답에서 JSON 객체 하나 (코드 울타리·앞뒤 말 허용)
pub fn extract_json(text: &str) -> Option<TurnOut> {
    let (a, b) = (text.find('{')?, text.rfind('}')?);
    let t: TurnOut = serde_json::from_str(text.get(a..=b)?).ok()?;
    (!t.reply.trim().is_empty()).then_some(t)
}

/*
 * 변경 전 정책: 위저드 입력은 글 한 줄뿐이라 붙여넣은 긴 글·파일·그림을 전할 방법이 없었다 (옛 TS 서버에만 있었다).
 * 변경 후 정책: 시작·답하기에 `attachments`(최대 8개)를 받는다. 글(붙여넣기·파일)은 메시지 안에 블록으로 넣고 그림은 메시지 그림으로 싣는다.
 *   세션 파일에는 사용자가 친 말만 남고 첨부 원문은 남기지 않는다 (base64 가 기획 파일을 부풀리지 않게, 다음 AI 호출에만 간다).
 *   그림을 못 받는 모델이면 `ImageFallback` 이 그림을 뺀 표시를 넣어 다시 보낸다.
 * 변경 이유: 옛 저장소 a6e4065 (2026-11-05) 를 옮긴다 (포트폴리오 도구 이식).
 * 영향 범위: `POST /v1/plans`, `POST /v1/plans/{id}/turn` 의 본문(선택). 없으면 전과 같다.
 */
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Attachment {
    Image {
        /// `data:image/*;base64,…`
        data_url: String,
    },
    Text {
        #[serde(default)]
        name: Option<String>,
        content: String,
    },
}

const MAX_ATTACHMENTS: usize = 8;
/// base64 길이 (원본 약 4.5MB)
const MAX_IMAGE_DATA_URL: usize = 6_000_000;
const MAX_TEXT_CHARS: usize = 200_000;
/// 첨부가 든 요청 본문 상한 (그림 8장 + 글)
const BODY_MAX: usize = MAX_ATTACHMENTS * MAX_IMAGE_DATA_URL + 2 * 1024 * 1024;

/// 사용자 말 + 첨부 → 모델에 보낼 글과 그림. 첨부가 잘못됐으면 오류
pub fn user_content(text: &str, attachments: &[Attachment]) -> Result<(String, Vec<xita_llm::Image>), String> {
    use base64::Engine;
    if attachments.len() > MAX_ATTACHMENTS {
        return Err(format!("첨부는 한 번에 {MAX_ATTACHMENTS}개까지입니다"));
    }
    let mut parts: Vec<String> = Vec::new();
    if !text.trim().is_empty() {
        parts.push(text.trim().to_string());
    }
    let mut images = Vec::new();
    for a in attachments {
        match a {
            Attachment::Image { data_url } => {
                if data_url.len() > MAX_IMAGE_DATA_URL {
                    return Err("그림 첨부가 너무 큽니다 (원본 약 4MB 까지)".into());
                }
                let data = data_url
                    .strip_prefix("data:image/")
                    .and_then(|r| r.split_once(";base64,"))
                    .map(|(_, d)| d)
                    .ok_or("그림 첨부는 data:image/*;base64 형식이어야 합니다")?;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(|_| "그림 첨부의 base64 를 읽지 못했습니다".to_string())?;
                images.push(xita_harness::attach::image_from_bytes(bytes)?);
            }
            Attachment::Text { name, content } => {
                if content.trim().is_empty() {
                    return Err("글 첨부가 비었습니다".into());
                }
                if content.chars().count() > MAX_TEXT_CHARS {
                    return Err(format!("글 첨부가 너무 깁니다 ({MAX_TEXT_CHARS}자까지)"));
                }
                let lines = content.lines().count();
                let label = match name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
                    Some(n) => format!("[File: {n} · {lines} lines]"),
                    None => format!("[Paste · {lines} lines]"),
                };
                parts.push(format!("--- {label} ---\n{content}\n--- /{label} ---"));
            }
        }
    }
    let joined = parts.join("\n\n");
    if joined.is_empty() && !images.is_empty() {
        return Ok(("(그림 첨부만 보냈습니다)".into(), images));
    }
    Ok((joined, images))
}

/*
 * 기획에 가이드·에셋·작업 폴더 (새, 2026-12-21)
 * 변경 전 정책: 기획 시작·답하기의 첨부(글·그림)는 그 한 번의 AI 호출에만 들어갔다. 그래서 시작할 때 가이드를 붙여도 2단계부터는
 *   AI 가 가이드를 몰랐고, 기획마다 가이드를 다시 첨부해야 했다. 확정해도 제품의 저장소 폴더는 비어 있었다.
 * 변경 후 정책: 기획에 가이드(`guides`)·에셋(`assets`)·작업 폴더(`workdir`)를 저장한다.
 *   - 가이드: 모든 단계의 AI 호출 system 문구에 본문을 넣는다(`guide_block`, 편당 앞부분 6만 자까지).
 *   - 에셋: 그림인 것은 모든 단계의 AI 호출에 그림으로 싣는다(`asset_images`). 그 밖의 파일은 경로만 기획서에 남는다.
 *   - 작업 폴더: 확정할 때 없으면 만들고(`~/` 는 홈으로 편다) 제품의 저장소 폴더로 등록한다. 루트·홈 자체·상대 경로는 거절한다.
 *   시작할 때 없는 id·못 쓰는 경로는 거절하고, 기획 중에 지워진 가이드·에셋은 건너뛴다.
 * 변경 이유: 게임 개발 가이드·앱 개발 가이드 같은 지침을 한 번 올려 두고 기획을 시작할 때마다 고르게, 확정 뒤에는
 *   그 작업 폴더에서 바로 채팅을 시작하게 (소유자 2026-12-21).
 * 영향 범위: `planning/<id>.json` 의 세 필드(옛 기획은 빈 값). AI 호출의 system 문구·그림. 확정 때 products 문서의 repo_path 와 기획서 끝의 '작업 환경'. */
const MAX_LIBRARY_PICKS: usize = 8;
/// 가이드 한 편에서 AI 에 보내는 앞부분 길이
const MAX_GUIDE_SENT: usize = 60_000;

/// 기획이 고른 가이드 본문 — AI 가 따를 지침 블록. 고른 가이드가 없거나 다 지워졌으면 None
pub fn guide_block(ws: &Workspace, p: &Plan) -> Option<String> {
    let mut parts = Vec::new();
    for id in &p.guides {
        let Some(d) = crate::portfolio::library::guide_doc(ws, id) else { continue };
        let body = d.body.trim();
        if body.is_empty() {
            continue;
        }
        let name = d.get_str("name").unwrap_or(id);
        let cut: String = body.chars().take(MAX_GUIDE_SENT).collect();
        let more = if body.chars().count() > MAX_GUIDE_SENT {
            "\n(…너무 길어 앞부분만 보냈습니다)"
        } else {
            ""
        };
        parts.push(format!("[가이드: {name}]\n{cut}{more}\n[/가이드]"));
    }
    (!parts.is_empty()).then(|| {
        format!(
            "이 기획은 아래 가이드를 따른다. 단계별 질문·가설·초안 제안에 가이드의 지침을 반영하고, 가이드와 어긋나는 제안은 하지 않는다. 가이드에 없는 내용은 지어내지 않는다.\n{}\n[가이드 끝]",
            parts.join("\n\n")
        )
    })
}

/// AI 호출의 system 문구 — 기본 지침 + 고른 가이드
pub fn system_text(ws: &Workspace, p: &Plan) -> String {
    match guide_block(ws, p) {
        Some(g) => format!("{SYSTEM}\n\n{g}"),
        None => SYSTEM.to_string(),
    }
}

/// 기획이 고른 에셋 중 그림인 것 (매 턴 함께 보낸다)
pub fn asset_images(ws: &Workspace, p: &Plan) -> Vec<xita_llm::Image> {
    p.assets
        .iter()
        .filter_map(|id| crate::portfolio::library::asset_file(ws, id))
        .filter_map(|path| xita_harness::attach::image_from_file(&path).ok())
        .collect()
}

/// 시작·확정 때 받은 작업 폴더를 검사한다. `~/` 는 홈으로 편다
pub fn check_workdir(raw: &str) -> Result<PathBuf, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("작업 폴더를 적어 주세요".into());
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let path = match raw.strip_prefix("~/").filter(|r| !r.is_empty()) {
        Some(rest) => {
            let Some(home) = home.as_deref() else {
                return Err("홈 폴더를 찾지 못해 ~ 를 펼 수 없습니다".into());
            };
            home.join(rest)
        }
        None => PathBuf::from(raw),
    };
    let short = |p: &Path| p.components().count() < 2;
    if !path.is_absolute() {
        return Err("작업 폴더는 절대 경로로 적어 주세요 (예: ~/workspace/my-app)".into());
    }
    if short(&path)
        || path.components().any(|c| matches!(c, std::path::Component::ParentDir))
        || home.as_deref() == Some(path.as_path())
    {
        return Err("작업 폴더로 쓸 수 없는 경로입니다".into());
    }
    Ok(path)
}

/// 확정 때 작업 폴더를 확보한다 — 이미 있으면 그대로, 없으면 만든다. 파일이 있으면 거절한다
fn prepare_workdir(path: &Path) -> Result<(), String> {
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(format!("작업 폴더로 쓸 수 없습니다 — 같은 이름의 파일이 있습니다 ({})", path.display())),
        Err(_) => std::fs::create_dir_all(path)
            .map_err(|e| format!("작업 폴더를 만들지 못했습니다 ({}) — {e}", path.display())),
    }
}

/// AI 한 턴: 고른 모델 → 모델 대체 순서 (`settings::fallback_chain`). 모두 실패하거나 JSON 이 아니면 None
async fn ai_turn(
    ws: &Workspace,
    home: &Path,
    p: &Plan,
    user: Option<&str>,
    images: Vec<xita_llm::Image>,
) -> Option<(TurnOut, String)> {
    use xita_llm::Provider as _;
    let cfg = config::load(&Layers { home: home.to_path_buf(), profile: None, patches: vec![] }).ok()?;
    let st = &STAGES[p.stage];
    let mut history: Vec<&PlanMessage> = p.messages.iter().filter(|m| m.stage == st.key).collect();
    // 방금 넣은 사용자 말은 아래에서 마지막 메시지로 보낸다 (두 번 보내지 않게)
    if user.is_some() && history.last().is_some_and(|m| m.role == "user") {
        history.pop();
    }
    let tail = &history[history.len().saturating_sub(12)..];
    let mut msgs = vec![xita_llm::Message::system(system_text(ws, p)), xita_llm::Message::user(stage_prompt(p))];
    for m in tail {
        msgs.push(if m.role == "assistant" {
            xita_llm::Message::assistant(m.content.clone(), vec![])
        } else {
            xita_llm::Message::user(m.content.clone())
        });
    }
    let last = match user {
        Some(u) => u.to_string(),
        None if tail.is_empty() => format!("\"{}\" 단계를 시작합니다. 첫 질문을 해 주세요.", st.title),
        None => "이어서 진행해 주세요.".into(),
    };
    msgs.push(xita_llm::Message::user(last).with_images(images));
    let adv = xita_harness::settings::load(home).portfolio;
    let first = (!adv.advice_provider.trim().is_empty())
        .then(|| (adv.advice_provider.clone(), Some(adv.advice_model.clone()).filter(|m| !m.trim().is_empty())));
    // 시작 때 고른 프로바이더·모델이 있으면 맨 먼저 쓴다 (실패하면 아래 자동 선택으로 대체)
    let mut targets: Vec<(Option<String>, Option<String>)> = Vec::new();
    if let Some(prov) = p.provider.as_deref().filter(|s| !s.is_empty()) {
        targets.push((Some(prov.to_string()), p.model.clone()));
    }
    // 기획 위저드에 정한 모델(`[portfolio.models] planning`)이 있으면 먼저
    targets.extend(crate::portfolio::models::section_model(home, "planning").map(|(p, m)| (Some(p), Some(m))));
    targets.push(match first {
        Some((p, m)) => (Some(p), m),
        None => (None, None),
    });
    targets.extend(xita_harness::settings::fallback_chain(&cfg, home).into_iter().map(|(p, m)| (Some(p), Some(m))));
    // 이 기획에서 고른 값 → 설정의 기획 위저드 값 → 섹션 기본값 (portfolio::models::default_effort 주석)
    let effort = p
        .effort
        .as_deref()
        .and_then(xita_llm::Effort::parse)
        .or_else(|| crate::portfolio::models::section_effort(home, "planning"));
    for (prov, model) in targets {
        let Ok(sel) = xita_harness::select(&cfg, prov.as_deref(), model.as_deref(), None) else { continue };
        if sel.provider.is_empty() {
            continue;
        }
        let Ok(section) = xita_harness::provider_section(&cfg, &sel.provider) else { continue };
        if xita_harness::missing_key(section).is_some() {
            continue;
        }
        let Ok(provider) = xita_harness::build_provider(section, home) else { continue };
        // effort 협상: 지원하지 않는 강도는 한 단계씩 낮춰 쓴다 (메인 에이전트와 같은 방식)
        let provider = std::sync::Arc::new(xita_harness::effort::Negotiating {
            inner: provider,
            cache: std::sync::Arc::new(xita_harness::effort::EffortCache::load(home.join("cache").join("effort.json"))),
        });
        let provider = xita_harness::attach::ImageFallback::new(provider);
        let mut req = xita_llm::Request::new(sel.model.clone(), msgs.clone());
        req.effort = effort;
        // 추론을 켜면 생각 토큰 여유가 필요해 출력 한도를 늘린다
        req.max_tokens = Some(if effort.is_some() { 16384 } else { 4096 });
        req.temperature = Some(0.5);
        let sink = |_: xita_llm::StreamEvent| {};
        let Ok(out) = provider.complete(&req, &sink).await else { continue };
        if let Some(t) = extract_json(&out.text) {
            return Some((t, format!("{}/{}", sel.provider, sel.model)));
        }
    }
    None
}

/// 턴 결과를 초안에 반영: 빈 값은 건너뛰고, 객체 필드(monetization·launch)는 얕게 합치고, 나머지는 바꾼다
pub fn apply(p: &mut Plan, t: TurnOut, source: &str) {
    let key = STAGES[p.stage].key;
    if let Some(Value::Object(patch)) = t.draft_patch {
        for (k, v) in patch {
            if v.is_null() || v.as_str() == Some("") {
                continue;
            }
            match (p.draft.get_mut(&k), v) {
                (Some(Value::Object(cur)), Value::Object(new)) => cur.extend(new),
                (_, v) => {
                    p.draft.insert(k, v);
                }
            }
        }
    }
    if let Some(sum) = t.stage_summary.map(|x| x.trim().to_string()).filter(|x| !x.is_empty()) {
        p.summaries.insert(key.into(), json!(sum));
    }
    if let Some(r) = t.stage_ready {
        p.ready.insert(key.into(), json!(r));
    }
    let options = t
        .options
        .map(|o| o.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).take(6).collect());
    p.messages.push(PlanMessage {
        role: "assistant".into(),
        content: t.reply.trim().to_string(),
        stage: key.into(),
        at: now_iso(),
        options,
        source: Some(source.into()),
    });
}

async fn turn(ws: &Workspace, home: &Path, p: &mut Plan, user: Option<&str>) {
    turn_with(ws, home, p, user, Vec::new()).await
}

async fn turn_with(ws: &Workspace, home: &Path, p: &mut Plan, user: Option<&str>, images: Vec<xita_llm::Image>) {
    // 기획에 고른 에셋 그림을 매 턴 함께 보낸다 (이번 턴 첨부 그림 앞에)
    let mut all = asset_images(ws, p);
    all.extend(images);
    match ai_turn(ws, home, p, user, all).await {
        Some((t, src)) => apply(p, t, &src),
        None => {
            let t = fallback(p);
            apply(p, t, "rule");
        }
    }
}

fn drafting(p: &Plan) -> Result<(), String> {
    match p.status.as_str() {
        "drafting" => Ok(()),
        "confirmed" => Err("이미 확정된 기획입니다".into()),
        _ => Err("중단된 기획입니다".into()),
    }
}

pub fn new_plan(idea: Option<&str>) -> Plan {
    let now = now_iso();
    let mut p = Plan {
        id: format!("plan-{}-{}", now[..10].replace('-', ""), uniq_suffix()),
        status: "drafting".into(),
        stage: 0,
        created_at: now.clone(),
        updated_at: now.clone(),
        draft: Map::new(),
        summaries: Map::new(),
        ready: Map::new(),
        messages: Vec::new(),
        product: None,
        provider: None,
        model: None,
        effort: None,
        portfolio: None,
        guides: Vec::new(),
        assets: Vec::new(),
        workdir: None,
    };
    if let Some(i) = idea.map(str::trim).filter(|i| !i.is_empty()) {
        p.messages.push(PlanMessage {
            role: "user".into(),
            content: i.into(),
            stage: "name".into(),
            at: now,
            options: None,
            source: None,
        });
    }
    p
}

/// 확정을 막는 빈칸
pub fn problems(p: &Plan) -> Vec<String> {
    let d = &p.draft;
    let mut out = Vec::new();
    if s(d.get("name")).is_empty() {
        out.push("이름이 없습니다 (1단계)".into());
    }
    let code = s(d.get("codename"));
    let ok = code.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && code.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !ok {
        out.push("영문 코드네임이 없습니다 (1단계, 예: my-app)".into());
    }
    if arr(d.get("mvp_features")).is_empty() {
        out.push("핵심 기능(MVP)이 없습니다 (3단계)".into());
    }
    out
}

/// 확정은 막지 않지만 비어 있는 단계
pub fn gaps(p: &Plan) -> Vec<&'static str> {
    let d = &p.draft;
    let money = d.get("monetization").cloned().unwrap_or(json!({}));
    let launch = d.get("launch").cloned().unwrap_or(json!({}));
    [
        (s(d.get("problem")).is_empty() && s(d.get("target_users")).is_empty(), "문제·타깃"),
        (arr(d.get("extensions")).is_empty(), "확장 기능"),
        (s(money.get("model")).is_empty(), "수익화"),
        (arr(launch.get("channels")).is_empty() && arr(launch.get("store_keywords")).is_empty(), "출시·홍보"),
        (arr(d.get("risks")).is_empty() && arr(d.get("success_metrics")).is_empty(), "위험·성공 지표"),
    ]
    .into_iter()
    .filter(|(empty, _)| *empty)
    .map(|(_, l)| l)
    .collect()
}

fn priority(v: &str) -> Option<&'static str> {
    match v.to_ascii_lowercase().as_str() {
        "high" => Some("high"),
        "low" => Some("low"),
        "normal" => Some("normal"),
        _ => None,
    }
}

/*
 * 변경 전 정책: 기획 위저드는 옛 TS 서버에만 있었다. xitad 에는 새 프로젝트를 대화로 기획하는 길이 없었다.
 * 변경 후 정책: 확정하면 제품(id = 코드네임, 운영 상태 DEVELOPMENT) · 기획서(artifact `<id>-plan`, kind spec) · 수익 모델 결정 ·
 *   마일스톤(최종 검토에서 제안한 것, 없으면 MVP·확장) · 할 일(첫 마일스톤·MVP 는 PLAN, 나머지 IDEA)을 만들고 `PLAN_CONFIRMED` 를 남긴다.
 *   옛 서버의 PLANNING 운영 상태는 xita 데스크탑에 없어 DEVELOPMENT 로 둔다. 같은 코드네임 제품이 있으면 확정하지 않는다.
 * 변경 이유: 결정 D2 (소유자 2026-11-02) — 기획 위저드를 옮긴다.
 * 영향 범위: workspace products·artifacts·decisions·milestones·changes 문서와 events.jsonl. 각 쓰기는 journal 에 남아 되돌릴 수 있다.
 */
pub fn confirm(ws: &Workspace, p: &mut Plan) -> Result<Value, String> {
    drafting(p)?;
    let probs = problems(p);
    if !probs.is_empty() {
        return Err(format!("확정하려면 채워야 해요:\n- {}", probs.join("\n- ")));
    }
    let d = p.draft.clone();
    let pid = s(d.get("codename"));
    if ws.read("product", &pid).map_err(|e| e.to_string())?.is_some() {
        return Err(format!("코드네임 {pid} 제품이 이미 있습니다 — 1단계에서 코드네임을 바꿔 주세요"));
    }
    // 작업 폴더는 제품을 만들기 전에 확보한다 — 못 만들면 확정하지 않는다
    if let Some(w) = p.workdir.as_deref() {
        prepare_workdir(Path::new(w))?;
    }
    let e = |x: xita_domain::DomainError| x.to_string();
    let money = d.get("monetization").cloned().unwrap_or(json!({}));
    let mut prod = Doc::default();
    prod.set("name", s(d.get("name")));
    prod.set("status", "production");
    prod.set("production_status", "DEVELOPMENT");
    if let Some(w) = p.workdir.as_deref() {
        prod.set("repo_path", w);
    }
    // 소유자가 확정한 포트폴리오(그룹) — 없으면 기타(빈 값)
    if let Some(pf) = p.portfolio.as_deref().filter(|x| !x.is_empty()) {
        prod.set("portfolio", pf);
    }
    for (k, v) in [("description", s(d.get("one_liner"))), ("current_goal", s(d.get("problem")))] {
        if !v.is_empty() {
            prod.set(k, v);
        }
    }
    ws.journal("product", &pid, &format!("기획 확정 제품: {}", name(p))).map_err(e)?;
    ws.upsert("product", &pid, prod).map_err(e)?;

    let art_id = format!("{pid}-plan");
    let mut art = Doc::default();
    art.set("name", format!("{} 기획서", name(p)));
    art.set("product", pid.as_str());
    art.set("kind", "spec");
    art.set("summary", s(d.get("one_liner")));
    art.set("source", format!("planning/{}", p.id));
    art.body = render(p, true);
    // 기획서 끝에 작업 환경을 남긴다 — 이 기획서를 읽고 작업하는 에이전트가 폴더·가이드·에셋을 알게
    let env = work_env(ws, p);
    if !env.is_empty() {
        art.body.push_str("\n## 작업 환경\n\n");
        art.body.push_str(&env);
        art.body.push('\n');
    }
    ws.journal("artifact", &art_id, "기획서").map_err(e)?;
    ws.upsert("artifact", &art_id, art).map_err(e)?;

    if !s(money.get("model")).is_empty() {
        let decision: Vec<String> =
            ["model", "details", "pricing"].iter().map(|k| s(money.get(*k))).filter(|x| !x.is_empty()).collect();
        let reason = s(money.get("free_vs_paid"));
        records::add_decision(
            ws,
            &pid,
            "수익 모델",
            &decision.join(" — "),
            Some(&reason).filter(|r| !r.is_empty()).map(|r| r.as_str()),
            None,
        )
        .map_err(e)?;
    }

    let mut created = Vec::new();
    let add_change = |title: &str, status: &str, ms: &str, note: Option<String>, prio: Option<&str>| {
        let title: String = title.trim().chars().take(200).collect();
        if title.chars().count() < 2 {
            return Ok::<(), String>(());
        }
        let note = note.filter(|n| !n.is_empty());
        work::create_change(
            ws,
            NewChange {
                product: &pid,
                title: &title,
                status: Some(status),
                priority: prio,
                note: note.as_deref(),
                milestone: Some(ms),
                origin: None,
            },
        )
        .map_err(e)?;
        Ok(())
    };
    let proposed: Vec<Value> = arr(d.get("milestones")).into_iter().filter(|m| !s(m.get("name")).is_empty()).collect();
    if !proposed.is_empty() {
        for (i, m) in proposed.iter().enumerate() {
            let target = s(m.get("target"));
            let date = target.len() == 10
                && target
                    .chars()
                    .enumerate()
                    .all(|(i, c)| if i == 4 || i == 7 { c == '-' } else { c.is_ascii_digit() });
            let ms = work::create_milestone(ws, &pid, &s(m.get("name")), date.then_some(target.as_str()), None)
                .map_err(e)?;
            let mid = ms.doc.id().to_string();
            created.push(json!({"id": mid, "name": s(m.get("name"))}));
            for it in arr(m.get("items")) {
                add_change(&feature_title(&it), if i == 0 { "PLAN" } else { "IDEA" }, &mid, None, None)?;
            }
        }
    } else {
        let ms = work::create_milestone(ws, &pid, "MVP", None, None).map_err(e)?;
        let mvp = ms.doc.id().to_string();
        created.push(json!({"id": mvp, "name": "MVP"}));
        for f in arr(d.get("mvp_features")) {
            add_change(&feature_title(&f), "PLAN", &mvp, Some(s(f.get("why"))), None)?;
        }
        let ext = arr(d.get("extensions"));
        if !ext.is_empty() {
            let ms = work::create_milestone(ws, &pid, "확장", None, None).map_err(e)?;
            let mid = ms.doc.id().to_string();
            created.push(json!({"id": mid, "name": "확장"}));
            for f in ext {
                add_change(&feature_title(&f), "IDEA", &mid, Some(s(f.get("why"))), priority(&s(f.get("priority"))))?;
            }
        }
    }
    let one = s(d.get("one_liner"));
    ws.record_event(
        "PLAN_CONFIRMED",
        Some(&pid),
        None,
        &format!("기획 확정: {}", name(p)),
        Some(&one).filter(|x| !x.is_empty()).map(|x| x.as_str()),
    )
    .map_err(e)?;
    p.status = "confirmed".into();
    p.product = Some(pid.clone());
    save(ws, p)?;
    Ok(json!({"product": pid, "milestones": created, "workdir": p.workdir}))
}

/// 기획서 '작업 환경' 항목 — 작업 폴더·가이드·에셋 (하나도 없으면 빈 문자열)
fn work_env(ws: &Workspace, p: &Plan) -> String {
    let mut lines = Vec::new();
    if let Some(w) = p.workdir.as_deref() {
        lines.push(format!("- **작업 폴더**: `{w}`"));
    }
    let name_of =
        |id: &str| ws.read("artifact", id).ok().flatten().map(|d| d.get_str("name").unwrap_or(id).to_string());
    let guides: Vec<String> = p.guides.iter().filter_map(|id| name_of(id)).collect();
    if !guides.is_empty() {
        lines.push(format!("- **참고 가이드**: {}", guides.join(", ")));
    }
    let mut assets = Vec::new();
    for id in &p.assets {
        let Some(path) = crate::portfolio::library::asset_file(ws, id) else { continue };
        let name = name_of(id).unwrap_or_else(|| id.clone());
        assets.push(format!("{name} (`{}`)", path.display()));
    }
    if !assets.is_empty() {
        lines.push(format!("- **참고 에셋**: {}", assets.join(", ")));
    }
    lines.join("\n")
}

fn model_ko(m: &str) -> &str {
    match m {
        "ads" => "광고",
        "iap" => "인앱 결제",
        "subscription" => "구독",
        "paid" => "유료",
        "mixed" => "혼합",
        "none" => "수익 없음",
        other => other,
    }
}

/// 사람이 읽는 기획서. 빈 섹션에는 "아직 정하지 않았어요" 를 넣는다
pub fn render(p: &Plan, for_artifact: bool) -> String {
    let d = &p.draft;
    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    let mut head = Vec::new();
    let code = s(d.get("codename"));
    head.push(format!("# {}{}", name(p), if code.is_empty() { String::new() } else { format!(" ({code})") }));
    head.push(String::new());
    let one = s(d.get("one_liner"));
    if !one.is_empty() {
        head.push(format!("> {one}"));
        head.push(String::new());
    }
    if !for_artifact {
        let state = match p.status.as_str() {
            "confirmed" => "확정".to_string(),
            "abandoned" => "중단".to_string(),
            _ => format!("작성 중 ({}/{} {})", p.stage + 1, STAGES.len(), STAGES[p.stage.min(STAGES.len() - 1)].title),
        };
        head.push(format!("상태: {state}"));
        head.push(String::new());
    }
    let platform = s(d.get("platform"));
    if !platform.is_empty() {
        head.push(format!("플랫폼: {platform}"));
        head.push(String::new());
    }
    let bullets =
        |items: Vec<String>| items.into_iter().filter(|x| !x.is_empty()).map(|x| format!("- {x}")).collect::<Vec<_>>();
    let with_why = |f: &Value| {
        let why = s(f.get("why"));
        format!("{}{}", feature_title(f), if why.is_empty() { String::new() } else { format!(" — {why}") })
    };

    let mut prob = Vec::new();
    for (k, label) in
        [("target_users", "타깃"), ("problem", "문제"), ("situation", "상황"), ("differentiator", "차별점")]
    {
        let v = s(d.get(k));
        if !v.is_empty() {
            prob.push(format!("- **{label}**: {v}"));
        }
    }
    let alts = arr(d.get("alternatives"));
    if !alts.is_empty() {
        let a: Vec<String> =
            alts.iter().map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string())).collect();
        prob.push(format!("- **대안·경쟁**: {}", a.join(", ")));
    }
    sections.push(("문제·타깃".into(), prob));

    let mut mvp = bullets(arr(d.get("mvp_features")).iter().map(with_why).collect());
    let oos = arr(d.get("out_of_scope"));
    if !oos.is_empty() {
        mvp.push(String::new());
        mvp.push("이번엔 안 함:".into());
        mvp.extend(bullets(oos.iter().map(|x| x.as_str().unwrap_or_default().to_string()).collect()));
    }
    sections.push(("핵심 기능 (MVP)".into(), mvp));
    sections.push(("확장 기능".into(), bullets(arr(d.get("extensions")).iter().map(with_why).collect())));

    let money = d.get("monetization").cloned().unwrap_or(json!({}));
    let mut m = Vec::new();
    let model = s(money.get("model"));
    if !model.is_empty() {
        m.push(format!("- **모델**: {}", model_ko(&model)));
    }
    for (k, label) in [("details", "내용"), ("pricing", "가격"), ("free_vs_paid", "무료/유료 경계")] {
        let v = s(money.get(k));
        if !v.is_empty() {
            m.push(format!("- **{label}**: {v}"));
        }
    }
    sections.push(("수익화".into(), m));

    let launch = d.get("launch").cloned().unwrap_or(json!({}));
    let join = |v: Vec<Value>| v.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
    let mut l = Vec::new();
    for (k, label) in [("stores", "스토어"), ("store_keywords", "키워드"), ("channels", "채널")] {
        let v = join(arr(launch.get(k)));
        if !v.is_empty() {
            l.push(format!("- **{label}**: {v}"));
        }
    }
    for (k, label) in [("first_week", "첫 주"), ("message", "홍보 한 줄")] {
        let v = s(launch.get(k));
        if !v.is_empty() {
            l.push(format!("- **{label}**: {v}"));
        }
    }
    sections.push(("출시·홍보".into(), l));

    let mut r = bullets(
        arr(d.get("risks"))
            .iter()
            .map(|x| {
                let mit = s(x.get("mitigation"));
                format!("{}{}", s(x.get("risk")), if mit.is_empty() { String::new() } else { format!(" → {mit}") })
            })
            .collect(),
    );
    let metrics = arr(d.get("success_metrics"));
    if !metrics.is_empty() {
        r.push(String::new());
        r.push("성공 지표:".into());
        r.extend(bullets(metrics.iter().map(|x| x.as_str().unwrap_or_default().to_string()).collect()));
    }
    let kill = s(d.get("kill_criteria"));
    if !kill.is_empty() {
        r.push(String::new());
        r.push(format!("접는 기준: {kill}"));
    }
    sections.push(("위험·성공 지표".into(), r));

    let ms = arr(d.get("milestones"));
    if !ms.is_empty() {
        let mut lines = Vec::new();
        for m in ms {
            let t = s(m.get("target"));
            lines.push(format!(
                "### {}{}",
                s(m.get("name")),
                if t.is_empty() { String::new() } else { format!(" ({t})") }
            ));
            lines.push(String::new());
            lines.extend(bullets(arr(m.get("items")).iter().map(feature_title).collect()));
            lines.push(String::new());
        }
        sections.push(("마일스톤".into(), lines));
    }

    let mut out = head.join("\n");
    for (title, body) in sections {
        let body: Vec<String> = body;
        let empty = body.iter().all(|x| x.trim().is_empty());
        out.push_str(&format!("\n## {title}\n\n"));
        if empty {
            out.push_str("_아직 정하지 않았어요_\n");
        } else {
            out.push_str(body.join("\n").trim_end());
            out.push('\n');
        }
    }
    while out.contains("\n\n\n") {
        out = out.replace("\n\n\n", "\n\n");
    }
    out.trim_end().to_string() + "\n"
}

// ---- HTTP ---------------------------------------------------------------------

/* 기획 변경의 출처 제한 해제 (변경, 2026-11-26)
 * 변경 전 정책: 기획 변경 요청(시작·답하기·단계 이동·직접 고치기·확정·중단)은 출발지 IP 가 loopback 일 때만 받았다(local 가드).
 *   같은 맥이라도 Tailscale 주소로 접속하면 출발지가 loopback 이 아니라 "planning can only be changed from this machine" 으로 막혔다.
 * 변경 후 정책: 출발지 IP 제한을 없앤다. 데몬 토큰만 맞으면 다른 기기(Tailscale 등)에서도 기획을 시작하고 진행·확정할 수 있다.
 *   인증은 데몬 auth 미들웨어(Bearer 토큰, /health·정적 웹 파일 제외 전부)가 그대로 담당한다.
 * 변경 이유: 외부 기기에서도 당연히 기획 작업이 가능해야 한다 (소유자 결정 2026-11-26). 같은 맥에서 Tailscale 주소로 열어도
 *   기획 시작이 막히던 문제를 푼다.
 * 영향 범위: /v1/plans 변경 API 6개(create·turn·stage·patch·confirm·abandon). 조회(list·get)는 원래부터 출처 제한이 없었다.
 *   다른 모듈(providers·deploy·adids·integrations·listing 등)의 로컬 가드는 그대로다. */
pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/v1/plans", get(list_req).post(create_req).layer(axum::extract::DefaultBodyLimit::max(BODY_MAX)))
        .route("/v1/plans/{id}", get(get_req))
        .route("/v1/plans/{id}/turn", post(turn_req).layer(axum::extract::DefaultBodyLimit::max(BODY_MAX)))
        .route("/v1/plans/{id}/stage", post(stage_req))
        .route("/v1/plans/{id}/patch", post(patch_req))
        .route("/v1/plans/{id}/model", post(model_req))
        .route("/v1/plans/{id}/setup", post(setup_req))
        .route("/v1/plans/{id}/confirm", post(confirm_req))
        .route("/v1/plans/{id}/abandon", post(abandon_req))
}

fn fail(message: impl Into<String>) -> Json<Value> {
    Json(json!({"ok": false, "code": "PLAN", "message": message.into(), "recoverable": true}))
}

fn view(p: &Plan) -> Json<Value> {
    let stages: Vec<Value> = STAGES.iter().map(|s| json!({"key": s.key, "title": s.title})).collect();
    Json(json!({
        "ok": true, "plan": p, "name": name(p), "stages": stages, "markdown": render(p, false),
        "problems": problems(p), "gaps": gaps(p),
    }))
}

/// 같은 기획에 겹친 요청은 차례로 (AI 턴이 길어도 서로 덮어쓰지 않게)
fn lock(id: &str) -> Arc<tokio::sync::Mutex<()>> {
    static L: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    L.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(id.to_string())
        .or_default()
        .clone()
}

async fn list_req(State(st): State<Shared>) -> Json<Value> {
    Json(json!({"ok": true, "plans": list(&st.ws)}))
}

async fn get_req(State(st): State<Shared>, UrlPath(id): UrlPath<String>) -> Json<Value> {
    match load(&st.ws, &id) {
        Ok(p) => view(&p),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize, Default)]
struct CreateReq {
    #[serde(default)]
    idea: Option<String>,
    #[serde(default)]
    attachments: Vec<Attachment>,
    /// 시작 때 고른 프로바이더·모델·추론 (선택). 비면 설정된 자동 선택을 쓴다.
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    /// 기획 내내 따를 가이드 문서·참고 에셋(artifact id)과 확정 때 등록할 작업 폴더 (선택)
    #[serde(default)]
    guides: Vec<String>,
    #[serde(default)]
    assets: Vec<String>,
    #[serde(default)]
    workdir: Option<String>,
}

/// 기획이 고른 가이드·에셋 id 를 검사한다 — 있는 것만, 중복 없이, 종류가 맞아야 한다
fn pick_library(ws: &Workspace, ids: &[String], guides: bool) -> Result<Vec<String>, String> {
    let (kind, many) = if guides {
        (crate::portfolio::library::GUIDE_KIND, "가이드는")
    } else {
        (crate::portfolio::library::ASSET_KIND, "에셋은")
    };
    let what = if guides { "가이드" } else { "에셋" };
    if ids.len() > MAX_LIBRARY_PICKS {
        return Err(format!("{many} 한 기획에 {MAX_LIBRARY_PICKS}개까지입니다"));
    }
    let mut out = Vec::new();
    for id in ids.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if out.iter().any(|x| x == id) {
            continue;
        }
        let doc = ws.read("artifact", id).map_err(|e| e.to_string())?;
        if doc.as_ref().and_then(|d| d.get_str("kind")) != Some(kind) {
            return Err(format!("{what}를 찾을 수 없습니다: {id}"));
        }
        out.push(id.to_string());
    }
    Ok(out)
}

/* 기획 시작 때 모델·추론 선택 (새, 2026-11-26)
 * 변경 전 정책: 기획 AI 는 설정된 자동 선택([portfolio.models] planning → advice_provider → fallback)만 썼고, 사용자가 고를 수 없었다.
 * 변경 후 정책: 시작 때 provider·model·effort 를 받아 기획에 저장하고, 그 기획의 모든 턴이 이 선택을 먼저 쓴다(실패 시 자동 대체).
 *   선택이 없으면 종전 자동 선택 그대로. effort 는 협상(Negotiating)으로 지원하지 않는 강도를 낮춰 쓴다.
 * 변경 이유: 어떤 프로바이더의 모델과 추론으로 기획할지 시작 때 골라야 한다 (소유자 2026-11-26).
 * 영향 범위: /v1/plans 생성 요청과 기획 AI 턴. 선택 없는 기획은 전과 같다. */
async fn create_req(State(st): State<Shared>, body: Option<Json<CreateReq>>) -> Json<Value> {
    let CreateReq { idea, attachments, provider, model, effort, guides, assets, workdir } =
        body.map(|b| b.0).unwrap_or_default();
    // 가이드·에셋·작업 폴더는 AI 를 부르기 전에 확인한다 — 틀리면 기획을 만들지 않는다
    let picked = pick_library(&st.ws, &guides, true).and_then(|g| Ok((g, pick_library(&st.ws, &assets, false)?)));
    let ((guides, assets), workdir) =
        match picked.and_then(|ga| match workdir.as_deref().map(str::trim).filter(|w| !w.is_empty()) {
            Some(w) => check_workdir(w).map(|p| (ga, Some(p.to_string_lossy().into_owned()))),
            None => Ok((ga, None)),
        }) {
            Ok(x) => x,
            Err(e) => return fail(e),
        };
    let text = idea.as_deref().map(str::trim).unwrap_or_default();
    let (full, images) = match user_content(text, &attachments) {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    // 세션에는 친 말만 남긴다 (첨부 원문은 이번 AI 호출에만)
    let shown = if text.is_empty() && !attachments.is_empty() { "(첨부로 시작)" } else { text };
    let mut p = new_plan(Some(shown));
    let pick = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    p.provider = pick(provider);
    p.model = pick(model);
    p.effort = pick(effort);
    p.guides = guides;
    p.assets = assets;
    p.workdir = workdir;
    turn_with(&st.ws, &st.home, &mut p, Some(full.as_str()).filter(|f| !f.is_empty()), images).await;
    match save(&st.ws, &mut p) {
        Ok(()) => view(&p),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
struct TurnReq {
    #[serde(default)]
    message: String,
    #[serde(default)]
    attachments: Vec<Attachment>,
}

async fn turn_req(State(st): State<Shared>, UrlPath(id): UrlPath<String>, Json(b): Json<TurnReq>) -> Json<Value> {
    let l = lock(&id);
    let _g = l.lock().await;
    let mut p = match load(&st.ws, &id).and_then(|p| drafting(&p).map(|_| p)) {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    let text = b.message.trim().to_string();
    if text.is_empty() && b.attachments.is_empty() {
        return fail("메시지가 비었습니다");
    }
    let (full, images) = match user_content(&text, &b.attachments) {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    p.messages.push(PlanMessage {
        role: "user".into(),
        // 세션에는 친 말만 남긴다 (첨부 원문은 이번 AI 호출에만)
        content: if text.is_empty() { "(첨부만 보냄)".into() } else { text },
        stage: STAGES[p.stage].key.into(),
        at: now_iso(),
        options: None,
        source: None,
    });
    turn_with(&st.ws, &st.home, &mut p, Some(&full), images).await;
    match save(&st.ws, &mut p) {
        Ok(()) => view(&p),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
struct StageReq {
    /// next | prev | 단계 key
    to: String,
}

async fn stage_req(State(st): State<Shared>, UrlPath(id): UrlPath<String>, Json(b): Json<StageReq>) -> Json<Value> {
    let l = lock(&id);
    let _g = l.lock().await;
    let mut p = match load(&st.ws, &id).and_then(|p| drafting(&p).map(|_| p)) {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    let idx = match b.to.as_str() {
        "next" => p.stage.checked_add(1),
        "prev" => p.stage.checked_sub(1),
        k => STAGES.iter().position(|s| s.key == k),
    };
    let Some(idx) = idx.filter(|i| *i < STAGES.len()) else { return fail("갈 수 없는 단계입니다") };
    p.stage = idx;
    let key = STAGES[idx].key;
    if !p.messages.iter().any(|m| m.stage == key && m.role == "assistant") {
        turn(&st.ws, &st.home, &mut p, None).await;
    }
    match save(&st.ws, &mut p) {
        Ok(()) => view(&p),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
struct PatchReq {
    patch: Map<String, Value>,
}

/// 초안 직접 고치기 (AI 를 거치지 않는다). null 은 지운다
async fn patch_req(State(st): State<Shared>, UrlPath(id): UrlPath<String>, Json(b): Json<PatchReq>) -> Json<Value> {
    let l = lock(&id);
    let _g = l.lock().await;
    let mut p = match load(&st.ws, &id).and_then(|p| drafting(&p).map(|_| p)) {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    for (k, v) in b.patch {
        if v.is_null() {
            p.draft.remove(&k);
        } else {
            p.draft.insert(k, v);
        }
    }
    match save(&st.ws, &mut p) {
        Ok(()) => view(&p),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize, Default)]
struct ModelReq {
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
}

/// 확정 때 제품이 들어갈 포트폴리오(그룹) 선택 — 없으면 기타. `workdir` 는 확정 전에 바꾼 작업 폴더(빈 값이면 없음)
#[derive(Deserialize, Default)]
struct ConfirmReq {
    #[serde(default)]
    portfolio: Option<String>,
    #[serde(default)]
    workdir: Option<String>,
}

/* 기획 진행 중 모델·추론 변경 (새, 2026-11-27)
 * 변경 전 정책: 모델·추론은 시작 때만 고를 수 있고, 진행 중에는 바꿀 수 없었다.
 * 변경 후 정책: 작성 중(drafting) 기획은 provider·model·effort 를 다시 정할 수 있다. 다음 턴부터 새 선택을 쓴다.
 *   빈 값은 자동 선택으로 되돌린다. 세 필드를 한꺼번에 보내 전체 선택을 맞춘다.
 * 변경 이유: 기획 중 현재 모델을 표시하고 중간에 모델을 바꿀 수 있게 (소유자 2026-11-27).
 * 영향 범위: /v1/plans/{id}/model 하나. 확정·중단된 기획은 거부. AI 턴·초안은 건드리지 않는다. */
async fn model_req(State(st): State<Shared>, UrlPath(id): UrlPath<String>, Json(b): Json<ModelReq>) -> Json<Value> {
    let l = lock(&id);
    let _g = l.lock().await;
    let mut p = match load(&st.ws, &id).and_then(|p| drafting(&p).map(|_| p)) {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    let pick = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    p.provider = pick(b.provider);
    p.model = pick(b.model);
    p.effort = pick(b.effort);
    match save(&st.ws, &mut p) {
        Ok(()) => view(&p),
        Err(e) => fail(e),
    }
}

/// 요청에 든 작업 폴더를 기획에 넣는다 — 빈 값이면 없음, 있으면 검사해서 저장
fn set_workdir(p: &mut Plan, raw: &str) -> Result<(), String> {
    p.workdir = if raw.trim().is_empty() { None } else { Some(check_workdir(raw)?.to_string_lossy().into_owned()) };
    Ok(())
}

#[derive(Deserialize, Default)]
struct SetupReq {
    /// 바꾸는 것만 보낸다 — 없는 필드는 그대로 둔다
    #[serde(default)]
    guides: Option<Vec<String>>,
    #[serde(default)]
    assets: Option<Vec<String>>,
    #[serde(default)]
    workdir: Option<String>,
}

/* 기획 중 가이드·에셋·작업 폴더 바꾸기 (새, 2026-12-21)
 * 변경 전 정책: 세 값은 기획을 시작할 때만 정할 수 있었다(작업 폴더는 확정 때 덮어쓰기만).
 * 변경 후 정책: 작성 중인 기획은 `POST /v1/plans/{id}/setup` 으로 가이드·에셋·작업 폴더를 다시 정한다. 보낸 것만 바꾸고
 *   다음 AI 턴부터 반영된다. 시작 때와 같은 검사(있는 id·쓸 수 있는 경로)를 거친다.
 * 변경 이유: 기획을 하다 작업 폴더를 정하거나 가이드를 더해도 화면이 다시 그려질 때 입력이 날아가지 않게 (소유자 2026-12-21).
 * 영향 범위: `/v1/plans/{id}/setup` 하나. 확정·중단된 기획은 거부한다. */
async fn setup_req(
    State(st): State<Shared>,
    UrlPath(id): UrlPath<String>,
    body: Option<Json<SetupReq>>,
) -> Json<Value> {
    let l = lock(&id);
    let _g = l.lock().await;
    let mut p = match load(&st.ws, &id).and_then(|p| drafting(&p).map(|_| p)) {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    if let Some(Json(req)) = body {
        let setup = (|| -> Result<(), String> {
            if let Some(g) = req.guides.as_deref() {
                p.guides = pick_library(&st.ws, g, true)?;
            }
            if let Some(a) = req.assets.as_deref() {
                p.assets = pick_library(&st.ws, a, false)?;
            }
            if let Some(w) = req.workdir.as_deref() {
                set_workdir(&mut p, w)?;
            }
            Ok(())
        })();
        if let Err(e) = setup {
            return fail(e);
        }
    }
    match save(&st.ws, &mut p) {
        Ok(()) => view(&p),
        Err(e) => fail(e),
    }
}

async fn confirm_req(
    State(st): State<Shared>,
    UrlPath(id): UrlPath<String>,
    body: Option<Json<ConfirmReq>>,
) -> Json<Value> {
    let l = lock(&id);
    let _g = l.lock().await;
    let mut p = match load(&st.ws, &id) {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    // 확정 때 고른 포트폴리오(그룹)가 있으면 제품에 싣는다 (없으면 기타)
    if let Some(Json(req)) = body.as_ref()
        && let Some(pf) = req.portfolio.as_deref()
    {
        let pf = pf.trim().to_string();
        p.portfolio = if pf.is_empty() { None } else { Some(pf) };
    }
    // 확정 전에 작업 폴더를 바꿨으면 그것을 쓴다 (빈 값이면 폴더 없이 제품만 만든다)
    if let Some(Json(req)) = body.as_ref()
        && let Some(w) = req.workdir.as_deref()
        && let Err(e) = set_workdir(&mut p, w)
    {
        return fail(e);
    }
    match confirm(&st.ws, &mut p) {
        Ok(out) => {
            let mut v = view(&p).0;
            v["created"] = out;
            Json(v)
        }
        Err(e) => fail(e),
    }
}

async fn abandon_req(State(st): State<Shared>, UrlPath(id): UrlPath<String>) -> Json<Value> {
    let l = lock(&id);
    let _g = l.lock().await;
    let mut p = match load(&st.ws, &id).and_then(|p| drafting(&p).map(|_| p)) {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    p.status = "abandoned".into();
    match save(&st.ws, &mut p) {
        Ok(()) => view(&p),
        Err(e) => fail(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws(tag: &str) -> Workspace {
        let root = std::env::temp_dir().join(format!("xita-plan-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        Workspace::open(root)
    }

    #[test]
    fn attachments_become_text_blocks_and_images() {
        // 1x1 PNG
        let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
        let att: Vec<Attachment> = serde_json::from_value(json!([
            {"kind": "text", "name": "spec.md", "content": "첫 줄\n둘째 줄"},
            {"kind": "text", "content": "붙여넣기"},
            {"kind": "image", "name": "shot.png", "data_url": png},
        ]))
        .unwrap();
        let (text, images) = user_content("  이거 봐 줘 ", &att).unwrap();
        assert!(text.starts_with("이거 봐 줘\n\n--- [File: spec.md · 2 lines] ---\n첫 줄\n둘째 줄\n"), "{text}");
        assert!(text.contains("[Paste · 1 lines]"), "{text}");
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].media_type, "image/png");

        let image_only: Vec<Attachment> = vec![att[2].clone()];
        assert_eq!(user_content("", &image_only).unwrap().0, "(그림 첨부만 보냈습니다)");
        assert_eq!(user_content("말만", &[]).unwrap().0, "말만");
    }

    #[test]
    fn bad_attachments_are_refused() {
        let text = |c: &str| Attachment::Text { name: None, content: c.into() };
        let image = |u: &str| Attachment::Image { data_url: u.into() };
        assert!(user_content("", &[text("  ")]).unwrap_err().contains("비었"));
        assert!(user_content("", &[text(&"가".repeat(MAX_TEXT_CHARS + 1))]).unwrap_err().contains("너무 깁니다"));
        assert!(user_content("", &[image("https://x/y.png")]).unwrap_err().contains("data:image"));
        assert!(user_content("", &[image("data:image/png;base64,@@@")]).unwrap_err().contains("base64"));
        assert!(user_content("", &[image(&"a".repeat(MAX_IMAGE_DATA_URL + 1))]).unwrap_err().contains("너무 큽니다"));
        let many: Vec<Attachment> = (0..=MAX_ATTACHMENTS).map(|_| text("x")).collect();
        assert!(user_content("", &many).unwrap_err().contains("8개"));
        assert!(serde_json::from_value::<Attachment>(json!({"kind": "video"})).is_err());
    }

    #[test]
    fn rule_questions_walk_the_stage_then_say_move_on() {
        let mut p = new_plan(Some("버스 도착 알림 앱"));
        for i in 0..3 {
            let t = fallback(&p);
            assert_eq!(t.stage_ready, Some(false), "question {i}");
            apply(&mut p, t, "rule");
        }
        let last = fallback(&p);
        assert_eq!(last.stage_ready, Some(true));
        assert!(last.reply.contains("다음 단계"));
        assert_eq!(p.messages[1].source.as_deref(), Some("rule"));
    }

    #[test]
    fn ai_json_is_merged_into_the_draft() {
        let mut p = new_plan(None);
        p.draft.insert("monetization".into(), json!({"model": "ads"}));
        let t = extract_json(
            "```json\n{\"reply\":\"좋아요\",\"options\":[\"광고\",1],\"draft_patch\":{\"name\":\"샘플앱\",\"codename\":\"\",\"monetization\":{\"pricing\":\"무료\"}},\"stage_summary\":\" 이름 정함 \",\"stage_ready\":true}\n```",
        )
        .unwrap();
        apply(&mut p, t, "zai/glm");
        assert_eq!(p.draft["name"], "샘플앱");
        assert!(p.draft.get("codename").is_none(), "empty values are skipped");
        assert_eq!(p.draft["monetization"], json!({"model": "ads", "pricing": "무료"}), "objects merge shallowly");
        assert_eq!(p.summaries["name"], "이름 정함");
        assert_eq!(p.ready["name"], true);
        assert_eq!(p.messages[0].options, Some(vec!["광고".to_string(), "1".to_string()]));
        assert!(extract_json("no json").is_none());
        assert!(extract_json("{\"reply\":\"  \"}").is_none());
    }

    #[test]
    fn confirm_needs_name_codename_and_mvp_then_creates_the_project() {
        let ws = ws("confirm");
        let mut p = new_plan(None);
        save(&ws, &mut p).unwrap();
        assert_eq!(problems(&p).len(), 3);
        assert!(confirm(&ws, &mut p).is_err());
        assert!(ws.read("product", "my-app").unwrap().is_none(), "nothing is created before confirming");
        p.draft.insert("name".into(), json!("샘플앱"));
        p.draft.insert("codename".into(), json!("My App"));
        p.draft.insert("mvp_features".into(), json!([{"title": "도착 알림", "why": "핵심"}, "즐겨찾기", "x"]));
        assert_eq!(problems(&p), vec!["영문 코드네임이 없습니다 (1단계, 예: my-app)".to_string()]);
        p.draft.insert("codename".into(), json!("my-app"));
        p.draft.insert("extensions".into(), json!([{"title": "위젯", "priority": "HIGH"}]));
        p.draft.insert(
            "monetization".into(),
            json!({"model": "ads", "pricing": "무료", "free_vs_paid": "광고 제거 유료"}),
        );
        assert_eq!(gaps(&p), vec!["문제·타깃", "출시·홍보", "위험·성공 지표"]);
        let out = confirm(&ws, &mut p).unwrap();
        assert_eq!(out["product"], "my-app");
        assert_eq!(out["milestones"].as_array().unwrap().len(), 2);
        let prod = ws.read("product", "my-app").unwrap().unwrap();
        assert_eq!(prod.get_str("production_status"), Some("DEVELOPMENT"));
        let changes: Vec<Doc> =
            ws.list("change").unwrap().into_iter().filter(|c| c.get_str("product") == Some("my-app")).collect();
        assert_eq!(changes.len(), 3, "the 1-char item is skipped");
        assert_eq!(changes.iter().filter(|c| c.get_str("status") == Some("PLAN")).count(), 2);
        assert!(changes.iter().any(|c| c.get_str("priority") == Some("high")));
        assert!(ws.read("artifact", "my-app-plan").unwrap().unwrap().body.contains("## 핵심 기능 (MVP)"));
        let decisions = ws.list("decision").unwrap();
        assert!(decisions.iter().any(|d| d.get_str("decision") == Some("ads — 무료")));
        assert_eq!(load(&ws, &p.id).unwrap().status, "confirmed");
        assert!(confirm(&ws, &mut p).is_err(), "confirmed once");

        // 같은 코드네임이 있으면 확정하지 않는다
        let mut q = new_plan(None);
        q.draft = p.draft.clone();
        q.status = "drafting".into();
        assert!(confirm(&ws, &mut q).unwrap_err().contains("이미 있습니다"));
    }

    #[test]
    fn confirm_writes_the_chosen_portfolio_group() {
        let ws = ws("confirm-portfolio");
        let mut p = new_plan(None);
        p.draft.insert("name".into(), json!("그룹제품"));
        p.draft.insert("codename".into(), json!("group-app"));
        p.draft.insert("mvp_features".into(), json!(["핵심"]));
        p.portfolio = Some("my-apps".into());
        save(&ws, &mut p).unwrap();
        confirm(&ws, &mut p).unwrap();
        let prod = ws.read("product", "group-app").unwrap().unwrap();
        assert_eq!(prod.get_str("portfolio"), Some("my-apps"), "고른 그룹이 제품에 실린다");

        // 그룹을 안 고르면 portfolio 필드가 없다(기타)
        let mut q = new_plan(None);
        q.draft.insert("name".into(), json!("기타제품"));
        q.draft.insert("codename".into(), json!("other-app"));
        q.draft.insert("mvp_features".into(), json!(["핵심"]));
        save(&ws, &mut q).unwrap();
        confirm(&ws, &mut q).unwrap();
        assert_eq!(ws.read("product", "other-app").unwrap().unwrap().get_str("portfolio"), None);
    }

    #[test]
    fn render_marks_empty_sections_and_list_skips_broken_files() {
        let ws = ws("render");
        let mut p = new_plan(None);
        p.draft.insert("name".into(), json!("앱"));
        let md = render(&p, false);
        assert!(md.starts_with("# 앱\n"));
        assert!(md.contains("상태: 작성 중 (1/8 이름·한 줄 소개)"));
        assert!(md.contains("## 수익화\n\n_아직 정하지 않았어요_\n"));
        assert!(!md.contains("\n\n\n"));
        assert!(!render(&p, true).contains("상태:"));
        save(&ws, &mut p).unwrap();
        std::fs::write(dir(&ws).join("broken.json"), "{").unwrap();
        assert_eq!(list(&ws).len(), 1);
        assert!(load(&ws, "../x").is_err());
    }

    /// 시작 때 고른 프로바이더·모델·추론이 기획에 저장되고 이어 읽어도 그대로다 (없으면 필드 자체를 안 남긴다)
    #[test]
    fn plan_model_selection_round_trips() {
        let ws = ws("model-sel");
        let mut p = new_plan(Some("앱"));
        p.provider = Some("zai".into());
        p.model = Some("glm-5.3".into());
        p.effort = Some("high".into());
        save(&ws, &mut p).unwrap();
        let loaded = load(&ws, &p.id).unwrap();
        assert_eq!(loaded.provider.as_deref(), Some("zai"));
        assert_eq!(loaded.model.as_deref(), Some("glm-5.3"));
        assert_eq!(loaded.effort.as_deref(), Some("high"));
        let q = new_plan(None);
        assert!(q.provider.is_none() && q.model.is_none() && q.effort.is_none());
        let raw = std::fs::read_to_string(dir(&ws).join(format!("{}.json", p.id))).unwrap();
        assert!(raw.contains("\"provider\"") && raw.contains("\"effort\""));
    }

    /// 단계 프롬프트에 '통과 기준'(질 게이트)이 실린다 — 최종 검토는 일관성 점검
    #[test]
    fn stage_prompt_carries_the_quality_gate() {
        let mut p = new_plan(Some("앱"));
        p.stage = 1; // problem
        let prompt = stage_prompt(&p);
        assert!(prompt.contains("통과 기준:"), "{prompt}");
        assert!(prompt.contains("구체적 한 사람"), "problem 게이트가 들어가야 한다");
        p.stage = STAGES.len() - 1; // confirm
        assert!(stage_prompt(&p).contains("일관성"), "최종 검토는 일관성 점검 게이트");
        // 모든 단계에 게이트가 있다
        assert!(STAGES.iter().all(|s| !s.gate.is_empty()));
    }

    fn add_doc(ws: &Workspace, kind: &str, id: &str, name: &str, body: &str) {
        let mut d = Doc::default();
        d.set("name", name);
        d.set("kind", kind);
        d.body = body.into();
        ws.upsert("artifact", id, d).unwrap();
    }

    /// 고른 가이드는 매 턴의 system 문구에 들어가고, 없는 것·빈 것·가이드가 아닌 것은 건너뛴다. 에셋 그림은 매 턴 실린다.
    /// 세 필드가 없는 옛 기획 파일도 그대로 읽힌다.
    #[test]
    fn guides_ride_every_turn_and_missing_ones_are_skipped() {
        let ws = ws("guides");
        add_doc(&ws, "guide", "guide-game", "게임 개발 가이드", "레벨은 30개까지.\n보스는 5스테이지마다.");
        add_doc(&ws, "guide", "guide-empty", "빈 가이드", "  ");
        add_doc(&ws, "runbook", "not-guide", "운영 문서", "가이드가 아니다");
        let png = crate::portfolio::library::decode_data_url(
            "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==",
        )
        .unwrap();
        let mut a = Doc::default();
        a.set("name", "레퍼런스");
        a.set("kind", "asset");
        a.set("file", "ref.png");
        std::fs::create_dir_all(ws.root().join("assets").join("asset-ref")).unwrap();
        std::fs::write(ws.root().join("assets").join("asset-ref").join("ref.png"), &png).unwrap();
        ws.upsert("artifact", "asset-ref", a).unwrap();

        let mut p = new_plan(Some("게임"));
        assert_eq!(system_text(&ws, &p), SYSTEM, "고른 가이드가 없으면 기본 지침 그대로");
        p.guides = vec!["guide-game".into(), "guide-empty".into(), "guide-gone".into(), "not-guide".into()];
        p.assets = vec!["asset-ref".into(), "asset-gone".into(), "guide-game".into()];
        let sys = system_text(&ws, &p);
        assert!(sys.starts_with(SYSTEM) && sys.ends_with("[가이드 끝]"), "{sys}");
        assert!(sys.contains("[가이드: 게임 개발 가이드]\n레벨은 30개까지."), "{sys}");
        assert!(
            !sys.contains("가이드가 아니다") && !sys.contains("빈 가이드"),
            "종류가 다른 것·빈 것·없는 것은 빠진다"
        );
        let images = asset_images(&ws, &p);
        assert_eq!(images.len(), 1, "그림 에셋 하나만 실린다");
        assert_eq!(images[0].media_type, "image/png");

        save(&ws, &mut p).unwrap();
        let path = dir(&ws).join(format!("{}.json", p.id));
        let mut old: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for k in ["guides", "assets", "workdir"] {
            old.as_object_mut().unwrap().remove(k);
        }
        std::fs::write(&path, serde_json::to_string(&old).unwrap()).unwrap();
        let loaded = load(&ws, &p.id).unwrap();
        assert!(loaded.guides.is_empty() && loaded.assets.is_empty() && loaded.workdir.is_none());
        let _ = std::fs::remove_dir_all(ws.root());
    }

    /// 가이드·에셋 id 검사 — 종류가 틀리면 거절하고 중복·빈 값은 묶는다
    #[test]
    fn picking_rejects_wrong_kinds_and_dedups() {
        let ws = ws("pick");
        add_doc(&ws, "guide", "g1", "가이드", "본문");
        add_doc(&ws, "asset", "a1", "그림", "");
        assert_eq!(pick_library(&ws, &["g1".into(), " g1 ".into(), "".into()], true).unwrap(), vec!["g1"]);
        assert!(pick_library(&ws, &["a1".into()], true).unwrap_err().contains("가이드를 찾을 수 없습니다"));
        assert!(pick_library(&ws, &["g1".into()], false).unwrap_err().contains("에셋"));
        assert!(pick_library(&ws, &["nope".into()], false).is_err());
        let _ = std::fs::remove_dir_all(ws.root());
    }

    /// 작업 폴더 검사 — 상대·루트·홈 자체·`..` 는 거절하고 `~/` 는 홈으로 편다
    #[test]
    fn workdir_must_be_a_real_folder_path() {
        assert!(check_workdir("").is_err());
        assert!(check_workdir("workspace/app").unwrap_err().contains("절대 경로"));
        assert!(check_workdir("/").is_err());
        assert!(check_workdir("/a/../b").is_err());
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
        assert!(check_workdir(home.to_str().unwrap()).is_err(), "홈 자체는 안 된다");
        assert_eq!(check_workdir("~/workspace/my-app").unwrap(), home.join("workspace").join("my-app"));
    }

    /// 확정하면 작업 폴더가 없으면 만들고 제품의 저장소 폴더로 등록하며 기획서에 작업 환경을 남긴다.
    /// 폴더를 못 쓰면(같은 이름의 파일) 제품을 만들지 않는다. 폴더 없이 확정하면 기존대로.
    #[test]
    fn confirm_creates_workdir_and_registers_it_as_the_repo() {
        let ws = ws("workdir");
        let work = ws.root().join("work").join("kit-app");
        add_doc(&ws, "guide", "guide-game", "게임 개발 가이드", "본문");
        let mut p = new_plan(None);
        p.draft.insert("name".into(), json!("키트앱"));
        p.draft.insert("codename".into(), json!("kit-app"));
        p.draft.insert("mvp_features".into(), json!([{"title": "시작 화면"}]));
        p.guides = vec!["guide-game".into()];
        let blocked = ws.root().join("a-file");
        std::fs::write(&blocked, "x").unwrap();
        p.workdir = Some(blocked.to_string_lossy().into_owned());
        assert!(confirm(&ws, &mut p).unwrap_err().contains("파일이 있습니다"));
        assert!(ws.read("product", "kit-app").unwrap().is_none());

        p.workdir = Some(work.to_string_lossy().into_owned());
        let out = confirm(&ws, &mut p).unwrap();
        assert!(work.is_dir(), "작업 폴더를 만든다");
        let prod = ws.read("product", "kit-app").unwrap().unwrap();
        assert_eq!(prod.get_str("repo_path"), Some(work.to_str().unwrap()));
        assert_eq!(out["workdir"], json!(work.to_str().unwrap()));
        let body = ws.read("artifact", "kit-app-plan").unwrap().unwrap().body;
        assert!(
            body.contains("## 작업 환경") && body.contains("게임 개발 가이드") && body.contains("작업 폴더"),
            "{body}"
        );

        let mut q = new_plan(None);
        q.draft = p.draft.clone();
        q.draft.insert("codename".into(), json!("kit-app-2"));
        confirm(&ws, &mut q).unwrap();
        assert!(ws.read("product", "kit-app-2").unwrap().unwrap().get_str("repo_path").is_none());
        assert!(!ws.read("artifact", "kit-app-2-plan").unwrap().unwrap().body.contains("## 작업 환경"));
        let _ = std::fs::remove_dir_all(ws.root());
    }
}
