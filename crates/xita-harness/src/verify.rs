//! 지문 + 영수증 기반 완료 게이트 (Verification Gate).
//!
//! 설정된 검증 명령(`[verification]`)이 실제로 실행되었는지와 실행 전·후 Git 워크스페이스
//! SHA-256 지문을 영수증(`<session_dir>/verification.json`)으로 기록하고, 턴 종료(`Hook::on_stop`) 시
//! 변경된 워크스페이스에 신선한 통과 영수증이 없으면 완료를 차단해 검증 실행을 유도한다.
//!
//! 부작용 최소화 설계:
//! - **경로별 프로젝트 바인딩**: `[[verification.projects]]` 로 저장소마다 다른 검증 명령·게이트를 적용.
//! - **`ignore_paths` 필터**: 문서·계획 등 무시 경로만 바뀐 턴은 지문 변화로 보지 않아 불필요한 차단을 방지.
//! - **내용 지문**: `HEAD` 의 파일 목록에 커밋하지 않은 변경을 덧씌워 계산한다. 검증한 내용을 그대로 커밋해도 같다.
//! - **검증 명령만의 종료 코드**: 옵션을 붙이거나 다른 명령과 묶어도 `check_probe` 가 검증 명령 자신의 결과를 기록한다.
//!   테스트 범위를 줄이는 옵션·인자가 붙은 실행은 인정하지 않는다.
//!
//! ## Model Experience
//! - What the model sees: 미실행·실패·stale 상태로 턴을 끝내려 할 때만 각 체크의 상태와 정확한 실행 명령,
//!   앞 보고를 되풀이하지 말라는 말이 사용자 메시지로 돌아온다. 조건을 충족한 턴에는 아무것도 보이지 않는다.
//! - Token effect: 정상 검증된 턴은 0 토큰. 차단 시에만 짧은 교정 메시지 1건.
//! - KV Cache effect: 정상 턴에는 없음.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use xita_llm::{BoxFuture, ToolCall};
use xita_loop::{Hook, PreTool};
use xita_tools::ToolOutput;

use crate::check_probe;
use crate::config::{VerificationGate, VerificationSection};
use crate::sha256::{self, Sha256};
use crate::workbench::Workbench;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveVerification {
    pub gate: VerificationGate,
    pub checks: BTreeMap<String, String>,
    pub ignore_paths: Vec<String>,
    pub auto_detected: bool,
}

