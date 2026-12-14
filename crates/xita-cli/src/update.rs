//! GitHub Release 로 받는 업데이트 (`xita update`).
//!
//! 릴리스는 로컬에서 `scripts/release.sh` 로 베타 `v<버전>-beta.<N>`(prerelease), `--stable` 로 안정 `v<버전>` 을
//! 올린다 (macOS arm64 는 `XITA_SIGN_IDENTITY` 인증서로 서명, 리눅스 arm64·amd64 는 musl 정적 빌드). CI 러너는 쓰지 않는다.
//! 공개 저장소이므로 GitHub Releases API 와 `curl` 로 직접 내려받는다 (`GH_TOKEN`/`GITHUB_TOKEN` 이 있으면 선택적으로 사용).
//! 받은 바이너리는 sha256 을 확인하고, macOS 면 격리 속성만 지운 뒤 릴리스에 담긴 서명(Developer ID·공증)을 그대로 유지해
//! 지금 실행 파일 자리에 바꿔 넣고, xitad LaunchAgent 가 떠 있으면 다시 띄운다. 기기에서 다시 서명하지 않는다 — 신원이 바뀌면
//! macOS 권한(Full Disk Access 등)이 초기화된다 (2026-12-04).
//! Xita.app 안에 든 xita(`Contents/Helpers`)는 앱째로 바꾼다 (앱 안 파일만 바꾸면 앱 서명이 깨진다).

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use xita_harness::tr;

pub const REPO: &str = "xita-app/core";

/// 이 OS·CPU 용 릴리스 파일 (`scripts/release.sh`·`scripts/install.sh` 와 같은 이름). 없으면 None
fn asset_for(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("xita-macos-arm64.tar.gz"),
        ("linux", "aarch64") => Some("xita-linux-arm64.tar.gz"),
        ("linux", "x86_64") => Some("xita-linux-amd64.tar.gz"),
        _ => None,
    }
}
/// xita 데스크탑 (Xita.app) 릴리스
pub const DESKTOP_REPO: &str = "xita-app/desktop";
const DESKTOP_ASSET: &str = "Xita-macos-arm64.zip";
const LABEL: &str = "app.xita.xitad";
/// 새 버전 확인 주기
const CHECK_TTL_SECS: u64 = 6 * 60 * 60;

/// `0.1.0` (안정) 또는 `0.1.0-beta.12` (베타, 12 = CI 빌드 번호). 같은 버전이면 안정이 베타보다 새것이다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    core: (u64, u64, u64),
    beta: Option<u64>,
}

impl Version {
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.strip_prefix('v').unwrap_or(s);
        let (core, beta) = match s.split_once("-beta.") {
            Some((c, b)) => (c, Some(b.parse().ok()?)),
            None => (s, None),
        };
        let mut it = core.split('.').map(|n| n.parse::<u64>());
        let v = (it.next()?.ok()?, it.next()?.ok()?, it.next()?.ok()?);
        it.next().is_none().then_some(Self { core: v, beta })
    }

    pub fn is_beta(self) -> bool {
        self.beta.is_some()
    }
}

impl Ord for Version {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        self.core.cmp(&o.core).then(match (self.beta, o.beta) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
            (Some(a), Some(b)) => a.cmp(&b),
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (a, b, c) = self.core;
        match self.beta {
            Some(n) => write!(f, "{a}.{b}.{c}-beta.{n}"),
            None => write!(f, "{a}.{b}.{c}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Stable,
    Beta,
}

/// 릴리스 빌드(`scripts/release.sh`)가 넣는 버전. 소스에서 직접 빌드하면 없다.
pub fn installed() -> Option<Version> {
    option_env!("XITA_RELEASE").and_then(Version::parse)
}

/// 따로 고르지 않으면 지금 깔린 것의 채널을 따른다 (소스 빌드는 테스트용이라 베타)
pub fn default_channel() -> Channel {
    match installed() {
        Some(v) if !v.is_beta() => Channel::Stable,
        _ => Channel::Beta,
    }
}

/* 업데이트 채널 설정 (새)
 * 변경 전 정책: 채널은 `xita update --beta/--stable` 로 그때만 고르고, 안 고르면 깔린 버전을 따랐다. 그래서 안정판(v0.1.0)을
 *   한 번 깔면 그 뒤로는 베타(0.2.0-beta.N)를 받지 않았다 — 다른 맥에서 변경마다 받아 테스트하는 흐름이 끊긴다.
 * 변경 후 정책: settings.toml `update_channel`(`beta`·`stable`)에 채널을 저장해 두고 `xita update`·새 버전 알림이 그 채널을 쓴다.
 *   `--beta/--stable` 로 고르면 저장된다. xita 데스크탑·xita 웹 설정의 '베타 업데이트 받기' 스위치도 같은 값을 바꾼다.
 *   저장된 값이 없으면 예전처럼 깔린 버전을 따른다.
 * 변경 이유: 소유자 요청 (2026-11-03) — 베타 채널을 켜 둬야 베타도 업데이트되게.
 * 영향 범위: `xita update`·`xita update --check`·TUI 새 버전 알림이 고르는 채널. 바이너리 교체 방식은 그대로. */
pub fn channel(home: &Path) -> Channel {
    match xita_harness::settings::load(home).update_channel.as_deref() {
        Some("beta") => Channel::Beta,
        Some("stable") => Channel::Stable,
        _ => default_channel(),
    }
}

/// 채널을 저장한다 (다음 `xita update` 부터 이 채널)
pub fn save_channel(home: &Path, channel: Channel) -> Result<(), String> {
    let v = match channel {
        Channel::Beta => "beta",
        Channel::Stable => "stable",
    };
    xita_harness::settings::update(home, |s| s.update_channel = Some(v.to_string())).map(|_| ())
}

pub fn version_text() -> String {
    match installed() {
        Some(v) => v.to_string(),
        None => format!("{} (local build)", env!("CARGO_PKG_VERSION")),
    }
}

/* 공개 저장소 릴리스 조회 (변경, 2026-12-14)
 * 변경 전 정책: `gh` CLI(`gh release list`/`gh release view`/`gh release download`)를 호출해 `gh` 설치·로그인을 필수로 요구했다.
 * 변경 후 정책: GitHub Releases REST API 와 `curl` 로 직접 조회·다운로드한다 (`GH_TOKEN`/`GITHUB_TOKEN` 이 있으면 rate limit 완화를 위해 선택적으로 사용).
 * 변경 이유: `xita-app/core`·`xita-app/desktop` 공개 전환으로 `gh` 없이도 `xita update` 가 동작해야 한다.
 * 영향 범위: `xita update`·`xita update --check`·앱 내 업데이트 확인. 릴리스 태그/파일 형식과 sha256 검증은 그대로라 기존 설치본 업데이트와 완전히 호환된다. */
fn curl_bin() -> &'static str {
    if Path::new("/usr/bin/curl").is_file() { "/usr/bin/curl" } else { "curl" }
}

fn github_token() -> Option<String> {
    std::env::var("GH_TOKEN").or_else(|_| std::env::var("GITHUB_TOKEN")).ok().filter(|t| !t.trim().is_empty())
}

fn curl_headers(cmd: &mut Command) {
    cmd.args(["-H", "Accept: application/vnd.github+json", "-H", "User-Agent: xita-cli"]);
    if let Some(tok) = github_token() {
        cmd.args(["-H", &format!("Authorization: Bearer {}", tok.trim())]);
    }
}

fn github_get(url: &str) -> Result<String, String> {
    let mut cmd = Command::new(curl_bin());
    cmd.args(["-fsSL", "-m", "15"]);
    curl_headers(&mut cmd);
    cmd.arg(url);
    match cmd.output() {
        Ok(out) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).trim().to_string()),
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(if err.is_empty() { format!("curl exited with {}", out.status) } else { err })
        }
        Err(e) => Err(tr!("curl 을 실행할 수 없다 ({e})", "cannot run curl ({e})")),
    }
}

