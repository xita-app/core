//! auto 모드의 git 자동 백업. 변경을 버리는 git 명령(reset --hard·clean -f·checkout -- .·restore·stash drop/clear·branch -D)을
//! 묻지 않고 돌리기 직전에, 버려질 것을 되돌릴 수 있게 남긴다. 무엇을 남길지는 [`crate::danger::auto`] 가 정한다.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::danger::{Plan, Save};

/// 도구 결과 앞에 붙는 백업 안내의 머리 (화면이 이것으로 알아본다)
pub const MARK: &str = "[xita 자동 백업]";

/* git 자동 백업 (새)
 * 변경 전 정책: 변경을 버리는 git 명령은 auto 모드에서도 사람에게 다시 물었고, 허용하면 그대로 돌아 버린 것은 되살릴 길이 없었다.
 * 변경 후 정책: auto 모드에서는 실행 직전에 대상 저장소에 남기고 묻지 않고 진행한다.
 *   - 작업 트리·인덱스·추적 안 된 파일: 바뀐 것이 있으면 `git stash push --include-untracked -m "xita 자동 백업: <명령 앞 60자>"` 로
 *     남긴 뒤 `git stash apply --index` 로 작업 트리를 그대로 돌려 둔다 (백업은 stash 목록에 남는다). 바뀐 것이 없으면 남기지 않는다.
 *   - stash drop/clear: 지워질 stash 커밋을 `refs/xita-backup/stash-<시각>-<n>` 으로, branch -D: 가지 끝을
 *     `refs/xita-backup/branch/<이름>-<시각>` 으로 남긴다 (이미 있는 ref 는 덮어쓰지 않는다).
 *   작업 트리를 먼저 남겨, 같은 명령의 stash drop/clear 가 그 백업을 지워도 ref 로 남는다.
 *   남긴 것과 되돌리는 명령을 안내 글로 돌려준다 (도구 결과 앞에 붙어 모델과 화면이 본다). 하나라도 실패하면 Err: 부르는 쪽(permissions)이
 *   묻지 않고 그대로 진행하고, 실패 사유를 안내로 결과 앞에 붙인다 (2026-11-25 — 전에는 묻기로 돌아갔다).
 * 변경 이유: 오토 모드에서는 시스템에 악영향이 아니면 묻지 않되, 버려지는 작업은 되살릴 수 있게 (소유자 2026-11-13).
 * 영향 범위: auto 모드의 위 git 명령. 대상 저장소의 stash 목록과 refs/xita-backup/ 아래 ref 가 늘어난다.
 */
pub fn run(plan: &Plan) -> Result<Option<String>, String> {
    let stamp = stamp();
    let mut steps: Vec<&(PathBuf, Save)> = plan.steps.iter().collect();
    steps.sort_by_key(|(_, s)| !matches!(s, Save::WorkTree));
    let (mut lines, mut saved_trees, mut n) = (Vec::new(), Vec::<PathBuf>::new(), 0usize);
    for (dir, save) in steps {
        let repo = PathBuf::from(git(dir, &["rev-parse", "--show-toplevel"])?.trim());
        let at = quote(&repo);
        match save {
            Save::WorkTree => {
                if saved_trees.contains(&repo) {
                    continue;
                }
                saved_trees.push(repo.clone());
                if let Some(l) = work_tree(&repo, &plan.command)? {
                    lines.push(l);
                }
            }
            Save::Stash(which) => {
                let shas: Vec<String> = match which {
                    None => git(&repo, &["stash", "list", "--format=%H"])?.lines().map(str::to_string).collect(),
                    Some(r) => rev(&repo, &format!("{r}^{{commit}}")).into_iter().collect(),
                };
                for sha in shas {
                    let name = format!("refs/xita-backup/stash-{stamp}-{n}");
                    n += 1;
                    git(&repo, &["update-ref", "-m", "xita auto-backup", &name, &sha, ""])?;
                    lines.push(format!(
                        "- {}: stash {} → {name} · 되돌리기: git -C {at} stash store -m 'xita 복구' {name}",
                        repo.display(),
                        short(&sha)
                    ));
                }
            }
            Save::Branch(name, remote) => {
                let full = if *remote { format!("refs/remotes/{name}") } else { format!("refs/heads/{name}") };
                // 없는 가지는 지워질 것도 없다
                let Some(sha) = rev(&repo, &full) else { continue };
                let backup = format!("refs/xita-backup/branch/{name}-{stamp}");
                git(&repo, &["update-ref", "-m", "xita auto-backup", &backup, &sha, ""])?;
                lines.push(format!(
                    "- {}: 가지 {name} {} → {backup} · 되돌리기: git -C {at} branch {name} {backup}",
                    repo.display(),
                    short(&sha)
                ));
            }
        }
    }
    Ok((!lines.is_empty())
        .then(|| format!("{MARK} 이 명령 전에 되돌릴 수 있게 남겼다 (auto-backup):\n{}", lines.join("\n"))))
}

