//! 턴 메트릭. 이벤트 스트림만 보고 계산하므로 로컬·데몬 모두 같다.
//!
//! - TTFT: 턴 시작 → 첫 답 텍스트
//! - TPS: 출력 토큰 ÷ 생성 시간. 생성 시간은 step 마다 (첫 토큰 → step 끝) 합, 도구 실행 시간은 뺀다.
//!   생성 시간이 250ms 미만이면 (한 번에 몰려 온 응답) TPS 를 내지 않는다.
//!   추론 토큰도 출력 토큰에 들어가므로 첫 토큰(추론 포함)부터 잰다.
//! - stall: 같은 step 안에서 텍스트·추론 조각 사이가 1초 이상 빈 구간. step·도구 경계는 세지 않는다.
//! - cache: 턴 입력 토큰 중 캐시 적중 비율 (토큰 기준, 요청 HIT/MISS 아님). `input_tokens` 는 캐시분 포함.
//! - write: 턴 동안 새로 캐시에 쓴 토큰 (provider 가 알려 줄 때만). 크면 캐시가 차가웠다.
//! - 모르는 값은 보이지 않는다 (N/A·0% 를 찍지 않는다).

use std::time::{Duration, Instant};

use xita_llm::Usage;
use xita_loop::AgentEvent;

const STALL: Duration = Duration::from_secs(1);
/// 이보다 짧은 생성 구간은 (한 번에 몰려 온 응답) TPS 를 재지 않는다
const MIN_GENERATION: Duration = Duration::from_millis(250);

#[derive(Debug, Clone)]
pub struct Turn {
    started: Instant,
    ended: Option<Instant>,
    first_text: Option<Instant>,
    round_first: Option<Instant>,
    last_delta: Option<Instant>,
    chain_broken: bool,
    generation: Duration,
    stalls: Vec<Duration>,
    pub tools: usize,
    usage: Usage,
    /// 이번 턴에 바뀐 파일 (경로, +줄, −줄). 같은 경로는 더한다 ([`file_change`])
    files: Vec<(String, u64, u64)>,
}

impl Turn {
    pub fn start(now: Instant) -> Self {
        Self {
            started: now,
            ended: None,
            first_text: None,
            round_first: None,
            last_delta: None,
            chain_broken: true,
            generation: Duration::ZERO,
            stalls: vec![],
            tools: 0,
            usage: Usage::default(),
            files: vec![],
        }
    }

    pub fn on_event(&mut self, e: &AgentEvent, now: Instant) {
        match e {
            AgentEvent::ToolResult { content, .. } => {
                if let Some((path, add, del)) = file_change(content) {
                    match self.files.iter_mut().find(|(p, ..)| *p == path) {
                        Some((_, a, d)) => {
                            *a += add;
                            *d += del;
                        }
                        None => self.files.push((path, add, del)),
                    }
                }
            }
            AgentEvent::Text(_) => {
                self.first_text.get_or_insert(now);
                self.delta(now);
            }
            AgentEvent::Reasoning(_) => self.delta(now),
            AgentEvent::ToolCall(_) => {
                self.tools += 1;
                self.chain_broken = true;
            }
            AgentEvent::StepStart { .. } => self.chain_broken = true,
            AgentEvent::StepEnd { usage, .. } => {
                self.close_round(now);
                self.usage.input_tokens += usage.input_tokens;
                self.usage.output_tokens += usage.output_tokens;
                self.usage.cache_read_tokens += usage.cache_read_tokens;
                self.usage.cache_write_tokens += usage.cache_write_tokens;
                self.usage.add_cost(usage.cost_usd);
            }
            _ => {}
        }
    }

    /// 턴이 끝났다. provider 집계(`usage`)가 있으면 그 값을 쓴다.
    pub fn finish(&mut self, now: Instant, usage: Option<&Usage>) {
        self.close_round(now);
        self.ended = Some(now);
        if let Some(u) = usage.filter(|u| u.input_tokens > 0 || u.output_tokens > 0) {
            self.usage = u.clone();
        }
    }

    fn delta(&mut self, now: Instant) {
        self.round_first.get_or_insert(now);
        if let Some(last) = self.last_delta
            && !self.chain_broken
        {
            let gap = now - last;
            if gap >= STALL {
                self.stalls.push(gap);
            }
        }
        self.last_delta = Some(now);
        self.chain_broken = false;
    }