/// 채널의 가장 새 릴리스. 베타 채널은 안정 릴리스도 포함해 가장 새것, 안정 채널은 안정 릴리스만.
/// 형식이 다른 태그(예전 `build-<N>`)는 무시한다.
pub fn latest(repo: &str, channel: Channel) -> Result<Version, String> {
    let url = format!("https://api.github.com/repos/{repo}/releases?per_page=100");
    let text = github_get(&url)?;
    let list: Vec<serde_json::Value> = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    pick(&list, channel).ok_or_else(|| tr!("받을 릴리스가 없다 ({:?})", "no release found ({:?})", channel))
}

/* 확인 결과 JSON (새)
 * 변경 전 정책: 확인 결과를 사람이 읽는 한 줄로만 내었다 — xita 데스크탑이 기계로 읽기 어려워 앱에서 버전 확인을 못 했다.
 * 변경 후 정책: 앱·cli 각각의 설치 버전과 최신 버전, 받을 게 있는지(updatable)를 JSON 으로 낸다.
 *   gh 가 실패해도 ok:true 에 error 필드로 이유를 담아 앱이 안내하게 한다.
 * 변경 이유: 설정 화면에서 업데이트 확인·실행을 하게 (소유자 2026-11-10).
 * 영향 범위: `xita update --check --json` 만. 사람용 한 줄 출력은 그대로. */
/// `xita update --check --json` 결과 — 앱(xita 데스크탑)이 버전 확인에 쓴다
pub fn check_json(home: &Path, channel: Channel) -> String {
    let _ = home;
    let cli_latest = latest(REPO, channel);
    let app = bundled_app().or_else(desktop_app).and_then(|a| desktop_version(&a));
    let app_latest = latest(DESKTOP_REPO, channel);
    let part = |installed: Option<Version>, latest: &Result<Version, String>| match latest {
        Ok(l) => serde_json::json!({
            "installed": installed.map(|v| v.to_string()),
            "latest": l.to_string(),
            "updatable": installed.map(|m| l > &m),
        }),
        Err(e) => serde_json::json!({ "error": e }),
    };
    let error = [&cli_latest, &app_latest].iter().find_map(|r| r.as_ref().err()).map(|e| e.to_string());
    let cli = match &cli_latest {
        Ok(l) => serde_json::json!({
            "installed": version_text(),
            "latest": l.to_string(),
            "updatable": installed().map(|m| l > &m),
        }),
        Err(e) => serde_json::json!({ "installed": version_text(), "error": e }),
    };
    serde_json::json!({
        "ok": true,
        "channel": channel,
        "app": part(app, &app_latest),
        "cli": cli,
        "error": error,
    })
    .to_string()
}

fn pick(list: &[serde_json::Value], channel: Channel) -> Option<Version> {
    list.iter()
        .filter(|r| !r["draft"].as_bool().or_else(|| r["isDraft"].as_bool()).unwrap_or(false))
        .filter_map(|r| Version::parse(r["tag_name"].as_str().or_else(|| r["tagName"].as_str())?))
        .filter(|v| channel == Channel::Beta || !v.is_beta())
        .max()
}

#[derive(Serialize, Deserialize)]
struct Checked {
    checked_at: u64,
    channel: Channel,
    latest: String,
}

