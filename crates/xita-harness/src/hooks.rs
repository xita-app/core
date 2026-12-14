//! 기본 hook: 재시도, spill.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use xita_llm::{LlmFailure, ToolCall};
use xita_loop::{Hook, RetryDecision};
use xita_tools::ToolOutput;

use crate::config::{RetrySection, SpillSection};

/// 일시적 오류 5종만, 지수 backoff + jitter, `Retry-After` 우선.
pub struct Retry(pub RetrySection);

impl Retry {
    pub fn delay_ms(&self, failure: &LlmFailure, attempt: u32) -> u64 {
        if let Some(ms) = failure.retry_after_ms {
            return ms.min(self.0.max_ms);
        }
        let exp = self.0.base_ms.saturating_mul(1u64 << (attempt.saturating_sub(1)).min(16));
        let capped = exp.min(self.0.max_ms) as f64;
        let nanos =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
        let unit = f64::from(nanos % 1000) / 1000.0 * 2.0 - 1.0; // -1..1
        (capped * (1.0 + self.0.jitter * unit)).max(0.0) as u64
    }
}

impl Hook for Retry {
    fn on_request_error(&self, failure: &LlmFailure, attempt: u32) -> RetryDecision {
        if failure.code.is_transient() && attempt <= self.0.attempts {
            RetryDecision::Retry { delay_ms: self.delay_ms(failure, attempt) }
        } else {
            RetryDecision::GiveUp
        }
    }
}

/// 긴 도구 결과는 파일로 빼고 모델에는 앞부분과 위치만 보인다.
pub struct Spill {
    pub cfg: SpillSection,
    pub dir: PathBuf,
    counter: AtomicU64,
}

impl Spill {
    pub fn new(cfg: SpillSection, dir: PathBuf) -> Self {
        Self { cfg, dir, counter: AtomicU64::new(0) }
    }
}

impl Hook for Spill {
    fn post_tool<'a>(&'a self, call: &'a ToolCall, output: ToolOutput) -> xita_llm::BoxFuture<'a, ToolOutput> {
        Box::pin(async move { self.spill(call, output) })
    }
}

impl Spill {
    /// 긴 결과는 페이지 파일로 빼고 미리보기 + 페이지 id 만 남긴다.
    /// 원문은 바이트 그대로 보관하고, 모델은 `context_recall` 로 필요한 부분만 다시 읽는다.
    fn spill(&self, call: &ToolCall, output: ToolOutput) -> ToolOutput {
        let n = output.content.chars().count();
        if n <= self.cfg.max_inline_chars {
            return output;
        }
        let idx = self.counter.fetch_add(1, Ordering::SeqCst);
        let page = format!("{}-{idx}", sanitize(&call.id));
        let path = pages_dir(&self.dir).join(format!("{page}.txt"));
        let saved = std::fs::create_dir_all(path.parent().expect("pages dir")).and_then(|()| {
            std::fs::write(&path, &output.content)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            }
            Ok(())
        });
        let lines = output.content.lines().count();
        let preview: String = output.content.chars().take(self.cfg.max_inline_chars / 4).collect();
        let note = match saved {
            Ok(()) => format!(
                "\n\n[paged out: {n} chars, {lines} lines. page id: {page}. Read more with context_recall {{\"page\": \"{page}\", \"start_line\": N, \"end_line\": M}} or {{\"page\": \"{page}\", \"query\": \"text\"}}]"
            ),
            Err(e) => format!("\n\n[truncated: {n} chars total; could not save the rest: {e}]"),
        };
        ToolOutput { content: preview + &note, is_error: output.is_error }
    }
}

pub fn pages_dir(session_dir: &std::path::Path) -> PathBuf {
    session_dir.join("pages")
}

fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use xita_llm::FailureCode;

    fn retry() -> Retry {
        Retry(RetrySection { attempts: 2, base_ms: 500, max_ms: 10_000, jitter: 0.1 })
    }

    #[test]
    fn retries_transient_within_budget_only() {
        let r = retry();
        let slow = LlmFailure::new(FailureCode::Server, "x");
        assert!(matches!(r.on_request_error(&slow, 1), RetryDecision::Retry { .. }));
        assert!(matches!(r.on_request_error(&slow, 2), RetryDecision::Retry { .. }));
        assert_eq!(r.on_request_error(&slow, 3), RetryDecision::GiveUp);
        assert_eq!(r.on_request_error(&LlmFailure::new(FailureCode::Auth, "x"), 1), RetryDecision::GiveUp);
    }

    #[test]
    fn backoff_honors_retry_after_and_jitter_bounds() {
        let r = retry();
        let mut f = LlmFailure::new(FailureCode::RateLimit, "x");
        let d = r.delay_ms(&f, 2);
        assert!((900..=1100).contains(&d), "{d}");
        f.retry_after_ms = Some(3000);
        assert_eq!(r.delay_ms(&f, 1), 3000);
    }

    #[test]
    fn spills_long_output() {
        let dir = std::env::temp_dir().join(format!("xita-spill-{}", std::process::id()));
        let s = Spill::new(SpillSection { max_inline_chars: 40 }, dir);
        let call = ToolCall { id: "c/1".into(), name: "t".into(), arguments: "{}".into() };
        assert_eq!(s.spill(&call, ToolOutput::ok("short")).content, "short");
        let out = s.spill(&call, ToolOutput::ok("x".repeat(100)));
        assert!(
            out.content.starts_with("xxxxxxxxxx\n\n[paged out: 100 chars, 1 lines. page id: c_1-0."),
            "{}",
            out.content
        );
    }
}
