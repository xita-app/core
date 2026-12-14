//! 응답 언어 일관성 가드 — 사용자 프롬프트 언어와 다른 언어로 새는 답을 막는다.
//!
//! 특정 언어(중국어)를 무조건 막는 게 아니라 **사용자 프롬프트의 언어 기준 상대적**이다.
//! 한국어로 물으면 한국어로, 영어로 물으면 영어로 답해야 하고, 그 밖의 언어로 새면 고쳐 쓰게 한다.
//!
//! ## 동작
//! - 턴마다 사용자 말은 [`crate::workbench::Workbench::owner_said`] 에 담긴다. 훅은 그걸 읽어 프롬프트 언어를 감지한다.
//! - 모델이 도구 없이 턴을 끝내려 할 때(`on_stop`) 마지막 답을 검사한다. 프롬프트 언어와 다른 문자가 산문에서 유의미한 비율(기본 30%) 이상이면
//!   끝내지 않고 "그 언어로 다시 쓰라" 는 사유를 사용자 메시지로 남긴다 → 루프가 이어서 돌며 고쳐 쓴다 (`xita_loop::Hook::on_stop`).
//!   같은 언어 답에 stray 문자 몇 자 섞인 것(비율 ≈ 0)은 잡지 않는다 — 긴 답의 재작성·중복 출력을 부르지 않는다.
//! - 무한 반복은 루프의 `MAX_STOP_BLOCKS` 가 막는다. 코드 블록·인라인 코드는 검사에서 뺀다 (기술 용어·경로는 그대로 허용).
//!
//! ## Model Experience
//! - What the model sees: 이탈이 있으면 교정 사유가 사용자 메시지로 한 번 더 보인다. 없으면 아무것도 추가되지 않는다.
//! - Token effect: 이탈이 있을 때만 재요청 1회. 정상 턴은 추가 토큰 0.
//! - KV Cache effect: 교정은 history 뒤에 덧붙는 사용자 메시지라 앞선 prefix 캐시는 그대로다.
//!
//! 문자(script) 기반 감지라 한글·가나·한자·키릴·라틴을 구분한다. 라틴은 여러 언어가 함께 쓰므로 기술 용어로 항상 허용한다.

use std::sync::{Arc, Mutex, PoisonError};

use xita_llm::BoxFuture;
use xita_loop::Hook;

/// 감지하는 언어 (문자 체계 기준). 라틴은 영어 등 라틴 문자 언어를 묶어 부른다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Korean,
    Japanese,
    Chinese,
    Russian,
    Latin,
}

impl Lang {
    /// 교정 지시문에 쓸 영어 이름 (모델이 확실히 알게)
    fn name(self) -> &'static str {
        match self {
            Self::Korean => "Korean",
            Self::Japanese => "Japanese",
            Self::Chinese => "Chinese",
            Self::Russian => "Russian",
            Self::Latin => "a Latin-script language (such as English)",
        }
    }

    /// 이 언어의 답에 섞이면 안 되는 문자 체계. 라틴(기술 용어)은 항상 허용한다.
    /// 라틴 프롬프트에 한글 답은 허용한다 — 프로젝트 지침이 한국어 답을 요구할 수 있어서다.
    fn foreign(self) -> &'static [Script] {
        match self {
            Self::Korean => &[Script::Han, Script::Kana, Script::Cyrillic],
            Self::Japanese => &[Script::Cyrillic, Script::Hangul],
            Self::Chinese => &[Script::Kana, Script::Cyrillic, Script::Hangul],
            Self::Russian => &[Script::Han, Script::Kana, Script::Hangul],
            Self::Latin => &[Script::Han, Script::Kana, Script::Cyrillic],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Script {
    Hangul,
    Kana,
    Han,
    Cyrillic,
    Latin,
}

/// 한 글자의 문자 체계 (글자가 아니면 None)
fn script_of(c: char) -> Option<Script> {
    let u = c as u32;
    let s = match u {
        0xAC00..=0xD7A3 | 0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xD7B0..=0xD7FF => Script::Hangul,
        0x3040..=0x309F | 0x30A0..=0x30FF | 0xFF66..=0xFF9F | 0x31F0..=0x31FF => Script::Kana,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F => Script::Han,
        0x0400..=0x052F => Script::Cyrillic,
        0x0041..=0x005A | 0x0061..=0x007A | 0x00C0..=0x024F | 0x1E00..=0x1EFF => Script::Latin,
        _ => return None,
    };
    Some(s)
}

#[derive(Default)]
struct Counts {
    hangul: usize,
    kana: usize,
    han: usize,
    cyrillic: usize,
    latin: usize,
}

fn counts(text: &str) -> Counts {
    let mut c = Counts::default();
    for ch in text.chars() {
        match script_of(ch) {
            Some(Script::Hangul) => c.hangul += 1,
            Some(Script::Kana) => c.kana += 1,
            Some(Script::Han) => c.han += 1,
            Some(Script::Cyrillic) => c.cyrillic += 1,
            Some(Script::Latin) => c.latin += 1,
            None => {}
        }
    }
    c
}

/// 텍스트의 주 언어. 한글·가나는 그 자체로 확실한 신호라 있으면 바로 그 언어로 본다.
/// 한자·키릴은 라틴보다 많을 때만 그 언어로 본다 (영어 글에 인용된 한자 몇 개를 중국어로 오인하지 않게).
pub fn detect(text: &str) -> Option<Lang> {
    let c = counts(text);
    if c.hangul > 0 {
        Some(Lang::Korean)
    } else if c.kana > 0 {
        Some(Lang::Japanese)
    } else if c.cyrillic > 0 && c.cyrillic >= c.latin {
        Some(Lang::Russian)
    } else if c.han > 0 && c.han >= c.latin {
        Some(Lang::Chinese)
    } else if c.latin > 0 {
        Some(Lang::Latin)
    } else {
        None
    }
}

/// 코드 블록(``` … ```)과 인라인 코드(` … `)를 뺀 산문만 남긴다 (기술 용어·경로 면제)
fn strip_code(text: &str) -> String {
    let mut out = String::new();
    let mut in_fence = false;
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        // 인라인 코드 제거
        let mut keep = String::new();
        let mut in_code = false;
        for ch in line.chars() {
            if ch == '`' {
                in_code = !in_code;
                continue;
            }
            if !in_code {
                keep.push(ch);
            }
        }
        out.push_str(&keep);
        out.push('\n');
    }
    out
}

