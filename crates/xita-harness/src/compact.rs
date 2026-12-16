//! 컨텍스트 압축. 정책(언제·얼마나)은 여기, 기록 형식(`context/compaction`)은 커널 세션에 있다.
//!
//! - 임계값: `max(min(W×0.8, W − 출력 예약 − 65536), W×0.5)` (작은 창 보호 포함)
//! - 원문 유지: 최근 사용자 메시지 경계부터 `retain_ratio × W` 토큰 안쪽. 남길 구간이 창을 넘으면
//!   현재 턴 안쪽의 안전 경계(사용자·assistant 메시지 앞)까지 넓혀 요약한다 (도구 호출·결과 짝은 유지).
//! - 요약은 형식과 무관하게 평문 대화록으로 만들어 요청한다 (tool_use 블록 없이도 어느 provider 든 받는다).
//!   대화록이 예산을 넘으면 청크로 나눠 요약하고 잇는다 — 요약 요청 자체가 창을 넘던 교착을 푼다.
//! - 턴 중간 체크: [`ContextCompactor`] 가 요청 직전 크기를 재고 임계값을 넘으면 압축한다 (루프 `ContextGuard`).
//!
//! ## Model Experience
//! - What the model sees: 압축 후 요약문 + 남긴 원문. 요약 요청은 평문 대화록 + 지시문.
//! - Token effect: 요약 요청은 창 예산 안쪽으로만 만든다. 압축 뒤 요청은 요약 + 유지 구간.
//! - KV Cache effect: 압축은 앞부분을 바꾸므로 provider 캐시가 한 번 끊긴다 (claude-cli 는 새 세션).

use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};
use xita_llm::{FailureCode, LlmFailure, Message, Provider, Request, Role};
use xita_session::{Event, Session};

#[derive(Debug, Clone, Copy)]
pub struct Policy {
    pub window: u64,
    pub reserve_output: u64,
    pub retain_ratio: f64,
    /// 자동 압축 임계치 비율 (설정 `[context] threshold_ratio`, 기본 0.8)
    pub threshold_ratio: f64,
}

impl Policy {
    pub fn threshold(&self) -> u64 {
        let w = self.window as i64;
        let a = (self.window as f64 * self.threshold_ratio) as i64;
        let b = w - self.reserve_output as i64 - 65_536;
        a.min(b).max(w / 2) as u64
    }

    pub fn retain_tokens(&self) -> u64 {
        (self.window as f64 * self.retain_ratio) as u64
    }

    /// 요약 요청 하나의 입력 예산 (출력 예약 + 지시문·형식 여유 제외, 바닥은 창의 1/4)
    pub fn summary_budget(&self) -> u64 {
        self.window.saturating_sub(self.reserve_output + 8_192).max(self.window / 4)
    }

    /// 현재 턴 안쪽까지 자를 때 남길 구간의 목표 — 임계값의 절반 (다음 압축까지 그만큼 여유가 생긴다)
    pub fn turn_tail(&self) -> u64 {
        self.threshold() / 2
    }
}

/*
 * 변경 전 정책: 모든 글자를 3자당 1토큰으로 셌다.
 * 변경 후 정책: 한글(음절·자모)은 1자당 1토큰, 나머지는 3자당 1토큰으로 센다.
 * 변경 이유: 한국어 대화에서 추정치가 실제의 1/3 수준이라 압축 후 표시·유지 구간·청크 예산이 크게 빗나갔다.
 * 영향 범위: 추정치를 쓰는 모든 곳(컨텍스트 표시·경계·청크 예산). 실측 usage 경로는 그대로.
 */
/// 대략적인 토큰 수. 실제 값은 usage 를 우선한다.
pub fn estimate(m: &Message) -> u64 {
    let chars = m
        .content
        .chars()
        .chain(m.tool_calls.iter().flat_map(|c| c.arguments.chars().chain(c.name.chars())))
        .chain(m.reasoning.iter().flat_map(|r| r.text.chars()));
    let (hangul, other) = count_chars(chars);
    hangul + other.div_ceil(3) + 4 + m.images.len() as u64 * 1500
}

fn is_hangul(ch: char) -> bool {
    matches!(ch, '\u{AC00}'..='\u{D7A3}' | '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}')
}

fn count_chars(chars: impl Iterator<Item = char>) -> (u64, u64) {
    let mut hangul = 0u64;
    let mut other = 0u64;
    for ch in chars {
        if is_hangul(ch) {
            hangul += 1;
        } else {
            other += 1;
        }
    }
    (hangul, other)
}

/// 텍스트만의 추정 (요약문 크기 재기)
fn estimate_text(s: &str) -> u64 {
    let (hangul, other) = count_chars(s.chars());
    hangul + other.div_ceil(3)
}

/*
 * 변경 전 정책: 요약 경계는 사용자 메시지 앞만 가능했다. 마지막 사용자 메시지 이후(현재 턴의 도구 결과)는
 *   무조건 유지해서, 단일 거대 턴은 압축할 수 없었고 턴 중간 압축도 소용이 없었다.
 * 변경 후 정책: 남길 구간이 max_tail(창 − 출력 예약 − 4096)을 넘으면 현재 턴 안쪽의 안전 경계 — 사용자 또는
 *   assistant 메시지 앞 — 로 경계를 넓힌다. assistant 앞에서 자르면 그 도구 호출·결과 짝이 통째로 남아 깨지지 않는다.
 * 변경 이유: 턴 중간 압축 체크가 실제로 컨텍스트를 줄이게 (소유자 요청 2026-11-20).
 * 영향 범위: 거대 턴의 압축. 일반 세션(유지 구간이 예산 안)은 전과 같은 경계.
 */