/// 저장소마다 따로 (앱 안 xita 와 따로 깐 xita 가 한 맥에 같이 있을 수 있다)
fn check_path(home: &Path) -> PathBuf {
    let name = if bundled_app().is_some() { "update-desktop.json" } else { "update.json" };
    home.join("cache").join(name)
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn read_checked(home: &Path) -> Option<Checked> {
    serde_json::from_str(&std::fs::read_to_string(check_path(home)).ok()?).ok()
}

fn write_checked(home: &Path, channel: Channel, latest: Version) {
    let _ = std::fs::create_dir_all(home.join("cache"));
    let c = Checked { checked_at: now(), channel, latest: latest.to_string() };
    let _ = std::fs::write(check_path(home), serde_json::to_string(&c).unwrap_or_default());
}

/// 지금 xita 가 든 Xita.app (`Xita.app/Contents/Helpers/xita`, 링크를 따라간다). 따로 깐 xita 면 None.
pub fn bundled_app() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let helpers = exe.parent()?;
    let contents = helpers.parent()?;
    let app = contents.parent()?;
    (helpers.ends_with("Contents/Helpers") && app.extension().is_some_and(|e| e == "app")).then(|| app.to_path_buf())
}

/// 업데이트를 견주는 (저장소, 깔린 버전): 앱에 든 xita 는 앱 릴리스로, 따로 깐 xita 는 core 릴리스로
fn tracked() -> Option<(&'static str, Version)> {
    match bundled_app() {
        Some(app) => Some((DESKTOP_REPO, desktop_version(&app)?)),
        None => Some((REPO, installed()?)),
    }
}

/// 마지막 확인 결과로 본 새 버전 (네트워크 없이). 릴리스 빌드에서만 알린다.
pub fn pending(home: &Path) -> Option<Version> {
    let (_, mine) = tracked()?;
    let c = read_checked(home).filter(|c| c.channel == channel(home))?;
    Version::parse(&c.latest).filter(|v| *v > mine)
}

/// 확인한 지 오래됐으면 뒤에서 최신 버전을 확인해 둔다 (다음 실행 때 [`pending`] 이 알린다). 실패는 조용히 넘긴다.
pub fn check_in_background(home: PathBuf) {
    let Some((repo, _)) = tracked() else { return };
    let channel = channel(&home);
    let fresh = read_checked(&home)
        .is_some_and(|c| c.channel == channel && now().saturating_sub(c.checked_at) < CHECK_TTL_SECS);
    if fresh {
        return;
    }
    tokio::task::spawn_blocking(move || {
        if let Ok(v) = latest(repo, channel) {
            write_checked(&home, channel, v);
        }
    });
}

fn run(cmd: &str, args: &[&str], dir: Option<&Path>) -> Result<(), String> {
    let mut c = Command::new(cmd);
    c.args(args);
    if let Some(d) = dir {
        c.current_dir(d);
    }
    let out = c.output().map_err(|e| format!("{cmd}: {e}"))?;
    if out.status.success() { Ok(()) } else { Err(format!("{cmd}: {}", String::from_utf8_lossy(&out.stderr).trim())) }
}

/*
 * 변경 전 정책: `xita update` 는 받기·확인·설치가 끝날 때까지 아무것도 찍지 않다가 결과 줄만 한 번에 냈다.
 * 변경 후 정책: 단계(`[1/5] 받는 중` …)를 stderr 에 찍고, 받는 동안은 릴리스 파일 크기 대비 받은 양을 막대·%·MB 로
 *   보여 준다. 터미널이면 한 줄을 고쳐 쓰고, 아니면(파이프·로그) 단계 줄만 남긴다. 결과 줄(stdout)은 그대로.
 * 변경 이유: 앱 zip 처럼 큰 파일은 오래 걸려 멈춘 것처럼 보였다 (사용자 요청).
 * 영향 범위: `xita update` 의 CLI·Xita.app 갱신 흐름의 stderr 출력. 받는 방법(gh)·검증·설치 순서는 같다.
 */
struct Progress {
    name: String,
    total: usize,
    step: usize,
    tty: bool,
}

impl Progress {
    fn new(name: &str, total: usize) -> Self {
        use std::io::IsTerminal;
        Self { name: name.to_string(), total, step: 0, tty: std::io::stderr().is_terminal() }
    }

    fn step(&mut self, label: &str) {
        self.step += 1;
        eprintln!("[{}/{}] {} · {label}", self.step, self.total, self.name);
    }

    fn bar(&self, done: u64, size: u64) {
        if !self.tty {
            return;
        }
        let mb = |b: u64| b as f64 / 1_048_576.0;
        let line = if size > 0 {
            let ratio = (done as f64 / size as f64).min(1.0);
            let filled = (ratio * 24.0).round() as usize;
            format!(
                "  {}{} {:>3}% {:.1}/{:.1} MB",
                "█".repeat(filled),
                "░".repeat(24 - filled),
                (ratio * 100.0).round(),
                mb(done),
                mb(size)
            )
        } else {
            format!("  {:.1} MB", mb(done))
        };
        eprint!("\r{line}\x1b[K");
    }

    fn end_bar(&self) {
        if self.tty {
            eprintln!();
        }
    }
}

/// 릴리스에서 이름이 `prefix` 로 시작하는 파일들의 크기 합 (모르면 0)
fn asset_size(repo: &str, tag: &str, prefix: &str) -> u64 {
    let url = format!("https://api.github.com/repos/{repo}/releases/tags/{tag}");
    let Ok(text) = github_get(&url) else { return 0 };
    let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    v["assets"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|x| x["name"].as_str().is_some_and(|n| n.starts_with(prefix)))
                .filter_map(|x| x["size"].as_u64())
                .sum()
        })
        .unwrap_or(0)
}

