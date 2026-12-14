//! 세 adapter 가 공유하는 HTTP·SSE 처리와 오류 분류.

use futures::StreamExt;
use serde_json::Value;

use crate::sse::SseBuffer;
use crate::{BoxFuture, Completion, Endpoint, FailureCode, LlmFailure, RateLimit};

/* 응답 머리의 한도 돌려주기 (변경, 2026-12-11)
 * 변경 전 정책: 성공 응답의 머리는 읽지 않았다 (실패 응답의 Retry-After 만 읽었다).
 * 변경 후 정책: 성공 응답 머리의 호출·토큰 한도([`rate_limits`])를 읽어 돌려주고, adapter 가 `Completion::rate_limits` 에 싣는다.
 * 변경 이유: 사용량 조회 API 없이 응답 머리로만 한도를 알려 주는 provider(EXAONE 등)의 사용량을 AI 사용량에 보이게 (사용자 2026-12-11).
 * 영향 범위: HTTP provider 세 형식의 성공 응답. 요청·본문·오류 처리는 그대로다. */
/// 요청을 보내고 SSE `data:` payload 를 JSON 으로 하나씩 넘긴다. `on` 이 true 를 주면 멈춘다.
/// `idle` 동안 응답 머리나 다음 조각이 오지 않으면 Timeout 으로 끝낸다. 성공하면 응답 머리의 한도를 돌려준다.
pub(crate) async fn stream_json(
    rb: reqwest::RequestBuilder,
    idle: std::time::Duration,
    mut on: impl FnMut(&Value) -> Result<bool, LlmFailure>,
) -> Result<Vec<RateLimit>, LlmFailure> {
    let stalled = || LlmFailure::new(FailureCode::Timeout, format!("no data from provider for {idle:?}"));
    let resp = tokio::time::timeout(idle, rb.send()).await.map_err(|_| stalled())?.map_err(transport)?;
    let status = resp.status();
    if !status.is_success() {
        let retry_after_ms = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<f64>().ok())
            .map(|s| (s * 1000.0) as u64);
        let text = resp.text().await.unwrap_or_default();
        let mut message = truncate(&text, 500);
        if let Some(h) = hint(&text) {
            message.push_str(h);
        }
        let mut f = LlmFailure::new(classify_status(status.as_u16(), &text), message);
        f.retry_after_ms = retry_after_ms;
        return Err(f);
    }
    let limits = rate_limits(resp.headers());
    let mut sse = SseBuffer::default();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = tokio::time::timeout(idle, stream.next()).await.map_err(|_| stalled())? {
        let chunk = chunk.map_err(transport)?;
        for data in sse.push(&chunk) {
            if data == "[DONE]" {
                return Ok(limits);
            }
            let v: Value = serde_json::from_str(&data)
                .map_err(|e| LlmFailure::new(FailureCode::Server, format!("bad stream json: {e}")))?;
            if on(&v)? {
                return Ok(limits);
            }
        }
    }
    Ok(limits)
}

/// 응답 머리의 호출·토큰 한도. 한도와 남은 값이 둘 다 있는 창만 (모르는 꼴은 비어 있다)
pub(crate) fn rate_limits(h: &reqwest::header::HeaderMap) -> Vec<RateLimit> {
    let text = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).map(str::trim);
    let num = |name: &str| text(name).and_then(|s| s.parse::<u64>().ok());
    let mut out = Vec::new();
    // 호출 수 창 (EXAONE 등): x-day-rate-limit · x-day-rate-limit-remaining
    for w in ["second", "minute", "hour", "day"] {
        if let (Some(limit), Some(remaining)) =
            (num(&format!("x-{w}-rate-limit")), num(&format!("x-{w}-rate-limit-remaining")))
        {
            out.push(RateLimit { window: w.into(), limit, remaining, reset_secs: None });
        }
    }
    // OpenAI 꼴: x-ratelimit-limit-requests · x-ratelimit-remaining-requests · x-ratelimit-reset-requests("6m0s")
    for w in ["requests", "tokens"] {
        if let (Some(limit), Some(remaining)) =
            (num(&format!("x-ratelimit-limit-{w}")), num(&format!("x-ratelimit-remaining-{w}")))
        {
            let reset_secs = text(&format!("x-ratelimit-reset-{w}")).and_then(duration_secs);
            out.push(RateLimit { window: w.into(), limit, remaining, reset_secs });
        }
    }
    out
}