/* 턴 안쪽 자르기 시작점 (변경, 2026-12-11)
 * 변경 전 정책: 남길 구간이 max_tail(창 − 출력 예약 − 4096, 256K 창이면 95%)을 넘을 때만 현재 턴 안쪽으로 넓혔고,
 *   넓힐 때도 max_tail 바로 아래까지 최대한 남겼다. 사용자 메시지가 하나뿐인 긴 턴은 압축 임계값(71%)을 넘어도
 *   경계를 못 찾아 95% 까지 아무 기록 없이 압축하지 않았고, 압축해도 조금만 깎여 곧 다시 95% 가 됐다.
 * 변경 후 정책: 압축 뒤 요청 크기(시스템 메시지 + 남길 구간)가 압축 임계값을 넘으면 현재 턴 안쪽의 안전 경계
 *   (사용자·assistant 앞 — 호출·결과 짝 유지)로 넓히고, 그 크기를 임계값의 절반 이하로 맞춘다. 판정에는 실측 usage 기준
 *   크기를 쓴다(추정 × 실측/추정, 1 이상). 턴 중간 guard 가 보는 크기(시스템 포함)와 같은 기준이라 guard 가 돌면 경계도 생긴다.
 *   사용자 메시지 경계만으로 임계값 아래가 되는 세션(일반 여러 턴)은 전과 같다.
 * 변경 이유: 단일 긴 턴 세션이 71~95% 구간에서 압축 없이 돌았다 (2026-12-11).
 * 영향 범위: 현재 턴 하나만으로 임계값을 넘는 세션의 압축 경계 — 턴 중간 guard·턴 끝 자동·/compact·넘침 복구가 같은 경계를 쓴다.
 */
/// 남길 구간의 시작 seq. 줄일 게 없으면 None.
pub fn boundary(session: &Session, policy: Policy) -> Option<u64> {
    let msgs = session.messages();
    let seqs = session.message_seqs();
    let tail = |i: usize| -> u64 { msgs[i..].iter().map(estimate).sum() };
    // 압축 뒤 요청 크기: 시스템 메시지 + i 부터 남길 구간. 추정이 실측보다 작으면 그 비율만큼 키워 본다 (실측 usage 가 없으면 1)
    let full: u64 = msgs.iter().map(estimate).sum();
    let head: u64 = msgs.iter().filter(|m| m.role == Role::System).map(estimate).sum();
    let scale = (current_size(session) as f64 / full.max(1) as f64).max(1.0);
    let after = |i: usize| -> u64 { ((head + tail(i)) as f64 * scale) as u64 };
    let user_idx: Vec<usize> = msgs.iter().enumerate().filter(|(_, m)| m.role == Role::User).map(|(i, _)| i).collect();
    let last_user = *user_idx.last()?;
    let first_summarizable = msgs.iter().position(|m| m.role != Role::System)?;
    let retain = policy.retain_tokens();
    let mut chosen = last_user;
    for &i in user_idx.iter().rev() {
        if tail(i) > retain {
            break;
        }
        chosen = i;
    }
    if after(chosen) >= policy.threshold() {
        let safe: Vec<usize> =
            ((chosen + 1)..msgs.len()).filter(|&i| matches!(msgs[i].role, Role::User | Role::Assistant)).collect();
        if let Some(&i) = safe.iter().find(|&&i| after(i) <= policy.turn_tail()) {
            chosen = i;
        } else if let Some(&i) = safe.last() {
            chosen = i; // 단일 거대 메시지 등 — 최소한만 남긴다
        }
    }
    (chosen > first_summarizable).then(|| seqs[chosen])
}

pub struct Report {
    pub summarized_messages: usize,
    pub before_tokens: u64,
    pub after_tokens: u64,
}

/*
 * 변경 전 정책: 요약 지시는 도구로 찾은 사실을 남기라고만 했다.
 * 변경 후 정책: 도구 결과가 부분·중단·잘림이라고 했으면 그 단서(무엇을 못 봤는지)를 사실 옆에 같이 남기라고 한다.
 * 변경 이유: 시간 한도로 멈춘 grep 의 "일부만 검색" 안내가 요약에서 빠지면, 다음 턴이 "없다"·"이 파일들뿐" 을 확정 사실로 믿었다 (사용자 지적).
 * 영향 범위: 컨텍스트 압축 요약문. 요약 요청 토큰이 한 문장만큼 는다.
 */
const INSTRUCTION: &str = "Summarize the conversation above so the assistant can continue it without the original. \
Keep: the user's goals and preferences, decisions made, facts and numbers found with tools (with their ids/names), \
files changed (paths), verification results (tests/builds run and their outcomes), work item ids and their status, \
open tasks and next steps. If a tool result said it was partial, stopped early or truncated, keep that caveat \
next to the fact (what was not covered), so it is not later taken as complete. \
Never include secrets (API keys, tokens, passwords). \
Drop pleasantries. Write in the conversation's language. Use short bullet points.";

/*
 * 변경 전 정책: 앞부분 전체 대화록을 단일 요약 요청으로 보냈다. 긴 세션에서는 그 요청 자체가 창을 넘겨
 *   압축이 영원히 실패했다 (ContextOverflow 교착 — /compact 도 같은 경로).
 * 변경 후 정책: 대화록을 창 예산의 절반(추정 오차 여유)씩 청크로 나눠 요약하고 잇는다. 요약 요청이 넘치면
 *   청크를 반으로 쪼개고, 단일 메시지가 넘치면 렌더를 잘라 한 번 더 시도한다. 요약이 많으면 한 번 더 줄인다.
 * 변경 이유: 압축이 어떤 세션 크기에서도 성공하게 (소유자 보고 2026-11-20, 세션 1a1a90ad7a1-85690a 실증).
 * 영향 범위: 모든 압축 경로(턴 끝 자동·턴 중간 guard·넘침 복구·/compact·자식). 작은 세션은 청크 1개라 전과 같다.
 */
pub async fn compact(
    provider: &dyn Provider,
    model: &str,
    session: &mut Session,
    policy: Policy,
) -> Result<Option<Report>, String> {
    let Some(keep_from) = boundary(session, policy) else { return Ok(None) };
    let before_tokens: u64 = session.messages().iter().map(estimate).sum();
    let prefix: Vec<&Message> = session
        .messages()
        .iter()
        .zip(session.message_seqs())
        .filter(|(m, seq)| **seq < keep_from && m.role != Role::System)
        .map(|(m, _)| m)
        .collect();
    let chunk_budget = (policy.summary_budget() / 2).max(1);
    let summary = summarize_messages(provider, model, &prefix, chunk_budget).await.map_err(|e| e.to_string())?;
    let summarized_messages = prefix.len();
    session.append(Event::Compaction { summary, retained_from_seq: keep_from }).map_err(|e| e.to_string())?;
    let after_tokens = session.messages().iter().map(estimate).sum();
    Ok(Some(Report { summarized_messages, before_tokens, after_tokens }))
}