fn dir_size(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|it| it.filter_map(|e| e.ok()?.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).sum())
        .unwrap_or(0)
}

/// 공개 GitHub Release 에서 `prefix` 와 `prefix.sha256` 을 `curl` 로 받으며 진행률을 보여 준다
fn download(repo: &str, tag: &str, prefix: &str, dir: &Path, p: &Progress) -> Result<(), String> {
    let size = asset_size(repo, tag, prefix);
    let base = format!("https://github.com/{repo}/releases/download/{tag}");
    for name in [prefix.to_string(), format!("{prefix}.sha256")] {
        let dest = dir.join(&name);
        let dest_str = dest.to_str().ok_or("non-utf8 path")?;
        let url = format!("{base}/{name}");
        let mut cmd = Command::new(curl_bin());
        cmd.args(["-fSL", "-o", dest_str]);
        curl_headers(&mut cmd);
        cmd.arg(&url).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| tr!("curl 을 실행할 수 없다 ({e})", "cannot run curl ({e})"))?;
        let status = loop {
            if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
                break st;
            }
            p.bar(dir_size(dir), size);
            std::thread::sleep(std::time::Duration::from_millis(150));
        };
        if !status.success() {
            p.end_bar();
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                use std::io::Read;
                let _ = e.read_to_string(&mut err);
            }
            return Err(if err.trim().is_empty() {
                format!("download failed ({name}): {status}")
            } else {
                err.trim().to_string()
            });
        }
    }
    p.bar(dir_size(dir), size);
    p.end_bar();
    Ok(())
}

/*
 * 변경 전 정책: 업데이트는 소스를 받아 `scripts/install-macos.sh` 로 직접 빌드·설치해야 했다.
 * 변경 후 정책: `xita update` 가 GitHub Release 에서 채널(안정·베타)의 가장 새 버전을 받아 (sha256 확인) 지금 실행 파일
 *   폴더의 xita·xitad 를 바꾸고, 서명 인증서가 있으면 다시 서명하고, xitad LaunchAgent 가 떠 있으면 다시 띄운다.
 *   채널은 따로 고르지 않으면 깔린 버전을 따른다 (소스 빌드는 베타). 깔린 것이 같거나 더 새것이면 아무것도 하지 않는다
 *   (`--force` 면 다시 설치, 안정으로 낮출 때도 쓴다).
 * 변경 이유: main 에 올린 변경(베타)과 확정한 버전(안정)을 빌드 도구 없이 받아 쓰게 (비공개 저장소라 gh 로그인을 쓴다).
 * 영향 범위: 실행 중인 xita 와 같은 폴더의 xita·xitad 바이너리, xitad LaunchAgent 재시작. 설정·세션·키는 건드리지 않는다.
 */
pub fn update(home: &Path, channel: Option<Channel>, force: bool) -> Result<Vec<String>, String> {
    let channel = channel.unwrap_or_else(|| self::channel(home));
    if let Some(app) = bundled_app() {
        return update_desktop(home, &app, channel, force);
    }
    let mut lines = update_cli(home, channel, force)?;
    let app = desktop_app();
    match app.as_deref().map_or(Ok(vec![]), |app| update_desktop(home, app, channel, force)) {
        Ok(more) => lines.extend(more),
        Err(e) => lines.push(format!("! Xita.app: {e}")),
    }
    Ok(lines)
}

/* OS·CPU 별 업데이트 (변경, 2026-11-15)
 * 변경 전 정책: 받는 파일은 xita-macos-arm64.tar.gz 하나였고, sha256 은 `shasum`, 받은 뒤 `xattr`·`codesign` 을 늘 불렀다.
 * 변경 후 정책: 이 OS·CPU 의 파일(macOS arm64, 리눅스 arm64·amd64)을 받는다. 맞는 파일이 없으면 받기 전에 알린다.
 *   sha256 은 macOS `shasum`, 그 밖 `sha256sum`. 격리 속성 지우기·다시 서명·"서명 인증서 없음" 안내는 macOS 만.
 * 변경 이유: 리눅스 빌드도 같은 릴리스로 내고 `xita update` 로 받게 (소유자 2026-11-15).
 * 영향 범위: `xita update` 의 xita cli 갱신. macOS 흐름은 그대로다.
 */
