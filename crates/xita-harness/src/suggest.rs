//! 다음 말 제안: 턴이 끝난 뒤 사용자가 이어서 칠 법한 한 줄을 모델에게 따로 묻는다.
//!
//! 대화 밖 요청이다. 세션 로그에 남지 않고 다음 턴 요청에도 들어가지 않는다(모델이 보는 대화는 그대로).
//!
//! What the model sees: 최근 대화 몇 개(잘라서)와 지시 한 줄. Token effect: 턴마다 작은 요청 하나(답 최대 80토큰).
//! KV Cache effect: 본 대화 캐시와 별개라 영향 없다.

use xita_llm::{Effort, Message, Provider, Request, Role};

const INSTRUCTION: &str = "Above is the latest part of a conversation between a user and an AI assistant. \
Write the single most likely next message the USER would send, as the user, in the user's language. \
Keep it short (under 60 characters) and concrete, e.g. a natural follow-up request or confirmation. \
Output only the message text with no quotes or explanation. If there is no natural next message, output NONE.";

/// 최근 사용자·답 메시지로 다음 말 하나. 실패하거나 마땅한 게 없으면 None.
pub async fn next_message(provider: &dyn Provider, model: &str, messages: &[Message]) -> Option<String> {
    const RECENT: usize = 6;
    const CAP: usize = 1_500;
    let picked: Vec<&Message> = messages
        .iter()
        .filter(|m| matches!(m.role, Role::User | Role::Assistant) && !m.content.trim().is_empty())
        .collect();
    let recent = &picked[picked.len().saturating_sub(RECENT)..];
    if !recent.iter().any(|m| m.role == Role::Assistant) {
        return None;
    }
    let mut transcript = String::new();
    for m in recent {
        let who = if m.role == Role::User { "user" } else { "assistant" };
        let text: String = m.content.chars().take(CAP).collect();
        transcript.push_str(&format!("[{who}] {text}\n"));
    }
    let mut req = Request::new(
        model,
        vec![Message::user(format!("<conversation>\n{transcript}</conversation>\n\n{INSTRUCTION}"))],
    );
    req.max_tokens = Some(80);
    req.effort = Some(Effort::Off);
    let sink = |_e: xita_llm::StreamEvent| {};
    let text = provider.complete(&req, &sink).await.ok()?.text;
    clean(&text)
}

/// 첫 줄만, 따옴표·접두어를 떼고, 너무 길거나 NONE 이면 버린다
fn clean(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let line = line.strip_prefix("[user]").unwrap_or(line).trim();
    let line = line.trim_matches(|c| matches!(c, '"' | '\'' | '“' | '”' | '`')).trim();
    if line.is_empty() || line.eq_ignore_ascii_case("none") || line.chars().count() > 120 {
        return None;
    }
    Some(line.to_string())
}

#[cfg(test)]
mod tests {
    use super::clean;

    #[test]
    fn cleans_model_output() {
        assert_eq!(clean("  \"테스트도 돌려줘\"\n설명"), Some("테스트도 돌려줘".into()));
        assert_eq!(clean("[user] 커밋해줘"), Some("커밋해줘".into()));
        assert_eq!(clean("NONE"), None);
        assert_eq!(clean("   "), None);
        assert_eq!(clean(&"가".repeat(200)), None);
    }
}