/*
 * 변경 전 정책: 코드 면제 밖 산문에서 프롬프트와 다른 문자가 절대 개수 `min`(기본 2) 이상이면 무조건 이탈로 봤다.
 *   → 1800자 한국어 답에 한자 두어 자(예: 표 헤더 '意味')만 섞여도 이탈로 잡혀 "답 전체를 다시 쓰라"고 요구했고,
 *     모델이 거의 같은 답을 통째로 재생성하면서 화면에 같은 응답이 두 번 보였다 (특히 한자를 섞는 qwen4).
 * 변경 후 정책: 다른 문자가 산문에서 '유의미한 비율'(`ratio`, 기본 0.3)을 차지할 때만 이탈로 본다.
 *   절대 개수 바닥(`min`)과 비율 바닥(`ratio`)을 둘 다 넘겨야 한다. 긴 한국어 답의 stray 한자(비율 ≈ 0)는 통과하고,
 *   실제로 다른 언어로 새는 답(중국어·일본어 등 비율 높음)만 잡는다. 주 언어가 같은 답은 stray 문자로 재작성을 요구하지 않는다.
 * 변경 이유: 가드 본래 목적(다른 언어로 새는 답 차단)은 유지하면서, stray 문자 몇 자 때문에 같은 답이 중복 출력되는 부작용 제거 (소유자 2026-11-29).
 * 영향 범위: 메인 에이전트 턴 종료 검사. 같은 언어 답 + 소량 외국 문자는 추가 동작 없음. 진짜 이탈(비율 ≥ ratio)은 기존처럼 교정.
 *   `[language] min_foreign_ratio` 로 조절(0이면 옛 절대 개수 동작), min_foreign_chars 는 절대 개수 바닥으로 유지.
 */
/// 프롬프트 언어와 다른 문자가 산문에서 유의미한 비율을 차지하면 이탈.
/// 절대 개수 `min` 이상 **이면서** 전체 문자 대비 비율 `ratio` 이상이어야 한다 (stray 문자 몇 자는 통과).
pub fn has_drift(user: Lang, response: &str, min: usize, ratio: f64) -> bool {
    let prose = strip_code(response);
    let foreign_scripts = user.foreign();
    let mut foreign = 0usize;
    let mut total = 0usize;
    for s in prose.chars().filter_map(script_of) {
        total += 1;
        if foreign_scripts.contains(&s) {
            foreign += 1;
        }
    }
    foreign >= min.max(1) && foreign as f64 >= ratio * total as f64
}

/// 모델에게 보낼 교정 지시 (사용자 메시지로 기록된다)
fn correction(user: Lang) -> String {
    format!(
        "[language guard] Your last reply drifted into a different language. The user's prompt is in {}. \
         Rewrite your entire reply in {}. Keep code, file paths, commands and technical identifiers unchanged.",
        user.name(),
        user.name()
    )
}

/// 사용자 프롬프트 언어와 다른 언어로 새는 답을 막는 훅. `owner` = 이번 턴의 사용자 말.
pub struct LanguageHook {
    owner: Arc<Mutex<String>>,
    min_foreign: usize,
    min_ratio: f64,
}