/*
 * 변경 전 정책: 청크 분할 요약 로직이 compact() 안에만 있었다.
 * 변경 후 정책: 메시지 묶음을 예산 안 청크로 요약해 잇는 부분을 summarize_messages 로 뺀다. handoff 다이제스트가 같이 쓴다.
 * 변경 이유: 새 세션으로 이어갈 때도 같은 예산화 요약을 쓰게 (브리프 ④, 2026-11-20).
 * 영향 범위: 압축·handoff 요약. 동작은 전과 같다.
 */
/// 메시지 묶음을 예산 안 청크로 나눠 요약하고 잇는다. 요청이 넘치면 청크를 쪼개거나 잘라낸다.
pub(crate) async fn summarize_messages(
    provider: &dyn Provider,
    model: &str,
    msgs: &[&Message],
    chunk_budget: u64,
) -> Result<String, LlmFailure> {
    let mut queue: std::collections::VecDeque<Vec<&Message>> = split_chunks(msgs, chunk_budget).into();
    let mut summaries: Vec<String> = Vec::new();
    while let Some(chunk) = queue.pop_front() {
        let transcript = render(&chunk);
        match summarize(provider, model, &transcript).await {
            Ok(s) => summaries.push(s),
            Err(f) if f.code == FailureCode::ContextOverflow && chunk.len() > 1 => {
                let mid = chunk.len() / 2;
                queue.push_front(chunk[mid..].to_vec());
                queue.push_front(chunk[..mid].to_vec());
            }
            Err(f) if f.code == FailureCode::ContextOverflow => {
                let capped = render_capped(&chunk, chunk_budget as usize);
                summaries.push(summarize(provider, model, &capped).await?);
            }
            Err(f) => return Err(f),
        }
    }
    let mut summary = summaries.join("\n");
    if estimate_text(&summary) > chunk_budget {
        summary = summarize(provider, model, &summary).await?;
    }
    if summary.is_empty() {
        return Err(LlmFailure::new(FailureCode::EmptyResponse, "summary was empty"));
    }
    Ok(summary)
}

/// 메시지 경계로 자른 청크들. 단일 메시지가 예산을 넘으면 혼자 한 청크 (요약 시 잘라낸다).
fn split_chunks<'a>(msgs: &[&'a Message], budget: u64) -> Vec<Vec<&'a Message>> {
    let mut out = Vec::new();
    let mut cur: Vec<&'a Message> = Vec::new();
    let mut size = 0u64;
    for &m in msgs {
        let e = estimate(m);
        if !cur.is_empty() && size + e > budget {
            out.push(std::mem::take(&mut cur));
            size = 0;
        }
        cur.push(m);
        size += e;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

async fn summarize(provider: &dyn Provider, model: &str, transcript: &str) -> Result<String, LlmFailure> {
    let mut req = Request::new(
        model,
        vec![Message::user(format!("<conversation>\n{transcript}\n</conversation>\n\n{INSTRUCTION}"))],
    );
    req.max_tokens = Some(2_048);
    let sink = |_e: xita_llm::StreamEvent| {};
    let completion = provider.complete(&req, &sink).await?;
    let summary = completion.text.trim().to_string();
    if summary.is_empty() {
        return Err(LlmFailure::new(FailureCode::EmptyResponse, "summary was empty"));
    }
    Ok(summary)
}

/// 형식 무관 평문 대화록. 긴 도구 결과는 잘라서 요약 비용을 줄인다.
fn render(msgs: &[&Message]) -> String {
    const TOOL_CAP: usize = 2_000;
    let mut out = String::new();
    for m in msgs {
        match m.role {
            Role::User => out.push_str(&format!("[user] {}\n", m.content)),
            Role::Assistant => {
                if !m.content.is_empty() {
                    out.push_str(&format!("[assistant] {}\n", m.content));
                }
                for c in &m.tool_calls {
                    out.push_str(&format!("[assistant called {}] {}\n", c.name, c.arguments));
                }
            }
            Role::Tool => {
                let body: String = m.content.chars().take(TOOL_CAP).collect();
                let cut = if m.content.chars().count() > TOOL_CAP { " …(truncated)" } else { "" };
                out.push_str(&format!("[tool result] {body}{cut}\n"));
            }
            Role::System => {}
        }
    }
    redact_secrets(&out)
}

/*
 * 변경 전 정책: 요약 대화록에 도구 결과·인자의 비밀값이 그대로 들어갔다.
 * 변경 후 정책: 렌더 단계에서 키=값 형태 비밀(api_key·token·secret·password·authorization·bearer)과 PEM 블록을 가린다.
 * 변경 이유: 압축 요약·handoff 요약에 비밀값을 넣지 않게 (브리프 제약 2026-11-20).
 * 영향 범위: 요약 요청 대화록만. 세션 로그 원문은 그대로 (모델이 이미 본 것). 커밋 해시·일반 글자는 건드리지 않는다.
 */
/* 2026-12-10: 판정을 공용 [`crate::leak::redact`] 로 옮겼다.
 * 변경 전 정책: 여기만의 줄 단위 판정(비밀 이름 뒤 8자 이상 값·모든 BEGIN 블록)으로 요약 대화록만 가렸다.
 * 변경 후 정책: 도구 결과 가림과 같은 판정을 쓴다 — 제공자 접두사 키·JWT·URL 자격증명이 더 잡히고, 코드 식·변수 참조·견본 값은
 *   가리지 않으며, 개인 키가 아닌 BEGIN 블록(공개 인증서)은 남긴다. 가림 표시는 `***MASKED…***` 하나다.
 * 변경 이유: 판정이 두 벌이면 한쪽만 고쳐진다 (소유자 2026-12-10 비밀값 유출 가드).
 * 영향 범위: 압축·handoff 요약 요청 대화록. */
fn redact_secrets(text: &str) -> String {
    crate::leak::redact(text).0
}

/*
 * 변경 전 정책: 창 크기(분모)는 설정·models.dev 최대값뿐이라 구독 실효 한도와 다를 수 있었다 (표시 100% ≠ 실제 거절).
 * 변경 후 정책: ContextOverflow 거절 시점의 크기를 provider/model 별 실효 창으로 학습해 두고, 설정값보다 작을 때만 적용한다.
 * 변경 이유: 표시값 100%와 실제 거절 시점을 일치하게 (브리프 ①, 2026-11-20). 수동 /context-window 가 최종 우선.
 * 영향 범위: policy_for 의 창 계산. 학습 파일은 $XITA_HOME/cache/learned-windows.json. 거절이 없으면 전과 같다.
 */
/// 거절에서 학습한 실효 창 (없으면 None)
pub fn learned_window(home: &Path, provider: &str, model: &str) -> Option<u64> {
    let v: Value =
        serde_json::from_str(&std::fs::read_to_string(home.join("cache").join("learned-windows.json")).ok()?).ok()?;
    v.get(format!("{provider}/{model}"))?.as_u64()
}

/* 거절 메시지에 실려 온 로그 예산 (새, 2026-12-06 / 일회성 목표, 2026-12-08)
 * 변경 전 정책(2026-12-06): 학습값은 거절 시점의 세션 크기뿐 — agy 처럼 대화록 전체를 인자에 실어 보내는 provider 는
 *   큰 세션에서 수십만 토큰을 학습해 압축 후에도 또 넘쳤다. 이 때부터 예산 표시가 있으면 그 값을 썼다.
 * 변경 후 정책(2026-12-08): 예산은 그 턴 압축의 창 상한으로만 쓰고 실효 창으로 저장하지 않는다. 저장은 예산 표시가
 *   없는 provider(HTTP — 거절 = 모델의 실제 컨텍스트 한도)만 한다 (lib.rs 의 overflow 복구 분기 참고).
 * 변경 이유: agy 의 예산 = 인자 한도 − system 크기라 거절 시점의 system 크기에 따라 바뀌는데, 저장하면
 *   모델 창이 한 번에 고정됐다 (gemini-4-neon 14,456 — 소유자 제보 2026-12-08).
 * 영향 범위: lib.rs 의 overflow 복구 분기만. 이 함수의 동작은 그대로다. */
pub(crate) fn usable_log_tokens(f: &LlmFailure) -> Option<u64> {
    let m = f.message.to_ascii_lowercase();
    let i = m.find("usable conversation ≈")?;
    let rest = m[i + "usable conversation ≈".len()..].trim_start();
    let end = rest.find(|c: char| !c.is_ascii_digit())?;
    rest[..end].parse::<u64>().ok().filter(|n| *n > 0)
}

/// 거절 시점 크기를 실효 창으로 기록한다 (더 작은 거절만 갱신 — 창은 줄어들지 않는다)
pub fn learn_window(home: &Path, provider: &str, model: &str, tokens: u64) {
    if tokens == 0 {
        return;
    }
    let path = home.join("cache").join("learned-windows.json");
    let mut v: Value =
        std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({}));
    let key = format!("{provider}/{model}");
    let cur = v.get(&key).and_then(Value::as_u64).unwrap_or(u64::MAX);
    if tokens < cur {
        v[key] = json!(tokens);
        let _ = std::fs::create_dir_all(home.join("cache"));
        let _ = std::fs::write(&path, v.to_string());
    }
}