    fn close_round(&mut self, now: Instant) {
        if let Some(first) = self.round_first.take() {
            self.generation += now.saturating_duration_since(first);
        }
        self.chain_broken = true;
    }

    pub fn elapsed(&self, now: Instant) -> Duration {
        self.ended.unwrap_or(now) - self.started
    }

    pub fn ttft(&self) -> Option<Duration> {
        self.first_text.map(|t| t - self.started)
    }

    /*
     * 변경 전 정책: 생성 시간이 0 보다 크면 TPS 를 냈다.
     * 변경 후 정책: 생성 시간이 MIN_GENERATION(250ms) 미만이면 TPS 를 모르는 값으로 둔다.
     * 변경 이유: provider 가 답을 모아 한 번에 보내면 생성 시간이 몇 ms 로 잡혀 TPS 가 10701 처럼 터무니없이 나온다
     *   (z.ai glm-5.1 실측). 너무 짧은 구간은 속도를 잴 수 없다.
     * 영향 범위: TUI 턴 요약, `xita run` 요약 줄, `--json` 의 tps. TTFT·시간·토큰은 그대로.
     */
    pub fn tps(&self) -> Option<f64> {
        let secs = self.generation.as_secs_f64();
        (self.usage.output_tokens > 0 && self.generation >= MIN_GENERATION)
            .then(|| self.usage.output_tokens as f64 / secs)
    }

    pub fn cache_rate(&self) -> Option<f64> {
        let u = &self.usage;
        (u.input_tokens > 0 && u.cache_read_tokens <= u.input_tokens)
            .then(|| u.cache_read_tokens as f64 / u.input_tokens as f64)
    }

    /*
     * 변경 전 정책: 턴 요약은 TPS · TTFT · 시간 · in · out · cache · write · tools · 비용 · stall 이었다.
     *   그 턴에 어떤 파일이 얼마나 바뀌었는지는 도구 묶음을 펼쳐 봐야 알았다.
     * 변경 후 정책: tools 뒤에 "파일 {n} +{A} −{D}" 를 붙인다. 도구 결과 첫 줄이 edit_file·write_file 의
     *   diff 요약(`edited|created|overwrote <경로> (+a -d)`)이면 경로별로 더한 값이다. 바뀐 파일이 없으면 없다.
     * 변경 이유: 턴이 끝나면 바뀐 파일 수와 줄 수가 바로 보이게 (2026-11-14).
     * 영향 범위: TUI 입력창 위 메트릭 줄(끝난 턴). `xita run` 은 compact 을 쓰지 않아 그대로다.
     */
    /// 한 줄 요약 (compact 순서: TPS · TTFT · 시간 · in · out · cache · stall)
    pub fn compact(&self, now: Instant) -> Vec<String> {
        let mut parts = Vec::new();
        if let Some(t) = self.tps() {
            parts.push(format!("TPS {}", tps(t)));
        }
        if let Some(t) = self.ttft() {
            parts.push(format!("TTFT {}", duration(t)));
        }
        parts.push(duration(self.elapsed(now)));
        if self.usage.input_tokens > 0 {
            parts.push(format!("in {}", tokens(self.usage.input_tokens)));
        }
        if self.usage.output_tokens > 0 {
            parts.push(format!("out {}", tokens(self.usage.output_tokens)));
        }
        if let Some(r) = self.cache_rate().filter(|r| *r > 0.0) {
            // 내림: 일부만 적중했는데 100% 로 보이지 않게
            parts.push(format!("cache {}%", (r * 100.0).floor()));
        }
        // 새로 캐시에 쓴 양: 크면 이번 턴은 캐시가 차가웠다 (첫 요청·5분 넘게 쉼·앞부분 바뀜)
        if self.usage.cache_write_tokens > 0 {
            parts.push(format!("write {}", tokens(self.usage.cache_write_tokens)));
        }
        if self.tools > 0 {
            parts.push(format!("tools {}", self.tools));
        }
        if !self.files.is_empty() {
            let (add, del) = self.files.iter().fold((0, 0), |(a, d), (_, x, y)| (a + x, d + y));
            parts.push(format!(
                "{} {} +{} −{}",
                xita_harness::i18n::t("파일", "files"),
                self.files.len(),
                tokens(add),
                tokens(del)
            ));
        }
        if let Some(c) = self.usage.cost_usd {
            parts.push(money(c));
        }
        if let Some(max) = self.stalls.iter().max() {
            parts.push(format!("stall {}×{}", duration(*max), self.stalls.len()));
        }
        parts
    }
}

