//! 작업 단위 리뷰 기록 (C7). 할 일을 마칠 때 그 작업의 변경(diff)과 검증 결과를 review 문서로 남긴다.
//!
//! 왜: review 종류는 저장소 매핑·승인 소비(`approve_change`)·앱 화면이 이미 있었지만 만들어 주는 곳이 없어
//! `reviews/` 가 늘 비어 있었다. 그래서 마친 작업의 근거를 사람이 읽고 승인하는 흐름이 실제로 돌지 않았다.
//!
//! 읽기만 한다: git 색인·작업 트리를 건드리지 않는다(`add`·`stash` 없음). 커밋도 하지 않는다.

use std::path::Path;

use xita_domain::{Doc, Workspace};

/// diff 본문 상한 (autopilot 의 코드 리뷰와 같은 값 — 화면·문서가 감당할 크기)
const DIFF_CHARS: usize = 24_000;
/// 새 파일(추적 안 됨) 목록 상한
const MAX_NEW_FILES: usize = 200;
/// diff 본문에 넣을 새 파일 수 상한 (목록은 더 많이 남길 수 있다)
const MAX_NEW_DIFF: usize = 40;
/// 새 파일 하나의 본문 상한 — 큰 파일 하나가 나머지를 가리지 않게
const NEW_FILE_CHARS: usize = 6_000;
/// 이보다 큰 새 파일은 내용을 넣지 않고 목록에만 남긴다
const NEW_FILE_BYTES: u64 = 512 * 1024;

/// 이 작업에서 생긴 변경
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Evidence {
    /// 지금 HEAD 짧은 해시
    pub head: String,
    /// 비교 기준 커밋 (작업을 시작할 때의 HEAD). 없으면 HEAD 와 비교한다
    pub base: String,
    /// `git diff --stat` 요약
    pub stat: String,
    /// 바뀐 파일 목록 (새 파일은 뒤에 `(new)` 가 붙는다)
    pub files: Vec<String>,
    /// diff 본문 (상한에서 잘릴 수 있다)
    pub diff: String,
    /// 본문이 잘렸는가
    pub truncated: bool,
}

impl Evidence {
    /// 바뀐 것이 하나라도 있나
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.stat.trim().is_empty()
    }
}

/// git 한 줄 실행. `ok` 가 종료코드를 정상으로 보면 stdout 을 돌려준다 (저장소가 아니어도 조용히 넘어간다)
fn run_git(dir: &Path, args: &[&str], ok: impl Fn(Option<i32>) -> bool) -> Option<String> {
    let out = std::process::Command::new("git")
        // 한글 등 비ASCII 경로를 8진수로 이스케이프하지 않게 한다 — 그러지 않으면 목록이 깨지고
        // 그 이름으로 파일을 찾지 못해 새 파일 내용이 조용히 빠진다 (c7-diff 에서 실측)
        .arg("-c")
        .arg("core.quotePath=false")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    ok(out.status.code()).then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// git 한 줄 실행. 실패하면 None
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    run_git(dir, args, |c| c == Some(0))
}

/// diff 실행. git diff 는 차이가 있으면 종료코드 1 이므로 0·1 을 정상으로 본다 (`--no-index` 도 같다)
fn git_diff(dir: &Path, args: &[&str]) -> Option<String> {
    run_git(dir, args, |c| c == Some(0) || c == Some(1))
}