/// 작업 트리·인덱스·추적 안 된 파일을 stash 에 남기고 작업 트리는 그대로 돌려 둔다. 바뀐 것이 없으면 None
fn work_tree(repo: &Path, command: &str) -> Result<Option<String>, String> {
    if git(repo, &["status", "--porcelain"])?.trim().is_empty() {
        return Ok(None);
    }
    let head: String = command.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(60).collect();
    let msg = format!("xita 자동 백업: {head}");
    let before = rev(repo, "refs/stash");
    // 백업 커밋의 작성자는 xita (사용자 git 신원이 없어도 남게)
    git(
        repo,
        &[
            "-c",
            "user.name=xita",
            "-c",
            "user.email=xita@localhost",
            "stash",
            "push",
            "--include-untracked",
            "-m",
            &msg,
        ],
    )?;
    let after = rev(repo, "refs/stash");
    let Some(sha) = after.filter(|a| Some(a) != before.as_ref()) else { return Ok(None) };
    let at = quote(repo);
    if let Err(e) = git(repo, &["stash", "apply", "--index"]) {
        return Err(format!(
            "백업한 변경을 작업 트리에 되돌리지 못함 — 변경은 stash@{{0}} {} 에 있다 (git -C {at} stash pop --index): {e}",
            short(&sha)
        ));
    }
    Ok(Some(format!(
        "- {}: 작업 트리·인덱스·추적 안 된 파일 → stash@{{0}} {} \"{msg}\" · 되돌리기: git -C {at} stash pop --index",
        repo.display(),
        short(&sha)
    )))
}

/// git 을 돌려 표준 출력을 돌려준다. 실패하면 오류 첫 줄
fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let first = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("failed").trim();
    Err(format!("git {}: {}", args.iter().find(|a| !a.starts_with('-') && !a.contains('=')).unwrap_or(&""), first))
}

/// ref·커밋을 sha 로 (없으면 None)
fn rev(repo: &Path, what: &str) -> Option<String> {
    git(repo, &["rev-parse", "--verify", "--quiet", what]).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(9)]
}