/// $0.0042, $0.18, $3.21
pub fn money(usd: f64) -> String {
    if usd < 0.01 { format!("${usd:.4}") } else { format!("${usd:.2}") }
}

fn trim_zero(v: f64) -> String {
    let s = format!("{v:.1}");
    s.strip_suffix(".0").map(str::to_string).unwrap_or(s)
}

/*
 * 변경 전 정책: 토큰 수를 621 · 4.3K · 18.2K · 128K · 1.2M 처럼 줄여 보였다.
 * 변경 후 정책: 줄이지 않고 천 단위 콤마로 보인다 (621 · 4,300 · 18,240 · 128,000 · 1,200,000).
 * 변경 이유: 숫자 카운팅은 천 단위 콤마로 (사용자 요청). 약어는 실제 값이 흐려진다.
 * 영향 범위: TUI 메트릭 줄·컨텍스트 표시·압축 안내, `xita run` 끝 줄.
 */
pub fn tokens(n: u64) -> String {
    xita_harness::i18n::commas(n)
}

/// 820ms, 1.3s, 42s, 1m 30s, 1h 5m
pub fn duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    let s = d.as_secs_f64();
    if s < 10.0 {
        return format!("{}s", trim_zero(s));
    }
    if s < 60.0 {
        return format!("{}s", s.round());
    }
    let m = (s / 60.0).floor() as u64;
    if m >= 60 {
        let rest = m % 60;
        return if rest > 0 { format!("{}h {rest}m", m / 60) } else { format!("{}h", m / 60) };
    }
    let rest = (s % 60.0).round() as u64;
    if rest > 0 { format!("{m}m {rest}s") } else { format!("{m}m") }
}

/* 변경 파일 읽기 (새)
 * 변경 전 정책: 도구 결과의 diff 요약 줄은 화면에 그리기만 했다.
 * 변경 후 정책: 결과 첫 줄이 `^(edited|created|overwrote) (.+?) \(\+(\d+) -(\d+)\)` 모양(xita-harness
 *   fs_tools.rs 의 diff_summary)이면 (경로, +줄, −줄) 을 돌려준다. 경로는 가장 짧게 맞는 것(정규식의 `.+?`)이다.
 *   regex 의존성 없이 손으로 읽고, 글자 경계가 아닌 자리는 자르지 않는다(`str::get`).
 * 변경 이유: 턴별 바뀐 파일 합계 (xita 웹·xita 데스크탑과 같은 규칙, 2026-11-14).
 * 영향 범위: 메트릭 줄의 "파일 n +A −D". 모양이 다르면 None 이라 세지 않는다.
 */
pub fn file_change(content: &str) -> Option<(String, u64, u64)> {
    let first = content.lines().next()?;
    let rest = ["edited ", "created ", "overwrote "].iter().find_map(|v| first.strip_prefix(v))?;
    // 숫자 하나 이상을 읽고 남은 글을 돌려준다
    let number = |s: &str| -> Option<(u64, String)> {
        let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
        let n = digits.parse().ok()?;
        Some((n, s.chars().skip(digits.chars().count()).collect()))
    };
    rest.match_indices(" (+").find_map(|(i, _)| {
        let path = rest.get(..i).filter(|p| !p.is_empty())?;
        let (add, tail) = number(rest.get(i + " (+".len()..)?)?;
        let (del, tail) = number(tail.strip_prefix(" -")?)?;
        tail.starts_with(')').then(|| (path.to_string(), add, del))
    })
}

/* 사람이 읽는 시간 글자 (새)
 * 변경 전 정책: 걸린 시간은 메트릭 형식(`duration`: 820ms · 1.3s · 1m 30s)만 있었다.
 * 변경 후 정책: `dur(ms)` — s = max(1, round(ms/1000)). 60초 미만 "{s}초", 1시간 미만 "{m}분"(+ " {r}초"),
 *   그 위 "{h}시간"(+ " {m}분"). 영어는 "{s}s" · "{m}m {r}s" · "{h}h {m}m".
 * 변경 이유: 추론에 걸린 시간을 xita 웹·xita 데스크탑과 같은 글자로 표시 (2026-11-14).
 * 영향 범위: TUI 대화 영역의 추론 줄. 메트릭 줄의 `duration`·`ticking` 은 그대로다.
 */