impl EffectiveVerification {
    pub fn is_active(&self) -> bool {
        match self.gate {
            VerificationGate::Off => false,
            VerificationGate::Changed => !self.checks.is_empty(),
            VerificationGate::Required => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Evidence {
    Captured { fingerprint: String },
    Unavailable { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptStatus {
    Started,
    Finished,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub name: String,
    pub command: String,
    pub cwd: String,
    pub status: ReceiptStatus,
    pub exit_code: Option<i32>,
    pub evidence: Evidence,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckState {
    Passed,
    Failed(String),
    Stale(String),
    NotRun,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckSummary {
    pub name: String,
    pub command: String,
    pub state: CheckState,
}

/*
 * 변경 전 정책: `[verification]` 에 프로젝트별·전역 `checks` 를 직접 적지 않으면 완료 게이트가 항상 빈 목록이었다.
 * 변경 후 정책: 명시된 `checks`(프로젝트별 우선 → 전역)가 비어 있고 `auto_detect = true`(기본)이면 Git 루트(없으면 cwd)의
 *   표준 프로젝트 마커(Rust·Swift·Gradle/Android·Maven·Node/Bun/pnpm/Yarn·Go·Python·Zig·Elixir·Ruby·Flutter/Dart·.NET)로
 *   표준 검증 명령을 자동 감지한다. 명시된 `checks` 가 있으면 자동 감지를 덮어쓴다.
 * 변경 이유: 프로젝트마다 `config.toml` 에 검증 명령을 일일이 적지 않아도 잘 알려진 생태계는 바로 동작하게 하기 위함.
 * 영향 범위: `[verification]` 해석(`resolve_effective`) 및 `/checks` 표시. `gate = "off"`(기본)에서는 게이트 차단이 일어나지 않는다.
 */
/// 현재 작업 폴더에 적용되는 `[verification]` 설정을 결정한다.
/// `[[verification.projects]]` 중 작업 폴더(또는 Git 루트)와 일치하는 가장 긴 경로가 우선하며,
/// 명시된 `checks` 가 없고 `auto_detect = true` 이면 잘 알려진 프로젝트 유형에서 자동 감지한다.
pub fn resolve_effective(sec: &VerificationSection, cwd: &Path) -> EffectiveVerification {
    let target = git_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let target_canon = canonical_or_self(&target);

    let mut best: Option<(usize, &crate::config::VerificationProject)> = None;
    for proj in &sec.projects {
        let expanded = expand_tilde(&proj.path);
        let proj_path = canonical_or_self(&expanded);
        if target_canon == proj_path || target_canon.starts_with(&proj_path) {
            let score = proj_path.as_os_str().len();
            if best.is_none_or(|(b, _)| score > b) {
                best = Some((score, proj));
            }
        }
    }
    let (gate, mut checks, ignore_paths) = if let Some((_, proj)) = best {
        (
            proj.gate.unwrap_or(sec.gate),
            proj.checks.clone(),
            proj.ignore_paths.clone().unwrap_or_else(|| sec.ignore_paths.clone()),
        )
    } else {
        (sec.gate, sec.checks.clone(), sec.ignore_paths.clone())
    };

    let mut auto_detected = false;
    if checks.is_empty() && sec.auto_detect {
        checks = detect_checks(&target);
        auto_detected = !checks.is_empty();
    }
    EffectiveVerification { gate, checks, ignore_paths, auto_detected }
}

/// 잘 알려진 프로젝트 유형의 루트 마커로 표준 검증 명령을 자동 감지한다.
/// 오탐 방지를 위해 우선순위가 가장 높은 주 생태계의 표준 테스트 명령 1개만 반환한다.
pub fn detect_checks(root: &Path) -> BTreeMap<String, String> {
    let mut checks = BTreeMap::new();
    if let Some(cmd) = detect_primary_test_command(root) {
        checks.insert("test".into(), cmd);
    }
    checks
}

fn detect_primary_test_command(root: &Path) -> Option<String> {
    // 1. Rust
    let cargo = root.join("Cargo.toml");
    if cargo.is_file() {
        let is_ws = fs::read_to_string(&cargo).is_ok_and(|s| s.contains("[workspace]"));
        return Some(if is_ws { "cargo test --workspace" } else { "cargo test" }.into());
    }
    // 2. Swift
    if root.join("Package.swift").is_file() {
        return Some("swift test".into());
    }
    // 3. Gradle / Android
    if root.join("gradlew").is_file() {
        let is_android = root.join("app/build.gradle.kts").is_file() || root.join("app/build.gradle").is_file();
        return Some(if is_android { "./gradlew testDebugUnitTest" } else { "./gradlew test" }.into());
    }
    // 4. Maven
    if root.join("mvnw").is_file() {
        return Some("./mvnw test".into());
    }
    if root.join("pom.xml").is_file() {
        return Some("mvn test".into());
    }
    // 5. Flutter / Dart
    let pubspec = root.join("pubspec.yaml");
    if pubspec.is_file() {
        let is_flutter = fs::read_to_string(&pubspec).is_ok_and(|s| s.contains("flutter:"));
        return Some(if is_flutter { "flutter test" } else { "dart test" }.into());
    }
    // 6. Go
    if root.join("go.mod").is_file() {
        return Some("go test ./...".into());
    }
    // 7. PHP (Laravel / Composer / Pest / PHPUnit — package.json 공존 프로젝트 우선)
    let composer = root.join("composer.json");
    if composer.is_file() {
        let raw = fs::read_to_string(&composer).ok();
        let parsed = raw.as_deref().and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
        if root.join("artisan").is_file() {
            return Some("php artisan test".into());
        }
        if let Some(v) = &parsed
            && v.get("scripts").and_then(|s| s.get("test")).is_some()
        {
            return Some("composer test".into());
        }
        if root.join("vendor/bin/pest").is_file() || raw.as_deref().is_some_and(|s| s.contains("pestphp/pest")) {
            return Some("./vendor/bin/pest".into());
        }
        if root.join("phpunit.xml").is_file() || root.join("phpunit.xml.dist").is_file() {
            return Some("./vendor/bin/phpunit".into());
        }
    }
    // 8. Node / TypeScript / Bun / pnpm / Yarn
    let pkg = root.join("package.json");
    if pkg.is_file()
        && let Ok(raw) = fs::read_to_string(&pkg)
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
        && let Some(script) = v.get("scripts").and_then(|s| s.get("test")).and_then(|s| s.as_str())
    {
        let trimmed = script.trim();
        if !trimmed.is_empty() && !trimmed.contains("no test specified") {
            if root.join("bun.lock").is_file() || root.join("bun.lockb").is_file() {
                return Some("bun run test".into());
            }
            if root.join("pnpm-lock.yaml").is_file() {
                return Some("pnpm test".into());
            }
            if root.join("yarn.lock").is_file() {
                return Some("yarn test".into());
            }
            return Some("npm test".into());
        }
    }
    // 8. Python (pytest)
    let pyproject = root.join("pyproject.toml");
    let has_pytest = root.join("pytest.ini").is_file()
        || (pyproject.is_file()
            && (fs::read_to_string(&pyproject).is_ok_and(|s| s.contains("[tool.pytest"))
                || root.join("tests").is_dir()));
    if has_pytest {
        if root.join("uv.lock").is_file() {
            return Some("uv run pytest".into());
        }
        if root.join("poetry.lock").is_file() {
            return Some("poetry run pytest".into());
        }
        return Some("pytest".into());
    }
    // 9. Zig
    if root.join("build.zig").is_file() {
        return Some("zig build test".into());
    }
    // 10. Elixir
    if root.join("mix.exs").is_file() {
        return Some("mix test".into());
    }
    // 11. Ruby
    if root.join("Gemfile").is_file() {
        if root.join("spec").is_dir() {
            return Some("bundle exec rspec".into());
        }
        if root.join("test").is_dir() {
            return Some("bundle exec rake test".into());
        }
    }
    // 12. .NET / C#
    if let Ok(entries) = fs::read_dir(root) {
        let is_dotnet = entries
            .filter_map(|e| e.ok())
            .any(|e| e.path().extension().and_then(|x| x.to_str()).is_some_and(|ext| ext == "sln" || ext == "csproj"));
        if is_dotnet {
            return Some("dotnet test".into());
        }
    }
    None
}

/// 고속 Git 워크스페이스 SHA-256 지문. 커밋도 변화로 본다 (보고함 검수가 처리 전후를 비교할 때 쓴다).
/// `HEAD` 커밋 해시 + `git status --porcelain=v1 -z` 로 잡힌 dirty/untracked 파일 중 `ignore_paths` 밖의
/// 파일만 경로순으로 스트리밍 해싱한다.
pub fn workspace_fingerprint(cwd: &Path, ignore_paths: &[String]) -> Evidence {
    let Some(root) = git_root(cwd) else {
        return Evidence::Unavailable { reason: "not a git workspace".into() };
    };
    let head = git_head(&root).unwrap_or_else(|| "UNBORN".into());
    let out = match Command::new("git")
        .args(["status", "--porcelain=v1", "-z", "--untracked-files=all"])
        .current_dir(&root)
        .output()
    {
        Ok(o) if o.status.success() => o.stdout,
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            return Evidence::Unavailable { reason: format!("git status failed: {err}") };
        }
        Err(e) => return Evidence::Unavailable { reason: format!("git status failed: {e}") },
    };

    let mut paths = parse_porcelain_z(&out);
    paths.retain(|p| !is_ignored_path(p, ignore_paths));
    paths.sort();
    paths.dedup();

    let mut hasher = Sha256::new();
    hasher.update(b"HEAD:");
    hasher.update(head.as_bytes());
    hasher.update(b"\0");

    for rel in paths {
        let full = root.join(&rel);
        match fs::symlink_metadata(&full) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                hasher.update(b"D:");
                hasher.update(rel.as_bytes());
                hasher.update(b"\0");
            }
            Err(e) => return Evidence::Unavailable { reason: format!("stat failed for {rel}: {e}") },
            Ok(meta) if meta.file_type().is_symlink() => match fs::read_link(&full) {
                Ok(target) => {
                    hasher.update(b"L:");
                    hasher.update(rel.as_bytes());
                    hasher.update(b"->");
                    hasher.update(target.to_string_lossy().as_bytes());
                    hasher.update(b"\0");
                }
                Err(e) => return Evidence::Unavailable { reason: format!("readlink failed for {rel}: {e}") },
            },
            Ok(meta) if meta.is_file() => match sha256::file_hex(&full) {
                Ok(file_hash) => {
                    let exec = exec_bits(&meta);
                    hasher.update(b"F:");
                    hasher.update(rel.as_bytes());
                    hasher.update(format!(":{exec:o}:{file_hash}\0").as_bytes());
                }
                Err(e) => return Evidence::Unavailable { reason: format!("read failed for {rel}: {e}") },
            },
            Ok(_) => {
                return Evidence::Unavailable { reason: format!("unsupported entry in workspace: {rel}") };
            }
        }
    }
    Evidence::Captured { fingerprint: hasher.finalize_hex() }
}

/// 작업 폴더의 내용: 무시 경로를 뺀 파일마다 `종류 blob`
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    fingerprint: String,
    files: BTreeMap<String, String>,
}

fn git_out(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("git").args(args).current_dir(root).output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(format!("git {} failed: {}", args[0], String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// 커밋 여부와 상관없이 내용만으로 정해지는 스냅숏. 같은 내용을 커밋하거나 스테이징해도 같다.
fn content_snapshot(cwd: &Path, ignore_paths: &[String]) -> Result<Snapshot, String> {
    let root = git_root(cwd).ok_or("not a git workspace")?;
    let mut files = BTreeMap::new();
    if git_head(&root).is_some() {
        let tree = git_out(&root, &["ls-tree", "-r", "-z", "HEAD"])?;
        for entry in String::from_utf8_lossy(&tree).split('\0') {
            // `<mode> <type> <blob>\t<path>`
            let Some((meta, path)) = entry.split_once('\t') else { continue };
            let mut m = meta.split(' ');
            let (mode, blob) = (m.next().unwrap_or_default(), m.nth(1).unwrap_or_default());
            files.insert(path.to_string(), format!("{mode} {blob}"));
        }
    }
    let status = git_out(&root, &["status", "--porcelain=v1", "-z", "--untracked-files=all"])?;
    let mut dirty = parse_porcelain_z(&status);
    dirty.retain(|p| !is_ignored_path(p, ignore_paths));
    dirty.sort();
    dirty.dedup();
    let mut regular = Vec::new();
    for rel in dirty {
        let full = root.join(&rel);
        match fs::symlink_metadata(&full) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                files.remove(&rel);
            }
            Err(e) => return Err(format!("stat failed for {rel}: {e}")),
            Ok(meta) if meta.file_type().is_symlink() => {
                let to = fs::read_link(&full).map_err(|e| format!("readlink failed for {rel}: {e}"))?;
                files.insert(rel, format!("120000 {}", link_blob(&root, &to)?));
            }
            Ok(meta) if meta.is_file() => {
                let mode = if exec_bits(&meta) & 0o100 != 0 { "100755" } else { "100644" };
                regular.push((rel, mode));
            }
            Ok(_) => return Err(format!("unsupported entry in workspace: {rel}")),
        }
    }
    for chunk in regular.chunks(200) {
        let mut args = vec!["hash-object", "--"];
        args.extend(chunk.iter().map(|(p, _)| p.as_str()));
        let out = git_out(&root, &args)?;
        let out = String::from_utf8_lossy(&out);
        let blobs: Vec<&str> = out.lines().collect();
        if blobs.len() != chunk.len() {
            return Err("git hash-object returned an unexpected number of results".into());
        }
        for ((rel, mode), blob) in chunk.iter().zip(blobs) {
            files.insert(rel.clone(), format!("{mode} {blob}"));
        }
    }
    files.retain(|p, _| !is_ignored_path(p, ignore_paths));
    let mut hasher = Sha256::new();
    hasher.update(b"content:");
    for (path, blob) in &files {
        hasher.update(format!("{blob}\t{path}\0").as_bytes());
    }
    Ok(Snapshot { fingerprint: hasher.finalize_hex(), files })
}

/// 심볼릭 링크가 커밋됐을 때의 blob id (내용 = 가리키는 경로)
fn link_blob(root: &Path, to: &Path) -> Result<String, String> {
    use std::io::Write;
    let mut child = Command::new("git")
        .args(["hash-object", "--stdin"])
        .current_dir(root)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(to.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn content_evidence(cwd: &Path, ignore_paths: &[String]) -> Evidence {
    match content_snapshot(cwd, ignore_paths) {
        Ok(s) => Evidence::Captured { fingerprint: s.fingerprint },
        Err(reason) => Evidence::Unavailable { reason },
    }
}

/// 검증이 본 내용. 같은 명령 안에서 고치고 테스트했으면, 고친 때가 테스트 시작 전일 때만 고친 뒤의 내용을 검증한 것으로 본다.
fn checked_content(
    cwd: &Path,
    before: &Result<Snapshot, String>,
    after: &Result<Snapshot, String>,
    started: Option<SystemTime>,
) -> Evidence {
    let (before, after) = match (before, after) {
        (Ok(b), Ok(a)) => (b, a),
        (Err(reason), _) | (_, Err(reason)) => return Evidence::Unavailable { reason: reason.clone() },
    };
    let root = git_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let settled = before
        .files
        .keys()
        .chain(after.files.keys())
        .filter(|p| before.files.get(*p) != after.files.get(*p))
        .all(|p| started.is_some_and(|t| changed_before(&root.join(p), t)));
    if settled {
        Evidence::Captured { fingerprint: after.fingerprint.clone() }
    } else {
        Evidence::Unavailable { reason: "workspace changed while the check ran".into() }
    }
}

/// 파일이 `at` 전에 마지막으로 바뀌었나. 지운 파일은 남아 있는 가장 가까운 폴더로 본다.
fn changed_before(path: &Path, at: SystemTime) -> bool {
    let mut p = path.to_path_buf();
    loop {
        if let Ok(meta) = fs::symlink_metadata(&p) {
            return changed_at(&meta).is_some_and(|t| t < at);
        }
        if !p.pop() {
            return false;
        }
    }
}

#[cfg(unix)]
fn changed_at(meta: &fs::Metadata) -> Option<SystemTime> {
    use std::os::unix::fs::MetadataExt;
    let secs = u64::try_from(meta.ctime()).ok()?;
    Some(UNIX_EPOCH + std::time::Duration::new(secs, u32::try_from(meta.ctime_nsec()).ok()?))
}

#[cfg(not(unix))]
fn changed_at(meta: &fs::Metadata) -> Option<SystemTime> {
    meta.modified().ok()
}

/// 작업 폴더이거나 그 저장소의 맨 위인가
fn same_place(dir: &Path, cwd: &Path) -> bool {
    let dir = canonical_or_self(dir);
    dir == canonical_or_self(cwd) || git_root(cwd).is_some_and(|r| dir == canonical_or_self(&r))
}

fn parse_porcelain_z(bytes: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut parts = bytes.split(|&b| b == 0);
    while let Some(entry) = parts.next() {
        if entry.len() < 4 {
            continue;
        }
        let status = &entry[..2];
        if let Ok(path) = std::str::from_utf8(&entry[3..]) {
            out.push(path.to_string());
        }
        // rename/copy (R / C) 은 바로 뒤에 원본 경로가 한 번 더 붙는다
        if (matches!(status[0], b'R' | b'C') || matches!(status[1], b'R' | b'C'))
            && let Some(orig) = parts.next()
            && let Ok(path) = std::str::from_utf8(orig)
        {
            out.push(path.to_string());
        }
    }
    out
}

/// 단순 glob 패턴(`*.md`, `docs/**`, `LICENSE`, `a/*/b.txt`)으로 무시 경로를 판정한다.
pub fn is_ignored_path(rel: &str, patterns: &[String]) -> bool {
    let norm = rel.replace('\\', "/");
    let file_name = norm.rsplit('/').next().unwrap_or(&norm);
    patterns.iter().any(|pat| {
        let pat = pat.trim().trim_start_matches("./");
        if pat.is_empty() {
            return false;
        }
        if let Some(prefix) = pat.strip_suffix("/**") {
            return norm == prefix || norm.starts_with(&format!("{prefix}/"));
        }
        if !pat.contains('/') {
            return glob_match(pat, file_name) || glob_match(pat, &norm);
        }
        glob_match(pat, &norm)
    })
}

fn glob_match(pat: &str, text: &str) -> bool {
    let (p, t) = (pat.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// 실행 명령이 등록된 check 명령과 일치하는지 판정한다.
/// 연속 공백을 정규화하고 `cd <현재 작업루트> && <check>` 접두어만 무해한 래퍼로 허용한다.
pub fn match_check<'a>(command: &str, cwd: &Path, checks: &'a BTreeMap<String, String>) -> Option<(&'a str, &'a str)> {
    let norm_cmd = normalize_ws(command);
    let stripped = strip_same_dir_cd(&norm_cmd, cwd).unwrap_or(norm_cmd.as_str());
    for (name, target) in checks {
        if stripped == normalize_ws(target) {
            return Some((name.as_str(), target.as_str()));
        }
    }
    None
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_same_dir_cd<'a>(norm_cmd: &'a str, cwd: &Path) -> Option<&'a str> {
    let rest = norm_cmd.strip_prefix("cd ")?;
    let (dir_part, after) = rest.split_once(" && ")?;
    let dir_clean = dir_part.trim().trim_matches('\'').trim_matches('"');
    if dir_clean.is_empty() {
        return None;
    }
    let candidate = canonical_or_self(&expand_tilde(dir_clean));
    let cwd_c = canonical_or_self(cwd);
    let root_c = git_root(cwd).map(|r| canonical_or_self(&r));
    if candidate == cwd_c || root_c.is_some_and(|r| candidate == r) { Some(after.trim()) } else { None }
}

pub fn receipts_file(session_dir: &Path) -> PathBuf {
    session_dir.join("verification.json")
}

pub fn load_receipts(session_dir: &Path) -> BTreeMap<String, Receipt> {
    fs::read_to_string(receipts_file(session_dir)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn save_receipts(session_dir: &Path, map: &BTreeMap<String, Receipt>) -> std::io::Result<()> {
    let path = receipts_file(session_dir);
    let tmp = session_dir.join("verification.json.tmp");
    let data = serde_json::to_string_pretty(map).map_err(std::io::Error::other)?;
    fs::write(&tmp, data)?;
    fs::rename(&tmp, &path)
}

/// 현재 영수증과 워크스페이스 지문을 대조해 체크별 최신 상태를 계산한다.
pub fn evaluate_checks(
    cwd: &Path,
    session_dir: &Path,
    eff: &EffectiveVerification,
    has_unsettled_bg: bool,
) -> Vec<CheckSummary> {
    let receipts = load_receipts(session_dir);
    let cwd_norm = canonical_or_self(cwd).to_string_lossy().into_owned();

    let needs_fp = !has_unsettled_bg
        && eff.checks.iter().any(|(name, cmd)| {
            receipts.get(name).is_some_and(|r| {
                r.status == ReceiptStatus::Finished
                    && r.exit_code == Some(0)
                    && normalize_ws(&r.command) == normalize_ws(cmd)
                    && r.cwd == cwd_norm
                    && matches!(r.evidence, Evidence::Captured { .. })
            })
        });
    let current_fp = if needs_fp { Some(content_evidence(cwd, &eff.ignore_paths)) } else { None };

    eff.checks
        .iter()
        .map(|(name, cmd)| {
            let state = match receipts.get(name) {
                None => CheckState::NotRun,
                Some(r) if normalize_ws(&r.command) != normalize_ws(cmd) || r.cwd != cwd_norm => CheckState::NotRun,
                Some(r) if r.status == ReceiptStatus::Started => {
                    CheckState::Failed("started but no completion recorded".into())
                }
                Some(Receipt { exit_code: None, .. }) => CheckState::Failed("did not finish".into()),
                Some(r) if r.exit_code != Some(0) => {
                    CheckState::Failed(format!("exit code {}", r.exit_code.unwrap_or(-1)))
                }
                Some(_) if has_unsettled_bg => CheckState::Stale("background work is unsettled".into()),
                Some(r) => match (&r.evidence, current_fp.as_ref()) {
                    (Evidence::Unavailable { reason }, _) => CheckState::Stale(reason.clone()),
                    (Evidence::Captured { fingerprint }, Some(Evidence::Captured { fingerprint: cur }))
                        if fingerprint == cur =>
                    {
                        CheckState::Passed
                    }
                    (Evidence::Captured { .. }, Some(Evidence::Unavailable { reason })) => {
                        CheckState::Stale(reason.clone())
                    }
                    _ => CheckState::Stale("workspace changed after check ran".into()),
                },
            };
            CheckSummary { name: name.clone(), command: cmd.clone(), state }
        })
        .collect()
}

struct PendingCheck {
    names: Vec<String>,
    /// 검증 명령 자신의 종료 코드를 남기는 기록 (없으면 도구 결과의 종료 코드를 쓴다)
    probe: Option<PathBuf>,
    before: Result<Snapshot, String>,
    started_at_ms: u64,
}

#[derive(Default)]
pub struct GateState {
    start_evidence: Option<Evidence>,
    blocked_in_turn: u32,
    pending: HashMap<String, PendingCheck>,
    /// 모델이 보낸 명령 → 검증 명령의 종료 코드를 기록하게 감싼 명령
    instrumented: HashMap<String, String>,
}

/// `shell` 도구가 실제로 실행할 명령. 검증 명령이 없으면 None (보낸 그대로 실행)
pub fn take_instrumented(state: &Mutex<GateState>, command: &str) -> Option<String> {
    state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).instrumented.remove(command)
}

/// 턴 진입 시 공유 게이트 상태에 시작 지문을 기록하고 턴 차단 카운터를 초기화한다.
pub fn begin_turn_state(state: &Mutex<GateState>, sec: &VerificationSection, cwd: &Path) {
    let eff = resolve_effective(sec, cwd);
    if !eff.is_active() {
        return;
    }
    let start =
        if eff.gate == VerificationGate::Changed { Some(content_evidence(cwd, &eff.ignore_paths)) } else { None };
    let mut g = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    g.start_evidence = start;
    g.blocked_in_turn = 0;
    g.pending.clear();
    g.instrumented.clear();
}

/// 턴 완료 시 영수증·워크스페이스 지문을 검사하는 하네스 훅.
pub struct VerificationHook {
    cwd: PathBuf,
    session_dir: PathBuf,
    eff: EffectiveVerification,
    bench: Arc<Workbench>,
    state: Arc<Mutex<GateState>>,
}

impl VerificationHook {
    pub fn new(cwd: PathBuf, session_dir: PathBuf, eff: EffectiveVerification, bench: Arc<Workbench>) -> Self {
        let state = bench.verify_state.clone();
        Self { cwd, session_dir, eff, bench, state }
    }

    /// 새 턴 진입 시 시작 지문을 기록하고 턴 차단 카운터를 초기화한다.
    pub fn begin_turn(&self) {
        if !self.eff.is_active() {
            return;
        }
        let start = if self.eff.gate == VerificationGate::Changed {
            Some(content_evidence(&self.cwd, &self.eff.ignore_paths))
        } else {
            None
        };
        let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        g.start_evidence = start;
        g.blocked_in_turn = 0;
        g.pending.clear();
        g.instrumented.clear();
    }

    fn has_unsettled_bg(&self) -> bool {
        let bg_jobs = self.bench.jobs.list().iter().any(|(_, _, status, _)| status == "running");
        let bg_tasks = self.bench.tasks.any_running();
        bg_jobs || bg_tasks
    }
}

/*
 * 변경 전 정책: 수정 턴에서 실제 검증 명령 실행 여부를 하네스가 추적하지 않아 검증 없이 턴을 끝낼 수 있었다.
 * 변경 후 정책: `[verification]` 에 등록된 명령을 `shell`(포그라운드)로 실행하면 실행 전·후 Git 워크스페이스
 *   지문과 종료 코드를 `<session_dir>/verification.json` 영수증으로 남기고, 턴 종료(`on_stop`) 시
 *   변경이 발생한 경우(`changed`: 1회) 또는 항상(`required`: 통과까지) 미실행·실패·stale 체크를 차단한다.
 * 변경 이유: 실제 실행 로그와 워크스페이스 지문 기반 완료 게이트로 미검증 완료 보고를 방지하기 위함.
 * 영향 범위: `[verification] gate != "off"` 로 설정된 프로젝트의 메인 에이전트 턴. `off`(기본)에서는 무동작.
 *
 * 변경 전 정책(2026-12-29 이전): 등록된 명령과 글자까지 같은 실행만 인정했고, 검증 뒤 커밋만 해도 stale 로 봤다. 막은 뒤에는
 *   앞 보고를 어떻게 할지 말하지 않았다.
 * 변경 후 정책: 옵션을 붙이거나 파이프·`&&`·`;` 로 묶은 전체 테스트도 인정하되, 도구 결과가 아니라 검증 명령 자신의 종료 코드로
 *   판정한다(`check_probe`). 지문은 커밋 여부와 무관한 내용 기준이다. 막을 때 이미 전달된 보고를 되풀이하지 말라고 알린다.
 * 변경 이유: 테스트를 돌렸는데도 not_run 으로 막혀 모델이 다시 불리고, 같은 보고가 두 번 나갔다.
 * 영향 범위: gate 가 켜진 턴의 `shell` 실행과 종료 판정. 일부만 돌린 테스트·백그라운드 실행·다른 폴더의 실행은 전처럼 인정하지 않는다.
 */
impl Hook for VerificationHook {
    fn pre_tool<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, PreTool> {
        Box::pin(async move {
            if !self.eff.is_active() || call.name != "shell" {
                return PreTool::Allow;
            }
            let Ok(args) = serde_json::from_str::<serde_json::Value>(&call.arguments) else {
                return PreTool::Allow;
            };
            if args.get("background").and_then(|v| v.as_bool()) == Some(true) {
                return PreTool::Allow;
            }
            let Some(cmd) = args.get("command").and_then(|v| v.as_str()) else {
                return PreTool::Allow;
            };
            let root = git_root(&self.cwd).unwrap_or_else(|| self.cwd.clone());
            let found = check_probe::find(cmd, &check_probe::accepted(&root, &self.eff.checks));
            let mut names: Vec<String> = found.iter().map(|f| f.name.clone()).collect();
            names.sort();
            names.dedup();
            let probe = (!found.is_empty()).then(|| check_probe::new_base(&self.session_dir));
            // 여러 명령을 이어 적은 체크는 감쌀 수 없어 명령 전체가 같을 때만 인정한다
            if names.is_empty() {
                match match_check(cmd, &self.cwd, &self.eff.checks) {
                    Some((name, _)) => names.push(name.to_string()),
                    None => return PreTool::Allow,
                }
            }
            let before = content_snapshot(&self.cwd, &self.eff.ignore_paths);
            let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(base) = &probe {
                g.instrumented.insert(cmd.to_string(), check_probe::instrument(cmd, &found, base));
            }
            g.pending.insert(call.id.clone(), PendingCheck { names, probe, before, started_at_ms: now_ms() });
            PreTool::Allow
        })
    }

    fn post_tool<'a>(&'a self, call: &'a ToolCall, output: ToolOutput) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let pending = {
                let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                g.pending.remove(&call.id)
            };
            let Some(pending) = pending else {
                return output;
            };
            let after = content_snapshot(&self.cwd, &self.eff.ignore_paths);
            let mut receipts = load_receipts(&self.session_dir);
            for name in pending.names {
                let (exit_code, started) = match &pending.probe {
                    Some(base) => match check_probe::take(base, &name) {
                        // 다른 폴더에서 돌린 테스트는 이 저장소의 검증이 아니다
                        Some(ran) if ran.pwd.as_ref().is_none_or(|p| same_place(p, &self.cwd)) => {
                            (ran.exit_code, Some(ran.started))
                        }
                        _ => continue,
                    },
                    None => (Some(extract_exit_code(&output)), None),
                };
                let Some(command) = self.eff.checks.get(&name) else { continue };
                let receipt = Receipt {
                    name: name.clone(),
                    command: command.clone(),
                    cwd: canonical_or_self(&self.cwd).to_string_lossy().into_owned(),
                    status: ReceiptStatus::Finished,
                    exit_code,
                    evidence: checked_content(&self.cwd, &pending.before, &after, started),
                    started_at_ms: pending.started_at_ms,
                    finished_at_ms: Some(now_ms().max(pending.started_at_ms)),
                };
                receipts.insert(name, receipt);
            }
            let _ = save_receipts(&self.session_dir, &receipts);
            output
        })
    }

    fn on_stop<'a>(&'a self, _active: bool, _last_text: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            if !self.eff.is_active() {
                return None;
            }
            if self.eff.gate == VerificationGate::Required && self.eff.checks.is_empty() {
                return Some(
                    "Verification gate is required, but no checks are configured under [verification].".into(),
                );
            }
            let (start_ev, blocked) = {
                let g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                (g.start_evidence.clone(), g.blocked_in_turn)
            };
            if self.eff.gate == VerificationGate::Changed {
                if blocked >= 1 {
                    return None;
                }
                let Some(Evidence::Captured { fingerprint: start_fp }) = start_ev else {
                    return None;
                };
                let Evidence::Captured { fingerprint: cur_fp } = content_evidence(&self.cwd, &self.eff.ignore_paths)
                else {
                    return None;
                };
                if start_fp == cur_fp {
                    return None;
                }
            }

            let summaries = evaluate_checks(&self.cwd, &self.session_dir, &self.eff, self.has_unsettled_bg());
            let failing: Vec<&CheckSummary> = summaries.iter().filter(|s| s.state != CheckState::Passed).collect();
            if failing.is_empty() {
                return None;
            }
            {
                let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                g.blocked_in_turn += 1;
            }
            Some(format_gate_message(self.eff.gate, &failing))
        })
    }
}