fn update_cli(home: &Path, channel: Channel, force: bool) -> Result<Vec<String>, String> {
    let asset = asset_for(std::env::consts::OS, std::env::consts::ARCH).ok_or_else(|| {
        tr!(
            "이 OS·CPU({}·{}) 용 릴리스가 없다 (macOS Apple Silicon, 리눅스 arm64·amd64)",
            "no release for this OS/CPU ({}·{}) (macOS Apple Silicon, Linux arm64·amd64)",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })?;
    let target = latest(REPO, channel)?;
    if !force && installed().is_some_and(|mine| mine >= target) {
        let mut lines = vec![tr!(
            "이미 최신이다: {} ({:?} 최신 {target})",
            "already up to date: {} ({:?} latest {target})",
            version_text(),
            channel
        )];
        lines.extend(ensure_daemon_current(home));
        return Ok(lines);
    }
    let tag = format!("v{target}");
    let bin = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(|e| e.to_string())?
        .parent()
        .ok_or("no install dir")?
        .to_path_buf();
    let work = home.join("cache").join(format!("update-{tag}"));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let mut lines = vec![tr!("설치 위치: {}", "install dir: {}", bin.display())];
    let mut p = Progress::new(&format!("xita {tag}"), 5);
    p.step(&tr!("받는 중", "downloading"));
    download(REPO, &tag, asset, &work, &p)?;
    p.step(&tr!("sha256 확인", "verifying sha256"));
    let sum = format!("{asset}.sha256");
    if cfg!(target_os = "macos") {
        run("shasum", &["-a", "256", "-c", &sum], Some(&work))?;
    } else {
        run("sha256sum", &["-c", &sum], Some(&work))?;
    }
    p.step(&tr!("푸는 중", "extracting"));
    run("tar", &["-xzf", asset], Some(&work))?;
    p.step(&tr!("서명 확인·설치", "verifying and installing"));
    for name in ["xita", "xitad"] {
        let new = work.join(name);
        if cfg!(target_os = "macos") {
            let _ = run("xattr", &["-d", "com.apple.quarantine", new.to_str().unwrap_or_default()], None);
            // 받은 서명(릴리스 Developer ID·공증)을 유지한다 — 기기에서 다시 서명하면 신원이 바뀌어 macOS 권한이 초기화된다 (2026-12-04)
            let _ = run("codesign", &["--verify", "--strict", new.to_str().unwrap_or_default()], None);
        }
        // 같은 폴더에 둔 뒤 rename 해야 실행 중인 파일도 한 번에 바뀐다
        let staged = bin.join(format!(".{name}.new"));
        std::fs::copy(&new, &staged).map_err(|e| format!("{}: {e}", staged.display()))?;
        std::fs::rename(&staged, bin.join(name)).map_err(|e| format!("{name}: {e}"))?;
    }
    let _ = std::fs::remove_dir_all(&work);
    p.step(&tr!("xitad 다시 띄우기", "restarting xitad"));
    if let Some(l) = restart_daemon(home, |_| true) {
        lines.push(l);
    }
    write_checked(home, channel, target);
    lines.push(tr!("✓ {tag} 설치 완료", "✓ installed {tag}"));
    Ok(lines)
}

/// 데몬의 `/v1/status` (같은 맥, 토큰). 데몬이 없거나 답하지 않으면 None
fn daemon_get(home: &Path, path: &str) -> Option<serde_json::Value> {
    let token = std::fs::read_to_string(home.join("daemon.token")).ok()?;
    let base = std::env::var("XITA_DAEMON").unwrap_or_else(|_| "http://127.0.0.1:4317".into());
    let out = Command::new("curl")
        .args(["-sf", "-m", "2", "-H", &format!("Authorization: Bearer {}", token.trim()), &format!("{base}{path}")])
        .output()
        .ok()?;
    out.status.success().then(|| serde_json::from_slice(&out.stdout).ok()).flatten()
}

/*
 * 변경 전 정책: 업데이트하면 xitad 를 바로 다시 띄웠다. 데몬 안에서 돌던 턴은 끊기고, 그 턴을 보던 CLI 에는
 *   "error decoding response body" 만 남았다.
 * 변경 후 정책: 데몬에 턴이 도는 세션이 있으면 다시 띄우지 않고 알린다. 나중에 `xita update` 를 다시 하면
 *   (이미 최신이어도) 데몬이 설치된 버전과 다르고 쉬고 있을 때 다시 띄운다.
 * 변경 이유: 다른 탭에서 쓰던 대화가 업데이트 때문에 중간에 끊겼다 (다른 프로젝트 세션의 턴이 끊긴 사례).
 * 영향 범위: `xita update` 의 xitad 재시작. 턴 수를 모르는 옛 데몬은 전처럼 바로 다시 띄운다.
 *
 * 변경 전 정책 (2): 도는 턴이 하나라도 있으면(busy_turns) 미뤘다.
 * 변경 후 정책 (2): 재시작에 같이 끊기는 턴(fragile_turns — 데몬 안에서 도는 턴)이 있을 때만 미룬다. 워커 턴은 데몬 밖에서
 *   살아 새 데몬이 다시 붙고 화면도 다시 붙는다. fragile_turns 를 모르는 옛 데몬이면 busy_turns 를 본다.
 * 변경 이유 (2): 앱 번들을 바꾼 뒤 데몬을 다시 띄우지 않으면 옛 번들로 도는 데몬이 macOS 전체 디스크 접근을 잃는다
 *   (사용자 2026-12-04, beta.82 설치 뒤 full_disk_access=false — 다시 띄우자 바로 true).
 * 영향 범위 (2): `xita update` 의 xitad 재시작 판단.
 */
fn daemon_busy(home: &Path) -> usize {
    daemon_get(home, "/v1/status").map_or(0, |v| restart_blockers(&v))
}

/// 데몬을 다시 띄우면 같이 끊기는 턴 수 (`/v1/status`)
fn restart_blockers(status: &serde_json::Value) -> usize {
    status["fragile_turns"].as_u64().or_else(|| status["busy_turns"].as_u64()).unwrap_or(0) as usize
}

/// 이미 최신이어도: 데몬이 설치된 버전이 아니고 쉬고 있으면 다시 띄운다 (바쁠 때 미룬 재시작)
fn ensure_daemon_current(home: &Path) -> Option<String> {
    let health = daemon_get(home, "/health")?;
    let running = health["release"].as_str().and_then(Version::parse)?;
    let mine = installed()?;
    if running == mine {
        return None;
    }
    restart_daemon(home, |_| true)
}

/*
 * 앱이 등록한 데몬도 다시 띄운다 (변경, 2026-11-26)
 * 변경 전 정책: `launchctl print` 의 `program = ` 줄만으로 LaunchAgent 가 띄우는 실행 파일을 알았다.
 * 변경 후 정책: 그 줄이 없으면(앱이 번들 plist 의 BundleProgram 으로 등록한 서비스) `path = ` 의 plist 가 든 앱을 실행 파일 자리로 쓰고,
 *   그것도 없으면 빈 경로로 본다 — 누구든 다시 띄우는 쪽(`|_| true`)은 멈추지 않는다.
 * 변경 이유: Xita.app 이 SMAppService 로 데몬을 등록하면 번들 상대경로(BundleProgram) 를 쓴다 (소유자 2026-11-26).
 * 영향 범위: `xita update` 뒤 xitad 재시작 판단. 같은 Label(app.xita.xitad) 으로 조회한다 — 앱이 등록한 뒤 `launchctl print gui/$UID/app.xita.xitad` 에
 *   `path = …/Contents/Library/LaunchAgents/…` 줄이 실제로 나오는지는 소유자가 확인한다 (이 세션에서는 등록하지 않았다).
 */
/*
 * SMAppService 등록의 실제 출력 읽기 (변경, 2026-12-05)
 * 변경 전 정책: `program = ` 줄과 `path = …/Contents/Library/LaunchAgents/…` 줄만 읽었다. SMAppService 로 등록한 실제 서비스는
 *   `path = (submitted by smd.N)` · `program identifier = Contents/Helpers/xitad (mode: 2)` 로만 나와 늘 None 이었고,
 *   앱 업데이트(`p.starts_with(app)`)는 데몬 재시작을 말없이 건너뛰었다 — 옛 번들 데몬이 남아 전체 디스크 접근이 꺼졌다.
 * 변경 후 정책: `program identifier` 의 번들 상대 경로를 `bundle`(설치된 Xita.app)에 붙여 실행 파일 경로로 쓴다.
 * 변경 이유: xita update 뒤 데몬이 한 번도 재시작되지 않음 (사용자 2026-12-05 설치 때 실측).
 * 영향 범위: `xita update` 의 데몬 재시작 판단. 옛 등록(program 줄)·번들 plist path 는 그대로.
 */
/// `launchctl print <service>` 출력에서 실행 파일 경로 (없으면 None). `bundle` 은 번들 상대 경로를 풀 앱 폴더
fn service_program(text: &str, bundle: Option<&Path>) -> Option<String> {
    let field = |key: &str| text.lines().find_map(|l| l.trim().strip_prefix(key).map(str::trim));
    if let Some(p) = field("program = ") {
        return Some(p.to_string());
    }
    if let Some(rel) = field("program identifier = ").map(|p| p.split(" (").next().unwrap_or(p))
        && rel.starts_with("Contents/")
        && let Some(app) = bundle
    {
        return Some(app.join(rel).display().to_string());
    }
    // 번들 plist 로 등록한 서비스: /…/Xita.app/Contents/Library/LaunchAgents/<label>.plist → 그 앱
    field("path = ")
        .filter(|p| p.contains("/Contents/Library/LaunchAgents/"))
        .map(|p| p.split("/Contents/").next().unwrap_or(p).to_string())
}

/// xitad LaunchAgent 가 있고 그 실행 파일이 `restart(경로)` 면 다시 띄운다. 턴이 도는 중이면 미룬다
fn restart_daemon(home: &Path, restart: impl Fn(&Path) -> bool) -> Option<String> {
    let uid = Command::new("id").arg("-u").output().ok()?;
    let target = format!("gui/{}/{LABEL}", String::from_utf8_lossy(&uid.stdout).trim());
    let out = Command::new("launchctl").args(["print", &target]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let program = service_program(&text, desktop_app().as_deref()).unwrap_or_default();
    if !restart(Path::new(&program)) {
        return None;
    }
    let busy = daemon_busy(home);
    if busy > 0 {
        return Some(tr!(
            "! xitad 안에서 도는 대화 {busy}개가 있어 다시 띄우지 않았다. 그동안 전체 디스크 접근 권한이 꺼져 보일 수 있다. 끝난 뒤 `xita update` 를 한 번 더 하면 새 데몬으로 바꾼다",
            "! xitad has {busy} in-daemon turn(s) running; not restarted. Full Disk Access may look off until then. Run `xita update` again when they finish"
        ));
    }
    Some(match run("launchctl", &["kickstart", "-k", &target], None) {
        Ok(()) => tr!("xitad 다시 띄움", "xitad restarted"),
        Err(e) => format!("! {e}"),
    })
}

/// 설치된 Xita.app (cask·직접 설치 모두 /Applications 또는 ~/Applications)
pub fn desktop_app() -> Option<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    [PathBuf::from("/Applications/Xita.app"), PathBuf::from(home).join("Applications/Xita.app")]
        .into_iter()
        .find(|p| p.join("Contents/Info.plist").is_file())
}

/// 앱 Info.plist 의 `XitaRelease` (CI 빌드만 있다)
pub fn desktop_version(app: &Path) -> Option<Version> {
    let plist = app.join("Contents/Info.plist");
    let out = Command::new("plutil").args(["-extract", "XitaRelease", "raw", plist.to_str()?]).output().ok()?;
    Version::parse(String::from_utf8_lossy(&out.stdout).trim())
}

/*
 * 변경 전 정책 (2): 앱만 바꾸고 데몬은 그대로 뒀다. 앱 안에 든 xita 로 실행해도 따로 깐 xita 처럼 바이너리를 바꿨다.
 * 변경 후 정책 (2): 앱 안 xita 로 실행하면 그 앱만 바꾼다 (xita·xitad 가 앱에 들어 있다). 바꾼 뒤 xitad LaunchAgent 가
 *   그 앱 안의 xitad 를 띄우고 있으면 다시 띄운다.
 * 변경 이유 (2): Xita.app 이 xita·xitad 를 품고 데몬을 등록한다 (앱 하나 설치로 CLI·데몬까지). 앱 안 파일만 바꾸면 서명이 깨진다.
 * 영향 범위 (2): 그 Xita.app 과 xitad LaunchAgent 재시작.
 *
 * 변경 전 정책: `xita update` 는 xita·xitad 만 바꿨다.
 * 변경 후 정책: Xita.app 이 설치돼 있으면 같은 채널의 xita-app/desktop 최신 릴리스도 받아 (sha256 확인) 앱을 바꾼다.
 *   서명 인증서가 있으면 다시 서명한다. 앱이 없으면 아무것도 하지 않는다 (설치는 brew cask 가 한다).
 * 변경 이유: xita 데스크탑도 CLI·데몬과 같이 테스트하며 한 명령으로 갱신하게.
 * 영향 범위: /Applications(또는 ~/Applications)/Xita.app. 실행 중이면 다시 열어야 새 버전이 뜬다.
 */
fn update_desktop(home: &Path, app: &Path, channel: Channel, force: bool) -> Result<Vec<String>, String> {
    let target = latest(DESKTOP_REPO, channel)?;
    let mine = desktop_version(app);
    if !force && mine.is_some_and(|m| m >= target) {
        return Ok(vec![tr!("Xita.app 이미 최신: {target}", "Xita.app already up to date: {target}")]);
    }
    let tag = format!("v{target}");
    let work = home.join("cache").join(format!("update-desktop-{tag}"));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let mut p = Progress::new(&format!("Xita.app {tag}"), 6);
    p.step(&tr!("받는 중", "downloading"));
    download(DESKTOP_REPO, &tag, DESKTOP_ASSET, &work, &p)?;
    p.step(&tr!("sha256 확인", "verifying sha256"));
    run("shasum", &["-a", "256", "-c", &format!("{DESKTOP_ASSET}.sha256")], Some(&work))?;
    p.step(&tr!("푸는 중", "extracting"));
    run("ditto", &["-x", "-k", DESKTOP_ASSET, "."], Some(&work))?;
    p.step(&tr!("서명 확인", "verifying signature"));
    let new = work.join("Xita.app");
    let new_s = new.to_str().ok_or("non-utf8 path")?;
    let _ = run("xattr", &["-dr", "com.apple.quarantine", new_s], None);
    /* 받은 서명 유지 (변경, 2026-12-04)
     * 변경 전 정책: 받은 앱을 이 기기의 인증서(기본 "Xita Local")로 다시 서명했다. 릴리스가 Developer ID 로 서명·공증된 경우
     *   재서명이 신원(cert leaf)을 바꿔 macOS 가 다른 앱으로 보고 Full Disk Access 허용을 초기화했다.
     * 변경 후 정책: 다시 서명하지 않고 릴리스에 담긴 서명(Developer ID·공증 스테이플)을 그대로 유지한다. 격리 속성만 지운다.
     *   서명이 유효한지 확인만 한다. 같은 신원이 유지되므로 업데이트마다 권한을 다시 묻지 않는다.
     * 변경 이유: xita update 만 해도 FDA 가 자꾸 초기화됨 (소유자 2026-12-04). 재서명이 신원을 바꾸는 것이 원인.
     * 영향 범위: xita update 의 Xita.app 설치만. 서명이 없는 옛 빌드는 그대로 설치(격리 속성 제거). */
    let _ = run("codesign", &["--verify", "--strict", new_s], None);
    p.step(&tr!("앱 바꾸는 중", "replacing the app"));
    // 바꾸는 도중 실패하면 원래 앱을 되돌린다
    let old = app.with_extension("app.old");
    let _ = std::fs::remove_dir_all(&old);
    std::fs::rename(app, &old).map_err(|e| format!("{}: {e}", app.display()))?;
    if let Err(e) = run("ditto", &[new_s, app.to_str().unwrap_or_default()], None) {
        let _ = std::fs::remove_dir_all(app);
        let _ = std::fs::rename(&old, app);
        return Err(e);
    }
    let _ = std::fs::remove_dir_all(&old);
    let _ = std::fs::remove_dir_all(&work);
    let mut lines = vec![tr!("✓ Xita.app {tag} 설치 완료", "✓ installed Xita.app {tag}")];
    p.step(&tr!("xitad 다시 띄우기", "restarting xitad"));
    if let Some(l) = restart_daemon(home, |p| p.starts_with(app)) {
        lines.push(l);
    }
    if bundled_app().is_some() {
        write_checked(home, channel, target);
    }
    if let Some(l) = relaunch_desktop(app) {
        lines.push(l);
    }
    Ok(lines)
}

/*
 * 변경 전 정책: 앱을 바꾼 뒤 Xita 가 떠 있으면 "다시 열면 새 버전이 뜬다"고만 알렸다.
 * 변경 후 정책: 떠 있던 Xita 를 정상 종료(quit)하고 새 앱을 다시 연다. 5초 안에 안 꺼지면 손대지 않고 안내만 한다.
 * 변경 이유: 업데이트 뒤에도 옛 화면이 그대로 떠 있어 새 버전이 안 깔린 것처럼 보였다.
 * 영향 범위: `xita update` 로 Xita.app 을 바꿨고 그 앱이 실행 중일 때만. 떠 있지 않았으면 열지 않는다.
 */
fn relaunch_desktop(app: &Path) -> Option<String> {
    run("pgrep", &["-x", "Xita"], None).ok()?;
    let _ = run("osascript", &["-e", "tell application id \"app.xita.desktop\" to quit"], None);
    for _ in 0..50 {
        if run("pgrep", &["-x", "Xita"], None).is_err() {
            return Some(match run("open", &[app.to_str().unwrap_or_default()], None) {
                Ok(()) => tr!("Xita.app 새 버전으로 다시 띄움", "relaunched Xita.app"),
                Err(e) => format!("! {e}"),
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Some(tr!(
        "Xita 가 종료되지 않았다. 직접 종료하고 다시 열면 새 버전이 뜬다",
        "Xita did not quit; quit and reopen it to use the new version"
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn restart_waits_only_for_turns_that_would_drop() {
        use super::restart_blockers;
        assert_eq!(
            restart_blockers(&json!({"busy_turns": 2, "fragile_turns": 0})),
            0,
            "워커 턴만 돌면 바로 다시 띄운다"
        );
        assert_eq!(restart_blockers(&json!({"busy_turns": 2, "fragile_turns": 1})), 1, "데몬 안 턴이 있으면 미룬다");
        assert_eq!(restart_blockers(&json!({"busy_turns": 3})), 3, "fragile_turns 를 모르는 옛 데몬은 busy_turns 로");
        assert_eq!(restart_blockers(&json!({})), 0);
    }

    /// 실제 릴리스를 받아 진행 막대를 본다 (네트워크·gh 로그인 필요): cargo test -p xita-cli -- --ignored --nocapture
    #[test]
    #[ignore]
    fn downloads_a_release_with_progress() {
        let dir = std::env::temp_dir().join(format!("xita-update-dl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tag = format!("v{}", super::latest(super::DESKTOP_REPO, super::Channel::Beta).unwrap());
        let mut p = super::Progress::new("test", 1);
        p.step("downloading");
        super::download(super::DESKTOP_REPO, &tag, super::DESKTOP_ASSET, &dir, &p).unwrap();
        let size = super::asset_size(super::DESKTOP_REPO, &tag, super::DESKTOP_ASSET);
        assert!(size > 0 && super::dir_size(&dir) == size, "받은 크기 = 릴리스 크기");
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;

    #[test]
    fn picks_the_release_file_for_this_os_and_cpu() {
        assert_eq!(asset_for("macos", "aarch64"), Some("xita-macos-arm64.tar.gz"));
        assert_eq!(asset_for("linux", "aarch64"), Some("xita-linux-arm64.tar.gz"));
        assert_eq!(asset_for("linux", "x86_64"), Some("xita-linux-amd64.tar.gz"));
        assert_eq!(asset_for("macos", "x86_64"), None, "Intel Mac 빌드는 없다");
        assert_eq!(asset_for("windows", "x86_64"), None);
        assert!(
            asset_for(std::env::consts::OS, std::env::consts::ARCH).is_some(),
            "지금 빌드하는 곳은 받을 파일이 있다"
        );
    }

    #[test]
    fn orders_stable_after_its_betas() {
        let v = |s| Version::parse(s).unwrap();
        assert!(v("v0.1.0-beta.12") > v("0.1.0-beta.3"), "빌드 번호는 숫자로 비교");
        assert!(v("0.1.0") > v("0.1.0-beta.99"), "같은 버전이면 안정이 새것");
        assert!(v("0.1.1-beta.1") > v("0.1.0"));
        assert_eq!(v("v0.2.0-beta.7").to_string(), "0.2.0-beta.7");
        assert!(Version::parse("build-1").is_none());
        assert!(Version::parse("0.1").is_none());
    }

    #[test]
    fn finds_the_program_of_legacy_and_app_registered_services() {
        let legacy = "\tpath = /Users/x/Library/LaunchAgents/app.xita.xitad.plist\n\tprogram = /Users/x/.local/bin/xitad\n\targuments = {\n";
        assert_eq!(service_program(legacy, None).as_deref(), Some("/Users/x/.local/bin/xitad"));
        // 앱이 번들 plist(BundleProgram) 로 등록한 서비스: program 줄이 없다
        let bundled =
            "\tpath = /Applications/Xita.app/Contents/Library/LaunchAgents/app.xita.xitad.plist\n\tstate = running\n";
        assert_eq!(service_program(bundled, None).as_deref(), Some("/Applications/Xita.app"));
        assert_eq!(
            service_program("\tpath = /Users/x/Library/LaunchAgents/app.xita.xitad.plist\n\tstate = running\n", None),
            None,
            "program 도 번들 plist 도 아니면 모른다 (호출자가 빈 경로로 본다)"
        );
        // SMAppService 실제 출력 (2026-12-05 이 맥에서 본 그대로): path 는 smd, 실행 파일은 번들 상대 경로
        let smapp = "\tpath = (submitted by smd.63800)\n\tprogram identifier = Contents/Helpers/xitad (mode: 2)\n";
        let app = std::path::Path::new("/Applications/Xita.app");
        let got = service_program(smapp, Some(app)).unwrap();
        assert_eq!(got, "/Applications/Xita.app/Contents/Helpers/xitad");
        assert!(std::path::Path::new(&got).starts_with(app), "앱 업데이트가 이 데몬을 다시 띄운다");
        assert_eq!(service_program(smapp, None), None, "설치된 앱을 모르면 풀 수 없다");
    }

    #[test]
    fn picks_latest_per_channel() {
        let list = vec![
            json!({"tag_name": "build-1", "draft": false}),
            json!({"tag_name": "v0.1.0", "draft": false}),
            json!({"tag_name": "v0.1.1-beta.9", "draft": false}),
            json!({"tag_name": "v0.1.1-beta.10", "draft": true}),
        ];
        assert_eq!(pick(&list, Channel::Stable).map(|v| v.to_string()).as_deref(), Some("0.1.0"));
        assert_eq!(pick(&list, Channel::Beta).map(|v| v.to_string()).as_deref(), Some("0.1.1-beta.9"));
    }
}
