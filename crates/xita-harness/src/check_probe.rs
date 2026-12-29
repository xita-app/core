//! 셸 명령 안에서 검증 명령을 찾아 그 명령만의 종료 코드를 기록하게 한다 (`verify.rs` 가 쓴다).
//!
//! `./gradlew test --offline 2>&1 | tail -5` 의 종료 코드는 `tail` 의 것이라 테스트 결과를 알 수 없다. 그래서 검증 명령 부분만
//! `{ …; }` 로 감싸 종료 코드와 실행 폴더를 파일에 남기고, 감싼 묶음은 원래 종료 코드로 끝나게 한다.
//!
//! 판정은 모르면 인정하지 않는 쪽이다: 허용 목록에 없는 옵션·인자(`--tests`, 경로, `-x` 등)가 붙으면 일부만 돌린 것으로 본다.
//!
//! ## Model Experience
//! - What the model sees: 없음. 도구 호출·결과·종료 코드는 원래 명령 그대로다.
//! - Token effect: 없음.
//! - KV Cache effect: 없음.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

/// 명령 안에서 찾은 검증 명령 한 곳 (바이트 범위)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub name: String,
    pub start: usize,
    pub end: usize,
}

/// 검증 명령이 실제로 돈 결과
#[derive(Debug, Clone)]
pub struct Ran {
    /// 끝나지 못했으면(시간 초과·강제 종료) None
    pub exit_code: Option<i32>,
    pub pwd: Option<PathBuf>,
    pub started: SystemTime,
}

#[derive(Default)]
struct Segment {
    words: Vec<String>,
    start: Option<usize>,
    end: usize,
    /// 백그라운드(`&`)이거나 heredoc 을 받는 명령은 감싸지 않는다
    skip: bool,
}

/// 명령 자리에서 건너뛰는 예약어
const RESERVED: &[&str] = &["{", "then", "do", "else", "elif", "if", "while", "until", "!", "time"];

