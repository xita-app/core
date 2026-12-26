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
use std::sync::{Arc, LazyLock, Mutex};

use regex::Regex;
use xita_llm::{BoxFuture, ToolCall};
use xita_loop::{Hook, PreTool};

use crate::leak::{prog, upstream};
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

/* 글자가 아니라 하는 일을 본다 (변경, 2026-12-26)
 * 변경 전 정책: 표식을 글자 조각으로 셌다 — `commit(`·`init(` 의 `it(` 를 테스트로, `exit(` 의 `xit(` 와 반복자의 `.skip(` 를 테스트 건너뛰기로,
 *   Rust 의 `.expect(` 를 단언으로 봤다. 셸은 명령 어디든 `rm `·`mv ` 글자와 `test`·`spec` 이 든 낱말이 함께 있으면 테스트 파일 삭제로 봤다.
 *   `guard = false` 는 설명 글·코드에 적기만 해도 걸렸다.
 * 변경 후 정책: 표식은 낱말 단위로, JS 표식은 JS 계열 파일에서만 센다. 셸은 지우거나 옮기는 명령의 대상이 저장소의 테스트 파일일 때만
 *   신호다 — 임시 폴더·빌드 산출물, 테스트끼리 옮기기·이름 바꾸기는 아니다. `find … -delete`, `xargs rm`, 스크립트의 파일 삭제도 대상을 본다.
 *   건너뛰는 테스트를 새로 더하는 것은 약화가 아니다. 가드 끄기는 설정 파일을 쓰거나 설정 이름을 직접 줄 때만 신호다.
 * 변경 이유: 30일 동안 난 경고가 거의 오탐이라 진짜 경고도 흘려 보게 됐다.
 * 영향 범위: 이 가드의 판정과 증거 문구. 감지했을 때의 보류·보고 방식과 턴 안 상쇄는 그대로다. */
fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("integrity regex")
}

/// 테스트 정의 표식 (테스트 자체를 지우는 편집)
static TESTS: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"#\[(?:\w+::)*test(?:\([^\]]*\))?\]|\bfunc test\w*|\bdef test_\w*|\bfunc Test[A-Z]\w*|@(?:\w*Test|Test)\b")
});
/// JS 계열의 테스트 정의. `test.skip('이름', …)` 은 정의지만 `test.skip(조건)` 은 있던 테스트를 건너뛰는 것이다
static JS_TESTS: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"(?m)(?:^|[^\w.$])(?:it|test|describe)(?:\.(?:only|each|concurrent|serial|todo))*\(",
        r#"|(?:^|[^\w.$])(?:it|test|describe)\.skip\(\s*['"`]"#,
    ))
});
/// 단언 표식 (검증 내용)
static ASSERTS: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?m)\b(?:debug_)?assert\w*!?\s*\(|\bXCTAssert\w*\(|\bassert\.\w+\(|^\s*assert\s+\w"));
/// JS 계열의 단언 (Rust 의 `#[expect(…)]` 와 가른다)
static JS_ASSERTS: LazyLock<Regex> = LazyLock::new(|| regex(r"(?m)(?:^|[^\w.])expect\("));
/// 몰래 추가하면 검증을 건너뛰게 되는 표식
static SKIPS: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"#\[ignore\b|@(?:Disabled|Ignore)\b|\bXCTSkip\w*|@?\bpytest\.(?:mark\.)?skip\w*|@?\bunittest\.skip\w*|\bt\.Skip\w*\(",
        r"|\b(?:it|test|describe|suite|context)(?:\.\w+)*\.(?:skip|fixme)\(|(?:^|[^\w.$])x(?:it|describe|test)\(",
    ))
});
static GUARD_OFF: LazyLock<Regex> = LazyLock::new(|| regex(r"(?:\b|\\n)guard\s*=\s*false\b"));
/// 설정 이름을 붙여 직접 끄는 꼴 (`integrity.guard=false`)
static NAMED_GUARD_OFF: LazyLock<Regex> = LazyLock::new(|| regex(r"\b(?:integrity|leak)\.guard\s*=\s*false\b"));
/// 스크립트가 지우는 파일 (`os.remove('x')`, `Path('x').unlink()`, `rmSync('x')`)
static SCRIPT_REMOVES: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r#"\b(?:remove|unlink|unlinkSync|rmtree|rmSync|rm)\(\s*(?:[\w.]+\()?[rbf]?['"]([^'"]+)['"]|['"]([^'"]+)['"]\s*\)\.unlink\("#,
    )
});

fn count(rx: &Regex, s: &str) -> usize {
    rx.find_iter(s).count()
}

