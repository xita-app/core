//! 보고함 처리의 검수 — 만든 세션이 아닌 새 세션이 원래 요청과 변경분만 보고 확인한다.
//!
//! /* 검수 (새, 2026-12-28)
//!  * 변경 전 정책: 처리한 세션이 스스로 검증한 말을 그대로 보고로 남겼다. 다른 눈으로 보는 것은 커밋된 뒤의 자동 코드 리뷰뿐이었다.
//!  * 변경 후 정책: 처리 턴이 성공하고 코드가 바뀌었으면 새 세션이 검수한다. 만든 쪽의 설명은 주지 않는다. 재현 방법이 있는 문제만
//!  *   불합격이고 나머지 지적은 참고로 남긴다. 불합격이면 만든 세션에 돌려보내 고치게 하고 다시 검수한다(최대 `MAX_FIX` 번).
//!  *   그래도 남으면 내보내지 않고 소유자가 정할 일로 남긴다. 검수 자체가 안 되면(모델 오류·읽을 수 없는 답) 그 사실만 적는다.
//!  *   모델은 설정 › 섹션별 모델 › 검수. 정하지 않으면 만든 모델과 계열이 다른 연결된 모델, 없으면 같은 모델의 새 세션.
//!  * 변경 이유: 만든 쪽이 자기 실수를 놓친 채 끝났다고 보고하지 않게 (사용자 요청 2026-12-28).
//!  * 영향 범위: 제품 저장소에서 코드를 바꾼 보고함 처리. 바뀐 것이 없거나 git 저장소가 아니거나 검수를 끄면 전과 같다. */

use std::path::{Path, PathBuf};

use serde_json::Value;
use xita_harness::review::{self, Evidence};
use xita_harness::{config, settings, verify};
use xita_loop::Cancel;

use super::exec;
use crate::portfolio::models;
use crate::{Choice, Shared};

pub const SECTION: &str = "review";
/// 만든 세션에 돌려보내는 횟수
pub const MAX_FIX: usize = 2;
const ORIGIN: &str = "review";
/// 보고에 남기는 참고 지적 수
const MAX_NOTES: usize = 5;

/// 처리 전의 저장소 상태
pub struct Before {
    dir: PathBuf,
    head: String,
    print: String,
    /// 처리 전부터 커밋하지 않은 채 있던 파일 (이번 변경이 아니다)
    dirty: Vec<String>,
}

fn print(dir: &Path) -> Option<String> {
    match verify::workspace_fingerprint(dir, &[]) {
        verify::Evidence::Captured { fingerprint } => Some(fingerprint),
        verify::Evidence::Unavailable { .. } => None,
    }
}

/// 검수를 켰고 git 저장소일 때만
pub fn before(home: &Path, dir: &Path) -> Option<Before> {
    if settings::load(home).portfolio.sections_off.iter().any(|s| s == SECTION) {
        return None;
    }
    let head = review::head(dir)?;
    let dirty = review::collect(dir, None).map(|e| e.files).unwrap_or_default();
    Some(Before { dir: dir.to_path_buf(), head, print: print(dir)?, dirty })
}