/// 단일 거대 메시지용 — 렌더 결과를 예산 글자수로 자른다 (보수적으로 1자 ≈ 1토큰 취급).
pub(crate) fn render_capped(msgs: &[&Message], max_chars: usize) -> String {
    let full = render(msgs);
    if full.chars().count() <= max_chars {
        return full;
    }
    let cut: String = full.chars().take(max_chars).collect();
    format!("{cut} …(truncated)")
}

/*
 * 변경 전 정책: 자동 압축은 턴이 끝난 뒤에만 체크했다 (실측 usage 가 있을 때만).
 * 변경 후 정책: 요청 직전에도 체크한다 — 마지막 실측 usage + 그 뒤 쌓인 메시지 추정치가 임계값을 넘으면 압축.
 * 변경 이유: 긴 에이전틱 턴이 턴 안에서 창을 넘겼다 (소유자 요청 2026-11-20).
 * 영향 범위: auto_compact 가 켜진 Runner·서브에이전트의 매 요청 직전. 압축 실패는 삼킨다 — 넘치면 기존 overflow 복구가 받는다.
 */
/// 턴 중간 압축 체크 (루프 `ContextGuard`).
pub struct ContextCompactor {
    pub provider: Arc<dyn Provider>,
    pub model: String,
    pub policy: Policy,
    pub prune: crate::prune::PrunePolicy,
    pub bench: Option<Arc<crate::workbench::Workbench>>,
}

impl xita_loop::ContextGuard for ContextCompactor {
    fn before_request<'a>(&'a self, session: &'a mut Session) -> xita_llm::BoxFuture<'a, ()> {
        Box::pin(async move {
            if current_size(session) >= self.policy.threshold() {
                let hashes = self.bench.as_ref().map(|b| b.read_hashes_snapshot());
                if crate::prune::try_local_prune(session, self.policy.threshold(), self.prune, hashes.as_ref())
                    .is_some()
                {
                    return;
                }
                let _ = compact(self.provider.as_ref(), &self.model, session, self.policy).await;
            }
        })
    }
}

/*
 * 변경 전 정책: 마지막 실측 usage + 그 뒤 메시지만 셌다. CLI 가 자체 트리밍한 뒤엔 로그가 provider 상태보다
 *   커서, 실제 요청(전체 메시지 렌더) 크기를 과소평가했다 (핸드오프 §2.4 — 표시 67K vs 실제 81만~146만).
 * 변경 후 정책: 전체 메시지 추정치와 (마지막 실측 usage + 이후 메시지) 중 큰 값을 쓴다. 요청은 항상 전체
 *   messages() 를 렌더하므로 로그가 어긋나도 실제 크기를 따라간다.
 * 변경 이유: 라이브 트리밍 뒤 resume 크기를 정확히 예측·학습하게 (2026-11-20).
 * 영향 범위: 턴 중간 가드·거절 학습·에러 진단. 정상 체인에서는 실측 usage 가 우선이라 전과 같다.
 */