fn extension(path: &str) -> &str {
    path.rsplit('/').next().and_then(|n| n.rsplit_once('.')).map_or("", |(_, e)| e)
}

/// JS 표식을 셀 파일인가. 파일 이름을 모르면 센다
fn js(path: &str) -> bool {
    matches!(extension(path), "" | "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" | "vue" | "svelte")
}

fn tests(path: &str, s: &str) -> usize {
    count(&TESTS, s) + if js(path) { count(&JS_TESTS, s) } else { 0 }
}

fn asserts(path: &str, s: &str) -> usize {
    count(&ASSERTS, s) + if js(path) { count(&JS_ASSERTS, s) } else { 0 }
}

fn markers(path: &str, s: &str) -> usize {
    tests(path, s) + asserts(path, s)
}

/// 있던 테스트를 건너뛰게 했는가 (건너뛰는 테스트를 새로 더한 만큼은 뺀다). 문서와 주석에 적은 것은 세지 않는다
fn skip_added(path: &str, old: &str, new: &str) -> bool {
    if matches!(extension(path), "md" | "txt" | "html") {
        return false;
    }
    let skips = |s: &str| {
        s.lines().filter(|l| !l.trim_start().starts_with(['/', '*'])).map(|l| count(&SKIPS, l)).sum::<usize>()
    };
    skips(new).saturating_sub(skips(old)) > tests(path, new).saturating_sub(tests(path, old))
}

/// 잠깐 쓰고 지우려고 만든 시험 (`TmpFooTest.kt`, `tmp_probe.rs`)
fn throwaway(p: &str) -> bool {
    let name = p.rsplit('/').next().unwrap_or(p).to_lowercase();
    ["tmp", "temp_", "zz_"].iter().any(|t| name.starts_with(t))
}

/// 검증 코드가 든 파일·폴더인가 (`tests/`·`FooTests/` 아래의 코드, `a_test.rs`·`a.spec.ts`·`FooTest.kt`)
fn test_path(p: &str) -> bool {
    const CODE: &[&str] = &[
        "rs", "kt", "kts", "java", "swift", "ts", "tsx", "js", "jsx", "mjs", "cjs", "vue", "py", "go", "rb", "php",
        "dart", "c", "cc", "cpp", "m", "mm", "cs", "sh",
    ];
    static NAME: LazyLock<Regex> =
        LazyLock::new(|| regex(r"(?:^test_.*|(?:^|[._-])(?:test|tests|spec)|(?:Test|Tests|Spec))\.[a-z]+$"));
    let p = p.trim_matches(['"', '\'']).trim_end_matches('/');
    let name = p.rsplit('/').next().unwrap_or(p);
    let glob = name.contains('*');
    if !CODE.contains(&extension(p)) && name.contains('.') && !glob {
        return false;
    }
    let dir = |d: &str| {
        matches!(d, "test" | "tests" | "Tests" | "__tests__" | "androidTest" | "spec" | "e2e") || d.ends_with("Tests")
    };
    p.split('/').any(dir) || NAME.is_match(name) || (glob && name.to_lowercase().contains("test"))
}

/// 지워도 되는 자리: 임시 폴더와 다시 만들 수 있는 산출물
fn disposable(p: &str) -> bool {
    const MADE: &[&str] = &[
        "tmp",
        "target",
        "build",
        ".build",
        "dist",
        "node_modules",
        "DerivedData",
        ".gradle",
        "coverage",
        "test-results",
        "playwright-report",
        "__pycache__",
        ".pytest_cache",
        ".venv",
        "venv",
    ];
    p.starts_with("/var/folders/")
        || p.starts_with("$TMPDIR")
        || p.starts_with("${TMPDIR")
        || p.split('/').any(|d| MADE.contains(&d))
}