pub fn dur(ms: u64) -> String {
    let s = (ms.saturating_add(500) / 1_000).max(1);
    if s < 60 {
        return xita_harness::tr!("{s}초", "{s}s");
    }
    if s < 3_600 {
        let (m, r) = (s / 60, s % 60);
        return if r > 0 {
            xita_harness::tr!("{m}분 {r}초", "{m}m {r}s")
        } else {
            xita_harness::tr!("{m}분", "{m}m")
        };
    }
    let (h, m) = (s / 3_600, s % 3_600 / 60);
    if m > 0 { xita_harness::tr!("{h}시간 {m}분", "{h}h {m}m") } else { xita_harness::tr!("{h}시간", "{h}h") }
}

/*
 * 변경 전 정책: 진행 중 타이머도 끝난 턴 요약과 같은 `duration` 형식(820ms · 1.3s · 2s · 12s)이라 매 프레임 글자 수가 바뀌었다.
 * 변경 후 정책: 진행 중에는 초 단위 정수만 쓰고 너비를 맞춘다 (` 0s`…`59s` · `1m 05s`…`59m 59s` · `1h 05m`).
 *   글자 수는 1분·1시간을 넘을 때만 바뀐다.
 * 변경 이유: 생각 중 시간이 자릿수·소수점 때문에 흔들려 뒤의 항목까지 좌우로 움직였다 (사용자 지적).
 * 영향 범위: TUI 진행 중 상태 줄의 경과 시간. 끝난 턴 요약·`xita run` 은 그대로 `duration`.
 */
/// 진행 중 타이머:  7s, 42s, 1m 05s, 1h 05m (같은 구간 안에서는 너비가 같다)
pub fn ticking(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s:>2}s")
    } else if s < 3_600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{}h {:02}m", s / 3_600, s % 3_600 / 60)
    }
}

