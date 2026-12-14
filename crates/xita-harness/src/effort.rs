//! 추론 강도 협상. 모델별 지원표를 코드에 두지 않고 provider 응답으로 알아낸다.
//!
//! - 요청한 강도를 그대로 보낸다. provider 가 강도 관련 오류(400)로 거부하면 한 단계 낮춰 다시 보낸다.
//! - `none` 까지 거부되면 마지막으로 effort 필드를 빼고(provider 기본값) 보낸다.
//! - 받아들여진·거부된 강도는 `$XITA_HOME/cache/effort.json` 에 남겨 다음부터 바로 맞는 강도로 시작한다.
//!   지원은 단조롭지 않다 (예: Alibaba glm-5.3 은 low·high·max 만 받고 medium 은 거부) — 강도별로 기억한다.
//! - [`probe`] 는 강도마다 짧은 요청을 보내 지원 여부를 직접 확인한다 (`/effort probe`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use xita_llm::{BoxFuture, Completion, Effort, FailureCode, LlmFailure, Message, Provider, Request, StreamSink};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Support {
    #[serde(default)]
    pub accepted: BTreeSet<Effort>,
    #[serde(default)]
    pub rejected: BTreeSet<Effort>,
    /// 거부 기록 시각(epoch ms). 없는 옛 기록은 만료로 보아 다음 턴에 재검증한다
    #[serde(default)]
    pub rejected_at: BTreeMap<Effort, u64>,
}

/// 거부 기록을 믿는 기간 — 지나면 다시 시도해 본다 (일시 오류가 영구 고착되는 것을 막는다)
const REJECT_TTL_MS: u64 = 24 * 3600 * 1000;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0))
}

/// `provider/api/model` → 지원 기록
pub struct EffortCache {
    path: Option<PathBuf>,
    map: Mutex<BTreeMap<String, Support>>,
}

impl EffortCache {
    pub fn load(path: PathBuf) -> Self {
        let map = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        Self { path: Some(path), map: Mutex::new(map) }
    }

    pub fn in_memory() -> Self {
        Self { path: None, map: Mutex::new(BTreeMap::new()) }
    }

    pub fn get(&self, key: &str) -> Support {
        self.map.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(key).cloned().unwrap_or_default()
    }

    fn record(&self, key: &str, effort: Effort, ok: bool) {
        let mut map = self.map.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let s = map.entry(key.to_string()).or_default();
        let changed = if ok {
            s.rejected_at.remove(&effort);
            s.rejected.remove(&effort);
            s.accepted.insert(effort)
        } else {
            s.accepted.remove(&effort);
            s.rejected_at.insert(effort, now_ms());
            s.rejected.insert(effort)
        };
        if changed && let Some(path) = &self.path {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if let Ok(text) = serde_json::to_string_pretty(&*map) {
                let _ = std::fs::write(path, text);
            }
        }
    }

    /// 지금 믿을 수 있는 거부 기록인가 (24h 지나거나 시각 없는 옛 기록은 재검증 대상)
    pub fn is_rejected(&self, key: &str, level: Effort) -> bool {
        let s = self.get(key);
        s.rejected.contains(&level)
            && s.rejected_at.get(&level).is_some_and(|ts| now_ms().saturating_sub(*ts) < REJECT_TTL_MS)
    }

    /// 요청 강도에서 시작해, 지금 믿을 수 있는 거부 강도는 건너뛴다. `None` = effort 생략.
    pub fn start(&self, key: &str, requested: Effort) -> Option<Effort> {
        let mut e = Some(requested);
        while let Some(level) = e {
            if !self.is_rejected(key, level) {
                return Some(level);
            }
            e = level.lower();
        }
        None
    }
}

/// 강도 거부로 볼 오류인가 (400 + 추론 관련 문구)
pub fn is_effort_rejection(f: &LlmFailure) -> bool {
    if f.code != FailureCode::BadRequest {
        return false;
    }
    let m = f.message.to_ascii_lowercase();
    ["effort", "reasoning", "thinking", "budget"].iter().any(|k| m.contains(k))
}