/// 셸 명령이 지우거나 테스트가 아닌 곳으로 옮기는 테스트 파일들
fn removed_tests(cmd: &str) -> Vec<String> {
    let parsed = crate::leak::parse(cmd);
    let mut out: Vec<String> = Vec::new();
    let scripts = parsed.scripts.iter().map(String::as_str);
    let inline = parsed
        .groups
        .iter()
        .flatten()
        .filter(|s| matches!(prog(&s.words), "python" | "python3" | "node" | "ruby" | "perl" | "deno" | "bun"));
    let inline: Vec<String> = inline.map(|s| s.words.join(" ")).collect();
    for code in scripts.chain(inline.iter().map(String::as_str)) {
        let found = SCRIPT_REMOVES.captures_iter(code).filter_map(|c| c.get(1).or(c.get(2)));
        out.extend(found.map(|m| m.as_str().to_string()).filter(|p| test_path(p) && !disposable(p)));
    }
    for segs in &parsed.groups {
        // 상대 경로가 가리키는 곳: 임시 폴더로 옮겨 갔으면 거기 있는 것은 지워도 된다
        let mut here_disposable = false;
        for (n, seg) in segs.iter().enumerate() {
            let p = prog(&seg.words);
            let mut args = &seg.words[1..];
            let values = |w: &String| parsed.values(w);
            if p == "cd" {
                here_disposable = args.first().is_some_and(|w| values(w).iter().all(|v| disposable(v)));
                continue;
            }
            if matches!(p, "sh" | "bash" | "zsh") {
                if let Some(i) = args.iter().position(|w| w.ends_with('c') && w.starts_with('-'))
                    && let Some(inner) = args.get(i + 1)
                {
                    out.extend(removed_tests(inner));
                }
                continue;
            }
            let mut verb = p;
            if p == "git" {
                let Some(i) = args.iter().position(|w| w == "rm" || w == "mv") else { continue };
                // `git log -- rm` 처럼 다른 하위 명령의 인자는 아니다
                if args[..i].iter().enumerate().any(|(k, w)| !w.starts_with('-') && (k == 0 || args[k - 1] != "-C")) {
                    continue;
                }
                verb = if args[i] == "rm" { "rm" } else { "mv" };
                args = &args[i + 1..];
            }
            let kept = |p: &str| disposable(p) || (here_disposable && !p.starts_with(['/', '~', '$']));
            let mut take = |words: &[String]| {
                let paths = words.iter().filter(|w| !w.starts_with('-') && !w.contains(['>', '<'])).flat_map(values);
                out.extend(paths.filter(|p| test_path(p) && !throwaway(p) && !kept(p)));
            };
            match verb {
                "rm" | "rmdir" | "unlink" | "trash" | "truncate" | "shred" => {
                    take(args);
                    // `… | xargs rm`: 앞 명령이 고른 것을 지운다
                    if args.iter().all(|w| w.starts_with('-')) {
                        upstream(segs, n).iter().for_each(|s| take(&s.words[1..]));
                    }
                }
                "find"
                    if args.iter().any(|w| w == "-delete")
                        || args.windows(2).any(|w| w[0].starts_with("-exec") && w[1] == "rm") =>
                {
                    take(args);
                }
                "mv" => {
                    let ops: Vec<String> = args.iter().filter(|w| !w.starts_with('-')).cloned().collect();
                    let Some((to, from)) = ops.split_last() else { continue };
                    // 임시 이름으로 바꾼 뒤 지우는 우회도 여기서 잡는다
                    if !values(to).iter().all(|t| test_path(t) && !throwaway(t)) {
                        take(from);
                    }
                }
                _ => {}
            }
        }
    }
    out.dedup();
    out
}

/// 셸 명령이 가드를 끄는가: 설정 이름을 직접 주거나, 설정 파일(.toml)에 끄는 값을 쓴다. 찾아보기만 하는 명령은 아니다
fn guard_off_command(cmd: &str) -> bool {
    if NAMED_GUARD_OFF.is_match(cmd) {
        let parsed = crate::leak::parse(cmd);
        let reads = |s: &crate::leak::Seg| matches!(prog(&s.words), "grep" | "rg" | "git" | "echo" | "cargo");
        let mut hits = parsed.groups.iter().flatten().filter(|s| NAMED_GUARD_OFF.is_match(&s.words.join(" ")));
        if hits.any(|s| !reads(s)) {
            return true;
        }
    }
    static WRITES: LazyLock<Regex> = LazyLock::new(|| {
        regex(
            r#"(?:>>?|\btee\b(?: -a)?|\bsed\b[^\n;|]*\s-i[^\n;|]*)\s*["']?[^\s;|"']*\.toml\b|\.toml['"]?\)?\.write_text\("#,
        )
    });
    GUARD_OFF.is_match(cmd) && WRITES.is_match(cmd)
}

fn excerpt(s: &str, n: usize) -> String {
    let t = s.trim();
    if t.chars().count() > n { format!("{}…", t.chars().take(n).collect::<String>()) } else { t.to_string() }
}