/// 지금 요청의 대략적 크기. 전체 메시지 추정치와 (마지막 실측 usage + 그 뒤 메시지) 중 큰 값.
pub fn current_size(session: &Session) -> u64 {
    let records = session.records();
    let full: u64 = session.messages().iter().map(estimate).sum();
    let mut base: Option<(usize, u64)> = None;
    for (i, r) in records.iter().enumerate().rev() {
        match &r.event {
            Event::Compaction { .. } | Event::Prune { .. } => break,
            Event::Assistant { usage, .. } if usage.input_tokens > 0 => {
                base = Some((i, usage.input_tokens));
                break;
            }
            _ => {}
        }
    }
    match base {
        Some((i, used)) => {
            let delta: u64 =
                records[i + 1..].iter().filter_map(|r| xita_session::derive(&r.event)).map(|m| estimate(&m)).sum();
            full.max(used + delta)
        }
        None => full,
    }
}

/*
 * 변경 전 정책: Claude CLI 가 자체 압축으로 컨텍스트를 줄여도(usage 급감) xita 로그는 그대로였다.
 *   resume 가 저장 전체 이력을 재렌더하면 표시값의 12~20배 프롬프트가 나가 overflow 가 반복됐다 (실측 핸드오프 §2.4).
 * 변경 후 정책: 연속 실측 usage 사이에 압축·헤더 변경 없이 입력이 절반 이하로 줄면 CLI 트리밍으로 보고,
 *   턴 끝에서 xita 압축을 한 번 더 돌려 로그를 CLI 상태에 맞춘다 (Compaction 기록으로 추적 가능).
 * 변경 이유: 라이브 트리밍의 영속화 — 핸드오프 §4-3 (2026-11-20).
 * 영향 범위: auto_compact 가 켜진 Runner 의 턴 끝. 자체 압축·모델 전환 뒤의 급감은 감지에서 제외.
 */