/// `open` 바로 뒤에서 시작해 짝이 맞는 `)` 다음 위치를 돌려준다
fn skip_parens(b: &[u8], mut i: usize) -> Option<usize> {
    let mut depth = 1usize;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 1,
            b'\'' => i = find_byte(b, i + 1, b'\'')?,
            b'"' => i = skip_double(b, i + 1)? - 1,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// 여는 `"` 바로 뒤에서 시작해 닫는 `"` 다음 위치를 돌려준다
fn skip_double(b: &[u8], mut i: usize) -> Option<usize> {
    while i < b.len() {
        match b[i] {
            b'\\' => i += 1,
            b'"' => return Some(i + 1),
            b'$' if b.get(i + 1) == Some(&b'(') => {
                i = skip_parens(b, i + 2)?;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn find_byte(b: &[u8], from: usize, want: u8) -> Option<usize> {
    b.get(from..)?.iter().position(|&c| c == want).map(|p| from + p)
}

/// 셸 명령을 단순 명령 단위로 나눈다. 따옴표·괄호 짝이 안 맞으면 None
fn segments(cmd: &str) -> Option<Vec<Segment>> {
    let b = cmd.as_bytes();
    let mut out = Vec::new();
    let mut seg = Segment::default();
    let mut word: Option<(usize, Vec<u8>)> = None;
    // 다음 낱말은 리다이렉션 대상이다 (Some(true) = heredoc 구분자)
    let mut target: Option<bool> = None;
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    let mut strip_tabs = false;
    let mut i = 0usize;

    macro_rules! end_word {
        () => {
            if let Some((at, text)) = word.take() {
                let text = String::from_utf8_lossy(&text).into_owned();
                match target.take() {
                    Some(true) => heredocs.push((text, strip_tabs)),
                    Some(false) => {}
                    None if seg.words.is_empty() && RESERVED.contains(&text.as_str()) => seg.start = None,
                    None => {
                        seg.start.get_or_insert(at);
                        seg.words.push(text);
                    }
                }
                seg.end = i;
            }
        };
    }
    macro_rules! end_segment {
        () => {
            end_word!();
            target = None;
            if !seg.words.is_empty() {
                out.push(std::mem::take(&mut seg));
            } else {
                seg = Segment::default();
            }
        };
    }

    while i < b.len() {
        let c = b[i];
        let next = b.get(i + 1).copied();
        match c {
            b'\\' if next == Some(b'\n') => i += 2,
            b'\\' => {
                word.get_or_insert((i, Vec::new())).1.extend(next);
                i += 2;
            }
            b'\'' => {
                let close = find_byte(b, i + 1, b'\'')?;
                word.get_or_insert((i, Vec::new())).1.extend(&b[i + 1..close]);
                i = close + 1;
            }
            b'"' => {
                let after = skip_double(b, i + 1)?;
                word.get_or_insert((i, Vec::new())).1.extend(&b[i + 1..after - 1]);
                i = after;
            }
            b'`' => {
                let close = find_byte(b, i + 1, b'`')?;
                word.get_or_insert((i, Vec::new())).1.extend(&b[i..=close]);
                i = close + 1;
            }
            b'$' if next == Some(b'(') => {
                let after = skip_parens(b, i + 2)?;
                word.get_or_insert((i, Vec::new())).1.extend(&b[i..after]);
                i = after;
            }
            b'$' if next == Some(b'{') => {
                let close = find_byte(b, i + 2, b'}')?;
                word.get_or_insert((i, Vec::new())).1.extend(&b[i..=close]);
                i = close + 1;
            }
            // 배열 대입 `a=(…)` 안은 명령이 아니다
            b'(' if word.as_ref().is_some_and(|(_, w)| w.last() == Some(&b'=')) => {
                let after = skip_parens(b, i + 1)?;
                word.get_or_insert((i, Vec::new())).1.extend(&b[i..after]);
                i = after;
            }
            b'#' if word.is_none() => i = find_byte(b, i, b'\n').unwrap_or(b.len()),
            b' ' | b'\t' | b'\r' => {
                end_word!();
                i += 1;
            }
            b'<' | b'>' if next == Some(b'(') => {
                let after = skip_parens(b, i + 2)?;
                word.get_or_insert((i, Vec::new())).1.extend(&b[i..after]);
                i = after;
            }
            b'<' | b'>' | b'&' if c != b'&' || next == Some(b'>') => {
                // `2>` 의 숫자는 인자가 아니라 fd 다
                if word.as_ref().is_some_and(|(_, w)| !w.is_empty() && w.iter().all(u8::is_ascii_digit)) {
                    let (at, _) = word.take()?;
                    seg.start.get_or_insert(at);
                }
                end_word!();
                seg.start.get_or_insert(i);
                let rest = &cmd[i..];
                let op = ["<<<", "&>>", "<<-", "<<", "&>", ">>", ">|", ">&", "<&", "<>", ">", "<"]
                    .into_iter()
                    .find(|o| rest.starts_with(o))?;
                let heredoc = matches!(op, "<<" | "<<-");
                strip_tabs = op == "<<-";
                seg.skip |= heredoc;
                target = Some(heredoc);
                i += op.len();
                seg.end = i;
            }
            b'&' | b'|' | b';' | b'(' | b')' | b'\n' => {
                if c == b'&' && next != Some(b'&') {
                    seg.skip = true;
                }
                end_segment!();
                i += if (c == b'&' && next == Some(b'&')) || (c == b'|' && matches!(next, Some(b'|' | b'&'))) {
                    2
                } else {
                    1
                };
                if c == b'\n' {
                    for (mark, tabs) in heredocs.drain(..) {
                        i = skip_heredoc(cmd, i, &mark, tabs);
                    }
                }
            }
            _ => {
                word.get_or_insert((i, Vec::new())).1.push(c);
                i += 1;
            }
        }
    }
    i = b.len();
    end_word!();
    if !seg.words.is_empty() {
        out.push(seg);
    }
    Some(out)
}

/// heredoc 본문을 지난 위치. 끝 표시가 없으면 명령 끝
fn skip_heredoc(cmd: &str, mut at: usize, mark: &str, tabs: bool) -> usize {
    while at < cmd.len() {
        let end = find_byte(cmd.as_bytes(), at, b'\n').unwrap_or(cmd.len());
        let line = &cmd[at..end];
        let line = if tabs { line.trim_start_matches('\t') } else { line };
        at = (end + 1).min(cmd.len());
        if line == mark {
            return at;
        }
    }
    cmd.len()
}

fn is_assignment(w: &str) -> bool {
    w.split_once('=').is_some_and(|(k, _)| {
        !k.is_empty()
            && !k.starts_with(|c: char| c.is_ascii_digit())
            && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// 앞에 붙은 환경 변수·`timeout 600`·`nohup`·`command`·`env` 를 떼어 낸다
fn bare(mut words: &[String]) -> &[String] {
    loop {
        match words.first().map(String::as_str) {
            Some(w) if is_assignment(w) => words = &words[1..],
            Some("nohup" | "command" | "env") => words = &words[1..],
            Some("timeout")
                if words.get(1).is_some_and(|d| {
                    let n = d.trim_end_matches(['s', 'm', 'h']);
                    !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
                }) =>
            {
                words = &words[2..]
            }
            _ => return words,
        }
    }
}

/// 테스트 범위를 줄이지 않는 인자인가 (모르는 것은 아니라고 본다)
fn harmless(program: &str, arg: &str) -> bool {
    if matches!(arg, "-q" | "--quiet" | "-v" | "--verbose" | "--offline" | "--no-color") || arg.starts_with("--color=")
    {
        return true;
    }
    match program {
        "gradlew" | "gradle" => {
            // 같이 돌리는 다른 task (assembleDebug, :server:test)
            let task = !arg.starts_with('-') && arg.chars().all(|c| c.is_ascii_alphanumeric() || ":_-.".contains(c));
            task || matches!(
                arg,
                "--rerun"
                    | "--rerun-tasks"
                    | "--daemon"
                    | "--no-daemon"
                    | "--stacktrace"
                    | "-s"
                    | "--info"
                    | "-i"
                    | "--warn"
                    | "--continue"
                    | "--console"
                    | "--parallel"
                    | "--no-parallel"
                    | "--build-cache"
                    | "--no-build-cache"
                    | "--configuration-cache"
                    | "--no-configuration-cache"
            ) || ["--console=", "--max-workers=", "--warning-mode="].iter().any(|p| arg.starts_with(p))
        }
        "cargo" => {
            matches!(arg, "--locked" | "--frozen" | "--no-fail-fast" | "--release" | "--all-features" | "--workspace")
        }
        "go" => matches!(arg, "-race" | "-count=1"),
        "npm" | "pnpm" | "yarn" | "bun" => matches!(arg, "--silent" | "-s"),
        "swift" => arg == "--parallel",
        "php" => matches!(arg, "--compact" | "--parallel"),
        "mvn" | "mvnw" => matches!(arg, "-B" | "-o" | "-ntp"),
        _ => false,
    }
}

/// `words` 가 검증 명령 `target` 전체를 돌리는가
fn covers(target: &[&str], words: &[String]) -> bool {
    let (Some(want), Some(got)) = (target.first(), words.first()) else { return false };
    if want != got {
        return false;
    }
    let program = got.rsplit('/').next().unwrap_or(got);
    let mut left = target[1..].iter().peekable();
    for w in &words[1..] {
        if left.peek().is_some_and(|t| **t == w.as_str()) {
            left.next();
        } else if !harmless(program, w) {
            return false;
        }
    }
    left.peek().is_none()
}

/// 이름마다 인정할 명령: 등록된 명령과, 이 저장소에서 똑같은 테스트를 돌리는 다른 표기
pub fn accepted(root: &Path, checks: &BTreeMap<String, String>) -> Vec<(String, String)> {
    const SCRIPT: &[&str] = &["npm test", "npm run test", "pnpm test", "pnpm run test", "yarn test", "bun run test"];
    let mut out = Vec::new();
    for (name, command) in checks {
        out.push((name.clone(), command.clone()));
        // 모두 package.json 의 test 스크립트를 돌린다
        if SCRIPT.contains(&command.as_str()) {
            out.extend(SCRIPT.iter().filter(|s| *s != command).map(|s| (name.clone(), s.to_string())));
        }
        // 모듈이 app 하나뿐이면 모듈을 적어도 전체다
        if command == "./gradlew testDebugUnitTest" && only_app_module(root) {
            out.push((name.clone(), "./gradlew :app:testDebugUnitTest".into()));
        }
    }
    out
}

fn only_app_module(root: &Path) -> bool {
    let text = ["settings.gradle.kts", "settings.gradle"].iter().find_map(|f| fs::read_to_string(root.join(f)).ok());
    let mut modules: Vec<String> = text
        .unwrap_or_default()
        .split(['"', '\''])
        .skip(1)
        .step_by(2)
        .filter(|s| s.starts_with(':'))
        .map(str::to_string)
        .collect();
    modules.dedup();
    modules == [":app"]
}

/// 명령 안에서 인정할 검증 명령을 모두 찾는다 (앞에서부터)
pub fn find(command: &str, checks: &[(String, String)]) -> Vec<Found> {
    let Some(segs) = segments(command) else { return Vec::new() };
    let mut found = Vec::new();
    for seg in segs.iter().filter(|s| !s.skip) {
        let words = bare(&seg.words);
        let hit = checks.iter().find(|(_, c)| covers(&c.split_whitespace().collect::<Vec<_>>(), words));
        if let (Some((name, _)), Some(start)) = (hit, seg.start) {
            found.push(Found { name: name.clone(), start, end: seg.end });
        }
    }
    found
}

/// 이번 실행의 기록 파일 앞부분 (호출마다 다르다)
pub fn new_base(dir: &Path) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    dir.join(format!("check-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)))
}

fn file(base: &Path, name: &str, kind: &str) -> PathBuf {
    let mut s = base.as_os_str().to_owned();
    s.push(format!("-{name}.{kind}"));
    PathBuf::from(s)
}

fn quote(p: &Path) -> String {
    format!("'{}'", p.to_string_lossy().replace('\'', r"'\''"))
}

/// 찾은 자리만 감싼 명령. 출력과 종료 코드는 원래와 같다
pub fn instrument(command: &str, found: &[Found], base: &Path) -> String {
    let mut out = command.to_string();
    for f in found.iter().rev() {
        let (start, exit) = (quote(&file(base, &f.name, "start")), quote(&file(base, &f.name, "exit")));
        let wrapped = format!(
            "{{ rm -f {exit}; : > {start}; {}; __xita_rc=$?; printf '%s\\n%s\\n' \"$__xita_rc\" \"$PWD\" > {exit}; (exit \"$__xita_rc\"); }}",
            &command[f.start..f.end]
        );
        out.replace_range(f.start..f.end, &wrapped);
    }
    out
}

/// 기록을 읽고 지운다. 검증 명령이 돌지 않았으면(조건문에서 건너뜀 등) None
pub fn take(base: &Path, name: &str) -> Option<Ran> {
    let (start, exit) = (file(base, name, "start"), file(base, name, "exit"));
    let started = fs::metadata(&start).and_then(|m| m.modified()).ok();
    let text = fs::read_to_string(&exit).unwrap_or_default();
    let _ = fs::remove_file(&start);
    let _ = fs::remove_file(&exit);
    let mut lines = text.lines();
    Some(Ran {
        started: started?,
        exit_code: lines.next().and_then(|l| l.parse().ok()),
        pwd: lines.next().map(PathBuf::from),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checks(cmd: &str) -> Vec<(String, String)> {
        vec![("test".to_string(), cmd.to_string())]
    }

    #[test]
    fn accepts_other_spellings_only_when_they_run_the_same_tests() {
        let dir = std::env::temp_dir().join(format!("xita-accept-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let hit = |target: &str, cmd: &str| {
            let map = BTreeMap::from([("test".to_string(), target.to_string())]);
            !find(cmd, &accepted(&dir, &map)).is_empty()
        };
        assert!(hit("bun run test", "npm test 2>&1 | tail -5"));
        assert!(!hit("bun run test", "bun test"), "bun 내장 테스트는 다른 것이다");
        let app = "./gradlew :app:testDebugUnitTest -q";
        let g = "./gradlew testDebugUnitTest";
        assert!(!hit(g, app), "모듈 구성을 모르면 인정하지 않는다");
        fs::write(dir.join("settings.gradle.kts"), "rootProject.name = \"x\"\ninclude(\":app\")\n").unwrap();
        assert!(hit(g, app));
        fs::write(dir.join("settings.gradle.kts"), "include(\":app\", \":core\")\n").unwrap();
        assert!(!hit(g, app), "모듈이 여럿이면 일부만 돌린 것이다");
        let _ = fs::remove_dir_all(&dir);
    }

    fn hits(target: &str, command: &str) -> Vec<String> {
        find(command, &checks(target)).iter().map(|f| command[f.start..f.end].to_string()).collect()
    }

    #[test]
    fn finds_full_runs_with_options_pipes_and_chains() {
        let g = "./gradlew testDebugUnitTest";
        for cmd in [
            "./gradlew testDebugUnitTest",
            "cd ~/app && ./gradlew testDebugUnitTest --offline --console=plain 2>&1 | tail -12",
            "cd ~/app; ./gradlew assembleDebug testDebugUnitTest :server:test --rerun > build/unit.log 2>&1; tail build/unit.log",
            "JAVA_HOME=/x timeout 600 ./gradlew testDebugUnitTest || echo failed",
            "if ./gradlew testDebugUnitTest; then echo ok; fi",
            "cat > a.txt <<'EOF'\nit's text\nEOF\n./gradlew testDebugUnitTest",
            "# it's a note\n./gradlew testDebugUnitTest",
            "(cd app && ./gradlew \\\n  testDebugUnitTest)",
        ] {
            assert_eq!(hits(g, cmd).len(), 1, "{cmd}");
        }
        assert_eq!(hits("cargo test --workspace", "cargo test --locked --workspace -q 2>&1 | grep result").len(), 1);
        assert_eq!(hits("bun run test", "bun run lint && bun run test && git status"), ["bun run test"]);
    }

    #[test]
    fn ignores_partial_runs_text_and_background() {
        let g = "./gradlew testDebugUnitTest";
        for cmd in [
            "./gradlew testDebugUnitTest --tests '*ReplayTest'",
            "./gradlew assembleDebug -x testDebugUnitTest",
            "./gradlew testDebugUnitTest --dry-run",
            "./gradlew testDebugUnitTest -PskipTests",
            "echo './gradlew testDebugUnitTest'",
            "echo ./gradlew testDebugUnitTest",
            "cat > run.sh <<EOF\n./gradlew testDebugUnitTest\nEOF",
            "# ./gradlew testDebugUnitTest",
            "a=(./gradlew testDebugUnitTest)",
            "./gradlew testDebugUnitTest &",
            "echo 'unclosed; ./gradlew testDebugUnitTest",
        ] {
            assert!(hits(g, cmd).is_empty(), "{cmd}");
        }
        assert!(hits("cargo test --workspace", "cargo test -p xita-harness").is_empty());
        assert!(hits("cargo test --workspace", "cargo test --workspace verify").is_empty());
        assert!(hits("bun run test", "bun run test tests/unit/a.spec.ts").is_empty());
        assert!(hits("php artisan test", "php artisan test --filter=Pay").is_empty());
    }

    /// 감싼 명령은 출력·종료 코드가 원래와 같고, 기록에는 검증 명령 자신의 종료 코드가 남는다
    #[test]
    fn instrumented_command_keeps_behaviour_and_records_real_exit_code() {
        let dir = std::env::temp_dir().join(format!("xita probe's {}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("ok.sh"), "echo pass; echo warn >&2\n").unwrap();
        fs::write(dir.join("bad.sh"), "echo broken; exit 3\n").unwrap();
        // (검증 명령, 실행한 명령, 기록될 종료 코드. None = 돌지 않음)
        for (target, cmd, want) in [
            ("sh ok.sh", "sh ok.sh", Some(Some(0))),
            ("sh bad.sh", "sh bad.sh", Some(Some(3))),
            ("sh bad.sh", "sh bad.sh 2>&1 | tail -1", Some(Some(3))),
            ("sh bad.sh", "sh bad.sh > out.log; cat out.log", Some(Some(3))),
            ("sh bad.sh", "sh bad.sh || echo handled", Some(Some(3))),
            ("sh bad.sh", "set -e; sh bad.sh; echo never", Some(None)),
            ("sh ok.sh", "sh ok.sh -q | wc -l", Some(Some(0))),
            ("sh ok.sh", "false && sh ok.sh", None),
            ("sh ok.sh", "if false; then sh ok.sh; fi", None),
            ("sh ok.sh", "for i in 1 2; do sh ok.sh; done", Some(Some(0))),
        ] {
            let run = |c: &str| {
                let o = std::process::Command::new("/bin/bash").arg("-c").arg(c).current_dir(&dir).output().unwrap();
                (o.status.code(), o.stdout, o.stderr)
            };
            let found = find(cmd, &checks(target));
            assert_eq!(found.len(), 1, "{cmd}");
            let base = new_base(&dir);
            assert_eq!(run(cmd), run(&instrument(cmd, &found, &base)), "{cmd}");
            let ran = take(&base, "test");
            assert_eq!(ran.as_ref().map(|r| r.exit_code), want, "{cmd}");
            if let Some(pwd) = ran.and_then(|r| r.pwd) {
                assert_eq!(fs::canonicalize(pwd).unwrap(), fs::canonicalize(&dir).unwrap());
            }
            assert!(take(&base, "test").is_none(), "읽은 기록은 지운다");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