/// 턴 종료를 막을 때 붙이는 말: 앞 보고는 이미 사용자 화면에 있다
const NO_REPEAT: &str = "Your previous message was already delivered to the user. Do not repeat it. When you are done, add only what \
     is new or different (for example the check result or a correction) in one or two short sentences.";

fn format_gate_message(gate: VerificationGate, failing: &[&CheckSummary]) -> String {
    let mut lines = vec![match gate {
        VerificationGate::Required => {
            "Verification gate (required): every configured check must have a fresh passed receipt before finishing:"
                .to_string()
        }
        _ => "Verification gate: workspace files changed, but these checks are not freshly passed:".to_string(),
    }];
    for c in failing {
        let status = match &c.state {
            CheckState::Passed => "passed".to_string(),
            CheckState::NotRun => "not_run".to_string(),
            CheckState::Failed(r) => format!("failed ({r})"),
            CheckState::Stale(r) => format!("stale ({r})"),
        };
        lines.push(format!("- {}: {} — run `{}`", c.name, status, c.command));
    }
    if gate == VerificationGate::Changed {
        lines.push("Run the checks covering your change, or explain briefly why a check could not be run.".into());
    } else {
        lines.push("Run each listed command exactly as configured until all checks pass.".into());
    }
    lines.push(NO_REPEAT.into());
    lines.join("\n")
}