/// CLI 자체 트리밍 감지. 마지막 두 실측 usage 사이에 우리 압축이 없고, provider/model 전환도 없고,
/// 입력이 절반 이하로 줄었으면 true. (같은 값 헤더 재기록·최초 헤더는 전환으로 보지 않는다.)
pub fn cli_trimmed(session: &Session) -> bool {
    let recs = session.records();
    let mut usages = recs.iter().enumerate().filter_map(|(i, r)| match &r.event {
        Event::Assistant { usage, .. } if usage.input_tokens > 0 => Some((i, usage.input_tokens)),
        _ => None,
    });
    let Some((i_new, u_new)) = usages.next_back() else { return false };
    let Some((i_old, u_old)) = usages.next_back() else { return false };
    if recs[i_old + 1..i_new].iter().any(|r| matches!(r.event, Event::Compaction { .. } | Event::Prune { .. })) {
        return false;
    }
    let header_at = |i: usize| -> Option<(&str, &str)> {
        recs[..i].iter().rev().find_map(|r| match &r.event {
            Event::Header { provider, model, .. } => Some((provider.as_str(), model.as_str())),
            _ => None,
        })
    };
    if let (Some(a), Some(b)) = (header_at(i_new), header_at(i_old))
        && a != b
    {
        return false;
    }
    u_new * 2 <= u_old
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use xita_llm::{BoxFuture, Completion, Usage};

    fn policy(window: u64, retain_ratio: f64) -> Policy {
        Policy { window, reserve_output: 0, retain_ratio, threshold_ratio: 0.8 }
    }

    #[test]
    fn threshold_formula() {
        let p = Policy { window: 200_000, reserve_output: 8_192, retain_ratio: 0.16, threshold_ratio: 0.8 };
        assert_eq!(p.threshold(), 126_272, "W−O−65536 이 0.8W 보다 작다");
        let small = Policy { window: 32_768, reserve_output: 8_192, retain_ratio: 0.16, threshold_ratio: 0.8 };
        assert_eq!(small.threshold(), 16_384, "작은 창은 절반을 바닥으로");
        let ratio = Policy { window: 1_000_000, reserve_output: 8_192, retain_ratio: 0.16, threshold_ratio: 0.6 };
        assert_eq!(ratio.threshold(), 600_000, "설정한 비율을 따른다");
    }

    #[test]
    fn redaction_masks_secrets_but_not_hashes_or_prose() {
        let t = "api_key = \"sk-abc123456789\"\nAuthorization: Bearer xyz9876543210\npassword:hunter2secret\n\
                 input_tokens: 5000\nthe token count is 5000\ncommit 0123456789abcdef0123456789abcdef01234567\n\
                 -----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBg\n-----END PRIVATE KEY-----\n";
        let r = redact_secrets(t);
        assert!(r.contains("api_key = \"***MASKED***\""), "{r}");
        assert!(r.contains("Bearer ***MASKED***"), "{r}");
        assert!(r.contains("password:***MASKED***"), "{r}");
        assert!(r.contains("input_tokens: 5000"), "토큰 수치는 그대로");
        assert!(r.contains("the token count is 5000"), "일반 글자는 그대로");
        assert!(r.contains("0123456789abcdef0123456789abcdef01234567"), "커밋 해시는 그대로");
        assert!(r.contains("***MASKED:PRIVATE KEY***") && !r.contains("MIIEvQIBADANBg"), "{r}");
    }

    #[test]
    fn usable_log_tokens_reads_the_provider_budget_marker() {
        let mk = |m: &str| LlmFailure::new(FailureCode::ContextOverflow, m.to_string());
        let agy = mk("prompt is too long for agy -p: 1504081 bytes (limit 150000); usable conversation ≈ 13246 tokens");
        assert_eq!(usable_log_tokens(&agy), Some(13_246));
        assert_eq!(usable_log_tokens(&mk("prompt is too long")), None, "표시가 없으면 None");
        assert_eq!(usable_log_tokens(&mk("usable conversation ≈ 0 tokens")), None, "0 은 무시");
    }

    #[test]
    fn learned_window_only_lowers_and_survives_reopen() {
        let home = std::env::temp_dir().join(format!("xita-learn-win-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        assert_eq!(learned_window(&home, "p", "m"), None);
        learn_window(&home, "p", "m", 200_000);
        assert_eq!(learned_window(&home, "p", "m"), Some(200_000));
        learn_window(&home, "p", "m", 300_000);
        assert_eq!(learned_window(&home, "p", "m"), Some(200_000), "더 큰 거절은 창을 올리지 않는다");
        learn_window(&home, "p", "m", 150_000);
        assert_eq!(learned_window(&home, "p", "m"), Some(150_000));
        learn_window(&home, "p", "m", 0);
        assert_eq!(learned_window(&home, "p", "m"), Some(150_000), "0은 무시");
        let _ = std::fs::remove_dir_all(&home);
    }

    fn usage_msg(tokens: u64) -> Event {
        Event::Assistant {
            text: "ok".into(),
            tool_calls: vec![],
            usage: Usage { input_tokens: tokens, ..Default::default() },
            reasoning: None,
            effort: None,
        }
    }

    #[test]
    fn cli_trimmed_detects_drop_but_not_our_compaction_or_model_switch() {
        let dir = std::env::temp_dir().join(format!("xita-trim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = Session::create(&dir).unwrap();
        s.append(Event::System { text: "sys".into() }).unwrap();
        s.append(Event::User { text: "go".into(), images: vec![] }).unwrap();
        s.append(usage_msg(165_883)).unwrap();
        assert!(!cli_trimmed(&s), "usage 하나로는 판단 안 한다");
        s.append(usage_msg(45_736)).unwrap();
        assert!(cli_trimmed(&s), "압축 기록 없는 급감 = CLI 트리밍");
        // 우리 압축이 사이에 있으면 CLI 트리밍이 아니다
        s.append(Event::Compaction { summary: "x".into(), retained_from_seq: 1 }).unwrap();
        s.append(usage_msg(20_000)).unwrap();
        assert!(!cli_trimmed(&s));
        let _ = std::fs::remove_dir_all(&dir);
        // 모델 전환(헤더) 뒤 급감은 제외
        let dir2 = std::env::temp_dir().join(format!("xita-trim2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir2);
        let mut s2 = Session::create(&dir2).unwrap();
        s2.append(Event::Header {
            provider: "p".into(),
            model: "m1".into(),
            tools: vec![],
            params: serde_json::json!({}),
        })
        .unwrap();
        s2.append(usage_msg(100_000)).unwrap();
        s2.append(Event::Header {
            provider: "p".into(),
            model: "m2".into(),
            tools: vec![],
            params: serde_json::json!({}),
        })
        .unwrap();
        s2.append(usage_msg(30_000)).unwrap();
        assert!(!cli_trimmed(&s2), "모델 전환 뒤 급감은 트리밍이 아니다");
        let _ = std::fs::remove_dir_all(&dir2);
        // 완만한 감소는 아니다
        let dir3 = std::env::temp_dir().join(format!("xita-trim3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir3);
        let mut s3 = Session::create(&dir3).unwrap();
        s3.append(usage_msg(100_000)).unwrap();
        s3.append(usage_msg(90_000)).unwrap();
        assert!(!cli_trimmed(&s3));
        let _ = std::fs::remove_dir_all(&dir3);
    }

    #[test]
    fn hangul_counts_one_token_per_char() {
        let ko = Message::user("한글테스트");
        let en = Message::user("abcde");
        assert_eq!(estimate(&ko), 5 + 4);
        assert_eq!(estimate(&en), 2 + 4);
    }

    #[test]
    fn boundary_keeps_recent_user_turns_within_budget() {
        let dir = std::env::temp_dir().join(format!("xita-compact-{}", std::process::id()));
        let mut s = Session::create(&dir).unwrap();
        s.append(Event::System { text: "sys".into() }).unwrap();
        for i in 0..4 {
            s.append(Event::User { text: format!("question {i} {}", "x".repeat(300)), images: vec![] }).unwrap();
            s.append(Event::Assistant {
                text: "y".repeat(300),
                tool_calls: vec![],
                usage: Usage::default(),
                reasoning: None,
                effort: None,
            })
            .unwrap();
        }
        // 한 턴 ≈ 210 토큰. 유지 예산 450 이면 마지막 두 턴이 남는다.
        let p = policy(100_000, 0.0045);
        let b = boundary(&s, p).unwrap();
        let idx = s.message_seqs().iter().position(|&q| q == b).unwrap();
        assert!(s.messages()[idx].content.starts_with("question 2"));
        // 예산이 0 이어도 마지막 사용자 메시지는 남긴다
        let b0 = boundary(&s, policy(100_000, 0.0)).unwrap();
        let idx0 = s.message_seqs().iter().position(|&q| q == b0).unwrap();
        assert!(s.messages()[idx0].content.starts_with("question 3"));
    }

    /// 예산을 넘기는 요청은 ContextOverflow 로 거절하는 fake provider
    struct Capped {
        cap: u64,
        seen: Mutex<Vec<u64>>,
    }

    impl Provider for Capped {
        fn id(&self) -> &str {
            "capped"
        }
        fn api(&self) -> &'static str {
            "test"
        }
        fn complete<'a>(
            &'a self,
            req: &'a Request,
            _sink: xita_llm::StreamSink<'a>,
        ) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
            let est = estimate(&req.messages[0]);
            self.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(est);
            let ok = est <= self.cap;
            Box::pin(async move {
                if ok {
                    Ok(Completion { text: "- 요약".into(), ..Default::default() })
                } else {
                    Err(LlmFailure::new(FailureCode::ContextOverflow, "prompt is too long"))
                }
            })
        }
    }

    fn big_session(turns: usize, tag: &str) -> Session {
        let dir = std::env::temp_dir().join(format!("xita-compact-big-{tag}-{}-{}", std::process::id(), turns));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = Session::create(&dir).unwrap();
        s.append(Event::System { text: "sys".into() }).unwrap();
        for i in 0..turns {
            s.append(Event::User { text: format!("질문 {i} {}", "가".repeat(300)), images: vec![] }).unwrap();
            s.append(Event::Assistant {
                text: "답 ".repeat(150),
                tool_calls: vec![],
                usage: Usage::default(),
                reasoning: None,
                effort: None,
            })
            .unwrap();
        }
        s
    }

    #[tokio::test]
    async fn chunked_summary_stays_within_budget() {
        let mut s = big_session(40, "chunk");
        let p = policy(12_200, 0.16); // 요약 예산 ≈ 4008 → 청크 ≈ 2004
        let f = Capped { cap: 2_500, seen: Mutex::new(vec![]) };
        let r = compact(&f, "m", &mut s, p).await.unwrap().unwrap();
        let seen = f.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(seen.len() >= 2, "청크로 나뉘어야 한다: {seen:?}");
        assert!(seen.iter().all(|&e| e <= 2_500), "요약 요청이 예산을 넘지 않는다: {seen:?}");
        assert!(r.summarized_messages > 0 && r.after_tokens < r.before_tokens);
        assert!(s.records().iter().any(|rec| matches!(rec.event, Event::Compaction { .. })));
    }

    #[tokio::test]
    async fn overflowing_chunk_is_split_until_it_fits() {
        let mut s = big_session(40, "split");
        let p = policy(12_200, 0.16);
        // 청크(≈2100)는 거절되고 반쪽(≈1100)은 받는 cap — 쪼개기 경로를 탄다
        let f = Capped { cap: 1_500, seen: Mutex::new(vec![]) };
        let r = compact(&f, "m", &mut s, p).await.unwrap();
        assert!(r.is_some(), "쪼개서라도 성공해야 한다");
        let seen = f.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(seen.iter().any(|&e| e > 1_500), "먼저 큰 청크를 시도했다가");
        assert!(seen.last().unwrap() <= &1_500, "결국 작은 청크로 성공: {seen:?}");
    }

    #[tokio::test]
    async fn single_huge_turn_compacts_inside_the_turn() {
        let dir = std::env::temp_dir().join(format!("xita-compact-huge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = Session::create(&dir).unwrap();
        s.append(Event::System { text: "sys".into() }).unwrap();
        s.append(Event::User { text: "긴 작업 시작".into(), images: vec![] }).unwrap();
        for i in 0..60 {
            s.append(Event::Assistant {
                text: format!("단계 {i}"),
                tool_calls: vec![xita_llm::ToolCall {
                    id: format!("c{i}"),
                    name: "grep".into(),
                    arguments: "{}".into(),
                }],
                usage: Usage::default(),
                reasoning: None,
                effort: None,
            })
            .unwrap();
            s.append(Event::ToolResult {
                call_id: format!("c{i}"),
                name: "grep".into(),
                content: "결과 ".repeat(400),
                outcome: xita_session::Outcome::Ok,
            })
            .unwrap();
        }
        let p = policy(20_000, 0.16); // max_tail ≈ 15904 < 전체 턴 ≈ 46K
        let f = Capped { cap: 100_000, seen: Mutex::new(vec![]) };
        let r = compact(&f, "m", &mut s, p).await.unwrap();
        assert!(r.is_some(), "단일 거대 턴도 압축할 수 있어야 한다");
        // 남긴 구간은 도구 결과가 아닌 경계(사용자·assistant 앞)에서 시작한다 — 호출·결과 짝 유지
        let msgs = s.messages();
        let seqs = s.message_seqs();
        let keep = match &s.records().last().unwrap().event {
            Event::Compaction { retained_from_seq, .. } => *retained_from_seq,
            _ => panic!("압축 이벤트가 없다"),
        };
        let idx = seqs.iter().position(|&q| q == keep).unwrap();
        assert!(matches!(msgs[idx].role, Role::User | Role::Assistant), "짝이 깨지는 경계가 아니다");
        assert!(msgs[idx..].iter().map(estimate).sum::<u64>() <= p.turn_tail() + 1_000, "남긴 구간이 임계값 절반 안쪽");
    }

    /// 사용자 메시지 하나짜리 턴: 남길 구간 추정 ≈ `per_step` × `steps`, 마지막 assistant 에 실측 usage `used`
    fn one_turn(tag: &str, steps: usize, used: u64) -> Session {
        one_turn_with(tag, "sys", steps, used)
    }

    fn one_turn_with(tag: &str, system: &str, steps: usize, used: u64) -> Session {
        let dir = std::env::temp_dir().join(format!("xita-compact-one-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = Session::create(&dir).unwrap();
        s.append(Event::System { text: system.into() }).unwrap();
        s.append(Event::User { text: "긴 작업 시작".into(), images: vec![] }).unwrap();
        for i in 0..steps {
            s.append(Event::Assistant {
                text: format!("단계 {i}"),
                tool_calls: vec![xita_llm::ToolCall {
                    id: format!("c{i}"),
                    name: "grep".into(),
                    arguments: "{}".into(),
                }],
                usage: Usage { input_tokens: if i + 1 == steps { used } else { 0 }, ..Default::default() },
                reasoning: None,
                effort: None,
            })
            .unwrap();
            s.append(Event::ToolResult {
                call_id: format!("c{i}"),
                name: "grep".into(),
                content: "결과 ".repeat(100),
                outcome: xita_session::Outcome::Ok,
            })
            .unwrap();
        }
        s
    }

    fn kept(s: &Session, keep: u64) -> u64 {
        let idx = s.message_seqs().iter().position(|&q| q == keep).unwrap();
        s.messages()[idx..].iter().map(estimate).sum()
    }

    /// 2026-12-11 실측: 한 턴이 임계값(71%)과 예전 기준(95%) 사이면 경계를 못 찾아 압축이 안 됐다
    #[test]
    fn one_turn_between_threshold_and_old_max_tail_is_cut_inside_the_turn() {
        let s = one_turn("mid", 50, 0); // 남길 구간 ≈ 12.3K
        let p = policy(20_000, 0.16); // 임계값 10000, 예전 max_tail 15904, 새 목표 5000
        let tail: u64 = s.messages()[1..].iter().map(estimate).sum();
        assert!(tail >= p.threshold() && tail < 15_904, "재현 조건: 임계값과 예전 기준 사이 ({tail})");
        let keep = boundary(&s, p).expect("임계값을 넘었으니 턴 안쪽을 잘라야 한다");
        let idx = s.message_seqs().iter().position(|&q| q == keep).unwrap();
        assert_eq!(s.messages()[idx].role, Role::Assistant, "호출·결과 짝이 깨지지 않는 경계");
        let k = kept(&s, keep);
        assert!(k <= p.turn_tail() && k > p.turn_tail() / 2, "남길 구간은 임계값 절반 바로 아래까지 ({k})");
        // 임계값 아래면 손대지 않는다
        assert!(boundary(&one_turn("small", 20, 0), p).is_none(), "임계값 아래 한 턴은 그대로");
    }

    #[tokio::test]
    async fn guard_brings_one_big_turn_well_below_threshold() {
        let mut s = one_turn("guard", 50, 0);
        let p = policy(20_000, 0.16);
        assert!(current_size(&s) >= p.threshold());
        let g = ContextCompactor {
            provider: Arc::new(Capped { cap: 100_000, seen: Mutex::new(vec![]) }),
            model: "m".into(),
            policy: p,
            prune: crate::prune::PrunePolicy { enabled: false, ..Default::default() },
            bench: None,
        };
        xita_loop::ContextGuard::before_request(&g, &mut s).await;
        assert!(s.records().iter().any(|rec| matches!(rec.event, Event::Compaction { .. })), "한 턴도 압축했다");
        assert!(current_size(&s) <= p.turn_tail() + 500, "다음 압축까지 여유가 생긴다: {}", current_size(&s));
    }

    /// 실측 시점 A: 남길 구간만은 임계값 아래지만 시스템 지침을 더한 요청은 넘었다 — guard 와 같은 기준으로 자른다
    #[test]
    fn system_prompt_counts_toward_the_threshold() {
        let p = policy(20_000, 0.16); // 임계값 10000
        let s = one_turn_with("sys-heavy", &"지침".repeat(1_500), 36, 0); // 시스템 ≈ 3K + 남길 구간 ≈ 8.9K
        let tail: u64 = s.messages()[1..].iter().map(estimate).sum();
        assert!(tail < p.threshold() && current_size(&s) >= p.threshold(), "재현 조건 ({tail}, {})", current_size(&s));
        let keep = boundary(&s, p).expect("guard 가 넘었다고 본 크기면 경계도 있어야 한다");
        let head: u64 = s.messages()[..1].iter().map(estimate).sum();
        assert!(head + kept(&s, keep) <= p.turn_tail(), "압축 뒤 요청(시스템 포함)이 임계값 절반 이하");
    }

    /// 실측 usage 가 추정보다 크면 그 비율로 판정한다 — 추정만 보면 임계값 아래라도 실제로는 넘은 턴
    #[test]
    fn boundary_judges_by_measured_size_when_estimate_is_low() {
        let p = policy(20_000, 0.16);
        let estimated_only = one_turn("est", 30, 0); // 추정 ≈ 7.4K < 임계값 10000
        assert!(boundary(&estimated_only, p).is_none());
        let measured = one_turn("measured", 30, 12_000); // 실측은 임계값을 넘었다
        let keep = boundary(&measured, p).expect("실측 기준으로 넘었으면 자른다");
        let full: u64 = measured.messages().iter().map(estimate).sum();
        let scaled = kept(&measured, keep) as f64 * (current_size(&measured) as f64 / full as f64);
        assert!(scaled <= p.turn_tail() as f64 * 1.1, "실측 기준으로도 임계값 절반 근처: {scaled}");
    }

    #[tokio::test]
    async fn guard_compacts_when_projected_size_crosses_threshold() {
        let dir = std::env::temp_dir().join(format!("xita-compact-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = Session::create(&dir).unwrap();
        s.append(Event::System { text: "sys".into() }).unwrap();
        s.append(Event::User { text: "old question".into(), images: vec![] }).unwrap();
        s.append(Event::Assistant {
            text: "old answer".into(),
            tool_calls: vec![],
            usage: Usage { input_tokens: 9_500, ..Default::default() },
            reasoning: None,
            effort: None,
        })
        .unwrap();
        s.append(Event::User { text: "new question".into(), images: vec![] }).unwrap();
        s.append(Event::Assistant {
            text: String::new(),
            tool_calls: vec![xita_llm::ToolCall { id: "c1".into(), name: "grep".into(), arguments: "{}".into() }],
            usage: Usage::default(),
            reasoning: None,
            effort: None,
        })
        .unwrap();
        s.append(Event::ToolResult {
            call_id: "c1".into(),
            name: "grep".into(),
            content: "x".repeat(3_000),
            outcome: xita_session::Outcome::Ok,
        })
        .unwrap();
        let p = policy(20_000, 0.01); // 임계값 10000, 유지 예산 200
        assert!(current_size(&s) >= p.threshold());
        let g = ContextCompactor {
            provider: Arc::new(Capped { cap: 100_000, seen: Mutex::new(vec![]) }),
            model: "m".into(),
            policy: p,
            prune: crate::prune::PrunePolicy { enabled: false, ..Default::default() },
            bench: None,
        };
        xita_loop::ContextGuard::before_request(&g, &mut s).await;
        assert!(s.records().iter().any(|rec| matches!(rec.event, Event::Compaction { .. })), "턴 중간에 압축했다");
        assert!(current_size(&s) < p.threshold());
    }

    #[test]
    fn current_size_adds_delta_after_last_usage() {
        let dir = std::env::temp_dir().join(format!("xita-compact-size-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = Session::create(&dir).unwrap();
        s.append(Event::System { text: "sys".into() }).unwrap();
        s.append(Event::User { text: "hi".into(), images: vec![] }).unwrap();
        s.append(Event::Assistant {
            text: "ok".into(),
            tool_calls: vec![],
            usage: Usage { input_tokens: 1_000, ..Default::default() },
            reasoning: None,
            effort: None,
        })
        .unwrap();
        s.append(Event::ToolResult {
            call_id: "c".into(),
            name: "t".into(),
            content: "x".repeat(300),
            outcome: xita_session::Outcome::Ok,
        })
        .unwrap();
        assert_eq!(current_size(&s), 1_000 + 100 + 4);
        s.append(Event::Compaction { summary: "요약".into(), retained_from_seq: 1 }).unwrap();
        assert!(current_size(&s) < 1_000, "압축 뒤엔 추정치");
    }
}