/// provider 를 감싸 effort 를 협상한다.
pub struct Negotiating {
    pub inner: Arc<dyn Provider>,
    pub cache: Arc<EffortCache>,
}

impl Negotiating {
    fn key(&self, model: &str) -> String {
        format!("{}/{}/{}", self.inner.id(), self.inner.api(), model)
    }
}

impl Provider for Negotiating {
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn api(&self) -> &'static str {
        self.inner.api()
    }
    fn complete<'a>(&'a self, req: &'a Request, sink: StreamSink<'a>) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
        Box::pin(async move {
            let Some(requested) = req.effort else {
                let mut c = self.inner.complete(req, sink).await?;
                c.effort_sent = Some("default".into());
                return Ok(c);
            };
            let key = self.key(&req.model);
            let mut attempt = req.clone();
            attempt.effort = self.cache.start(&key, requested);
            loop {
                match self.inner.complete(&attempt, sink).await {
                    Ok(mut c) => {
                        if let Some(e) = attempt.effort {
                            self.cache.record(&key, e, true);
                        }
                        c.effort_sent = Some(attempt.effort.map_or("default", Effort::as_str).to_string());
                        return Ok(c);
                    }
                    Err(f) if is_effort_rejection(&f) && attempt.effort.is_some() => {
                        let e = attempt.effort.expect("checked");
                        self.cache.record(&key, e, false);
                        // 한 단계 아래, none 도 안 되면 effort 를 빼고 보낸다
                        attempt.effort = e.lower();
                        while let Some(level) = attempt.effort {
                            if !self.cache.is_rejected(&key, level) {
                                break;
                            }
                            attempt.effort = level.lower();
                        }
                    }
                    Err(f) => return Err(f),
                }
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProbeResult {
    Supported,
    Rejected,
    /// 강도와 무관한 오류 (네트워크·인증 등)
    Unknown(String),
}

/// 강도마다 짧은 요청을 보내 지원 여부를 확인하고 캐시에 남긴다.
pub async fn probe(provider: &dyn Provider, model: &str, cache: &EffortCache) -> Vec<(Effort, ProbeResult)> {
    let key = format!("{}/{}/{}", provider.id(), provider.api(), model);
    let sink = |_e: xita_llm::StreamEvent| {};
    let mut out = Vec::new();
    for e in Effort::ALL {
        let mut req = Request::new(model, vec![Message::user("Reply with the single word: ok")]);
        req.effort = Some(e);
        req.max_tokens = Some(e.budget_tokens().map_or(64, |b| b + 64));
        let r = match provider.complete(&req, &sink).await {
            Ok(_) => {
                cache.record(&key, e, true);
                ProbeResult::Supported
            }
            Err(f) if is_effort_rejection(&f) => {
                cache.record(&key, e, false);
                ProbeResult::Rejected
            }
            Err(f) => ProbeResult::Unknown(f.message.chars().take(120).collect()),
        };
        out.push((e, r));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use super::*;
    use xita_llm::Completion;

    /// 허용 목록에 없는 강도는 400 으로 거부하는 가짜 provider
    struct Picky {
        allowed: Vec<Option<Effort>>,
        seen: StdMutex<Vec<Option<Effort>>>,
    }

    impl Provider for Picky {
        fn id(&self) -> &str {
            "p"
        }
        fn api(&self) -> &'static str {
            "test"
        }
        fn complete<'a>(
            &'a self,
            req: &'a Request,
            _s: StreamSink<'a>,
        ) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
            self.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(req.effort);
            let ok = self.allowed.contains(&req.effort);
            Box::pin(async move {
                if ok {
                    Ok(Completion { text: "ok".into(), ..Default::default() })
                } else {
                    Err(LlmFailure::new(FailureCode::BadRequest, "'reasoning_effort' must be one of: 'low', 'high'"))
                }
            })
        }
    }

    fn req(e: Option<Effort>) -> Request {
        let mut r = Request::new("m", vec![Message::user("hi")]);
        r.effort = e;
        r
    }

    #[tokio::test]
    async fn steps_down_skipping_unsupported_and_remembers() {
        let picky =
            Arc::new(Picky { allowed: vec![Some(Effort::Low), Some(Effort::High)], seen: StdMutex::new(vec![]) });
        let n = Negotiating { inner: picky.clone(), cache: Arc::new(EffortCache::in_memory()) };
        let c = n.complete(&req(Some(Effort::Ultra)), &|_| {}).await.unwrap();
        assert_eq!(c.effort_sent.as_deref(), Some("high"));
        let c = n.complete(&req(Some(Effort::Medium)), &|_| {}).await.unwrap();
        assert_eq!(c.effort_sent.as_deref(), Some("low"), "medium 이 없으면 low");
        // 두 번째 ultra 는 기억한 거부 목록 덕에 바로 high
        picky.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        n.complete(&req(Some(Effort::Ultra)), &|_| {}).await.unwrap();
        assert_eq!(*picky.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner), vec![Some(Effort::High)]);
    }

    #[tokio::test]
    async fn falls_back_to_omitting_effort_when_none_is_rejected() {
        let picky = Arc::new(Picky { allowed: vec![None], seen: StdMutex::new(vec![]) });
        let n = Negotiating { inner: picky.clone(), cache: Arc::new(EffortCache::in_memory()) };
        let c = n.complete(&req(Some(Effort::Low)), &|_| {}).await.unwrap();
        assert_eq!(c.effort_sent.as_deref(), Some("default"));
        assert_eq!(
            *picky.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![Some(Effort::Low), Some(Effort::Off), None]
        );
    }

    #[tokio::test]
    async fn other_errors_are_not_retried() {
        struct Down;
        impl Provider for Down {
            fn id(&self) -> &str {
                "d"
            }
            fn api(&self) -> &'static str {
                "test"
            }
            fn complete<'a>(
                &'a self,
                _r: &'a Request,
                _s: StreamSink<'a>,
            ) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
                Box::pin(async { Err(LlmFailure::new(FailureCode::Auth, "bad key")) })
            }
        }
        let n = Negotiating { inner: Arc::new(Down), cache: Arc::new(EffortCache::in_memory()) };
        assert_eq!(n.complete(&req(Some(Effort::High)), &|_| {}).await.unwrap_err().code, FailureCode::Auth);
    }

    /// 거부 기록은 24h 만 믿는다 — 지나거나 시각 없는 옛 기록은 다음 턴에 재검증 (일시 오류 고착 방지)
    #[test]
    fn stale_rejections_are_retried() {
        let c = EffortCache::in_memory();
        c.record("p/test/m", Effort::High, false);
        assert_eq!(c.start("p/test/m", Effort::High), Some(Effort::Medium), "방금 기록한 거부는 건너뛴다");
        // 시각을 25h 전으로 되돌리면 만료 → high 다시 시도
        {
            let mut map = c.map.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let s = map.get_mut("p/test/m").unwrap();
            s.rejected_at.insert(Effort::High, now_ms() - 25 * 3600 * 1000);
        }
        assert_eq!(c.start("p/test/m", Effort::High), Some(Effort::High));
        // 시각 없는 옛 캐시 기록도 만료로 본다
        {
            let mut map = c.map.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let s = map.get_mut("p/test/m").unwrap();
            s.rejected_at.clear();
        }
        assert_eq!(c.start("p/test/m", Effort::High), Some(Effort::High));
    }

    #[tokio::test]
    async fn probe_records_each_level() {
        let picky = Picky { allowed: vec![Some(Effort::Low), Some(Effort::Max)], seen: StdMutex::new(vec![]) };
        let cache = EffortCache::in_memory();
        let r = probe(&picky, "m", &cache).await;
        assert_eq!(r.len(), 7);
        let s = cache.get("p/test/m");
        assert_eq!(s.accepted, [Effort::Low, Effort::Max].into_iter().collect());
        assert!(s.rejected.contains(&Effort::Medium) && s.rejected.contains(&Effort::Ultra));
    }
}