impl LanguageHook {
    pub fn new(owner: Arc<Mutex<String>>, min_foreign: usize, min_ratio: f64) -> Self {
        Self { owner, min_foreign, min_ratio }
    }

    fn check(&self, last_text: &str) -> Option<String> {
        let owner = self.owner.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let user = detect(&owner)?;
        if has_drift(user, last_text, self.min_foreign, self.min_ratio) { Some(correction(user)) } else { None }
    }
}

impl Hook for LanguageHook {
    fn on_stop<'a>(&'a self, _active: bool, last_text: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move { self.check(last_text) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 기본 비율 바닥 (config default_min_foreign_ratio 와 같은 값)
    const R: f64 = 0.3;

    #[test]
    fn detects_prompt_language_by_script() {
        assert_eq!(detect("버스 도착 시간을 알려줘"), Some(Lang::Korean));
        assert_eq!(detect("Tell me the bus arrival time"), Some(Lang::Latin));
        assert_eq!(detect("告诉我公交车到达时间"), Some(Lang::Chinese));
        assert_eq!(detect("バスの到着時間を教えて"), Some(Lang::Japanese));
        assert_eq!(detect("Скажи время прибытия автобуса"), Some(Lang::Russian));
        // 영어 글에 인용된 한자 몇 개는 중국어로 오인하지 않는다
        assert_eq!(detect("the word 巴士 means bus"), Some(Lang::Latin));
        // 코드·경로만 있으면 언어 신호 없음
        assert_eq!(detect("/work xita-c-123"), Some(Lang::Latin));
        assert_eq!(detect("1234 !!!"), None);
    }

    #[test]
    fn korean_prompt_flags_cjk_and_cyrillic_drift() {
        // 한국어 프롬프트에 중국어 답 → 이탈
        assert!(has_drift(Lang::Korean, "好的，我来帮你分析这个问题。", 2, R));
        // 일본어 답 → 이탈
        assert!(has_drift(Lang::Korean, "はい、わかりました。確認します。", 2, R));
        // 러시아어 답 → 이탈
        assert!(has_drift(Lang::Korean, "Хорошо, я помогу вам.", 2, R));
        // 한국어 답 + 영어 기술 용어 → 정상
        assert!(!has_drift(Lang::Korean, "네, `cargo build` 로 빌드하면 됩니다. API 는 그대로예요.", 2, R));
        // 한 글자 stray 는 임계값(2) 아래라 통과
        assert!(!has_drift(Lang::Korean, "이건 巴 라는 글자예요", 2, R));
    }

    /// 회귀(소유자 2026-11-29): 긴 한국어 답에 한자 두어 자만 섞이면 이탈이 아니다.
    /// 옛 절대 개수 판정은 이걸 잡아 "전체 재작성"을 요구했고, 같은 응답이 두 번 출력됐다.
    #[test]
    fn stray_han_in_long_korean_reply_passes() {
        // 실제 사례: 표 헤더 '意味' 한자 2자가 섞인 1800자 급 한국어 답 (의미→의미 한 단어만 고치면 되는 수준)
        let mut reply = String::from(
            "## 매칭판권 변경안 이해 정리\n\n**핵심 한 줄**: 자격자 6명을 찾아 올라가는 방식을 추천라인 무조건 10대로 바꿉니다.\n\n",
        );
        for _ in 0..40 {
            reply.push_str("등급별 수신 가능 위치와 정산 비율을 아래 표로 정리했습니다. 확인해 보세요. ");
        }
        reply.push_str("\n\n| 등급 | 수신 가능 위치 |意味 |\n|---|---|---|\n| 1 | 상단 | 가능 |\n");
        // 한자 2자(意味)가 있지만 전체 대비 비율은 극히 낮다 → 이탈 아님
        assert!(!has_drift(Lang::Korean, &reply, 2, R));
        // 같은 답이라도 비율 바닥을 0으로 낮추면(엄격 모드) 옛처럼 잡힌다
        assert!(has_drift(Lang::Korean, &reply, 2, 0.0));
    }

    /// 주 언어가 한국어라도 외국 문자가 유의미한 비율(≥30%)을 차지하면 여전히 이탈로 잡는다.
    #[test]
    fn mixed_drift_above_ratio_still_caught() {
        // 한국어 절반 + 중국어 절반 → 비율 ≈ 0.5 → 이탈
        let mixed = "네, 알겠습니다. 확인해 보겠습니다. 好的，我来帮你分析这个问题。这是中文内容。";
        assert!(has_drift(Lang::Korean, mixed, 2, R));
        // 짧은 답이라도 대부분이 중국어면 이탈
        assert!(has_drift(Lang::Korean, "네 好的我来帮你", 2, R));
    }

    #[test]
    fn code_blocks_and_inline_code_are_exempt() {
        // 코드 블록 안 중국어 주석은 면제
        let r = "네, 아래처럼 고치면 됩니다.\n```rust\n// 这是中文注释\nfn main() {}\n```\n확인해 보세요.";
        assert!(!has_drift(Lang::Korean, r, 2, R));
        // 인라인 코드 안 한자도 면제
        assert!(!has_drift(Lang::Korean, "변수 `巴士时间` 를 쓰세요. 네.", 2, R));
        // 코드 밖 산문의 중국어는 여전히 잡는다
        let r2 = "```rust\nfn main() {}\n```\n好的，我来帮你。";
        assert!(has_drift(Lang::Korean, r2, 2, R));
    }

    #[test]
    fn latin_prompt_allows_korean_but_flags_cjk() {
        // 프로젝트 지침이 한국어 답을 요구할 수 있어 라틴 프롬프트 + 한글 답은 허용
        assert!(!has_drift(Lang::Latin, "네, 도와드릴게요. 빌드는 이렇게 합니다.", 2, R));
        // 라틴 프롬프트에 중국어 답은 이탈
        assert!(has_drift(Lang::Latin, "好的，我来帮你。", 2, R));
        // 영어 답은 정상
        assert!(!has_drift(Lang::Latin, "Sure, run `cargo build` to compile.", 2, R));
    }

    #[test]
    fn chinese_prompt_allows_han_flags_kana() {
        assert!(!has_drift(Lang::Chinese, "好的，我来帮你分析。", 2, R));
        assert!(has_drift(Lang::Chinese, "はい、わかりました。", 2, R));
    }

    #[tokio::test]
    async fn hook_blocks_drift_and_passes_clean_reply() {
        let owner = Arc::new(Mutex::new("한국어로 답해줘".to_string()));
        let h = LanguageHook::new(owner.clone(), 2, R);
        // 중국어 답 → 교정 사유
        assert!(h.on_stop(false, "好的，我来帮你。").await.is_some());
        // 한국어 답 → 통과
        assert!(h.on_stop(false, "네, 알겠습니다.").await.is_none());
        // 프롬프트 언어를 못 정하면(빈 말) 막지 않는다
        *owner.lock().unwrap() = "123 !!!".into();
        assert!(h.on_stop(false, "好的，我来帮你。").await.is_none());
    }

    /// 실제 루프: 한국어 프롬프트에 중국어 답이 오면 on_stop 이 막고, 한국어로 고쳐 쓴 답으로 턴이 끝난다
    #[tokio::test]
    async fn a_real_turn_corrects_a_drifted_reply() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Script(AtomicUsize);
        impl xita_llm::Provider for Script {
            fn id(&self) -> &str {
                "s"
            }
            fn api(&self) -> &'static str {
                "test"
            }
            fn complete<'a>(
                &'a self,
                _req: &'a xita_llm::Request,
                _sink: xita_llm::StreamSink<'a>,
            ) -> BoxFuture<'a, Result<xita_llm::Completion, xita_llm::LlmFailure>> {
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    Ok(xita_llm::Completion {
                        text: if n == 0 {
                            "好的，我来帮你分析这个问题。".into()
                        } else {
                            "네, 도와드릴게요.".into()
                        },
                        ..Default::default()
                    })
                })
            }
        }
        let owner = Arc::new(Mutex::new("한국어로 답해줘".to_string()));
        let agent = xita_loop::Agent {
            provider: Arc::new(Script(AtomicUsize::new(0))),
            tools: xita_tools::Registry::default(),
            hooks: vec![Arc::new(LanguageHook::new(owner.clone(), 2, R))],
            config: xita_loop::LoopConfig::new("m"),
            approver: None,
            steer: None,
            context_guard: None,
        };
        let root = std::env::temp_dir().join(format!("xita-lang-turn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut session = xita_session::Session::create(&root).unwrap();
        let blocked = Arc::new(AtomicUsize::new(0));
        let b = blocked.clone();
        let emit = move |e: xita_loop::AgentEvent| {
            if matches!(e, xita_loop::AgentEvent::StopBlocked { .. }) {
                b.fetch_add(1, Ordering::SeqCst);
            }
        };
        let r =
            agent.run_turn(&mut session, Some("한국어로 답해줘"), &emit, &xita_loop::Cancel::default()).await.unwrap();
        assert_eq!(r.text, "네, 도와드릴게요.", "중국어 답이 막히고 한국어로 고쳐져야 한다");
        assert_eq!(blocked.load(Ordering::SeqCst), 1, "stop 훅이 한 번 막아야 한다");
        let _ = std::fs::remove_dir_all(&root);
    }
}
