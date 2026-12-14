//! 모델 응답 머리의 호출·토큰 한도를 provider 별로 남긴다 (`$XITA_HOME/cache/rate-limits.json`). AI 사용량(`GET /v1/usage`)이 읽는다.
//!
//! - What the model sees: 없음 — 요청·응답·세션 로그를 바꾸지 않는다. 받은 [`Completion::rate_limits`] 를 파일에 적기만 한다.
//! - Token effect: 없음.
//! - KV Cache effect: 없음.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use xita_llm::{BoxFuture, Completion, LlmFailure, Provider, Request, StreamSink};

/// 한도 기록 파일
pub fn path(home: &Path) -> PathBuf {
    home.join("cache").join("rate-limits.json")
}

/// 한도 하나 ([`xita_llm::RateLimit`] 를 파일에 적는 모양)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limit {
    pub window: String,
    pub limit: u64,
    pub remaining: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_secs: Option<u64>,
}

/// provider 하나의 마지막 응답 머리
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// 그 응답을 받은 시각 (Unix 초)
    pub at: i64,
    pub limits: Vec<Limit>,
}

/// provider id → 마지막 응답 머리. 파일이 없거나 깨졌으면 비어 있다
pub fn load(path: &Path) -> BTreeMap<String, Snapshot> {
    std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// provider 하나의 값을 바꿔 적는다 (다른 provider 값은 둔다). 임시 파일에 쓴 뒤 바꿔치기해 반쯤 쓴 파일이 보이지 않는다
pub fn save(path: &Path, provider: &str, snapshot: Snapshot) -> std::io::Result<()> {
    let mut all = load(path);
    all.insert(provider.to_string(), snapshot);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    let tmp = path.with_extension(format!("json.{}-{nanos}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec(&all).map_err(std::io::Error::other)?)?;
    std::fs::rename(&tmp, path)
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/* 응답 머리 한도 기록 (새, 2026-12-11)
 * 변경 전 정책: 없음 — 응답 머리로만 한도를 알려 주는 provider(EXAONE: 일·분·초 호출 수)는 사용량을 볼 방법이 없었다.
 * 변경 후 정책: HTTP provider 의 응답에 한도가 실려 오면 provider id 로 마지막 값을 파일에 남긴다. 사용량을 보려고 따로 부르지 않는다
 *   (EXAONE 은 일일 100회라 확인용 호출이 그대로 한도를 깎는다). 적지 못해도 응답은 그대로 돌려준다.
 * 변경 이유: AI 사용량에 EXAONE 을 보이게 (사용자 2026-12-11).
 * 영향 범위: `build_provider` 로 만든 HTTP provider 의 성공 응답마다 작은 파일 쓰기 하나. 요청·응답 내용은 그대로다. */
/// provider 를 감싸 응답 머리의 한도를 기록한다
pub struct Recorded {
    pub inner: Arc<dyn Provider>,
    pub path: PathBuf,
}

impl Provider for Recorded {
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn api(&self) -> &'static str {
        self.inner.api()
    }
    fn complete<'a>(&'a self, req: &'a Request, sink: StreamSink<'a>) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
        Box::pin(async move {
            let c = self.inner.complete(req, sink).await?;
            if !c.rate_limits.is_empty() {
                let limits = c
                    .rate_limits
                    .iter()
                    .map(|l| Limit {
                        window: l.window.clone(),
                        limit: l.limit,
                        remaining: l.remaining,
                        reset_secs: l.reset_secs,
                    })
                    .collect();
                let _ = save(&self.path, self.inner.id(), Snapshot { at: now_secs(), limits });
            }
            Ok(c)
        })
    }
    fn source(&self) -> String {
        self.inner.source()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xita_llm::RateLimit;

    struct Fixed(Vec<RateLimit>);

    impl Provider for Fixed {
        fn id(&self) -> &str {
            "exaone"
        }
        fn api(&self) -> &'static str {
            "openai-chat"
        }
        fn complete<'a>(
            &'a self,
            _r: &'a Request,
            _s: StreamSink<'a>,
        ) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
            let c = Completion { text: "ok".into(), rate_limits: self.0.clone(), ..Default::default() };
            Box::pin(async move { Ok(c) })
        }
    }

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xita-ratelimits-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[tokio::test]
    async fn records_the_last_headers_per_provider_and_keeps_others() {
        let home = dir("rec");
        let file = path(&home);
        save(&file, "other", Snapshot { at: 1, limits: vec![] }).unwrap();
        let day = RateLimit { window: "day".into(), limit: 100, remaining: 94, reset_secs: None };
        let p = Recorded { inner: Arc::new(Fixed(vec![day])), path: file.clone() };
        let c = p.complete(&Request::new("k-exaone", vec![]), &|_| {}).await.unwrap();
        assert_eq!(c.text, "ok", "응답은 그대로");
        let all = load(&file);
        let s = &all["exaone"];
        assert_eq!(s.limits, vec![Limit { window: "day".into(), limit: 100, remaining: 94, reset_secs: None }]);
        assert!(s.at > 1_700_000_000, "받은 시각");
        assert!(all.contains_key("other"), "다른 provider 값은 둔다");
        // 머리가 없는 응답은 적지 않는다 (마지막 값이 남는다)
        let quiet = Recorded { inner: Arc::new(Fixed(vec![])), path: file.clone() };
        quiet.complete(&Request::new("k-exaone", vec![]), &|_| {}).await.unwrap();
        assert_eq!(load(&file)["exaone"].limits.len(), 1);
        assert!(
            std::fs::read_dir(home.join("cache")).unwrap().all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")),
            "임시 파일이 남지 않는다"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn broken_file_reads_as_empty() {
        let home = dir("broken");
        std::fs::create_dir_all(home.join("cache")).unwrap();
        std::fs::write(path(&home), "{not json").unwrap();
        assert!(load(&path(&home)).is_empty());
        let _ = std::fs::remove_dir_all(&home);
    }
}