/// `6m0s`·`1h2m3s`·`20ms`·`0.5s`·`30`(초) → 초 (올림). 모르는 꼴은 None
fn duration_secs(s: &str) -> Option<u64> {
    if let Ok(n) = s.parse::<f64>() {
        return (n.is_finite() && n >= 0.0).then(|| n.ceil() as u64);
    }
    let (mut total, mut num) = (0.0_f64, String::new());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        let n: f64 = num.parse().ok()?;
        num.clear();
        total += match c {
            'h' => n * 3600.0,
            'm' if chars.peek() == Some(&'s') => {
                chars.next();
                n / 1000.0
            }
            'm' => n * 60.0,
            's' => n,
            _ => return None,
        };
    }
    num.is_empty().then(|| total.ceil() as u64)
}

/// 한 요청 전체의 상한. 평소에는 [`stream_json`] 의 무응답 시간(`timeout`)이 먼저 걸린다.
const TOTAL_FACTOR: u32 = 10;

/*
 * 변경 전 정책: `timeout_secs` 가 요청 전체 시간 상한이라, 끊김 없이 길게 스트리밍하는 정상 응답도 잘렸다.
 * 변경 후 정책: `timeout_secs` 는 무응답 시간(응답 머리·다음 조각 사이)에 쓰고, 전체 상한은 그 10배로 둔다.
 * 변경 이유: 긴 답·긴 추론이 중간에 끊기지 않게. 멈춘 연결은 전처럼 `timeout_secs` 안에 끝난다.
 * 영향 범위: HTTP provider(openai-chat·openai-responses·anthropic-messages)의 모든 요청.
 */
pub(crate) fn with_timeout<'a>(
    ep: &'a Endpoint,
    fut: impl std::future::Future<Output = Result<Completion, LlmFailure>> + Send + 'a,
) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
    Box::pin(async move {
        let total = ep.timeout * TOTAL_FACTOR;
        match tokio::time::timeout(total, fut).await {
            Ok(r) => r,
            Err(_) => Err(LlmFailure::new(FailureCode::Timeout, format!("no completion in {total:?}"))),
        }
    })
}

pub(crate) fn transport(e: reqwest::Error) -> LlmFailure {
    let code = if e.is_timeout() { FailureCode::Timeout } else { FailureCode::Transport };
    LlmFailure::new(code, e.to_string())
}

/*
 * 변경 전 정책: 429 는 모두 RateLimit 이라 재시도했다. z.ai 의 1113("Insufficient balance or no resource package")도
 *   사용량 초과처럼 보이며 몇 번 재시도한 뒤 같은 원문만 남겼다.
 * 변경 후 정책: 본문에 z.ai 오류 코드 1113 이 있으면 Auth(재시도 안 함)로 보고, 메시지 끝에 키 종류 안내를 붙인다.
 * 변경 이유: 코딩 플랜이 있어도 API Keys 의 Standard 탭 키는 1113 을 받는다. Personal Coding Plan 탭 키를 써야 한다
 *   (zai-org/feedback#789). 기다려도 풀리지 않는 오류라 재시도는 시간만 쓴다.
 * 영향 범위: HTTP provider 오류 응답 중 본문에 1113 코드가 있는 것만. 다른 429 는 그대로 RateLimit.
 *
 * 쿼터 소진도 재시도하지 않는다 (변경, 2026-12-05)
 * 변경 전 정책: `insufficient_quota`(Alibaba token-plan 월간 쿼터 소진 등) 429 도 RateLimit 이라 [retry] 횟수만큼 재시도한 뒤 실패했다.
 * 변경 후 정책: 본문에 `insufficient_quota` 또는 quota…exhausted 가 있으면 1113 과 같이 Auth(provider 단위로 막힘, 재시도 안 함)로 본다.
 *   대체 모델로 넘기는 것(하네스 can_fall_back)은 그대로 된다.
 * 변경 이유: 사용자 2026-12-05 — 쿼터 소진 때 3번 재시도하고, 대체 카드에서 고른 같은 provider 모델도 또 3번 재시도 후 실패.
 * 영향 범위: 쿼터 소진 문구가 든 429 만. 보통 요청 한도 429 는 그대로 RateLimit 재시도.
 */