fn tps(v: f64) -> String {
    if v >= 100.0 { format!("{}", v.round()) } else { trim_zero(v) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticking_keeps_its_width_within_each_range() {
        let w = |secs: u64| ticking(Duration::from_millis(secs * 1000 + 999)).chars().count();
        assert_eq!(ticking(Duration::from_millis(300)), " 0s");
        assert_eq!(ticking(Duration::from_millis(7_900)), " 7s");
        assert!((0..60).all(|s| w(s) == 3));
        assert!((60..600).all(|s| w(s) == 6) && (600..3600).all(|s| w(s) == 7));
        assert_eq!(ticking(Duration::from_secs(65)), "1m 05s");
        assert_eq!(ticking(Duration::from_secs(3_900)), "1h 05m");
    }

    #[test]
    fn formats_turn_metrics() {
        assert_eq!(
            [tokens(621), tokens(4_300), tokens(18_240), tokens(128_000), tokens(1_200_000)],
            ["621", "4,300", "18,240", "128,000", "1,200,000"]
        );
        let ms = Duration::from_millis;
        assert_eq!(
            [duration(ms(820)), duration(ms(1_300)), duration(ms(42_000)), duration(ms(90_000))],
            ["820ms", "1.3s", "42s", "1m 30s"]
        );
        assert_eq!((tps(72.44), tps(621.2)), ("72.4".to_string(), "621".to_string()));
    }

    #[test]
    fn ttft_tps_stall_and_cache() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut t = Turn::start(t0);
        t.on_event(&AgentEvent::StepStart { turn: 1, step: 1 }, at(0));
        t.on_event(&AgentEvent::Reasoning("r".into()), at(500));
        t.on_event(&AgentEvent::Text("a".into()), at(1_000));
        t.on_event(&AgentEvent::Text("b".into()), at(2_500)); // 1.5s 빈 구간 = stall
        let usage = Usage { input_tokens: 1_000, output_tokens: 100, cache_read_tokens: 800, ..Default::default() };
        t.on_event(&AgentEvent::StepEnd { turn: 1, step: 1, usage: usage.clone() }, at(2_500));
        // 도구 실행 3초는 생성 시간·stall 에 들어가지 않는다
        t.on_event(&AgentEvent::StepStart { turn: 1, step: 2 }, at(5_500));
        t.on_event(&AgentEvent::Text("c".into()), at(6_000));
        t.finish(
            at(6_500),
            Some(&Usage { input_tokens: 2_000, output_tokens: 150, cache_read_tokens: 1_800, ..Default::default() }),
        );

        assert_eq!(t.ttft(), Some(Duration::from_millis(1_000)));
        assert_eq!(t.stalls, vec![Duration::from_millis(1_500)]);
        assert_eq!(t.generation, Duration::from_millis(2_500), "2.0s + 0.5s");
        assert_eq!(t.tps().map(|v| v.round()), Some(60.0));
        assert_eq!(t.cache_rate(), Some(0.9));
        assert_eq!(
            t.compact(at(9_999)).join(" · "),
            "TPS 60 · TTFT 1s · 6.5s · in 2,000 · out 150 · cache 90% · stall 1.5s×1"
        );
    }

    #[test]
    fn dur_reads_like_people_talk() {
        if xita_harness::i18n::en() {
            return;
        }
        assert_eq!([dur(0), dur(400), dur(1_499), dur(1_500), dur(59_400)], ["1초", "1초", "1초", "2초", "59초"]);
        assert_eq!([dur(59_500), dur(60_000), dur(61_000), dur(3_599_000)], ["1분", "1분", "1분 1초", "59분 59초"]);
        assert_eq!([dur(3_600_000), dur(3_660_000), dur(3_659_000)], ["1시간", "1시간 1분", "1시간"]);
    }

    #[test]
    fn reads_diff_summary_lines() {
        assert_eq!(file_change("edited src/a.rs (+3 -1)\n@@ -1 +1 @@"), Some(("src/a.rs".into(), 3, 1)));
        assert_eq!(file_change("created 새 폴더/메모 (1).md (+12 -0)"), Some(("새 폴더/메모 (1).md".into(), 12, 0)));
        assert_eq!(
            file_change("edited a (+b).txt (+2 -2) · 3 replacements"),
            Some(("a (+b).txt".into(), 2, 2)),
            "모양이 맞지 않는 앞 괄호는 건너뛴다"
        );
        assert_eq!(file_change("overwrote x (+1 -9)"), Some(("x".into(), 1, 9)));
        assert_eq!(file_change("edited  (+1 -1)"), None, "빈 경로는 없다");
        assert_eq!(file_change("read src/a.rs (+3 -1)"), None);
        assert_eq!(file_change("edited src/a.rs"), None);
        assert_eq!(file_change("edited src/a.rs (+x -1)"), None);
        assert_eq!(file_change("\nedited a (+1 -1)"), None, "첫 줄만 본다");
    }

    #[test]
    fn turn_sums_changed_files_by_path() {
        let t0 = Instant::now();
        let mut t = Turn::start(t0);
        let res = |content: &str| AgentEvent::ToolResult {
            call_id: "c".into(),
            name: "edit_file".into(),
            outcome: xita_session::Outcome::Ok,
            content: content.into(),
        };
        assert!(!t.compact(t0).iter().any(|p| p.contains('−')), "바뀐 파일이 없으면 없다");
        t.on_event(&res("edited a.rs (+3 -1)"), t0);
        t.on_event(&res("edited a.rs (+2 -2)"), t0);
        // 숫자 모양이 아니면 세지 않는다
        t.on_event(&res("created b.rs (+1,000 -0)"), t0);
        t.on_event(&res("created b.rs (+1000 -0)"), t0);
        let part = t.compact(t0).into_iter().find(|p| p.contains('−')).expect("파일 조각");
        let want = format!("{} 2 +1,005 −3", xita_harness::i18n::t("파일", "files"));
        assert_eq!(part, want);
    }

    #[test]
    fn burst_response_has_no_tps() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut t = Turn::start(t0);
        t.on_event(&AgentEvent::StepStart { turn: 1, step: 1 }, at(0));
        t.on_event(&AgentEvent::Text("all at once".into()), at(5_300));
        let usage = Usage { input_tokens: 7_000, output_tokens: 52, cache_read_tokens: 0, ..Default::default() };
        t.on_event(&AgentEvent::StepEnd { turn: 1, step: 1, usage: usage.clone() }, at(5_305));
        t.finish(at(5_310), Some(&usage));
        assert_eq!(t.tps(), None);
        assert_eq!(t.ttft(), Some(Duration::from_millis(5_300)));
    }
}
