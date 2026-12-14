//! 요청 비용: provider 가 알려 주지 않으면 설정의 단가(`[providers.prices]`)로 계산한다.

use std::collections::BTreeMap;
use std::sync::Arc;

use xita_llm::{BoxFuture, Completion, LlmFailure, Provider, Request, StreamSink, Usage};

/// 단가(USD / 100만 토큰: 입력, 출력, 캐시 읽기, 캐시 쓰기)로 계산한 비용.
/// `input_tokens` 는 캐시 적중·쓰기를 포함한 전체라 그만큼 빼고 입력 단가를 매긴다.
pub fn cost(p: &[f64; 4], u: &Usage) -> f64 {
    let fresh = u.input_tokens.saturating_sub(u.cache_read_tokens + u.cache_write_tokens);
    (fresh as f64 * p[0]
        + u.output_tokens as f64 * p[1]
        + u.cache_read_tokens as f64 * p[2]
        + u.cache_write_tokens as f64 * p[3])
        / 1_000_000.0
}

/*
 * 변경 전 정책: 토큰 수만 보여 주고 돈으로는 얼마인지 알 수 없었다.
 * 변경 후 정책: provider 가 비용을 주면(OpenRouter `usage.cost`, Claude Code `total_cost_usd`, opencode `cost`) 그 값을,
 *   아니면 provider 설정 `prices` 의 모델 단가(없으면 `"*"`)로 계산해 usage 에 넣는다. 둘 다 없으면 비용은 비운다.
 * 변경 이유: 턴·세션 비용을 바로 확인할 수 있게 (사용자 요청).
 * 영향 범위: usage.cost_usd (세션 로그·턴 요약·/cost). 구독형은 API 기준 환산값이라 실제 청구액이 아니다.
 */
pub struct Priced {
    pub inner: Arc<dyn Provider>,
    pub prices: BTreeMap<String, [f64; 4]>,
}

impl Provider for Priced {
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn api(&self) -> &'static str {
        self.inner.api()
    }
    fn complete<'a>(&'a self, req: &'a Request, sink: StreamSink<'a>) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
        Box::pin(async move {
            let mut c = self.inner.complete(req, sink).await?;
            if c.usage.cost_usd.is_none()
                && let Some(p) = self.prices.get(&req.model).or_else(|| self.prices.get("*"))
            {
                c.usage.cost_usd = Some(cost(p, &c.usage));
            }
            Ok(c)
        })
    }
    fn source(&self) -> String {
        self.inner.source()
    }
}

/// 세션의 모든 응답 비용 합 (모르는 응답은 건너뛴다) · 비용을 아는 응답 수
pub fn session_cost(session: &xita_session::Session) -> (f64, usize) {
    let mut total = 0.0;
    let mut known = 0;
    for r in session.records() {
        if let xita_session::Event::Assistant { usage, .. } = &r.event
            && let Some(c) = usage.cost_usd
        {
            total += c;
            known += 1;
        }
    }
    (total, known)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_splits_fresh_and_cached_input() {
        let u = Usage {
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            cache_read_tokens: 800_000,
            cache_write_tokens: 100_000,
            cost_usd: None,
        };
        // 새 입력 10만 × 3 + 출력 10만 × 15 + 읽기 80만 × 0.3 + 쓰기 10만 × 3.75
        let c = cost(&[3.0, 15.0, 0.3, 3.75], &u);
        assert!((c - (0.3 + 1.5 + 0.24 + 0.375)).abs() < 1e-9, "{c}");
    }
}