impl Before {
    /// 처리 전과 달라진 것. 없으면 None
    pub fn changed(&self) -> Option<Evidence> {
        if print(&self.dir)? == self.print {
            return None;
        }
        review::collect(&self.dir, Some(&self.head)).filter(|e| !e.is_empty())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    pub title: String,
    pub file: String,
    pub why: String,
    pub repro: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Pass {
        by: String,
        notes: Vec<String>,
    },
    Fail {
        by: String,
        found: Vec<Finding>,
    },
    /// 검수하지 못했다 (이유)
    Unread(String),
}

/// 답의 마지막 JSON 을 읽는다. 재현 방법이 없는 문제는 참고로 내린다
fn read(by: &str, answers: &[String], last: &str) -> Option<Verdict> {
    let all = answers.iter().rev().map(String::as_str).chain([last]);
    let v = all.filter_map(models::last_json).find(|v| v["verdict"].is_string())?;
    let s = |f: &Value, k: &str| f[k].as_str().unwrap_or_default().trim().to_string();
    let (mut found, mut notes) = (Vec::new(), Vec::new());
    for f in v["findings"].as_array().into_iter().flatten() {
        let x = Finding { title: s(f, "title"), file: s(f, "file"), why: s(f, "why"), repro: s(f, "repro") };
        if x.title.is_empty() {
            continue;
        }
        if x.repro.is_empty() { notes.push(x.title) } else { found.push(x) }
    }
    notes.extend(v["notes"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(|t| t.trim().to_string())));
    notes.retain(|n| !n.is_empty());
    notes.truncate(MAX_NOTES);
    let by = by.to_string();
    Some(if found.is_empty() { Verdict::Pass { by, notes } } else { Verdict::Fail { by, found } })
}

/// 검수할 모델들 (앞에서부터 해 보고 안 되면 다음). `made` 는 만든 (provider, model)
fn pick(home: &Path, made: &(String, String)) -> Vec<(String, String)> {
    if let Some(m) = models::section_model(home, SECTION) {
        return vec![m];
    }
    let other = config::load(&crate::layers(home)).ok().and_then(|cfg| models::other_family(&cfg, SECTION, &made.1));
    other.into_iter().chain([made.clone()]).collect()
}

fn prompt(title: &str, request: &str, b: &Before, e: &Evidence, checks: &[String]) -> String {
    let list = |v: &[String]| if v.is_empty() { "(없음)".to_string() } else { v.join(", ") };
    format!(
        "검수: {title}\n\n\
         다른 에이전트가 아래 요청을 처리했습니다. 당신은 만든 사람이 아니라 검수자입니다. 만든 쪽의 설명은 일부러 주지 않습니다.\n\
         요청과 실제 변경만 보고, 요청대로 되었는지와 기존 동작이 깨지지 않았는지 확인하세요.\n\n\
         ## 요청\n{request}\n\n\
         ## 변경 (기준 커밋 {} 뒤)\n{}\n\n```diff\n{}\n```\n{}\
         처리 전부터 커밋하지 않은 채 있던 파일 (이번 변경이 아님): {}\n\n\
         ## 방법\n\
         1. 바뀐 파일과 그것을 부르는 곳을 직접 읽으세요.\n\
         2. 이 저장소의 검증 명령을 실제로 돌리세요: {}. 실패하면 이번 변경 탓인지 확인하세요.\n\
         3. 문제를 의심하면 직접 재현하세요. 실행한 명령·입력과 실제 결과를 repro 에 적습니다. 재현하지 못한 것과 취향은 notes 에만 적으세요.\n\
         4. 저장소의 파일을 고치거나 만들거나 지우지 말고, 커밋·푸시·배포도 하지 마세요. 재현용 파일은 임시 폴더에 두세요.\n\n\
         끝에 JSON 블록 하나만 적으세요. 문제가 없으면 findings 를 비웁니다.\n\
         ```json\n{{\"verdict\": \"pass 또는 fail\", \"findings\": [{{\"title\": \"무엇이 잘못됐나\", \"file\": \"경로:줄\", \"why\": \"왜 문제인가\", \"repro\": \"실행한 명령과 결과\"}}], \"notes\": [\"참고\"]}}\n```",
        e.base,
        e.stat,
        e.diff,
        if e.truncated { "(길어서 잘랐습니다. 전체는 git diff 로 보세요)\n" } else { "" },
        list(&b.dirty),
        list(checks),
    )
}

/// 만든 세션에 돌려보내는 말. 보고를 처음 형식으로 다시 받는다
pub fn fix_prompt(found: &[Finding], ship: bool) -> String {
    let list: String = found
        .iter()
        .enumerate()
        .map(|(n, f)| format!("{}. {} ({})\n   - 이유: {}\n   - 재현: {}\n", n + 1, f.title, f.file, f.why, f.repro))
        .collect();
    let block = if ship { " 올릴 것이 있으면 ship 블록도 다시 적으세요." } else { "" };
    format!(
        "검수에서 재현되는 문제가 나왔습니다. 먼저 재현해 보고, 맞으면 원인을 고치고 검증을 다시 돌리세요. \
         틀린 지적이면 고치지 말고 근거를 보고에 적으세요. 처음과 같은 규칙(바깥에 영향을 주는 일 금지)을 지키세요.\n\n{list}\n\
         끝나면 처음 작업까지 합친 전체 보고를 처음과 같은 형식으로 다시 적으세요.{block}"
    )
}

pub async fn review(
    st: &Shared,
    title: &str,
    request: &str,
    b: &Before,
    e: &Evidence,
    made: &(String, String),
    cancel: &Cancel,
) -> Verdict {
    let checks: Vec<String> = config::load(&crate::layers(&st.home))
        .map(|cfg| verify::resolve_effective(&cfg.verification, &b.dir).checks.into_values().collect())
        .unwrap_or_default();
    let input = prompt(title, request, b, e, &checks);
    let effort = settings::load(&st.home).portfolio.efforts.get(SECTION).cloned();
    let mut why = String::new();
    for (provider, model) in pick(&st.home, made) {
        let by = format!("{provider}/{model}");
        let choice = Choice { provider: Some(provider), model: Some(model), effort: effort.clone() };
        let end = exec::unattended_turn(st, b.dir.clone(), choice, input.clone(), ORIGIN, cancel, |_| {}).await;
        if cancel.is_cancelled() {
            return Verdict::Unread("사용자가 멈췄습니다".into());
        }
        if !end.ok {
            why = format!("{by}: {}", end.text.trim());
            continue;
        }
        match read(&by, &end.answers, &end.text) {
            Some(v) => return v,
            None => why = format!("{by}: 검수 결과를 읽지 못했습니다"),
        }
    }
    Verdict::Unread(why)
}

/// 보고에 붙이는 글
pub fn note(v: &Verdict, fixed: usize, touched: bool) -> String {
    let mut t = String::from("## 검수\n");
    match v {
        Verdict::Pass { by, notes } => {
            t.push_str(&format!("- {by} 가 변경을 확인했고 재현되는 문제가 없습니다"));
            t.push_str(&if fixed > 0 { format!(" (지적받아 {fixed}번 고침)\n") } else { "\n".to_string() });
            notes.iter().for_each(|n| t.push_str(&format!("- 참고: {n}\n")));
        }
        Verdict::Fail { by, found } => {
            t.push_str(&format!("- {by} 가 재현한 문제가 {fixed}번 고친 뒤에도 남았습니다\n\n## 남은 일 (검수)\n"));
            found.iter().for_each(|f| t.push_str(&format!("- {} ({}): {}\n", f.title, f.file, f.repro)));
        }
        Verdict::Unread(why) => t.push_str(&format!("- 검수하지 못했습니다: {why}\n")),
    }
    if touched {
        t.push_str("\n## 남은 일 (검수 흔적)\n- 검수하는 동안 저장소 파일이 바뀌었습니다. 원하지 않은 변경이 섞이지 않았는지 확인해 주세요\n");
    }
    t.trim_end().to_string()
}

/// 검수가 저장소를 건드렸는지 견줄 지문
pub fn mark(b: &Before) -> Option<String> {
    print(&b.dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_reproduced_problems_fail_a_review() {
        let a = |t: &str| read("p/m", &[], t);
        let v = a(
            "봤다\n```json\n{\"verdict\":\"fail\",\"findings\":[{\"title\":\"이름이 별로\"}],\"notes\":[\"메모\"]}\n```",
        );
        assert_eq!(v, Some(Verdict::Pass { by: "p/m".into(), notes: vec!["이름이 별로".into(), "메모".into()] }));
        let v = a(
            "{\"verdict\":\"pass\",\"findings\":[{\"title\":\"빈 입력에서 죽음\",\"file\":\"a.rs:3\",\"why\":\"x\",\"repro\":\"run ''\"}]}",
        );
        assert!(
            matches!(v, Some(Verdict::Fail { ref found, .. }) if found.len() == 1),
            "말과 달리 재현된 문제가 있으면 불합격"
        );
        assert_eq!(a("다 좋습니다"), None, "읽을 수 없는 답은 통과가 아니다");
        assert!(note(&Verdict::Unread("오류".into()), 0, false).contains("검수하지 못했습니다"));
    }

    #[test]
    fn the_reviewer_is_another_model_family_unless_chosen() {
        let home = std::env::temp_dir().join(format!("xita-check-{}", xita_domain::store::uniq_suffix()));
        std::fs::create_dir_all(&home).unwrap();
        let cfg = |models: &str| {
            let t = format!(
                "[[providers]]\nid = \"mine\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [{models}]\ntimeout_secs = 5\n"
            );
            std::fs::write(home.join("config.toml"), t).unwrap();
        };
        let made = ("mine".to_string(), "claude-opus-5-5".to_string());
        cfg("\"claude-opus-5-5\", \"claude-sonnet-5-5\", \"glm-5.3\"");
        assert_eq!(pick(&home, &made), [("mine".to_string(), "glm-5.3".to_string()), made.clone()]);
        cfg("\"claude-opus-5-5\", \"claude-sonnet-5-5\"");
        assert_eq!(pick(&home, &made), std::slice::from_ref(&made), "다른 계열이 없으면 같은 모델의 새 세션");
        models::apply(&home, &serde_json::json!({"section": "review", "value": "mine/claude-sonnet-5-5"})).unwrap();
        assert_eq!(pick(&home, &made), [("mine".to_string(), "claude-sonnet-5-5".to_string())], "고른 모델만 쓴다");
        let _ = std::fs::remove_dir_all(&home);
    }
}