pub(crate) fn classify_status(status: u16, body: &str) -> FailureCode {
    let lower = body.to_ascii_lowercase();
    match status {
        401 | 403 => FailureCode::Auth,
        408 => FailureCode::Timeout,
        429 if is_zai_no_package(body) || is_quota_exhausted(&lower) => FailureCode::Auth,
        429 => FailureCode::RateLimit,
        400 | 413 if is_overflow(&lower) => FailureCode::ContextOverflow,
        500..=599 => FailureCode::Server,
        _ => FailureCode::BadRequest,
    }
}

/// 스트림 안에서 온 오류 객체 분류 (Anthropic `overloaded_error`, Responses `response.failed` 등)
pub(crate) fn classify_error_value(err: &Value) -> LlmFailure {
    let kind = err.get("type").or_else(|| err.get("code")).and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    let message = err.get("message").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| err.to_string());
    let code = if kind.contains("overloaded") || kind.contains("server") || kind.contains("api_error") {
        FailureCode::Server
    } else if is_quota_exhausted(&kind) || is_quota_exhausted(&message.to_ascii_lowercase()) {
        // 쿼터 소진은 기다려도 풀리지 않는다 (classify_status 주석)
        FailureCode::Auth
    } else if kind.contains("rate") {
        FailureCode::RateLimit
    } else if kind.contains("auth") || kind.contains("permission") {
        FailureCode::Auth
    } else if is_overflow(&message.to_ascii_lowercase()) || kind.contains("context") {
        FailureCode::ContextOverflow
    } else if kind.contains("invalid") || kind.contains("parameter") || kind.contains("bad_request") {
        FailureCode::BadRequest
    } else {
        FailureCode::Server
    };
    LlmFailure::new(code, truncate(&message, 500))
}

/// z.ai 1113: 잔액·리소스 패키지 없음 (OpenAI 호환 `"code":"1113"`, Anthropic 호환 `[1113]`)
fn is_zai_no_package(body: &str) -> bool {
    body.contains("\"1113\"") || body.contains("[1113]")
}

/// 쿼터 소진 (OpenAI 호환 `insufficient_quota`, "quota has been exhausted"). 소문자로 받는다
fn is_quota_exhausted(lower: &str) -> bool {
    lower.contains("insufficient_quota") || (lower.contains("quota") && lower.contains("exhausted"))
}

/// 원문만으로는 고치는 법을 알기 어려운 오류에 붙일 안내
fn hint(body: &str) -> Option<&'static str> {
    is_zai_no_package(body).then_some(
        " — z.ai Coding Plan: use a key from the API Keys \"Personal Coding Plan\" tab; Standard-tab keys get 1113 even with an active plan",
    )
}

fn is_overflow(lower: &str) -> bool {
    lower.contains("context") && (lower.contains("length") || lower.contains("window") || lower.contains("too long"))
        || lower.contains("prompt is too long")
}