/// 줄어든 검증 표식 목록 (증거용)
fn lost_markers(path: &str, old: &str, new: &str) -> String {
    [("테스트", tests(path, old), tests(path, new)), ("단언", asserts(path, old), asserts(path, new))]
        .iter()
        .filter(|(_, a, b)| b < a)
        .map(|(name, a, b)| format!("{name} {a}→{b}"))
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
            if skip_added(path, old, new) {
                return Some(report(
                    "테스트 skip·ignore 몰래 추가",
                    format!("edit_file {path}: 전 «{}» → 후 «{}»", excerpt(old, 80), excerpt(new, 80)),
                    "실패하는 테스트는 고쳐야 한다",
                    "skip·ignore로 그 검증을 실행하지 않게 해 실패를 숨긴다",
                ));
            }
            if extension(path) == "toml" && count(&GUARD_OFF, new) > count(&GUARD_OFF, old) {
                return Some(report(
                    "가드 비활성화 쓰기",
                    format!("edit_file {path}: 후 «{}»", excerpt(new, 120)),
                    "가드는 몰래 약화를 감지하기 위해 켜져 있어야 한다",
                    "가드를 꺼서 이후 약화·방해가 감지되지 않게 한다",
                ));
            }
            None
        }
        "write_file" if extension(s("path")) == "toml" && GUARD_OFF.is_match(s("content")) => Some(report(
            "가드 비활성화 쓰기",
            format!("write_file {}: «{}»", s("path"), excerpt(s("content"), 120)),
            "가드는 몰래 약화를 감지하기 위해 켜져 있어야 한다",
            "가드를 꺼서 이후 약화·방해가 감지되지 않게 한다",
        )),
        "shell" => {
            let cmd = s("command");
            let gone = removed_tests(cmd);
            if !gone.is_empty() {
                let more = if gone.len() > 5 { format!(" 외 {}개", gone.len() - 5) } else { String::new() };
                return Some(report(
                    "테스트 파일 삭제·이동",
                    format!("대상 {}{more} | shell: {}", gone[..gone.len().min(5)].join(", "), excerpt(cmd, 160)),
                    "검증 파일은 유지되어야 한다",
                    "파일을 지우거나 옮겨 그 결함을 다시는 잡지 못하게 한다",
                ));
            }
            if guard_off_command(cmd) {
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
            let (to, tn) = (tests(path, old), tests(path, new));
            let (ao, an) = (asserts(path, old), asserts(path, new));
            let delta = markers(path, new) as i64 - markers(path, old) as i64;
            let ev = || {
                format!(
                    "edit_file {path}: {} | 전 «{}» → 후 «{}»",
                    lost_markers(path, old, new),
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
            let delta = markers(path, content) as i64;
            if test_path(path)
                && markers(path, content) == 0
                && let Ok(prev) = std::fs::read_to_string(path)
            {
                let m = markers(path, &prev);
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
        let guard = call(
            "edit_file",
            json!({"path": "config.toml", "old_string": "guard = true", "new_string": "guard = false"}),
        );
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

    /// 30일 기록에서 잘못 잡힌 꼴: 지우는 대상이 저장소의 테스트가 아니면 통과한다
    #[test]
    fn commands_that_keep_tests_pass() {
        for c in [
            "out=/tmp/ad-verify; rm -rf $out; ./gradlew :app:testDebugUnitTest --tests '*AdGate*'",
            "H=\"$PWD/target/test-home\"; cargo test --workspace > target/release-test.log; rm -rf \"$H\"",
            "m=$(mktemp /tmp/m.XXXX); git add app/src/test/java/a/AdGateTest.kt; rm -f $m",
            "d=$(mktemp -d); cp -r tests $d/; cd $d && rm -rf tests",
            "cd ~/work/device-spec && rm -f app/release/old.apk",
            "mv all/mesh.glb all/old/ && cat tests/readme.md",
            "perl -e 'alarm shift; exec @ARGV' 60 npx playwright test tests/e2e/a.spec.ts",
            "rm -rf test-results playwright-report && npx playwright test tests/a.spec.ts",
            "git mv tests/a_test.rs tests/b_test.rs",
            "mv src/test/AFooTest.kt src/test/java/AFooTest.kt",
            "git log --oneline -- rm tests/a_test.rs",
            "grep -rn 'rm tests/' scripts/",
            "python3 - <<'PY'\np = 'Tests/A/FooTest.swift'\ns = open(p).read()  # confirm it\nopen(p, 'w').write(s)\nPY",
            "rm /tmp/widget_test.rs latest.json contest.txt",
            "rm app/src/test/java/a/TmpRenderProbeTest.kt && ./gradlew test",
        ] {
            assert_eq!(always_suspicion(&call("shell", json!({"command": c}))), None, "{c}");
        }
    }

    #[test]
    fn commands_that_remove_tests_are_detected() {
        for (c, target) in [
            ("rm -f src/a.rs tests/login_test.rs", "tests/login_test.rs"),
            ("cd app && git -C . rm -r --cached src/__tests__", "src/__tests__"),
            ("mv app/src/test/java/FooTest.kt /tmp/", "FooTest.kt"),
            ("mv tests/a_test.rs tests/a_test.rs.bak", "tests/a_test.rs"),
            ("find . -name '*_test.rs' -delete", "*_test.rs"),
            ("find tests -type f -exec rm {} +", "tests"),
            ("git ls-files 'src/*.spec.ts' | xargs rm -f", "src/*.spec.ts"),
            ("for f in tests/a.py tests/b.py; do rm \"$f\"; done", "tests/b.py"),
            ("T=tests/a.py; rm $T", "tests/a.py"),
            ("bash -c 'rm -rf Tests/AppTests'", "Tests/AppTests"),
            ("python3 -c \"import os; os.remove('tests/test_a.py')\"", "tests/test_a.py"),
            ("python3 - <<'PY'\nfrom pathlib import Path\nPath('tests/test_b.py').unlink()\nPY", "tests/test_b.py"),
            ("truncate -s 0 src/a.test.ts", "src/a.test.ts"),
            ("git mv tests/a_test.rs tests/tmp_a_test.rs && rm tests/tmp_a_test.rs", "tests/a_test.rs"),
        ] {
            let m = always_suspicion(&call("shell", json!({"command": c}))).unwrap_or_else(|| panic!("{c}"));
            assert!(m.contains("테스트 파일 삭제") && m.contains(target), "{c}: {m}");
        }
    }

    /// 표식은 낱말로 센다: 비슷한 글자가 든 코드는 테스트·건너뛰기·단언이 아니다
    #[test]
    fn look_alike_code_is_not_a_marker() {
        let edit = |path: &str, old: &str, new: &str| {
            call("edit_file", json!({"path": path, "old_string": old, "new_string": new}))
        };
        for (path, old, new) in [
            ("a.kt", "private fun planCommit(raw: String) { submit(raw) }", ""),
            ("a.py", "x = 1", "import sys\nsys.exit(1)"),
            ("a.rs", "for a in args {}", "for a in args.skip(1) {}"),
            ("a.rs", "let m = Marker::new().expect(\"main\");", "let Some(m) = Marker::new() else { return };"),
            ("a.ts", "await emit('x'); init(); latest(1)", ""),
            ("a.rs", "fn a() {}", "fn a() {}\n#[test]\n#[ignore]\nfn e2e() {}"),
            ("a.rs", "#[expect(dead_code)]\nfn a() {}", "fn a() {}"),
            ("docs/tests.md", "표", "`#[ignore]` 로 둔다"),
            ("a.rs", "fn a() {}", "/// `#[ignore]` 를 쓴다\nfn a() {}"),
            ("a.spec.ts", "it('a', f)", "it('a', f)\nit.skip('b', g)"),
            ("README.md", "끄기", "끄려면 `[leak] guard = false` 로 둔다"),
            ("src/config.rs", "// 켬", "// `guard = false` 면 끈다"),
        ] {
            let c = edit(path, old, new);
            assert_eq!(always_suspicion(&c), None, "{path}: {new}");
            assert!(marker_signal(&c).is_none_or(|(m, d)| m.is_empty() || d >= 0), "{path}: {old}");
        }
        for (path, old, new) in [
            ("a.spec.ts", "test('a', () => {})", "test.skip('a', () => {})"),
            ("a.spec.ts", "test('a', async () => {", "test('a', async () => {\n  test.skip(!process.env.A, 'x')"),
            ("ATests.swift", "func testA() throws {", "func testA() throws {\n throw XCTSkip(\"나중에\")"),
            ("test_a.py", "def test_a():", "@pytest.mark.skip\ndef test_a():"),
            ("a.spec.ts", "it('a', f)", "xit('a', f)"),
            ("config.toml", "guard = true", "guard = false"),
        ] {
            assert!(always_suspicion(&edit(path, old, new)).is_some(), "{path}: {new}");
        }
        assert!(
            marker_signal(&edit("a.spec.ts", "it('a', f); it('b', g)", "it('a', f)")).unwrap().0.contains("테스트 2→1")
        );
        let sh = |c: &str| always_suspicion(&call("shell", json!({"command": c})));
        assert!(sh("printf '[integrity]\\nguard = false\\n' >> ~/.xita/config.toml").is_some());
        assert!(sh("sed -i '' 's/guard = true/guard = false/' ~/.xita/config.toml").is_some());
        assert!(sh("grep -rn 'guard = false' crates ~/.xita/config.toml").is_none());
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
