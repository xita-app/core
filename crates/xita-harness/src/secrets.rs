//! provider API 키 찾기: 환경변수 → `$XITA_HOME/auth.toml` → macOS 키체인.
//!
//! - `auth.toml` (0600) 이 기본 저장소다. 파일 기반이라
//!   등록·수정이 쉽고 권한 창이 뜨지 않는다. `xita auth set ZAI_API_KEY` 로 넣거나 파일을 직접 고친다:
//!   `ZAI_API_KEY = "..."` (이름 = 설정의 `api_key_env`).
//! - 키체인(서비스 `xita`, 계정 = 변수 이름)은 선택 사항이다. 파일에 없을 때만 본다.
//! - launchd 로 띄운 xitad 는 셸 환경변수를 받지 못하므로 파일(또는 키체인)이 데몬의 키 경로다.

use std::path::{Path, PathBuf};

/// 키체인 서비스 이름
pub const SERVICE: &str = "xita";

/// 키 파일 이름 (`$XITA_HOME` 아래)
pub const FILE: &str = "auth.toml";

/// 키를 어디서 찾았는가
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Env,
    File,
    Keychain,
}

impl Source {
    /// 화면이 비교하는 id (`env` · `file` · `keychain`)
    pub fn id(self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::File => "file",
            Self::Keychain => "keychain",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Env => "환경변수",
            Self::File => FILE,
            Self::Keychain => "키체인",
        }
    }
}

/// 키가 없을 때 알려 줄 등록 방법
pub fn hint(env: &str) -> String {
    format!("connect it with `xita connect` (or env {env})")
}

/*
 * 변경 전 정책: 환경변수가 없으면 macOS 키체인(서비스 `xita`)에서만 읽었다.
 * 변경 후 정책: 환경변수 → `$XITA_HOME/auth.toml`(0600) → 키체인 순서로 찾는다. 등록 기본값은 파일이다.
 * 변경 이유: 파일 기반 저장이 등록·수정이 쉽고, 앱·데몬에서 권한 창이 뜨지 않는다.
 * 영향 범위: `api_key_env` 를 쓰는 모든 provider 의 키 조회 (CLI·데몬). 환경변수가 있으면 동작은 전과 같다.
 */
pub fn api_key(env: &str) -> Option<String> {
    lookup(&crate::config::home(), env).map(|(v, _)| v)
}

pub fn lookup(home: &Path, env: &str) -> Option<(String, Source)> {
    let found = std::env::var(env)
        .ok()
        .map(|v| (v, Source::Env))
        .filter(|(v, _)| !clean(v).is_empty())
        .or_else(|| {
            read_file(home)
                .get(env)
                .and_then(|v| v.as_str())
                .map(|v| (v.to_string(), Source::File))
                .filter(|(v, _)| !clean(v).is_empty())
        })
        .or_else(|| keychain(env).map(|v| (v, Source::Keychain)));
    found.map(|(v, src)| (clean(&v), src))
}

/*
 * 변경 전 정책: 키 값을 저장·조회한 그대로 HTTP 헤더에 넣었다.
 * 변경 후 정책: 저장할 때와 읽을 때 모두 터미널 붙여넣기 표시(`ESC[200~`·`ESC[201~`)와 제어 문자·앞뒤 공백을 걷어 낸다.
 * 변경 이유: 붙여넣기 모드가 켜진 터미널에서 `xita auth set` 에 키를 붙여 넣으면 표시가 같이 저장돼, 데몬(파일 키)의
 *   요청이 "Transport: builder error"(헤더에 넣을 수 없는 글자)로 실패했다.
 * 영향 범위: 모든 provider 키 조회(환경변수·auth.toml·키체인)와 `secrets::store`. 정상 키는 그대로다.
 */
pub fn clean(v: &str) -> String {
    v.replace("\u{1b}[200~", "")
        .replace("\u{1b}[201~", "")
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn path(home: &Path) -> PathBuf {
    home.join(FILE)
}

fn read_file(home: &Path) -> toml::Table {
    std::fs::read_to_string(path(home)).ok().and_then(|t| t.parse().ok()).unwrap_or_default()
}

/// 파일에 저장된 키 이름들 (값은 돌려주지 않는다)
pub fn names(home: &Path) -> Vec<String> {
    read_file(home).keys().cloned().collect()
}

/// 키를 파일에 넣거나(`Some`) 지운다(`None`). 다른 키와 주석 없는 형식은 유지하고, 권한은 항상 0600.
pub fn store(home: &Path, env: &str, value: Option<&str>) -> std::io::Result<()> {
    if env.is_empty() || !env.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("invalid key name: {env}")));
    }
    let mut table = read_file(home);
    match value {
        Some(v) => {
            table.insert(env.to_string(), toml::Value::String(clean(v)));
        }
        None => {
            table.remove(env);
        }
    }
    let body = format!(
        "# xita provider API 키 (이름 = 설정의 api_key_env). 직접 고쳐도 된다. 이 파일은 0600 으로 둔다.\n{}",
        toml::to_string(&table).map_err(std::io::Error::other)?
    );
    std::fs::create_dir_all(home)?;
    let file = path(home);
    let tmp = file.with_extension("toml.tmp");
    {
        use std::io::Write;
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let mut f = o.open(&tmp)?;
        f.write_all(body.as_bytes())?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(tmp, file)
}

#[cfg(target_os = "macos")]
fn keychain(account: &str) -> Option<String> {
    let out = std::process::Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", SERVICE, "-a", account, "-w"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v = String::from_utf8(out.stdout).ok()?.trim_end_matches('\n').to_string();
    (!v.is_empty()).then_some(v)
}

#[cfg(not(target_os = "macos"))]
fn keychain(_account: &str) -> Option<String> {
    None
}

/// 키체인에 xita 이름으로 넣어 둔 키를 지운다 (없으면 아무것도 안 한다)
#[cfg(target_os = "macos")]
pub fn forget_keychain(account: &str) {
    let _ = std::process::Command::new("/usr/bin/security")
        .args(["delete-generic-password", "-s", SERVICE, "-a", account])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(not(target_os = "macos"))]
pub fn forget_keychain(_account: &str) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_bracketed_paste_and_controls() {
        assert_eq!(clean("\u{1b}[200~sk-abc\u{1b}[201~"), "sk-abc");
        assert_eq!(clean("  sk-abc\r\n"), "sk-abc");
        assert_eq!(clean("sk-abc"), "sk-abc");
    }

    #[test]
    fn env_then_file_and_store_keeps_0600() {
        let home = std::env::temp_dir().join(format!("xita-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(lookup(&home, "PATH").map(|(_, s)| s), Some(Source::Env));
        let name = "XITA_TEST_AUTH_KEY_7c1e";
        assert_eq!(lookup(&home, name), None);
        store(&home, name, Some("v1")).unwrap();
        store(&home, "OTHER_KEY", Some("o")).unwrap();
        assert_eq!(lookup(&home, name), Some(("v1".into(), Source::File)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(path(&home)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        store(&home, name, None).unwrap();
        assert_eq!(lookup(&home, name), None);
        assert_eq!(names(&home), vec!["OTHER_KEY".to_string()], "다른 키는 남는다");
        assert!(store(&home, "bad name", Some("x")).is_err());
    }
}