pub(crate) fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classifies_http_errors() {
        assert_eq!(classify_status(429, ""), FailureCode::RateLimit);
        assert_eq!(classify_status(400, "maximum context length exceeded"), FailureCode::ContextOverflow);
        assert_eq!(classify_status(400, "prompt is too long: 210000 tokens"), FailureCode::ContextOverflow);
        assert_eq!(classify_status(502, ""), FailureCode::Server);
        assert_eq!(classify_status(529, ""), FailureCode::Server);
        assert_eq!(classify_status(401, ""), FailureCode::Auth);
        let zai =
            r#"{"error":{"code":"1113","message":"Insufficient balance or no resource package. Please recharge."}}"#;
        assert_eq!(classify_status(429, zai), FailureCode::Auth);
        assert!(hint(zai).is_some_and(|h| h.contains("Personal Coding Plan")));
        let zai_anthropic = r#"{"type":"error","error":{"type":"rate_limit_error","code":"1113","message":"[1113][Insufficient balance]"}}"#;
        assert_eq!(classify_status(429, zai_anthropic), FailureCode::Auth);
        assert_eq!(hint(r#"{"error":{"code":"1308"}}"#), None);
        // 쿼터 소진은 재시도하지 않는다 (Alibaba token-plan 실제 응답 모양)
        let quota = r#"{"error":{"message":"Your token-plan 1-month quota has been exhausted. The quota will reset at 12-20 16:00:00 UTC.","type":"insufficient_quota","code":"insufficient_quota"}}"#;
        assert_eq!(classify_status(429, quota), FailureCode::Auth);
        assert_eq!(
            classify_error_value(&json!({"type": "insufficient_quota", "message": "x"})).code,
            FailureCode::Auth
        );
        assert_eq!(classify_status(429, r#"{"error":{"type":"rate_limit_exceeded"}}"#), FailureCode::RateLimit);
    }

    /// 실제 EXAONE 응답 머리 값(2026-12-11 실측)과 OpenAI 꼴
    #[test]
    fn reads_rate_limit_headers() {
        use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
        let map = |pairs: &[(&str, &str)]| {
            let mut h = HeaderMap::new();
            for (k, v) in pairs {
                h.insert(HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
            }
            h
        };
        let rl = |w: &str, limit, remaining, reset_secs| RateLimit { window: w.into(), limit, remaining, reset_secs };
        let exaone = map(&[
            ("x-day-rate-limit", "100"),
            ("x-day-rate-limit-remaining", "94"),
            ("x-minute-rate-limit", "60"),
            ("x-minute-rate-limit-remaining", "57"),
            ("x-second-rate-limit", "1"),
            ("x-second-rate-limit-remaining", "0"),
            ("x-request-id", "01a1b489"),
        ]);
        assert_eq!(
            rate_limits(&exaone),
            vec![rl("second", 1, 0, None), rl("minute", 60, 57, None), rl("day", 100, 94, None)]
        );
        let openai = map(&[
            ("x-ratelimit-limit-requests", "500"),
            ("x-ratelimit-remaining-requests", "499"),
            ("x-ratelimit-reset-requests", "120ms"),
            ("x-ratelimit-limit-tokens", "30000"),
            ("x-ratelimit-remaining-tokens", "29000"),
            ("x-ratelimit-reset-tokens", "1m2s"),
        ]);
        assert_eq!(
            rate_limits(&openai),
            vec![rl("requests", 500, 499, Some(1)), rl("tokens", 30_000, 29_000, Some(62))]
        );
        // 짝이 안 맞거나 숫자가 아니면 뺀다
        assert!(rate_limits(&map(&[("x-day-rate-limit", "100")])).is_empty());
        assert!(rate_limits(&map(&[("x-day-rate-limit", "lots"), ("x-day-rate-limit-remaining", "1")])).is_empty());
        for (s, want) in [
            ("6m0s", Some(360)),
            ("1h2m3s", Some(3_723)),
            ("0.5s", Some(1)),
            ("30", Some(30)),
            ("20ms", Some(1)),
            ("soon", None),
            ("5x", None),
        ] {
            assert_eq!(duration_secs(s), want, "{s}");
        }
    }

    #[test]
    fn classifies_stream_errors() {
        assert_eq!(
            classify_error_value(&json!({"type": "overloaded_error", "message": "busy"})).code,
            FailureCode::Server
        );
        assert_eq!(classify_error_value(&json!({"code": "rate_limit_exceeded"})).code, FailureCode::RateLimit);
    }
}