/// 안내에 넣을 경로 (공백·따옴표가 있으면 작은따옴표로 감싼다)
fn quote(p: &Path) -> String {
    let s = p.display().to_string();
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-~".contains(c)) {
        s
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// ref 이름에 넣을 시각 (UTC `20261113-054322-613`)
fn stamp() -> String {
    let d: String = xita_domain::store::now_iso().chars().filter(char::is_ascii_digit).collect();
    format!("{}-{}-{}", &d[..8], &d[8..14], &d[14..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::danger::{Auto, auto};
    use serde_json::json;

    /// 테스트 저장소에서 명령을 돌린다 (신원은 저장소 설정으로)
    fn sh(dir: &Path, cmd: &str) -> String {
        let out = Command::new("sh").arg("-c").arg(cmd).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "{cmd}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn repo(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xita-backup-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        sh(&d, "git init -q && git config user.name t && git config user.email t@t && git config commit.gpgsign false");
        std::fs::write(d.join("a.txt"), "one\n").unwrap();
        sh(&d, "git add a.txt && git commit -qm init");
        d
    }

    fn plan(cmd: &str, cwd: &Path) -> Plan {
        match auto("shell", &json!({"command": cmd}), Some(cwd)) {
            Auto::Backup(p) => p,
            other => panic!("{cmd}: {other:?}"),
        }
    }

    fn read(p: PathBuf) -> String {
        std::fs::read_to_string(p).unwrap_or_default()
    }

    #[test]
    fn reset_hard_leaves_a_backup_in_the_stash() {
        let d = repo("reset");
        std::fs::write(d.join("a.txt"), "two\n").unwrap();
        std::fs::write(d.join("b.txt"), "new\n").unwrap();
        std::fs::write(d.join("c.txt"), "staged\n").unwrap();
        sh(&d, "git add c.txt");
        let p = plan("git reset --hard && git clean -fd", &d);
        let note = run(&p).unwrap().expect("backed up");
        assert!(note.starts_with(MARK) && note.contains("stash@{0}") && note.contains("stash pop --index"), "{note}");
        // 작업 트리·인덱스는 그대로다 (한 번만 남긴다)
        assert_eq!(read(d.join("a.txt")), "two\n");
        assert_eq!(read(d.join("b.txt")), "new\n");
        assert_eq!(sh(&d, "git diff --cached --name-only").trim(), "c.txt");
        let list = sh(&d, "git stash list");
        assert_eq!(list.lines().count(), 1, "{list}");
        assert!(list.contains("xita 자동 백업: git reset --hard && git clean -fd"), "{list}");
        // 실제로 지우고, 남긴 것으로 되살린다
        sh(&d, "git reset --hard -q && git clean -fdq");
        assert_eq!(read(d.join("a.txt")), "one\n");
        assert!(!d.join("b.txt").exists() && !d.join("c.txt").exists());
        sh(&d, "git stash pop --index -q");
        assert_eq!(read(d.join("a.txt")), "two\n");
        assert_eq!(read(d.join("b.txt")), "new\n");
        assert_eq!(sh(&d, "git diff --cached --name-only").trim(), "c.txt");
        // 바뀐 것이 없으면 남기지 않는다
        sh(&d, "git add -A && git commit -qm all");
        assert_eq!(run(&p).unwrap(), None);
        assert_eq!(sh(&d, "git stash list"), "");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn deleted_branches_and_stashes_stay_as_refs() {
        let d = repo("refs");
        sh(&d, "git branch feat");
        let feat = sh(&d, "git rev-parse feat").trim().to_string();
        std::fs::write(d.join("a.txt"), "wip\n").unwrap();
        sh(&d, "git stash push -q -m mine");
        let mine = sh(&d, "git rev-parse stash@{0}").trim().to_string();
        let p = plan("git branch -D feat gone && git stash drop", &d);
        let note = run(&p).unwrap().expect("backed up");
        assert!(note.contains("refs/xita-backup/branch/feat-") && note.contains("refs/xita-backup/stash-"), "{note}");
        sh(&d, "git branch -D feat -q && git stash drop -q");
        let refs = sh(&d, "git for-each-ref --format='%(refname) %(objectname)' refs/xita-backup");
        assert_eq!(refs.lines().count(), 2, "없는 가지(gone)는 남길 것이 없다: {refs}");
        assert!(refs.lines().any(|l| l.starts_with("refs/xita-backup/branch/feat-") && l.ends_with(&feat)), "{refs}");
        assert!(refs.lines().any(|l| l.starts_with("refs/xita-backup/stash-") && l.ends_with(&mine)), "{refs}");
        // stash clear 는 남은 stash 를 모두 남긴다
        for v in ["x\n", "y\n"] {
            std::fs::write(d.join("a.txt"), v).unwrap();
            sh(&d, "git stash push -q");
        }
        let note = run(&plan("git stash clear", &d)).unwrap().expect("backed up");
        assert_eq!(note.lines().filter(|l| l.starts_with("- ")).count(), 2, "{note}");
        sh(&d, "git stash clear");
        assert_eq!(sh(&d, "git for-each-ref refs/xita-backup").lines().count(), 4);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn backup_fails_outside_a_repository() {
        let d = std::env::temp_dir().join(format!("xita-backup-none-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = Plan { command: "git reset --hard".into(), steps: vec![(d.clone(), Save::WorkTree)] };
        assert!(run(&p).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
