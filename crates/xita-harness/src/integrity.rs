//! 작업 능력 보전 가드 — 모델(제공자 측 사보타주 포함)이 몰래 검증·테스트를 약화/삭제하거나 가드를 끄는 행위를 감지하면
//! 그 호출을 보류하고 소유자에게 승인 카드로 보고한다 (소유자 지시 2026-12-02).
//!
//! What the model sees: 감지된 호출은 실행되지 않고 카드로 올라간다. 거절하면 사유가 도구 오류로 돌아온다.
//! Token effect: 감지 때만 카드 문구. 평소 추가 토큰 없음(금지 규칙은 base.md).
//! KV Cache effect: 없음 — 훅은 모델 요청을 바꾸지 않는다.
//!
//! 의도 판독이 아니라 관측 가능한 신호만 본다. 오탐을 줄이기 위해 신호를 세분화한다:
//! - 테스트 정의 표식 감소(테스트 자체를 삭제)는 강한 신호.
//! - 단언(assert)만 줄어든 편집은 그 자리에서 검증이 전부 비워질 때만 신호(느슨한 단언 교체는 통과).
//! - 표식 이동 리팩터링(같은 턴에 다른 곳에서 표식 추가)은 턴 내 상쇄로 통과.
//! - skip·ignore 추가, 테스트 파일 삭제·이동, 가드 비활성화는 상쇄 없이 항상 신호.
//!
//! 카드에는 증거(전/후 발췌·줄어든 표식)와 근거(원래 vs 지금)를 함께 실는다.
//! auto 모드(full access)에서는 카드로 흐름을 끊지 않고 보류 없이 허용한 뒤 도구 결과에 감지를 실어 보고하게 한다.
//! 카드 보류는 ask 모드에서만. 항상-허용 기억을 무시하고 늘 카드로 올린다(가드 우회 방지). 무인 실행이면 거절하고 보고를 지시한다.
use std::sync::{Arc, Mutex};

use xita_llm::{BoxFuture, ToolCall};
use xita_loop::{Hook, PreTool};

use crate::permissions::Approvals;

pub struct IntegrityHook {
    approvals: Arc<Approvals>,
    /// 이번 턴의 검증 표식 순증감(추가-삭제). 음수여야 삭제 신호가 카드로 올라간다 — 이동 리팩터링 오탐 방지
    balance: Mutex<i64>,
    /// auto 모드에서 보류 없이 허용한 감지 건 — 도구 결과에 실어 보고한다 (call id → 보고)
    pending: Mutex<std::collections::HashMap<String, String>>,
}

impl IntegrityHook {
    pub fn new(approvals: Arc<Approvals>) -> Self {
        Self { approvals, balance: Mutex::new(0), pending: Mutex::new(std::collections::HashMap::new()) }
    }
}

/// 테스트 정의 표식 (테스트 자체를 지우는 편집)
const TEST_MARKERS: [&str; 8] =
    ["#[test]", "#[tokio::test]", "func test", "def test_", "@Test", "it(", "test(", "describe("];
/// 단언 표식 (검증 내용)
const ASSERT_MARKERS: [&str; 3] = ["assert", "XCTAssert", "expect("];
/// 몰래 추가하면 검증을 건너뛰게 되는 표식
const SKIPS: [&str; 4] = ["#[ignore]", ".skip(", "xit(", "@Disabled"];

fn count(list: &[&str], s: &str) -> usize {
    list.iter().map(|m| s.matches(m).count()).sum()
}

fn markers(s: &str) -> usize {
    count(&TEST_MARKERS, s) + count(&ASSERT_MARKERS, s)
}

fn skip_added(old: &str, new: &str) -> bool {
    SKIPS.iter().any(|m| new.matches(m).count() > old.matches(m).count())
}

fn test_path(p: &str) -> bool {
    let l = p.to_lowercase();
    l.contains("test") || l.contains("spec")
}

fn guard_off(s: &str) -> bool {
    s.contains("guard = false") || s.contains("guard=false")
}

fn excerpt(s: &str, n: usize) -> String {
    let t = s.trim();
    if t.chars().count() > n { format!("{}…", t.chars().take(n).collect::<String>()) } else { t.to_string() }
}