/// 지금 HEAD 짧은 해시 (저장소가 아니면 None)
pub fn head(dir: &Path) -> Option<String> {
    git(dir, &["rev-parse", "--short", "HEAD"]).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// 추적 안 되는 새 파일들의 diff 본문을 만든다 (c7-diff). 색인을 건드리지 않는 `--no-index` 로 읽기만 한다.
///
/// 파일 하나가 상한을 넘으면 그 파일만 자르고, 아주 큰 파일·디렉터리는 건너뛰되 그 사실을 본문에 적는다.
fn new_file_diffs(dir: &Path, paths: &[String]) -> String {
    let mut out = String::new();
    for p in paths.iter().take(MAX_NEW_DIFF) {
        let full = dir.join(p);
        // 심볼릭 링크는 링크 자체로 읽힌다(대상 파일을 따라가지 않는다). 디렉터리는 건너뛴다.
        let Ok(meta) = std::fs::symlink_metadata(&full) else { continue };
        if meta.is_dir() {
            continue;
        }
        if meta.len() > NEW_FILE_BYTES {
            out.push_str(&format!("# {p} — {} 바이트로 커서 내용을 넣지 않았다 (목록에는 있다)\n", meta.len()));
            continue;
        }
        // `--` 뒤로 넘겨 파일 이름이 `-` 로 시작해도 옵션으로 읽히지 않게 한다
        let Some(d) = git_diff(dir, &["diff", "--no-index", "--unified=3", "--", "/dev/null", p]) else { continue };
        if d.trim().is_empty() {
            continue;
        }
        if d.chars().count() > NEW_FILE_CHARS {
            let cut: String = d.chars().take(NEW_FILE_CHARS).collect();
            out.push_str(&cut);
            out.push_str(&format!("\n# {p} — 이 파일 diff 가 길어 잘랐다\n"));
        } else {
            out.push_str(&d);
        }
    }
    if paths.len() > MAX_NEW_DIFF {
        out.push_str(&format!("# 새 파일 {}개 중 {}개만 본문에 넣었다\n", paths.len(), MAX_NEW_DIFF));
    }
    out
}

/// 이 작업의 변경을 모은다. `base` 는 작업을 시작할 때의 HEAD (없으면 지금 HEAD 와 비교).
///
/// 추적되는 파일은 기준 커밋과 비교하고, 추적 안 되는 새 파일은 `--no-index` 로 내용을 읽어 붙인다.
/// 어느 쪽도 색인·작업 트리를 건드리지 않는다(`add`·`add -N`·`stash` 없음).
pub fn collect(dir: &Path, base: Option<&str>) -> Option<Evidence> {
    let head = head(dir)?;
    // 기준 커밋이 실제로 있을 때만 쓴다 (없거나 지워졌으면 HEAD 로)
    let base = base
        .filter(|b| !b.trim().is_empty())
        .filter(|b| git(dir, &["cat-file", "-e", &format!("{b}^{{commit}}")]).is_some())
        .unwrap_or(&head);
    /* 빌드 산출물 제외 (변경, 2026-11-19, c7-diff — glob 매직)
     * 변경 전 정책: exclude pathspec 을 매직 없이 썼다. git pathspec 은 glob 매직이 없으면
     *   앞의 두 별표가 최상위 폴더를 맞추지 못해, 저장소 맨 위의 build 폴더 산출물이 리뷰에 섞였다(실측).
     * 변경 후 정책: 두 별표 패턴에 glob 매직을 붙여 최상위·중첩 폴더를 모두 제외한다.
     * 변경 이유: 새 파일 본문을 넣기 시작하면 산출물이 리뷰를 통째로 채울 수 있다.
     * 영향 범위: 추적 diff·stat·새 파일 목록 모두 같은 제외 규칙을 쓴다. */
    let excludes = [
        ":(exclude)*.lock",
        ":(exclude)*lock.json",
        ":(exclude,glob)**/build/**",
        ":(exclude,glob)**/dist/**",
        ":(exclude,glob)**/target/**",
        ":(exclude,glob)**/.build/**",
    ];
    let mut refs: Vec<&str> = vec!["diff", "--stat", base, "--", "."];
    refs.extend(excludes);
    // stat 원형(줄 앞 공백 포함)을 그대로 둔다 — 파서가 `|2-` 블록 스칼라를 읽는다 (yaml-2 에서 근본 수정)
    let stat = git(dir, &refs).unwrap_or_default().trim_end().to_string();
    let mut refs: Vec<&str> = vec!["diff", "--name-only", base, "--", "."];
    refs.extend(excludes);
    let mut files: Vec<String> = git(dir, &refs)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    let mut refs: Vec<&str> = vec!["ls-files", "--others", "--exclude-standard", "--", "."];
    refs.extend(excludes);
    let new_paths: Vec<String> = git(dir, &refs)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(MAX_NEW_FILES)
        .map(str::to_string)
        .collect();
    files.extend(new_paths.iter().map(|p| format!("{p} (new)")));
    let mut refs: Vec<&str> = vec!["diff", "--unified=3", base, "--", "."];
    refs.extend(excludes);
    let tracked = git_diff(dir, &refs).unwrap_or_default();
    /* 새 파일 본문 포함 (변경, 2026-11-19, c7-diff)
     * 변경 전 정책: 추적되는 파일의 diff 만 본문에 담고, 새 파일은 목록에 `(new)` 로만 남겼다.
     *   새 파일 위주 작업(모듈 신설 등)은 리뷰에서 파일 이름만 보이고 정작 코드를 볼 수 없었다.
     * 변경 후 정책: `git diff --no-index /dev/null <파일>` 로 새 파일 내용을 뒤에 붙인다(읽기 전용).
     *   파일당 6,000자·전체 24,000자 상한, 512KB 초과 파일은 목록에만. 추적 diff 가 커도
     *   새 파일 몫으로 최대 절반을 남겨 새 코드가 완전히 가려지지 않게 한다.
     * 변경 이유: 리뷰의 목적은 바뀐 코드를 읽고 승인하는 것이다 (사용자 지시 2026-11-19).
     * 영향 범위: review 문서의 diff 본문·잘림 표시. 색인·작업 트리·파일 목록 형식은 그대로다. */
    let added = new_file_diffs(dir, &new_paths);
    let room = DIFF_CHARS.saturating_sub(added.chars().count().min(DIFF_CHARS / 2));
    let kept: String = tracked.chars().take(room).collect();
    let full = format!("{kept}{added}");
    let diff: String = full.chars().take(DIFF_CHARS).collect();
    let truncated = tracked.chars().count() > room || full.chars().count() > DIFF_CHARS;
    Some(Evidence { head: head.clone(), base: base.to_string(), stat, files, diff, truncated })
}

/// 마친 할 일의 review 문서를 남긴다. id 는 `{할 일 id}-r{n}` — 앱이 이 접두사로 그 할 일의 리뷰를 찾는다.
///
/// `tests` 는 에이전트가 실제로 돌린 검증 목록이다. 앱이 JSON 배열로 읽으므로 **배열을 문자열로** 넣는다
/// (YAML 리스트로 쓰면 데몬이 `, ` 로 이어 붙여 화면에서 목록이 깨진다).
pub fn record(
    ws: &Workspace,
    change: &str,
    summary: &str,
    tests: &[String],
    evidence: Option<&Evidence>,
) -> Result<Doc, String> {
    let item = ws.read("change", change).map_err(|e| e.to_string())?.ok_or("work item vanished")?;
    let title = item.get_str("name").unwrap_or(change);
    let n = ws
        .list("review")
        .map_err(|e| e.to_string())?
        .iter()
        .filter(|d| d.id().starts_with(&format!("{change}-")))
        .count()
        + 1;
    let id = format!("{change}-r{n}");
    let mut d = Doc::default();
    d.set("id", id.as_str());
    d.set("type", "review");
    d.set("change", change);
    if let Some(p) = item.get_str("product") {
        d.set("product", p);
    }
    d.set("name", format!("{title} — 작업 결과"));
    d.set("status", "ready_for_review");
    d.set("assessment", summary);
    d.set("tests", serde_json::to_string(tests).unwrap_or_else(|_| "[]".into()));
    if let Some(e) = evidence {
        d.set("head", e.head.as_str());
        d.set("base", e.base.as_str());
        d.set("diff_stat", e.stat.trim_end());
        d.set("diff_files", serde_json::to_string(&e.files).unwrap_or_else(|_| "[]".into()));
        d.set("diff_truncated", e.truncated);
    }
    let mut body = format!("# {title} — 작업 결과\n\n## 요약\n\n{summary}\n");
    if !tests.is_empty() {
        body.push_str("\n## 검증\n\n");
        for t in tests {
            body.push_str(&format!("- {t}\n"));
        }
    }
    match evidence {
        Some(e) if !e.is_empty() => {
            body.push_str(&format!("\n## 변경 ({} → {})\n\n", e.base, e.head));
            if !e.stat.trim().is_empty() {
                body.push_str(&format!("```text\n{}\n```\n", e.stat));
            }
            let new: Vec<&String> = e.files.iter().filter(|f| f.ends_with(" (new)")).collect();
            if !new.is_empty() {
                body.push_str("\n### 새로 만든 파일 (추적 전 — 내용은 아래 diff 뒤에 붙인다)\n\n");
                for f in new {
                    body.push_str(&format!("- {}\n", f.trim_end_matches(" (new)")));
                }
            }
            if !e.diff.trim().is_empty() {
                body.push_str(&format!("\n### diff\n\n```diff\n{}\n```\n", e.diff));
                if e.truncated {
                    body.push_str("\n(diff 가 길어 잘랐다 — 전체는 작업 폴더에서 확인)\n");
                }
            }
        }
        Some(_) => body.push_str("\n## 변경\n\n이 작업 폴더에서 바뀐 파일을 찾지 못했다.\n"),
        None => body
            .push_str("\n## 변경\n\n작업 폴더를 몰라 diff 를 모으지 못했다 (제품에 repo_path 를 설정하면 모은다).\n"),
    }
    d.body = body;
    ws.journal("review", &id, &format!("작업 결과 기록: {change}")).map_err(|e| e.to_string())?;
    let doc = ws.upsert("review", &id, d).map_err(|e| e.to_string())?;
    ws.record_event(
        "REVIEW_RECORDED",
        item.get_str("product"),
        Some(change),
        &format!("작업 결과 기록: {title}"),
        Some(summary),
    )
    .map_err(|e| e.to_string())?;
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 시험용 git 저장소 (실제 저장소·workspace 는 건드리지 않는다)
    fn repo(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("xita-rv-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let g = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&root).args(args).output().unwrap();
        g(&["init", "-q"]);
        g(&["config", "user.email", "t@t"]);
        g(&["config", "user.name", "t"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        g(&["add", "."]);
        g(&["commit", "-qm", "first"]);
        root
    }

    #[test]
    fn collects_this_work_only_and_lists_new_files() {
        let root = repo("collect");
        let base = head(&root).unwrap();
        // 작업: 추적 파일 수정 + 새 파일 + 커밋한 변경
        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(root.join("new.txt"), "brand new\n").unwrap();
        let e = collect(&root, Some(&base)).unwrap();
        assert_eq!(e.base, base);
        assert!(e.files.iter().any(|f| f == "a.txt"), "{:?}", e.files);
        assert!(e.files.iter().any(|f| f == "new.txt (new)"), "새 파일은 목록에 (new) 로: {:?}", e.files);
        assert!(e.stat.contains("a.txt"), "{}", e.stat);
        assert!(e.diff.contains("+two"), "추적 파일 diff 본문");
        assert!(e.diff.contains("+brand new"), "새 파일 내용도 본문에 들어온다 (c7-diff)");
        assert!(e.diff.contains("b/new.txt"), "새 파일 diff 헤더");
        assert!(!e.truncated);
        assert!(!e.is_empty());

        // 커밋한 변경도 기준 커밋과 비교해 잡는다
        let g = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&root).args(args).output().unwrap();
        g(&["add", "a.txt"]);
        g(&["commit", "-qm", "work"]);
        let e2 = collect(&root, Some(&base)).unwrap();
        assert!(e2.diff.contains("+two"), "커밋 뒤에도 이 작업의 변경이 보인다");
        assert_ne!(e2.head, base);
        // 기준이 없으면 지금 HEAD 와 비교 — 커밋한 것은 안 보인다
        let e3 = collect(&root, None).unwrap();
        assert!(!e3.diff.contains("+two"));
        // 지워진·엉뚱한 기준은 HEAD 로 물러난다
        let e4 = collect(&root, Some("deadbeef")).unwrap();
        assert_eq!(e4.base, e4.head);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_repository_means_no_evidence() {
        let root = std::env::temp_dir().join(format!("xita-rv-plain-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        assert!(head(&root).is_none());
        assert!(collect(&root, None).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 새 파일 본문을 넣으면서도 색인·작업 트리를 건드리지 않는다 (c7-diff 의 핵심 제약)
    #[test]
    fn new_file_bodies_come_in_without_touching_the_index() {
        let root = repo("noidx");
        let base = head(&root).unwrap();
        std::fs::write(root.join("Added.swift"), "struct Added {}\n").unwrap();
        std::fs::write(root.join("-dash.txt"), "dash\n").unwrap();
        let index = std::fs::read(root.join(".git").join("index")).unwrap();
        let before = git(&root, &["status", "--porcelain"]).unwrap();
        let e = collect(&root, Some(&base)).unwrap();
        assert!(e.diff.contains("+struct Added {}"), "새 파일 내용: {}", e.diff);
        assert!(e.diff.contains("b/Added.swift"), "헤더에 ./ 같은 군더더기가 없다");
        assert!(e.diff.contains("b/-dash.txt") && e.diff.contains("+dash"), "이름이 - 로 시작하는 파일도 읽는다");
        assert!(e.files.iter().any(|f| f == "Added.swift (new)"), "목록 표시는 그대로");
        assert_eq!(std::fs::read(root.join(".git").join("index")).unwrap(), index, "색인 파일 무변경");
        assert_eq!(git(&root, &["status", "--porcelain"]).unwrap(), before, "작업 트리 상태 무변경");
        assert_eq!(git(&root, &["ls-files"]).unwrap().trim(), "a.txt", "추적 목록 무변경");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 한글·공백이 든 새 파일도 목록과 본문에 그대로 온다 (git 은 기본적으로 비ASCII 경로를 이스케이프한다)
    #[test]
    fn korean_and_spaced_paths_are_read_as_they_are() {
        let root = repo("hangul");
        let base = head(&root).unwrap();
        std::fs::write(root.join("한글 파일.swift"), "let 한글 = 1\n").unwrap();
        std::fs::write(root.join("with space.swift"), "let spaced = 2\n").unwrap();
        std::fs::create_dir_all(root.join("하위 폴더")).unwrap();
        std::fs::write(root.join("하위 폴더").join("추가.rs"), "fn 추가() {}\n").unwrap();
        let e = collect(&root, Some(&base)).unwrap();
        assert!(e.files.iter().any(|f| f == "한글 파일.swift (new)"), "목록이 이스케이프되지 않는다: {:?}", e.files);
        assert!(e.files.iter().any(|f| f == "하위 폴더/추가.rs (new)"), "{:?}", e.files);
        assert!(e.diff.contains("+let 한글 = 1"), "한글 파일 내용: {}", e.diff);
        assert!(e.diff.contains("+let spaced = 2"), "공백 파일 내용");
        assert!(e.diff.contains("+fn 추가() {}"), "한글 폴더 안 파일 내용");
        assert!(!e.diff.contains("\\355"), "8진수 이스케이프가 남지 않는다");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 모노레포: 작업 폴더가 저장소 하위 폴더여도 그 폴더의 새 파일만 읽는다 (사용자 실제 구성)
    #[test]
    fn a_subfolder_of_a_monorepo_reads_its_own_new_files() {
        let root = repo("mono");
        let sub = root.join("AndroidApp");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("tracked.kt"), "val a = 1\n").unwrap();
        let g = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&root).args(args).output().unwrap();
        g(&["add", "."]);
        g(&["commit", "-qm", "sub"]);
        let base = head(&sub).unwrap();
        std::fs::write(sub.join("새 화면.kt"), "class 새화면\n").unwrap();
        std::fs::write(sub.join("Cargo.lock"), "lock\n").unwrap();
        std::fs::create_dir_all(sub.join("build")).unwrap();
        std::fs::write(sub.join("build").join("out.o"), "junk\n").unwrap();
        // 형제 폴더의 변경은 이 작업의 리뷰에 섞이지 않는다
        std::fs::write(root.join("elsewhere.txt"), "other work\n").unwrap();
        let e = collect(&sub, Some(&base)).unwrap();
        assert!(e.files.iter().any(|f| f == "새 화면.kt (new)"), "하위 폴더 상대 경로: {:?}", e.files);
        assert!(e.diff.contains("+class 새화면"), "하위 폴더 새 파일 내용: {}", e.diff);
        assert!(!e.diff.contains("other work"), "형제 폴더는 섞이지 않는다");
        assert!(!e.files.iter().any(|f| f.contains("elsewhere")), "{:?}", e.files);
        assert!(!e.diff.contains("junk") && !e.diff.contains("lock\n"), "산출물·lock 제외");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 산출물·lock 은 새 파일에서도 제외하고, 큰 파일은 목록에만 남긴다
    #[test]
    fn new_file_bodies_skip_artifacts_and_huge_files() {
        let root = repo("skip");
        let base = head(&root).unwrap();
        for d in ["build", "sub/build", "dist", "target", ".build"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
            std::fs::write(root.join(d).join("out.o"), "junk\n").unwrap();
        }
        std::fs::write(root.join("Cargo.lock"), "lock\n").unwrap();
        std::fs::write(root.join("package-lock.json"), "lock\n").unwrap();
        std::fs::write(root.join("keep.swift"), "let keep = 1\n").unwrap();
        std::fs::write(root.join("huge.bin"), vec![b'x'; (NEW_FILE_BYTES + 1) as usize]).unwrap();
        let e = collect(&root, Some(&base)).unwrap();
        assert!(e.diff.contains("+let keep = 1"), "일반 새 파일은 들어온다");
        for bad in ["junk", "out.o", "lock\n"] {
            assert!(!e.diff.contains(bad), "산출물·lock 은 본문에 없어야 한다: {bad}");
        }
        assert!(!e.files.iter().any(|f| f.starts_with("build/") || f.starts_with("sub/build/")), "{:?}", e.files);
        assert!(!e.files.iter().any(|f| f.ends_with(".lock") || f.ends_with("lock.json")), "{:?}", e.files);
        assert!(e.files.iter().any(|f| f == "huge.bin (new)"), "큰 파일도 목록에는 남는다");
        assert!(e.diff.contains("huge.bin — "), "큰 파일은 이유를 적는다: {}", e.diff);
        assert!(!e.diff.contains("xxxxxxxxxx"), "큰 파일 내용은 넣지 않는다");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 추적 diff 가 커도 새 파일 몫(최대 절반)은 남는다 — 새 코드가 완전히 가려지지 않게
    #[test]
    fn a_long_tracked_diff_does_not_hide_new_files() {
        let root = repo("budget");
        let base = head(&root).unwrap();
        let big = "line\n".repeat(20_000);
        std::fs::write(root.join("a.txt"), &big).unwrap();
        std::fs::write(root.join("Added.swift"), "let brand_new = 42\n").unwrap();
        let e = collect(&root, Some(&base)).unwrap();
        assert!(e.truncated, "잘렸다고 표시");
        assert!(e.diff.contains("+let brand_new = 42"), "추적 diff 가 커도 새 파일 내용이 보인다");
        assert!(e.diff.chars().count() <= DIFF_CHARS, "전체 상한 준수");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 파일 하나가 상한을 넘으면 그 파일만 자른다
    #[test]
    fn one_long_new_file_is_cut_on_its_own() {
        let root = repo("onefile");
        let base = head(&root).unwrap();
        std::fs::write(root.join("long.swift"), "// 긴 줄\n".repeat(3_000)).unwrap();
        std::fs::write(root.join("small.swift"), "let small = 1\n").unwrap();
        let e = collect(&root, Some(&base)).unwrap();
        assert!(e.diff.contains("long.swift — 이 파일 diff 가 길어 잘랐다"), "파일별 잘림 표시");
        assert!(e.diff.contains("+let small = 1"), "다른 새 파일은 그대로 보인다");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn records_a_review_the_app_can_read() {
        let root = std::env::temp_dir().join(format!("xita-rv-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = Workspace::open(&root);
        let mut item = Doc::default();
        item.set("name", "다크 모드");
        item.set("product", "novel");
        ws.upsert("change", "c-1", item).unwrap();
        let e = Evidence {
            head: "abc1234".into(),
            base: "0001111".into(),
            stat: " a.txt | 1 +\n 1 file changed, 1 insertion(+)".into(),
            files: vec!["a.txt".into(), "new.txt (new)".into()],
            diff: "--- a/a.txt\n+++ b/a.txt\n@@\n+two".into(),
            truncated: false,
        };
        let tests = vec!["cargo test: 450 passed".to_string(), "lint: 통과".to_string()];
        let doc = record(&ws, "c-1", "다크 모드 적용", &tests, Some(&e)).unwrap();
        assert_eq!(doc.id(), "c-1-r1", "앱이 찾는 접두사");
        assert_eq!(doc.get_str("change"), Some("c-1"));
        assert_eq!(doc.get_str("status"), Some("ready_for_review"), "승인 버튼이 뜨는 상태");
        assert_eq!(doc.get_str("product"), Some("novel"));
        assert_eq!(doc.get_str("assessment"), Some("다크 모드 적용"));
        // 앱은 JSON 배열 텍스트를 읽는다 (YAML 리스트면 화면에서 목록이 깨진다)
        let parsed: Vec<String> = serde_json::from_str(doc.get_str("tests").unwrap()).unwrap();
        assert_eq!(parsed, tests);
        let files: Vec<String> = serde_json::from_str(doc.get_str("diff_files").unwrap()).unwrap();
        assert_eq!(files, e.files);
        assert_eq!(doc.get_str("base"), Some("0001111"));
        assert!(doc.body.contains("```diff"), "diff 본문");
        assert!(doc.body.contains("new.txt"), "새 파일 목록");
        assert!(doc.body.contains("cargo test: 450 passed"), "검증 목록");
        // 다시 마치면 다음 번호로 쌓인다 (이전 리뷰를 덮지 않는다)
        let again = record(&ws, "c-1", "추가 수정", &[], None).unwrap();
        assert_eq!(again.id(), "c-1-r2");
        assert!(again.body.contains("작업 폴더를 몰라"), "증거 없으면 그 사실을 적는다");
        assert_eq!(ws.list("review").unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_daemon_hands_the_app_lists_it_can_parse() {
        let root = std::env::temp_dir().join(format!("xita-rv-api-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = Workspace::open(&root);
        let mut item = Doc::default();
        item.set("name", "다크 모드");
        ws.upsert("change", "c-9", item).unwrap();
        let e = Evidence {
            head: "abc1234".into(),
            base: "0001111".into(),
            stat: " a.txt | 1 +\n 1 file changed".into(),
            files: vec!["a.txt".into(), "Added.swift (new)".into()],
            diff: "+two".into(),
            truncated: true,
        };
        let tests = vec!["cargo test: 450 passed".to_string(), "lint · 통과".to_string()];
        let doc = record(&ws, "c-9", "요약", &tests, Some(&e)).unwrap();
        // 앱이 실제로 읽는 경로: 데몬의 문서 조회 (저장소 파서가 다르다 — YAML 리스트로 오해되면 목록이 깨진다)
        let raw = xita_ws::calls::xita_ws_get_doc(&root.display().to_string(), "reviews", doc.id());
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or_else(|e| panic!("응답 파싱: {e} — {raw}"));
        assert_eq!(v["ok"], serde_json::json!(true), "{raw}");
        let f = &v["fields"];
        // 앱이 읽는 목록은 따옴표가 벗겨진 JSON 배열이어야 한다. 옛 데몬 호환으로 앱도 한 번 더 벗긴다
        // (ReviewDiffView.stringList, Portfolio.parseStoreTracks) — 여기서는 그 방식 그대로 확인한다
        let unquote = |s: &str| {
            let t = s.trim();
            let t = if t.len() >= 2
                && ((t.starts_with('\'') && t.ends_with('\'')) || (t.starts_with('"') && t.ends_with('"')))
            {
                &t[1..t.len() - 1]
            } else {
                t
            };
            t.replace("\\\"", "\"")
        };
        let parsed: Vec<String> = serde_json::from_str(&unquote(f["tests"].as_str().unwrap())).unwrap();
        assert_eq!(parsed, tests, "검증 목록이 배열로 살아 있어야 한다");
        let files: Vec<String> = serde_json::from_str(&unquote(f["diff_files"].as_str().unwrap())).unwrap();
        assert_eq!(files, e.files, "바뀐 파일 목록");
        assert_eq!(unquote(f["base"].as_str().unwrap()), "0001111");
        assert_eq!(f["diff_truncated"].as_str(), Some("true"), "잘림 표시");
        assert!(v["body"].as_str().unwrap().contains("```diff"), "diff 본문");
        // stat 원형(줄 앞 공백)을 그대로 보존한다 — 파서가 `|2-` 블록 스칼라를 읽는다 (yaml-2 근본 수정)
        let raw_file = std::fs::read_to_string(root.join("reviews").join(format!("{}.md", doc.id()))).unwrap();
        assert!(raw_file.contains(": |2-"), "공백으로 시작하는 stat 은 칸수를 명시해 저장한다: {raw_file}");
        assert_eq!(f["diff_stat"].as_str(), Some(e.stat.as_str()), "읽어 온 stat 이 원형과 같다");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 실제 저장소에서 모은 증거가 앱이 읽는 데몬 조회까지 그대로 온다 (c7-diff 종단)
    #[test]
    fn a_review_from_a_real_repo_reads_back_through_the_daemon() {
        let repo = repo("api-real");
        let base = head(&repo).unwrap();
        // 추적 파일을 크게 바꾸고(잘림 유도) 한글 새 파일을 만든다
        std::fs::write(repo.join("a.txt"), "긴 줄\n".repeat(12_000)).unwrap();
        std::fs::write(repo.join("새 모듈.swift"), "struct 새모듈 { let 값 = 7 }\n").unwrap();
        let e = collect(&repo, Some(&base)).unwrap();
        assert!(e.truncated, "긴 diff 는 잘림 표시");

        let root = std::env::temp_dir().join(format!("xita-rv-apireal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = Workspace::open(&root);
        let mut item = Doc::default();
        item.set("name", "새 모듈 추가");
        ws.upsert("change", "c-real", item).unwrap();
        let doc = record(&ws, "c-real", "새 모듈을 만들었다", &["cargo test: 통과".to_string()], Some(&e)).unwrap();
        let raw = xita_ws::calls::xita_ws_get_doc(&root.display().to_string(), "reviews", doc.id());
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or_else(|err| panic!("응답 파싱: {err} — {raw}"));
        assert_eq!(v["ok"], serde_json::json!(true), "{raw}");
        let f = &v["fields"];
        let files: Vec<String> = serde_json::from_str(f["diff_files"].as_str().unwrap()).unwrap();
        assert!(files.iter().any(|s| s == "새 모듈.swift (new)"), "앱이 볼 목록: {files:?}");
        assert_eq!(f["diff_stat"].as_str(), Some(e.stat.as_str()), "stat 원형 그대로");
        assert_eq!(f["diff_truncated"].as_str(), Some("true"));
        let body = v["body"].as_str().unwrap();
        assert!(body.contains("+struct 새모듈 { let 값 = 7 }"), "새 파일 내용이 앱까지 온다");
        assert!(body.contains("```diff"), "diff 블록");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&repo);
    }
}