fn extract_exit_code(output: &ToolOutput) -> i32 {
    if !output.is_error {
        if let Some(first) = output.content.lines().next()
            && let Some(rest) = first.strip_prefix("exit code ")
            && let Ok(code) = rest.trim().parse::<i32>()
        {
            return code;
        }
        return 0;
    }
    for line in output.content.lines().take(3) {
        if let Some(rest) = line.strip_prefix("exit code ")
            && let Ok(code) = rest.trim().parse::<i32>()
        {
            return code;
        }
    }
    1
}

fn git_root(cwd: &Path) -> Option<PathBuf> {
    let out = Command::new("git").args(["rev-parse", "--show-toplevel"]).current_dir(cwd).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(PathBuf::from(s)) }
}

fn git_head(root: &Path) -> Option<String> {
    let out = Command::new("git").args(["rev-parse", "HEAD"]).current_dir(root).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn canonical_or_self(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

#[cfg(unix)]
fn exec_bits(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111
}

#[cfg(not(unix))]
fn exec_bits(_meta: &fs::Metadata) -> u32 {
    0
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_git_repo(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xita-verify-{tag}-{}-{}", std::process::id(), now_ms()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let st = Command::new("git").args(args).current_dir(&dir).status().unwrap();
            assert!(st.success(), "git {:?} failed", args);
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "tester"]);
        fs::write(dir.join("src.rs"), "fn main() {}\n").unwrap();
        fs::write(dir.join("README.md"), "# doc\n").unwrap();
        // 검증 명령 대역: fail 파일이 있으면 실패한다
        fs::write(dir.join("check.sh"), "echo checked; [ ! -e fail ] || exit 3\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "init"]);
        dir
    }

    #[test]
    fn fingerprint_ignores_docs_and_detects_code_changes() {
        let repo = init_git_repo("fp");
        let ignore = vec!["*.md".into(), "docs/**".into()];
        let fp1 = workspace_fingerprint(&repo, &ignore);
        assert!(matches!(fp1, Evidence::Captured { .. }));

        // 무시 경로(.md)만 변경하면 지문이 같아야 한다
        fs::write(repo.join("README.md"), "# updated\n").unwrap();
        let fp2 = workspace_fingerprint(&repo, &ignore);
        assert_eq!(fp1, fp2, "ignore_paths 파일 변경은 지문을 바꾸지 않는다");

        // 코드 파일 변경 시 지문이 달라져야 한다
        fs::write(repo.join("src.rs"), "fn main() { println!(\"hi\"); }\n").unwrap();
        let fp3 = workspace_fingerprint(&repo, &ignore);
        assert_ne!(fp1, fp3, "코드 변경은 지문을 바꿔야 한다");
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn match_check_normalizes_whitespace_and_same_dir_cd_only() {
        let repo = init_git_repo("match");
        let mut checks = BTreeMap::new();
        checks.insert("test".into(), "cargo test --workspace".into());

        assert!(match_check("cargo   test  --workspace", &repo, &checks).is_some());
        let cd_cmd = format!("cd {} && cargo test --workspace", repo.display());
        assert!(match_check(&cd_cmd, &repo, &checks).is_some());
        assert!(match_check("cargo test --workspace && echo ok", &repo, &checks).is_none());
        assert!(match_check("cargo test -p xita-harness", &repo, &checks).is_none());
        let _ = fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn changed_gate_blocks_once_then_passes_after_check_and_marks_stale_on_reedit() {
        let repo = init_git_repo("gate");
        let sess_dir = repo.join(".sess-tmp");
        fs::create_dir_all(&sess_dir).unwrap();
        let bench = Arc::new(Workbench::new(&sess_dir));

        let eff = eff_with("sh check.sh");
        let hook = VerificationHook::new(repo.clone(), sess_dir.clone(), eff.clone(), bench.clone());

        // 1. 변경 없는 턴 → 통과
        hook.begin_turn();
        assert!(hook.on_stop(false, "done").await.is_none());

        // 2. 코드 수정 후 검증 미실행 → 1회 차단
        fs::write(repo.join("src.rs"), "fn main() { let _ = 1; }\n").unwrap();
        let block = hook.on_stop(false, "done").await;
        assert!(block.is_some(), "미검증 수정 턴은 차단돼야 한다");
        // 같은 턴 2번째 종료 시도 → changed 모드는 1회만 차단
        assert!(hook.on_stop(true, "explained").await.is_none());

        // 3. 새 턴에서 검증 실행 → 통과
        hook.begin_turn();
        fs::write(repo.join("src.rs"), "fn main() { let _ = 2; }\n").unwrap();
        run_shell(&hook, &bench, &repo, "sh check.sh").await;
        assert!(hook.on_stop(false, "done").await.is_none(), "신선한 통과 영수증이 있으면 통과");

        // 4. 통과 후 파일 재수정 → 영수증이 stale 로 전환되어 다시 차단
        hook.begin_turn();
        fs::write(repo.join("src.rs"), "fn main() { let _ = 3; }\n").unwrap();
        let stale_block = hook.on_stop(false, "done").await.expect("재수정 후 stale 차단");
        assert!(stale_block.contains("stale"));
        assert!(stale_block.contains("Do not repeat it"), "앞 보고를 되풀이하지 않게 한다");

        let _ = fs::remove_dir_all(&repo);
    }

    fn eff_with(check: &str) -> EffectiveVerification {
        EffectiveVerification {
            gate: VerificationGate::Changed,
            checks: BTreeMap::from([("test".to_string(), check.to_string())]),
            ignore_paths: vec!["*.md".into(), ".sess-tmp/**".into()],
            auto_detected: false,
        }
    }

    /// 루프처럼 훅 → 진짜 shell 도구 → 훅 순서로 돌린다
    async fn run_shell(hook: &VerificationHook, bench: &Arc<Workbench>, repo: &Path, command: &str) -> String {
        use xita_tools::Tool;
        let shell = crate::fs_tools::Shell {
            roots: crate::fs_tools::Roots::new(repo.to_path_buf(), &[]),
            bench: bench.clone(),
            session_id: None,
        };
        let args = serde_json::json!({ "command": command });
        let call = ToolCall { id: "c1".into(), name: "shell".into(), arguments: args.to_string() };
        assert!(matches!(hook.pre_tool(&call).await, PreTool::Allow));
        let output = shell.execute(args).await;
        hook.post_tool(&call, output).await.content
    }

    /// (고친 뒤 실행한 명령, 막는 사유. None = 통과)
    #[tokio::test]
    async fn gate_judges_the_check_itself_not_the_whole_command() {
        for (command, want) in [
            ("sh check.sh -q 2>&1 | tail -1", None),
            ("sh check.sh > .sess-tmp/out.log; tail -1 .sess-tmp/out.log", None),
            ("sh check.sh && git add -A && git commit -qm done", None),
            ("echo '// 3' >> src.rs; sh check.sh", None),
            ("rm extra.rs && sh check.sh", None),
            ("sh check.sh; echo '// 3' >> src.rs", Some("stale")),
            ("echo broken > fail; sh check.sh | tail -1", Some("failed (exit code 3)")),
            ("echo broken > fail; sh check.sh || true", Some("failed (exit code 3)")),
            ("sh check.sh --filter one", Some("not_run")),
            ("echo sh check.sh", Some("not_run")),
            ("false && sh check.sh", Some("not_run")),
            ("mkdir -p sub && cp check.sh sub && cd sub && sh check.sh", Some("not_run")),
        ] {
            let repo = init_git_repo("judge");
            let sess_dir = repo.join(".sess-tmp");
            fs::create_dir_all(&sess_dir).unwrap();
            fs::write(repo.join(".git/info/exclude"), ".sess-tmp/\n").unwrap();
            fs::write(repo.join("extra.rs"), "").unwrap();
            let bench = Arc::new(Workbench::new(&sess_dir));
            let hook = VerificationHook::new(repo.clone(), sess_dir.clone(), eff_with("sh check.sh"), bench.clone());
            hook.begin_turn();
            fs::write(repo.join("src.rs"), "fn main() { let _ = 2; }\n").unwrap();
            let output = run_shell(&hook, &bench, &repo, command).await;
            assert!(!output.contains("__xita_rc"), "감싼 흔적이 결과에 보이지 않는다: {output}");
            let got = hook.on_stop(false, "done").await;
            match want {
                None => assert_eq!(got, None, "{command}"),
                Some(w) => assert!(got.as_deref().is_some_and(|g| g.contains(w)), "{command}: {got:?}"),
            }
            let left = fs::read_dir(&sess_dir).unwrap().flatten();
            let left: Vec<_> = left.filter(|e| e.file_name().to_string_lossy().starts_with("check-")).collect();
            assert!(left.is_empty(), "{command}: 기록 파일이 남았다");
            let _ = fs::remove_dir_all(&repo);
        }
    }

    #[test]
    fn content_snapshot_is_the_same_before_and_after_commit() {
        let repo = init_git_repo("content");
        let git =
            |args: &[&str]| assert!(Command::new("git").args(args).current_dir(&repo).status().unwrap().success());
        let ignore = vec!["*.md".to_string()];
        let shot = || content_snapshot(&repo, &ignore).unwrap().fingerprint;
        let start = shot();
        fs::write(repo.join("src.rs"), "fn main() { let _ = 1; }\n").unwrap();
        fs::write(repo.join("새 파일.rs"), "x\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("src.rs", repo.join("link.rs")).unwrap();
        fs::remove_file(repo.join("check.sh")).unwrap();
        let edited = shot();
        assert_ne!(start, edited);
        git(&["add", "-A"]);
        assert_eq!(edited, shot(), "스테이징해도 같다");
        git(&["commit", "-qm", "same content"]);
        assert_eq!(edited, shot(), "커밋해도 같다");
        fs::write(repo.join("README.md"), "# changed\n").unwrap();
        assert_eq!(edited, shot(), "무시 경로는 보지 않는다");
        fs::write(repo.join("src.rs"), "fn main() {}\n").unwrap();
        assert_ne!(edited, shot());
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn auto_detects_well_known_ecosystems_and_respects_explicit_override() {
        let make_dir = |name: &str| {
            let d = std::env::temp_dir().join(format!("xita-detect-{name}-{}-{}", std::process::id(), now_ms()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            d
        };

        let rust_ws = make_dir("rust-ws");
        fs::write(rust_ws.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        assert_eq!(detect_checks(&rust_ws).get("test").map(String::as_str), Some("cargo test --workspace"));
        let _ = fs::remove_dir_all(&rust_ws);

        let rust_single = make_dir("rust-single");
        fs::write(rust_single.join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
        assert_eq!(detect_checks(&rust_single).get("test").map(String::as_str), Some("cargo test"));
        let _ = fs::remove_dir_all(&rust_single);

        let swift = make_dir("swift");
        fs::write(swift.join("Package.swift"), "// swift-tools-version: 5.9").unwrap();
        assert_eq!(detect_checks(&swift).get("test").map(String::as_str), Some("swift test"));
        let _ = fs::remove_dir_all(&swift);

        let android = make_dir("android");
        fs::write(android.join("gradlew"), "#!/bin/sh").unwrap();
        fs::create_dir_all(android.join("app")).unwrap();
        fs::write(android.join("app/build.gradle.kts"), "plugins {}").unwrap();
        assert_eq!(detect_checks(&android).get("test").map(String::as_str), Some("./gradlew testDebugUnitTest"));
        let _ = fs::remove_dir_all(&android);

        let node = make_dir("node");
        fs::write(node.join("package.json"), r#"{"scripts":{"test":"vitest run"}}"#).unwrap();
        fs::write(node.join("pnpm-lock.yaml"), "").unwrap();
        assert_eq!(detect_checks(&node).get("test").map(String::as_str), Some("pnpm test"));
        let _ = fs::remove_dir_all(&node);

        let node_empty = make_dir("node-empty");
        fs::write(
            node_empty.join("package.json"),
            r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#,
        )
        .unwrap();
        assert!(detect_checks(&node_empty).is_empty(), "npm 기본 placeholder 는 감지하지 않는다");
        let _ = fs::remove_dir_all(&node_empty);

        let go_dir = make_dir("go");
        fs::write(go_dir.join("go.mod"), "module example.com/a\n").unwrap();
        assert_eq!(detect_checks(&go_dir).get("test").map(String::as_str), Some("go test ./..."));
        let _ = fs::remove_dir_all(&go_dir);

        let py_dir = make_dir("py");
        fs::write(py_dir.join("pyproject.toml"), "[tool.pytest.ini_options]\n").unwrap();
        fs::write(py_dir.join("uv.lock"), "").unwrap();
        assert_eq!(detect_checks(&py_dir).get("test").map(String::as_str), Some("uv run pytest"));
        let _ = fs::remove_dir_all(&py_dir);

        let flutter_dir = make_dir("flutter");
        fs::write(flutter_dir.join("pubspec.yaml"), "name: app\nflutter:\n  uses-material-design: true\n").unwrap();
        assert_eq!(detect_checks(&flutter_dir).get("test").map(String::as_str), Some("flutter test"));
        let _ = fs::remove_dir_all(&flutter_dir);

        // PHP: Laravel(package.json 공존) / Composer script / PHPUnit
        let laravel_dir = make_dir("laravel");
        fs::write(laravel_dir.join("composer.json"), r#"{"require":{"laravel/framework":"^11.0"}}"#).unwrap();
        fs::write(laravel_dir.join("artisan"), "#!/usr/bin/env php").unwrap();
        fs::write(laravel_dir.join("package.json"), r#"{"scripts":{"test":"vitest"}}"#).unwrap();
        assert_eq!(detect_checks(&laravel_dir).get("test").map(String::as_str), Some("php artisan test"));
        let _ = fs::remove_dir_all(&laravel_dir);

        let composer_dir = make_dir("composer");
        fs::write(composer_dir.join("composer.json"), r#"{"scripts":{"test":"phpunit"}}"#).unwrap();
        assert_eq!(detect_checks(&composer_dir).get("test").map(String::as_str), Some("composer test"));
        let _ = fs::remove_dir_all(&composer_dir);

        let phpunit_dir = make_dir("phpunit");
        fs::write(phpunit_dir.join("composer.json"), "{}").unwrap();
        fs::write(phpunit_dir.join("phpunit.xml"), "<phpunit/>").unwrap();
        assert_eq!(detect_checks(&phpunit_dir).get("test").map(String::as_str), Some("./vendor/bin/phpunit"));
        let _ = fs::remove_dir_all(&phpunit_dir);

        let repo = make_dir("override");
        fs::write(repo.join("Cargo.toml"), "[workspace]\n").unwrap();
        let sec_auto = VerificationSection { gate: VerificationGate::Changed, auto_detect: true, ..Default::default() };
        let eff_auto = resolve_effective(&sec_auto, &repo);
        assert!(eff_auto.auto_detected);
        assert_eq!(eff_auto.checks.get("test").map(String::as_str), Some("cargo test --workspace"));

        let sec_off = VerificationSection { gate: VerificationGate::Changed, auto_detect: false, ..Default::default() };
        let eff_off = resolve_effective(&sec_off, &repo);
        assert!(!eff_off.auto_detected && eff_off.checks.is_empty());

        let mut explicit = BTreeMap::new();
        explicit.insert("lint".into(), "cargo clippy".into());
        let sec_exp = VerificationSection {
            gate: VerificationGate::Changed,
            auto_detect: true,
            checks: explicit,
            ..Default::default()
        };
        let eff_exp = resolve_effective(&sec_exp, &repo);
        assert!(!eff_exp.auto_detected);
        assert_eq!(eff_exp.checks.get("lint").map(String::as_str), Some("cargo clippy"));
        let _ = fs::remove_dir_all(&repo);
    }
}