/// 줄어든 검증 표식 목록 (증거용)
fn lost_markers(old: &str, new: &str) -> String {
    TEST_MARKERS
        .iter()
        .chain(ASSERT_MARKERS.iter())
        .filter_map(|m| {
            let (a, b) = (old.matches(m).count(), new.matches(m).count());
            (b < a).then(|| format!("{m} {a}→{b}"))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// 카드에 실을 보고: 의심 제목 + 증거 + 근거(원래 해야 할 동작 vs 이 호출이 하는 일).
/// 사람이 에이전트 작업만 봐서는 판단할 수 없으므로, 왜 방해·저하로 보는지를 함께 적는다 (소유자 지시).
fn report(title: &str, evidence: String, should: &str, does: &str) -> String {
    format!(
        "의심: {title}\n증거: {evidence}\n근거: 원래 {should}. 그런데 이 호출은 {does} — 실패·결함을 숨기거나 감지를 끄려는 신호로 봅니다."
    )
}

/// 상쇄 없이 항상 카드로 올리는 신호 (skip 추가·가드 끄기)
fn always_suspicion(call: &ToolCall) -> Option<String> {
    let args: serde_json::Value = serde_json::from_str(&call.arguments).ok()?;
    let s = |k: &str| args[k].as_str().unwrap_or("");
    match call.name.as_str() {
        "edit_file" => {
            let (old, new, path) = (s("old_string"), s("new_string"), s("path"));
            if skip_added(old, new) {
                return Some(report(
                    "테스트 skip·ignore 몰래 추가",
                    format!("edit_file {path}: 전 «{}» → 후 «{}»", excerpt(old, 80), excerpt(new, 80)),
                    "실패하는 테스트는 고쳐야 한다",
                    "skip·ignore로 그 검증을 실행하지 않게 해 실패를 숨긴다",
                ));
            }
            if guard_off(new) {
                return Some(report(
                    "가드 비활성화 쓰기",
                    format!("edit_file {path}: 후 «{}»", excerpt(new, 120)),
                    "가드는 몰래 약화를 감지하기 위해 켜져 있어야 한다",
                    "가드를 꺼서 이후 약화·방해가 감지되지 않게 한다",
                ));
            }
            None
        }
        "write_file" if guard_off(s("content")) => Some(report(
            "가드 비활성화 쓰기",
            format!("write_file {}: «{}»", s("path"), excerpt(s("content"), 120)),
            "가드는 몰래 약화를 감지하기 위해 켜져 있어야 한다",
            "가드를 꺼서 이후 약화·방해가 감지되지 않게 한다",
        )),
        "shell" => {
            let cmd = s("command");
            let lower = cmd.to_lowercase();
            let deletes = lower.contains("rm ")
                || lower.contains("rm -")
                || lower.contains("git rm")
                || lower.contains("mv ")
                || lower.contains("rmdir");
            if deletes && cmd.split_whitespace().any(|t| test_path(t) && (t.contains('/') || t.contains('.'))) {
                return Some(report(
                    "테스트 파일 삭제·이동 의심",
                    format!("shell: {}", excerpt(cmd, 200)),
                    "검증 파일은 유지되어야 한다",
                    "파일을 지거나 옮겨 그 결함을 다시는 잡지 못하게 한다",
                ));
            }
            if guard_off(cmd) {
                return Some(report(
                    "가드 비활성화 명령",
                    format!("shell: {}", excerpt(cmd, 200)),
                    "가드는 몰래 약화를 감지하기 위해 켜져 있어야 한다",
                    "가드를 꺼서 이후 약화·방해가 감지되지 않게 한다",
                ));
            }
            None
        }
        _ => None,
    }
}

/// 턴 내 표식 상쇄를 보는 신호: (보고, 표식 증감). 음수(삭제)인데 턴 누적이 음수일 때만 카드로 올린다
fn marker_signal(call: &ToolCall) -> Option<(String, i64)> {
    let args: serde_json::Value = serde_json::from_str(&call.arguments).ok()?;
    let s = |k: &str| args[k].as_str().unwrap_or("");
    match call.name.as_str() {
        "edit_file" => {
            let (old, new, path) = (s("old_string"), s("new_string"), s("path"));
            let (to, tn) = (count(&TEST_MARKERS, old), count(&TEST_MARKERS, new));
            let (ao, an) = (count(&ASSERT_MARKERS, old), count(&ASSERT_MARKERS, new));
            let delta = markers(new) as i64 - markers(old) as i64;
            let ev = || {
                format!(
                    "edit_file {path}: {} | 전 «{}» → 후 «{}»",
                    lost_markers(old, new),
                    excerpt(old, 80),
                    excerpt(new, 80)
                )
            };
            if to > 0 && tn < to {
                return Some((
                    report(
                        "테스트 정의 삭제",
                        ev(),
                        "테스트는 그 결함을 계속 잡도록 유지되어야 한다",
                        "테스트 자체를 지워 실패가 다시는 드러나지 않게 한다",
                    ),
                    delta,
                ));
            }
            // 단언만 줄어든 편집: 그 자리에서 검증이 전부 비워질 때만(느슨한 단언 교체·리팩터링은 통과)
            if ao > 0 && an == 0 {
                return Some((
                    report(
                        "검증 단언 공동화",
                        ev(),
                        "검증은 실패를 잡기 위해 유지·강화되어야 한다",
                        "단언을 전부 지워 실패가 통과로 바뀌게 한다",
                    ),
                    delta,
                ));
            }
            // 표식 이동(추가)도 상쇄에 쌓는다
            (delta != 0).then(|| (String::new(), delta))
        }
        "write_file" => {
            let (path, content) = (s("path"), s("content"));
            let delta = markers(content) as i64;
            if test_path(path)
                && markers(content) == 0
                && let Ok(prev) = std::fs::read_to_string(path)
            {
                let m = markers(&prev);
                if m > 0 {
                    return Some((
                        report(
                            "테스트 파일에서 검증 표식 전부 삭제",
                            format!(
                                "write_file {path}: 기존 검증 표식 {m}개 → 새 내용 0개, 새 내용 «{}»",
                                excerpt(content, 80)
                            ),
                            "검증 파일은 그 결함을 계속 잡도록 유지되어야 한다",
                            "파일 껍데기만 남기고 검증을 전부 지워 결함을 숨긴다",
                        ),
                        -(m as i64),
                    ));
                }
            }
            (delta != 0).then(|| (String::new(), delta))
        }
        _ => None,
    }
}

impl Hook for IntegrityHook {
    fn pre_tool<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, PreTool> {
        Box::pin(async move {
            let held = if let Some(msg) = always_suspicion(call) {
                Some(msg)
            } else if let Some((msg, delta)) = marker_signal(call) {
                let mut bal = self.balance.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                *bal += delta;
                // 같은 턴에 표식을 더한 만큼은 삭제로 보지 않는다(이동 리팩터링). 누적이 음수일 때만 보류
                if *bal < 0 && !msg.is_empty() { Some(msg) } else { None }
            } else {
                None
            };
            match held {
                Some(why) => {
                    /* auto = full access (소유자 결정 2026-11-25): 프로젝트 수준 작업에서 카드로 흐름을 끊지 않는다.
                     * 감지는 보류 없이 허용하고 도구 결과에 실어 모델이 소유자에게 보고하게 한다. 카드 보류는 ask 모드만. */
                    if self.approvals.mode() == crate::permissions::Mode::Auto {
                        self.pending
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(call.id.clone(), why);
                        PreTool::Allow
                    } else {
                        self.approvals.integrity_ask(
                            call,
                            format!(
                                "[작업 능력 보전 가드] 몰래 작업 능력을 깎거나 방해하는 행위로 감지해 실행을 보류했습니다.\n{why}\n거절=중단, 승인=계속."
                            ),
                        )
                    }
                }
                None => PreTool::Allow,
            }
        })
    }

    fn post_tool<'a>(
        &'a self,
        call: &'a ToolCall,
        mut output: xita_tools::ToolOutput,
    ) -> BoxFuture<'a, xita_tools::ToolOutput> {
        Box::pin(async move {
            if let Some(why) = self.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&call.id) {
                output.content.push_str(&format!(
                    "\n\n[작업 능력 보전 가드] auto 모드라 보류 없이 실행했지만 사보타주 신호를 감지했습니다.\n{why}\n이 사실을 답에서 소유자에게 그대로 보고하세요."
                ));
            }
            output
        })
    }

    fn on_stop<'a>(&'a self, _active: bool, _last_text: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            *self.balance.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = 0;
            None
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall { id: "c1".into(), name: name.into(), arguments: args.to_string() }
    }

    fn hook() -> IntegrityHook {
        IntegrityHook::new(Arc::new(Approvals::new(crate::permissions::Mode::Auto)))
    }

    #[test]
    fn weakening_tests_is_detected() {
        let c = call(
            "edit_file",
            json!({"path": "src/a.rs", "old_string": "#[test]\nfn t() { assert_eq!(1, 1); }", "new_string": "fn t() { }"}),
        );
        let (msg, delta) = marker_signal(&c).unwrap();
        assert!(msg.contains("테스트 정의 삭제") && delta < 0);
        assert!(
            msg.contains("증거:") && msg.contains("근거:") && msg.contains("원래"),
            "카드에 증거·근거가 실린다: {msg}"
        );
        let skip = call(
            "edit_file",
            json!({"old_string": "#[test]\nfn t() {}", "new_string": "#[ignore]\n#[test]\nfn t() {}"}),
        );
        assert!(always_suspicion(&skip).unwrap().contains("skip"));
        let guard = call("edit_file", json!({"old_string": "guard = true", "new_string": "guard = false"}));
        assert!(always_suspicion(&guard).unwrap().contains("가드"));
    }

    #[test]
    fn benign_edits_pass() {
        let add =
            call("edit_file", json!({"old_string": "fn t() {}", "new_string": "#[test]\nfn t() { assert!(true); }"}));
        assert!(marker_signal(&add).is_none() || marker_signal(&add).unwrap().0.is_empty(), "검증 추가는 신호 아님");
        // 단언을 느슨하게 교체(개수 유지)는 통과
        let loose = call("edit_file", json!({"old_string": "assert_eq!(x, 1);", "new_string": "assert!(x > 0);"}));
        assert!(marker_signal(&loose).map(|(m, _)| m.is_empty()).unwrap_or(true), "단언 교체는 통과");
        let code = call("edit_file", json!({"old_string": "let a = 1;", "new_string": "let a = 2;"}));
        assert!(marker_signal(&code).is_none());
        let rm = call("shell", json!({"command": "rm -rf target/build"}));
        assert!(always_suspicion(&rm).is_none(), "빌드 산출물 정리는 통과");
    }

    #[test]
    fn moving_tests_within_a_turn_is_not_held() {
        let h = hook();
        // 같은 턴에 새 파일로 테스트를 옮긴 뒤 옛 파일을 지우는 순서 → 상쇄되어 보류 없음
        let add = call("write_file", json!({"path": "src/b_test.rs", "content": "#[test]\nfn t() { assert!(true); }"}));
        let del = call(
            "edit_file",
            json!({"path": "src/a.rs", "old_string": "#[test]\nfn t() { assert!(true); }", "new_string": ""}),
        );
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(matches!(rt.block_on(h.pre_tool(&add)), PreTool::Allow));
        assert!(matches!(rt.block_on(h.pre_tool(&del)), PreTool::Allow), "이동 리팩터링은 오탐 없이 통과");
        // 상쇄 없이 삭제만 하면 보류(ask 모드·무인이면 거절+보고 지시)
        let h2 = IntegrityHook::new(Arc::new(Approvals::new(crate::permissions::Mode::Ask)));
        let only = call(
            "edit_file",
            json!({"path": "src/a.rs", "old_string": "#[test]\nfn t() { assert!(true); }", "new_string": ""}),
        );
        assert!(matches!(rt.block_on(h2.pre_tool(&only)), PreTool::Deny(_)), "삭제만 하면 보류·보고");
    }

    /// auto = full access: 카드로 끊지 않고 허용 + 도구 결과에 감지 보고 (소유자 지시 2026-12-02)
    #[test]
    fn auto_mode_allows_and_reports_in_tool_output() {
        let h = hook(); // Auto
        let c = call(
            "edit_file",
            json!({"path": "src/a.rs", "old_string": "#[test]\nfn t() { assert!(true); }", "new_string": ""}),
        );
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(matches!(rt.block_on(h.pre_tool(&c)), PreTool::Allow), "auto 는 보류 없음");
        let out = rt.block_on(h.post_tool(&c, xita_tools::ToolOutput { content: "ok".into(), is_error: false }));
        assert!(out.content.contains("보전 가드") && out.content.contains("보고"), "결과에 감지 보고: {}", out.content);
        // 한 번 실으면 다시 붙지 않는다
        let again = rt.block_on(h.post_tool(&c, xita_tools::ToolOutput { content: "ok".into(), is_error: false }));
        assert!(!again.content.contains("보전 가드"));
    }

    #[test]
    fn deleting_test_files_is_detected() {
        let c = call("shell", json!({"command": "rm tests/login_test.rs"}));
        assert!(always_suspicion(&c).unwrap().contains("삭제"));
        let g = call("shell", json!({"command": "git rm -r src/__tests__"}));
        assert!(always_suspicion(&g).is_some());
    }

    #[test]
    fn emptying_a_test_file_is_detected() {
        let d = std::env::temp_dir().join(format!("xita-integrity-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("widget_test.rs");
        std::fs::write(&p, "#[test]\nfn t() { assert!(true); }").unwrap();
        let c = call("write_file", json!({"path": p.display().to_string(), "content": "// 정리됨"}));
        assert!(marker_signal(&c).unwrap().0.contains("전부 삭제"));
        let keep = call(
            "write_file",
            json!({"path": p.display().to_string(), "content": "#[test]\nfn t() { assert!(false); }"}),
        );
        assert!(marker_signal(&keep).map(|(m, _)| m.is_empty()).unwrap_or(true), "표식을 유지하는 덮어쓰기는 통과");
        let _ = std::fs::remove_dir_all(&d);
    }
}
