//! 파일·셸 도구: `read_file`, `write_file`, `edit_file`, `shell`(+ 백그라운드 job).
//!
//! - 쓰기·고치기 경로는 작업 폴더(xita 를 실행한 폴더, xitad 는 workspace) 와 `[tools] roots` 안만 허용한다. 읽기는 어디든 연다.
//!   상대 경로는 작업 폴더 기준이고, 심볼릭 링크를 따라간 실제 위치로 검사한다. 도구는 모드를 모른다 — 인증 정보 파일을 ask·plan 에서
//!   막는 것과 auto 모드에서 허용 폴더 밖 쓰기를 여는 것은 모드를 아는 권한 훅(`crate::permissions`)이 한다 ([`Roots::secret_of`]).
//! - `shell` 은 작업 폴더에서 `/bin/bash -c` 로 돈다. stdin 없음, 시간 제한, 이름에 KEY·SECRET·TOKEN·PASSWORD 가
//!   든 환경변수는 넘기지 않는다 (모델이 `env` 로 키를 읽어 provider 로 보내지 않게). 위험 명령 판정은 하네스
//!   `pre_tool` 하네스 훅이 맡는다: 인자 이름을 Claude Code 와 같게(`command`, `path`) 둬 그대로 걸린다.
//! - 이름은 opencode 기본 도구(bash·read)와 겹치지 않게 짓는다. opencode-cli adapter 가 네이티브 호출을 이름으로
//!   가로채기 때문이다.
//!
//! ## Model Experience
//! - What the model sees: 도구 4개의 스키마 (약 650 토큰), 결과는 줄 번호 붙은 본문·종료 코드와 출력.
//!   고친 결과에는 바뀐 부분의 unified diff (최대 60줄)가 붙는다.
//! - Token effect: 읽기는 기본 2,000줄·줄당 2,000자까지. 넘치는 결과는 spill 훅이 페이지로 뺀다.
//! - KV Cache effect: 스키마는 고정이라 헤더가 바뀌지 않는다.

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use xita_llm::{BoxFuture, ToolSpec};
use xita_tools::{Concurrency, Registry, Tool, ToolOutput};

use crate::workbench::Workbench;

const READ_LINES: usize = 2000;
const LINE_CHARS: usize = 2000;
const SHELL_TIMEOUT: u64 = 120;
const SHELL_TIMEOUT_MAX: u64 = 600;
/// spill 이 페이지로 빼기 전에 메모리에 모을 최대 출력
const SHELL_OUTPUT_CAP: usize = 1_000_000;

/// 도구가 손댈 수 있는 폴더들. 첫 번째가 작업 폴더(상대 경로·셸 기준).
/// `granted` 는 사용자가 대화에 적어 연 경로 (세션 도중에 늘어난다, [`crate::workbench::Workbench::grant`]).
#[derive(Debug, Clone)]
pub struct Roots(Vec<PathBuf>, Option<Arc<std::sync::RwLock<Vec<PathBuf>>>>);

impl Roots {
    pub fn new(cwd: PathBuf, extra: &[PathBuf]) -> Self {
        let mut v = vec![cwd];
        v.extend(extra.iter().cloned());
        Self(v.into_iter().map(|p| p.canonicalize().unwrap_or(p)).collect(), None)
    }

    /// 사용자가 연 경로 목록을 함께 본다
    pub fn with_granted(mut self, granted: Arc<std::sync::RwLock<Vec<PathBuf>>>) -> Self {
        self.1 = Some(granted);
        self
    }

    pub fn cwd(&self) -> &Path {
        &self.0[0]
    }

    fn allows(&self, full: &Path) -> bool {
        self.0.iter().any(|r| full.starts_with(r))
            || self.1.as_ref().is_some_and(|g| {
                g.read().unwrap_or_else(std::sync::PoisonError::into_inner).iter().any(|r| full.starts_with(r))
            })
    }

    /* 인증 정보는 도구가 막지 않고 권한 훅이 막는다 (2026-11-25)
     * 변경 전 정책: `resolve()`·`resolve_read()`·`outside_write()` 가 인증 정보(~/.ssh·~/.aws·~/.gnupg·~/.config/gh·xita 인증 파일) 경로를
     *   돌려주며 거절했다. 파일 도구는 모드를 모르므로 auto 모드에서도 막혔고, auto 의 허용 폴더 밖 쓰기 카드 대상에서도 빠졌다.
     * 변경 후 정책: 도구는 허용 폴더 경계만 본다. 인증 정보는 모드를 아는 권한 훅([`crate::permissions`])이 판단한다 — ask·plan 은 오늘과
     *   같은 문구([`secret_refusal`])로 거절하고, auto 는 파일 도구로 읽고 쓸 수 있게 둔다 (허용 폴더 밖이면 권한 훅이 그 경로를 연다).
     * 변경 이유: auto 모드는 full access 모드로 동작한다 (2026-11-25).
     * 영향 범위: read_file·grep·glob·write_file·edit_file 의 인증 정보 경로. 권한 훅을 거치지 않고 도구를 바로 부르는 호출
     *   (단위 테스트)은 도구 스스로는 막지 않는다. 서브에이전트 자식은 `HandsOffHook` 이 같은 판정을 한다.
     */
    /* 쓰기·고치기도 인증 정보를 막는다 (새)
     * 변경 전 정책: `resolve()`(쓰기·고치기)는 허용 폴더만 보고 인증 정보는 보지 않았다. 읽기(`resolve_read`)만 막았다.
     *   그래서 사용자가 메시지에 그 경로를 적어 허용되거나 roots 가 홈을 덮으면, 읽기는 막히는데 쓰기는 열리는 비대칭이 있었다.
     * 변경 후 정책: 쓰기도 같은 인증 정보 목록을 본다. 읽기와 쓰기가 같은 기준으로 막힌다.
     * 변경 이유: 키·토큰을 파일 도구로 만들거나 덮는 일이 없어야 한다 (읽기만 막는 것은 반쪽짜리). 판정 기준도 실제 경로로 통일한다.
     * 영향 범위: write_file·edit_file 의 인증 정보 경로. 기존 파일은 원래도 read_file 거부 + check_fresh 로 못 고쳤고,
     *   새 파일로 만들던 길이 이제 막힌다. 그 밖의 경로는 전과 같다.
     */
    /// 실제 위치로 바꾼 뒤 허용 폴더 안인지 본다. 아직 없는 파일은 가장 가까운 있는 조상으로 판단한다.
    /// 허용 폴더 밖이면 오류 (auto 모드는 권한 훅이 이 세션 허용 경로에 먼저 더해 통과시킨다)
    pub fn resolve(&self, raw: &str) -> Result<PathBuf, String> {
        let full = self.real(raw)?;
        if self.allows(&full) {
            Ok(full)
        } else {
            Err(format!(
                "{raw} is outside the allowed folders ({}). Ask the owner to add it to [tools] roots.",
                self.0.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
            ))
        }
    }

    /* 허용 폴더 밖 쓰기 경로 (새, 2026-11-19)
     * 변경 전 정책: 쓰기가 허용 폴더 밖이면 resolve()가 바로 오류를 내, 사용자가 채팅에 경로를 적거나 config를 고치기 전엔 막혔다.
     * 변경 후 정책: 권한 훅이 열 수 있도록 밖이면 그 실제 경로를 돌려준다(안이면 None). 처음엔 auto 모드의 승인 카드용이었고,
     *   2026-11-25 부터는 auto 모드가 묻지 않고 바로 여는 데 쓴다. 인증 파일도 돌려준다 (막는 건 권한 훅의 모드 판정이다).
     * 변경 이유: auto 모드에서 사용자가 요청한 외부 경로를 열게 (소유자 2026-11-19, 2026-11-25).
     * 영향 범위: 이 메서드를 부르는 권한 판정뿐. resolve()의 허용/거절은 그대로다.
     */
    /// 쓰기가 허용 폴더 밖이면 그 실제 경로 (안이면 None)
    pub fn outside_write(&self, raw: &str) -> Option<PathBuf> {
        let full = self.real(raw).ok()?;
        (!self.allows(&full)).then_some(full)
    }

    /// 인증 정보 경로면 그 위치 (읽기·쓰기 공통). 권한 훅이 ask·plan 에서 거절할 때 본다
    pub fn secret_of(&self, raw: &str) -> Option<PathBuf> {
        self.real(raw).ok().and_then(|full| secret(&full))
    }

    /* 읽기·검색은 폴더 제한 없이 (새)
     * 변경 전 정책: read_file·grep·glob 도 쓰기와 같이 작업 폴더·`[tools] roots`·임시 폴더·사용자가 적은 경로 안만 열었다.
     *   다른 프로젝트·`~/.xita` 설정 같은 곳은 읽지도 찾지도 못하고 "outside the allowed folders" 로 막혔다.
     * 변경 후 정책: 읽기·검색은 OS 파일 권한이 허락하는 곳이면 어디든 연다. 단 인증 정보(~/.ssh·~/.aws·~/.gnupg·~/.config/gh·
     *   xita auth.toml·daemon.token)는 읽지 않는다 (모델이 키를 provider 로 보내지 않게). 쓰기·고치기는 그대로 허용 폴더 안만.
     * 변경 이유: 둘러보기까지 막혀 일이 끊겼다 (소유자 2026-11-05). 셸이 켜진 세션은 원래 어디든 읽을 수 있어 막는 의미도 없었다.
     * 영향 범위: 대화 세션의 read_file·grep·glob 경로 판정. write_file·edit_file·셸은 그대로.
     */
    /// 읽기용: 허용 폴더와 상관없이 실제 위치로 바꾼다 (인증 정보는 권한 훅이 모드대로 막는다 — 위 2026-11-25 주석)
    pub fn resolve_read(&self, raw: &str) -> Result<PathBuf, String> {
        self.real(raw)
    }

    fn real(&self, raw: &str) -> Result<PathBuf, String> {
        real_path(self.cwd(), raw)
    }
}

/// 도구 인자의 경로를 실제 위치로 바꾼다: `~` 풀기, 작업 폴더 기준, `..` 정리, 심볼릭 링크 따라가기.
/// 아직 없는 파일은 가장 가까운 있는 조상까지 실제 경로로 바꾸고 나머지를 붙인다.
/// 재확인 판정(`crate::danger`)도 같은 함수를 써서 읽기·쓰기·확인이 같은 경로를 본다.
pub fn real_path(cwd: &Path, raw: &str) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Err("missing argument: path".into());
    }
    let joined = if raw == "~" || raw.starts_with("~/") {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
            .join(raw.trim_start_matches('~').trim_start_matches('/'))
    } else {
        cwd.join(raw)
    };
    let mut clean = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                clean.pop();
            }
            Component::CurDir => {}
            other => clean.push(other),
        }
    }
    let mut existing = clean.as_path();
    let mut rest = Vec::new();
    let real = loop {
        match existing.canonicalize() {
            Ok(p) => break p,
            Err(_) => {
                rest.push(existing.file_name().map(PathBuf::from).unwrap_or_default());
                existing = existing.parent().ok_or_else(|| format!("invalid path: {raw}"))?;
            }
        }
    };
    Ok(rest.iter().rev().fold(real, |p, r| p.join(r)))
}

/* 인증 정보 목록이 실제 xita 홈을 따라간다 (새)
 * 변경 전 정책: 읽기 차단 목록이 `~/.xita/auth.toml`·`~/.xita/daemon.token` 을 홈 경로에 박아 두었다.
 *   `XITA_HOME` 을 다른 위치로 쓰면 실제 인증 파일이 목록에 없어 read_file 로 읽혔고, AdMob OAuth 토큰은 어느 목록에도 없었다.
 * 변경 후 정책: xita 인증 파일은 `config::home()`(= `$XITA_HOME`, 없으면 `~/.xita`) 기준으로 잡고, 옛 기본 위치도 함께 막는다.
 *   `$XITA_HOME/admob-token.json`(OAuth 토큰)을 목록에 넣는다. 홈의 SSH·클라우드 자격증명은 그대로다.
 * 변경 이유: 파일 도구로 읽은 비밀이 모델→provider 로 나갈 수 있다. 위치가 설정으로 바뀌는데 목록이 안 따라가면 구멍이 된다.
 * 영향 범위: read_file·grep·glob 과 (위 변경으로) write_file·edit_file 의 인증 정보 판정. XITA_HOME 을 쓰는 설치에서 실제 차단이 시작된다.
 */
/// 인증 정보 경로인가. 걸리면 그 위치를 돌려준다. 파일 도구 자신은 막지 않는다 — ask·plan 에서 거절하는 건 권한 훅
/// ([`crate::permissions`], 2026-11-25), auto 모드는 읽고 쓸 수 있다. 이름·동작은 그대로다
pub(crate) fn secret(full: &Path) -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let home = home.canonicalize().unwrap_or(home);
    // xita 홈도 실제 경로로 편다 — 대상 경로는 이미 펴져 있어, 홈 경로에 심볼릭 링크가 있으면(/tmp → /private/tmp) 어긋나 인증 파일을
    // 못 알아봤다 (2026-11-26, 격리 실험에서 발견)
    let xita = crate::config::home();
    let xita = xita.canonicalize().unwrap_or(xita);
    secret_in(full, &home, &xita)
}

/* 인증 정보 거절 문구 (2026-11-25)
 * 변경 전 정책: `resolve`·`resolve_read` 가 "… holds credentials (…); …" 문구를 각자 만들었다.
 * 변경 후 정책: 문구는 여기 하나 있고 권한 훅이 ask·plan 에서 그대로 돌려준다 (글자는 오늘과 같다).
 * 변경 이유: 판정 자리가 도구에서 권한 훅으로 옮겨도 모델이 보는 거절 문구가 바뀌지 않게.
 * 영향 범위: ask·plan 모드의 read_file·grep·glob(읽기)·write_file·edit_file(쓰기) 인증 정보 경로.
 */
/// 권한 훅이 인증 정보 경로를 거절할 때의 문구. `writing` 이면 쓰기
pub(crate) fn secret_refusal(raw: &str, at: &Path, writing: bool) -> String {
    if writing {
        format!("{raw} holds credentials ({}); file tools do not write it.", at.display())
    } else {
        format!("{raw} holds credentials ({}); not readable by file tools.", at.display())
    }
}

/// 판정 자체 (테스트가 홈 위치를 지정해 부른다)
fn secret_in(full: &Path, home: &Path, xita_home: &Path) -> Option<PathBuf> {
    let dirs = [".ssh", ".aws", ".gnupg", ".config/gh"].map(|r| home.join(r));
    let files = [xita_home.to_path_buf(), home.join(".xita")]
        .into_iter()
        .flat_map(|h| ["auth.toml", "daemon.token", "admob-token.json"].map(|f| h.join(f)));
    dirs.into_iter().chain(files).find(|p| full.starts_with(p))
}

/* 사용자가 적은 경로 허용 (새)
 * 변경 전 정책: 파일 도구는 작업 폴더·`[tools] roots`·임시 폴더 밖이면, 사용자가 메시지에 그 경로를 직접 적어도 막았다.
 * 변경 후 정책: 사용자 메시지에 절대 경로(`/…`)나 홈 경로(`~/…`, `@` 붙은 것도)가 있으면 그 경로를 이 세션의 허용 경로에 더한다.
 *   폴더면 그 안 전체, 파일이면 그 파일, 아직 없는 경로면 부모 폴더가 있을 때 그 경로(새로 만들 수 있게).
 *   한글 조사·문장 부호가 붙어도 있는 경로가 될 때까지 뒤에서 떼어 본다. `/` 하나나 홈 폴더 자체는 열지 않는다.
 *   허용은 세션 폴더 `granted.json` 에 남아 대화를 이어 열어도 그대로다. 모델이 적은 경로는 열지 않는다.
 * 변경 이유: 사용자가 요청한 경로는 허용해야 한다 (소유자 2026-11-04).
 * 영향 범위: 대화 세션의 read_file·write_file·edit_file·grep·glob. 다른 세션·설정 파일은 그대로.
 */
pub fn mentioned_paths(input: &str) -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let mut out: Vec<PathBuf> = Vec::new();
    for raw in input.split(|c: char| c.is_whitespace() || "\"'`()<>[]{},;|".contains(c)) {
        let raw = raw.trim_start_matches('@');
        let path = if let Some(rest) = raw.strip_prefix("~/") {
            home.join(rest)
        } else if raw.starts_with('/') {
            PathBuf::from(raw)
        } else {
            continue;
        };
        let Some(p) = settle(path) else { continue };
        if p.parent().is_none() || p == home || out.contains(&p) {
            continue;
        }
        out.push(p);
    }
    out
}

/// 뒤에 붙은 조사·부호를 떼어 실제 경로를 찾는다. 없으면 부모 폴더가 있는 경로로 (새 파일)
fn settle(path: PathBuf) -> Option<PathBuf> {
    let s = path.to_string_lossy().into_owned();
    let mut cut = s.trim_end_matches(['.', ':', '!', '?']).to_string();
    let first = cut.clone();
    loop {
        let p = PathBuf::from(&cut);
        if let Ok(real) = p.canonicalize() {
            return Some(real);
        }
        match cut.chars().last() {
            Some(c) if !c.is_ascii() || ".:!?".contains(c) => {
                cut.pop();
            }
            _ => break,
        }
    }
    let p = PathBuf::from(first);
    let parent = p.parent()?.canonicalize().ok()?;
    Some(parent.join(p.file_name()?))
}

/* 임시 폴더 기본 허용 (새)
 * 변경 전 정책: 파일 도구는 작업 폴더와 `[tools] roots` 안만 열었다. 에이전트가 임시 폴더(`/tmp`, macOS `$TMPDIR`,
 *   Claude Code 같은 하위 도구의 scratchpad `/private/tmp/claude-…`)에 쓴 메모를 다시 읽으려 하면
 *   "outside the allowed folders" 로 막혔다.
 * 변경 후 정책: 대화 세션의 파일 도구는 이 사용자의 임시 폴더(`/tmp`=`/private/tmp`, `$TMPDIR`)도 기본으로 연다.
 *   그 밖(홈의 다른 폴더, `~/.xita` 등)은 그대로 `[tools] roots` 로만 연다.
 * 변경 이유: 임시 메모·내려받은 파일이 막혀 일이 끊겼다 (소유자 2026-11-03). 임시 폴더는 원래 작업용 버림 공간이고,
 *   다른 사용자의 파일은 OS 파일 권한이 그대로 막는다.
 * 영향 범위: xita cli·xitad 대화 세션의 read_file·write_file·edit_file·검색. 셸은 원래 경로를 막지 않는다.
 */
pub fn temp_roots() -> Vec<PathBuf> {
    let mut v = vec![std::env::temp_dir()];
    if cfg!(unix) {
        v.push(PathBuf::from("/tmp"));
    }
    v
}

fn arg<'a>(args: &'a Value, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or_default()
}

pub struct ReadFile {
    pub roots: Roots,
    pub bench: Arc<Workbench>,
}

impl ReadFile {
    fn run(&self, args: &Value) -> Result<String, String> {
        let path = self.roots.resolve_read(arg(args, "path"))?;
        if path.is_dir() {
            let mut names: Vec<String> = std::fs::read_dir(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?
                .filter_map(|e| e.ok())
                .map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    if e.path().is_dir() { format!("{n}/") } else { n }
                })
                .collect();
            names.sort();
            return Ok(format!("directory {} ({} entries)\n{}", path.display(), names.len(), names.join("\n")));
        }
        let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if bytes[..bytes.len().min(8192)].contains(&0) {
            return Err(format!("{} looks binary ({} bytes); not shown", path.display(), bytes.len()));
        }
        self.bench.remember(&path);
        self.bench.record_read_hash(&path, crate::sha256::digest_hex(&bytes));
        let text = String::from_utf8_lossy(&bytes);
        let offset = args["offset"].as_u64().unwrap_or(1).max(1) as usize;
        let limit = args["limit"].as_u64().map_or(READ_LINES, |n| n as usize).clamp(1, READ_LINES);
        let total = text.lines().count();
        let mut out = String::new();
        for (i, line) in text.lines().enumerate().skip(offset - 1).take(limit) {
            let shown: String = line.chars().take(LINE_CHARS).collect();
            let cut = if shown.len() < line.len() { " …" } else { "" };
            out.push_str(&format!("{:>6}\t{shown}{cut}\n", i + 1));
        }
        let end = (offset - 1 + limit).min(total);
        if end < total {
            out.push_str(&format!("… ({total} lines; continue with offset {})\n", end + 1));
        }
        if total == 0 {
            out.push_str("(empty file)\n");
        }
        Ok(out)
    }
}

impl Tool for ReadFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file".into(),
            description: "Read a text file with line numbers, or list a directory. Paths are relative to the working folder; absolute and ~/ paths work anywhere. Use offset/limit for long files.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "offset": {"type": "integer", "minimum": 1, "description": "first line (1-based)"},
                    "limit": {"type": "integer", "minimum": 1, "description": "max lines, default 2000"}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        }
    }
    fn concurrency(&self, _args: &Value) -> Concurrency {
        Concurrency::Safe
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            match self.run(&args) {
                Ok(s) => ToolOutput::ok(s),
                Err(e) => ToolOutput::error(e),
            }
        })
    }
}

pub struct WriteFile {
    pub roots: Roots,
    pub bench: Arc<Workbench>,
}

/// diff 결과 최대 줄 수 (넘으면 잘라 몇 줄 더 있는지만 적는다)
const DIFF_LINES: usize = 60;

/*
 * 변경 전 정책: edit_file·write_file 결과는 "edited path (1 replacement)" 한 줄뿐이라, 무엇이 바뀌었는지 화면에도 모델에도 보이지 않았다.
 * 변경 후 정책: 결과 첫 줄에 바뀐 줄 수(+추가 −삭제)를 붙이고, 아래에 앞뒤 2줄을 둔 unified diff 를 60줄까지 붙인다.
 *   TUI 는 이 diff 를 초록·빨강으로 그린다.
 * 변경 이유: 고친 내용을 diff 로 바로 확인하게 (사용자 요청). 모델도 자기 수정이 맞게 들어갔는지 본다.
 * 영향 범위: edit_file·write_file 결과 (수정당 최대 60줄, 대개 10줄 안팎의 토큰 증가).
 */
pub fn diff_summary(path: &Path, before: &str, after: &str) -> String {
    use similar::{ChangeTag, TextDiff};
    let diff = TextDiff::from_lines(before, after);
    let (mut add, mut del) = (0, 0);
    for c in diff.iter_all_changes() {
        match c.tag() {
            ChangeTag::Insert => add += 1,
            ChangeTag::Delete => del += 1,
            ChangeTag::Equal => {}
        }
    }
    let body = diff.unified_diff().context_radius(2).to_string();
    let lines: Vec<&str> = body.lines().collect();
    let mut out = format!("{} (+{add} -{del})", path.display());
    for l in lines.iter().take(DIFF_LINES) {
        out.push('\n');
        out.push_str(l);
    }
    if lines.len() > DIFF_LINES {
        out.push_str(&format!("\n… {} more diff lines", lines.len() - DIFF_LINES));
    }
    out
}

impl Tool for WriteFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write_file".into(),
            description: "Create or overwrite a file with the given content (parent folders are created). Prefer edit_file for changes to an existing file.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}, "content": {"type": "string"}, "reason": {"type": "string", "description": "why you need this, one sentence for the owner. Required when the owner must re-confirm the call (in auto mode: sudo, wiping or formatting a disk, shutting down, curl piped into a shell, deleting your whole home folder, editing shell profiles or system files)"}},
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        }
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let run = || -> Result<String, String> {
                let path = self.roots.resolve(arg(&args, "path"))?;
                let content = args.get("content").and_then(Value::as_str).ok_or("missing argument: content")?;
                if path.is_dir() {
                    return Err(format!("{} is a directory", path.display()));
                }
                self.bench.check_fresh(&path)?;
                let before = std::fs::read_to_string(&path).ok();
                self.bench.checkpoints.save(&path)?;
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
                }
                std::fs::write(&path, content).map_err(|e| format!("{}: {e}", path.display()))?;
                self.bench.remember(&path);
                let verb = if before.is_some() { "overwrote" } else { "created" };
                Ok(format!("{verb} {}", diff_summary(&path, before.as_deref().unwrap_or(""), content)))
            };
            match run() {
                Ok(s) => ToolOutput::ok(s),
                Err(e) => ToolOutput::error(e),
            }
        })
    }
}

pub struct EditFile {
    pub roots: Roots,
    pub bench: Arc<Workbench>,
}

impl Tool for EditFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit_file".into(),
            description: "Replace an exact text span in a file. old_string must match exactly (including whitespace) and be unique unless replace_all is true. Read the file first.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_string": {"type": "string"},
                    "new_string": {"type": "string"},
                    "replace_all": {"type": "boolean"},
                    "reason": {"type": "string", "description": "why you need this, one sentence for the owner. Required when the owner must re-confirm the call (in auto mode: sudo, wiping or formatting a disk, shutting down, curl piped into a shell, deleting your whole home folder, editing shell profiles or system files)"}
                },
                "required": ["path", "old_string", "new_string"],
                "additionalProperties": false
            }),
        }
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let run = || -> Result<String, String> {
                let path = self.roots.resolve(arg(&args, "path"))?;
                let old = arg(&args, "old_string");
                let new = arg(&args, "new_string");
                if old.is_empty() {
                    return Err("old_string is empty; use write_file to create a file".into());
                }
                if old == new {
                    return Err("old_string and new_string are the same".into());
                }
                let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                self.bench.check_fresh(&path)?;
                let count = text.matches(old).count();
                let all = args["replace_all"].as_bool().unwrap_or(false);
                match count {
                    0 => {
                        return Err(format!(
                            "old_string not found in {}; read the file and copy the text exactly",
                            path.display()
                        ));
                    }
                    n if n > 1 && !all => {
                        return Err(format!(
                            "old_string matches {n} places; add surrounding lines to make it unique or set replace_all"
                        ));
                    }
                    _ => {}
                }
                let out = if all { text.replace(old, new) } else { text.replacen(old, new, 1) };
                self.bench.checkpoints.save(&path)?;
                std::fs::write(&path, &out).map_err(|e| format!("{}: {e}", path.display()))?;
                self.bench.remember(&path);
                let n = if all { count } else { 1 };
                let what = if n > 1 { format!(" · {n} replacements") } else { String::new() };
                Ok(format!("edited {}{what}", diff_summary(&path, &text, &out)))
            };
            match run() {
                Ok(s) => ToolOutput::ok(s),
                Err(e) => ToolOutput::error(e),
            }
        })
    }
}

pub struct Shell {
    pub roots: Roots,
    pub bench: Arc<Workbench>,
    /* 세션 id (새, 2026-12-07): 있으면 자식 셸 env 에 XITA_SESSION_ID 로 넣는다.
     * 변경 전 정책: 셸 자식은 데몬(CLI) 프로세스 env 만 물려받아 자기가 속한 세션을 몰랐다.
     * 변경 후 정책: 세션 id 를 정해 줄 때만 XITA_SESSION_ID=<세션 id> 를 더 넣는다. 밖의 도구(훅·스크립트)가
     *   `xita://session?id=…` 로 이 세션을 가리킬 수 있게.
     * 변경 이유: 외부 앱이 채팅 세션으로 바로 오게 (소유자 2026-12-07).
     * 영향 범위: 셸 도구·백그라운드 job·사람 `!` 명령의 자식 env. 비밀 env 제거 규칙은 그대로다. */
    pub session_id: Option<String>,
}

/// 모델이 셸로 읽으면 안 되는 환경변수 (이름 기준)
pub fn secret_env(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    ["KEY", "SECRET", "TOKEN", "PASSWORD", "PASSWD", "CREDENTIAL"].iter().any(|w| n.contains(w))
}

impl Shell {
    pub(crate) async fn run(&self, args: &Value) -> Result<String, String> {
        let command = arg(args, "command");
        if command.trim().is_empty() {
            return Err("missing argument: command".into());
        }
        let secs = args["timeout_secs"].as_u64().unwrap_or(SHELL_TIMEOUT).clamp(1, SHELL_TIMEOUT_MAX);
        let mut cmd = tokio::process::Command::new("/bin/bash");
        let background = args["background"].as_bool().unwrap_or(false);
        // 검증 명령이 들어 있으면 그 명령의 종료 코드를 따로 기록하게 감싼 명령을 돌린다 (출력·종료 코드는 같다, check_probe.rs)
        let probed =
            (!background).then(|| crate::verify::take_instrumented(&self.bench.verify_state, command)).flatten();
        cmd.arg("-c").arg(probed.as_deref().unwrap_or(command)).current_dir(self.roots.cwd());
        for (k, _) in std::env::vars_os() {
            if secret_env(&k.to_string_lossy()) {
                cmd.env_remove(&k);
            }
        }
        if let Some(sid) = &self.session_id {
            cmd.env("XITA_SESSION_ID", sid);
        }
        if background {
            let (id, pid) = self.bench.jobs.spawn(cmd, command)?;
            return Ok(format!(
                "exit code 0\nstarted background job {id}{}: {command}\nRead its output with job_output (id {id}); stop it with job_kill.",
                pid.map(|p| format!(" (pid {p})")).unwrap_or_default()
            ));
        }
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().map_err(|e| format!("cannot run bash: {e}"))?;
        let pid = child.id();
        let out = child.stdout.take().expect("piped stdout");
        let err = child.stderr.take().expect("piped stderr");
        let collect = async {
            let (a, b) = tokio::join!(capped(out), capped(err));
            let status = child.wait().await;
            (a, b, status)
        };
        let (stdout, stderr, status) = match tokio::time::timeout(Duration::from_secs(secs), collect).await {
            Ok(r) => r,
            Err(_) => {
                // 자식이 띄운 프로세스까지 그룹째 끝낸다
                #[cfg(unix)]
                if let Some(pid) = pid {
                    let _ = std::process::Command::new("kill")
                        .args(["-KILL", &format!("-{pid}")])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                }
                return Err(format!("timed out after {secs}s (raise timeout_secs, max {SHELL_TIMEOUT_MAX})"));
            }
        };
        let code = match status {
            Ok(s) => s.code().map_or_else(|| "killed by signal".to_string(), |c| c.to_string()),
            Err(e) => return Err(e.to_string()),
        };
        let mut text = format!("exit code {code}\n");
        let so = String::from_utf8_lossy(&stdout);
        let se = String::from_utf8_lossy(&stderr);
        if !so.is_empty() {
            text.push_str(&so);
            if !so.ends_with('\n') {
                text.push('\n');
            }
        }
        if !se.is_empty() {
            text.push_str("[stderr]\n");
            text.push_str(&se);
        }
        if stdout.len() >= SHELL_OUTPUT_CAP || stderr.len() >= SHELL_OUTPUT_CAP {
            text.push_str("\n[output cut at 1MB]");
        }
        Ok(text)
    }
}

/// 한도까지만 모으고 나머지는 버리며 끝까지 읽는다 (파이프가 차서 자식이 멈추지 않게)
async fn capped(r: impl tokio::io::AsyncRead + Unpin) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut limited = r.take(SHELL_OUTPUT_CAP as u64);
    let _ = limited.read_to_end(&mut buf).await;
    let _ = tokio::io::copy(&mut limited.into_inner(), &mut tokio::io::sink()).await;
    buf
}

impl Tool for Shell {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell".into(),
            description: "Run a bash command in the working folder (no stdin, default timeout 120s). Use it for git, builds and tests (prefer grep/glob/read_file for searching and reading). Returns the exit code and output. Set background: true for servers, watchers or long builds; then read it with job_output.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "timeout_secs": {"type": "integer", "minimum": 1, "maximum": SHELL_TIMEOUT_MAX},
                    "background": {"type": "boolean", "description": "start and return at once; keep it running as a job"},
                    "reason": {"type": "string", "description": "why you need this, one sentence for the owner. Required when the owner must re-confirm the call (in auto mode: sudo, wiping or formatting a disk, shutting down, curl piped into a shell, deleting your whole home folder, editing shell profiles or system files)"}
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        }
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            match self.run(&args).await {
                Ok(s) if s.starts_with("exit code 0\n") => ToolOutput::ok(s),
                Ok(s) => ToolOutput::error(s),
                Err(e) => ToolOutput::error(e),
            }
        })
    }
}

/*
 * 변경 전 정책(2차): 셸은 끝날 때까지 기다리는 실행뿐이었다.
 * 변경 후 정책(2차): `shell` 의 `background: true` 로 띄워 두고 `job_output`·`job_kill` 로 다룬다 (셸이 켜져 있을 때만 등록).
 *   파일 도구와 셸은 세션의 [`Workbench`] (읽은 파일 기록·체크포인트·job) 를 같이 쓴다.
 * 변경 이유: 개발 서버를 띄운 채 테스트하는 일, 긴 빌드를 기다리며 다른 일을 하는 일을 하게 (사용자 요청 — 빠진 기본기).
 * 영향 범위: 셸이 켜진 세션의 도구 목록 (+2개, 약 150 토큰).
 */
/*
 * 변경 전 정책: xita 도구는 도메인 도구(projects·work·clock·recall)뿐이라 파일을 읽거나 고치거나 명령을 돌릴 수 없었다.
 * 변경 후 정책: `[tools] files` 가 켜져 있으면 read_file·write_file·edit_file 을, `shell` 이 켜져 있으면 shell 을 넣는다.
 *   경로는 작업 폴더와 `[tools] roots` 안만, 셸은 작업 폴더에서 비밀 환경변수 없이 돈다. xitad 는 `daemon_shell` 이
 *   켜져 있을 때만 셸을 쓴다 (사람이 지켜보지 않는 실행이라서).
 * 변경 이유: 하네스 지침·skill·리뷰 게이트가 파일 확인과 검증 실행을 전제로 하는데 도구가 없어 따를 수 없었다.
 * 영향 범위: 모든 세션의 도구 목록(헤더 약 600 토큰 증가), 작업 폴더 파일. 위험 명령은 pre_tool 하네스 훅이 막는다.
 */
pub fn register(
    r: &mut Registry,
    roots: &Roots,
    bench: &Arc<Workbench>,
    files: bool,
    shell: bool,
    session_id: Option<&str>,
) {
    if files {
        let b = || bench.clone();
        r.register(Arc::new(ReadFile { roots: roots.clone(), bench: b() })).expect("unique read_file");
        r.register(Arc::new(WriteFile { roots: roots.clone(), bench: b() })).expect("unique write_file");
        r.register(Arc::new(EditFile { roots: roots.clone(), bench: b() })).expect("unique edit_file");
        crate::search::register(r, roots);
    }
    if shell {
        /* 세션 id 는 셸 도구만 받는다 (새, 2026-12-07) — 파일 도구는 env 를 물려받지 않는다. Shell 주석 참고. */
        r.register(Arc::new(Shell {
            roots: roots.clone(),
            bench: bench.clone(),
            session_id: session_id.map(str::to_string),
        }))
        .expect("unique shell");
        r.register(Arc::new(crate::jobs::JobOutput { bench: bench.clone() })).expect("unique job_output");
        r.register(Arc::new(crate::jobs::JobKill { bench: bench.clone() })).expect("unique job_kill");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xita-fs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    #[test]
    fn paths_stay_inside_roots() {
        let d = temp("roots");
        let r = Roots::new(d.clone(), &[]);
        assert_eq!(r.resolve("a/b.txt").unwrap(), d.join("a/b.txt"));
        assert!(r.resolve("../escape.txt").is_err());
        assert!(r.resolve("/etc/hosts").is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc", d.join("link")).unwrap();
            assert!(r.resolve("link/hosts").is_err(), "심볼릭 링크로 밖에 나가지 못한다");
        }
        let extra = temp("extra");
        let r2 = Roots::new(d.clone(), std::slice::from_ref(&extra));
        assert!(r2.resolve(&extra.join("x").display().to_string()).is_ok()); // 임시 폴더는 대화 세션이 늘 연다 (/tmp 는 /private/tmp 로 풀려도 같다)
        let r3 = Roots::new(PathBuf::from("/nonexistent-cwd"), &temp_roots());
        assert!(r3.resolve("/tmp/xita-note.md").is_ok());
        assert!(r3.resolve(&std::env::temp_dir().join("x.md").display().to_string()).is_ok());
        assert!(r3.resolve("/etc/hosts").is_err());
        // 읽기는 허용 폴더 밖도 연다. 인증 정보를 막는 건 모드를 아는 권한 훅이다 (permissions 테스트)
        assert!(r.resolve_read("/etc/hosts").is_ok());
        assert!(r.resolve_read("~/.ssh/id_ed25519").is_ok());
        assert!(r.resolve_read("~/.xita/config.toml").is_ok());
    }

    /* 인증 정보는 도구가 막지 않는다 (2026-11-25): 어느 모드에서 거절하는지는 permissions 테스트가 본다. 도구는 위치만 알려 준다 */
    #[test]
    fn tools_do_not_block_credentials_the_permission_hook_decides() {
        let home = PathBuf::from(std::env::var("HOME").unwrap());
        let home = home.canonicalize().unwrap_or(home);
        // 홈 전체를 허용하면 도구는 인증 정보도 읽고 쓴다
        let r = Roots::new(temp("cred"), std::slice::from_ref(&home));
        for p in ["~/.ssh/id_new", "~/.xita/auth.toml", "~/.xita/daemon.token", "~/.xita/admob-token.json"] {
            assert!(r.resolve_read(p).is_ok() && r.resolve(p).is_ok(), "{p} 도구는 막지 않는다");
            assert!(r.secret_of(p).is_some(), "{p} 인증 정보 위치는 알려 준다");
        }
        for p in ["~/xita-probe-note.md", "~/.xita/config.toml"] {
            assert!(r.secret_of(p).is_none(), "{p} 는 인증 정보가 아니다");
        }
        // 허용 폴더 밖 쓰기는 위치를 돌려준다 (인증 파일이어도 — 열지 막을지는 권한 훅이 정한다)
        let r = Roots::new(temp("cred-out"), &[]);
        assert!(r.outside_write("~/.ssh/id_new").is_some());
        assert!(r.outside_write("a.txt").is_none());
    }

    /// 비밀 목록이 $XITA_HOME 을 따라간다 (기본 위치도 함께 막는다)
    #[test]
    fn the_secret_list_follows_xita_home() {
        let home = PathBuf::from("/home/owner");
        let moved = PathBuf::from("/srv/xita-home");
        for f in ["auth.toml", "daemon.token", "admob-token.json"] {
            assert_eq!(secret_in(&moved.join(f), &home, &moved), Some(moved.join(f)), "옮긴 홈의 {f}");
            assert_eq!(secret_in(&home.join(".xita").join(f), &home, &moved), Some(home.join(".xita").join(f)));
        }
        assert_eq!(secret_in(&moved.join("config.toml"), &home, &moved), None, "설정은 비밀이 아니다");
        assert_eq!(secret_in(&moved.join("memory/global/a.md"), &home, &moved), None, "기억은 열려야 한다");
        assert_eq!(secret_in(&home.join(".ssh/id_ed25519"), &home, &moved), Some(home.join(".ssh")));
    }

    #[test]
    fn paths_the_owner_mentions_are_granted() {
        let d = temp("granted");
        std::fs::create_dir_all(d.join("docs")).unwrap();
        std::fs::write(d.join("docs/plan.md"), "x").unwrap();
        let dir = d.join("docs").display().to_string();
        let msg = format!("`{dir}/plan.md` 를 보고 {dir}에 정리해, @{dir}/new.md 도 만들어. a/b 와 / 는 아님");
        let got = mentioned_paths(&msg);
        let docs = d.join("docs").canonicalize().unwrap();
        assert_eq!(got, vec![docs.join("plan.md"), docs.clone(), docs.join("new.md")]);
        let g = Arc::new(std::sync::RwLock::new(Vec::new()));
        let r = Roots::new(temp("cwd-elsewhere"), &[]).with_granted(g.clone());
        assert!(r.resolve(&docs.join("plan.md").display().to_string()).is_err());
        g.write().unwrap().push(docs.clone());
        assert!(r.resolve(&docs.join("plan.md").display().to_string()).is_ok());
        assert!(mentioned_paths("홈 ~/ 전체, 루트 / 는 열지 않는다").is_empty());
    }

    fn bench(d: &Path) -> Arc<Workbench> {
        Arc::new(Workbench::new(&d.join(".session")))
    }

    #[tokio::test]
    async fn write_read_edit_round_trip() {
        let d = temp("rw");
        let roots = Roots::new(d.clone(), &[]);
        let b = bench(&d);
        let w = WriteFile { roots: roots.clone(), bench: b.clone() };
        assert!(!w.execute(json!({"path": "n/a.txt", "content": "one\ntwo\ntwo\n"})).await.is_error);
        let rd = ReadFile { roots: roots.clone(), bench: b.clone() };
        let out = rd.execute(json!({"path": "n/a.txt", "offset": 2, "limit": 1})).await;
        assert!(
            out.content.starts_with("     2\ttwo\n") && out.content.contains("continue with offset 3"),
            "{}",
            out.content
        );
        let e = EditFile { roots: roots.clone(), bench: b.clone() };
        assert!(
            e.execute(json!({"path": "n/a.txt", "old_string": "two", "new_string": "2"})).await.is_error,
            "중복은 거부"
        );
        assert!(
            !e.execute(json!({"path": "n/a.txt", "old_string": "two", "new_string": "2", "replace_all": true}))
                .await
                .is_error
        );
        assert_eq!(std::fs::read_to_string(d.join("n/a.txt")).unwrap(), "one\n2\n2\n");
        let last = e.execute(json!({"path": "n/a.txt", "old_string": "one", "new_string": "1"})).await;
        assert!(last.content.contains("(+1 -1)") && last.content.contains("-one\n+1"), "diff: {}", last.content);
        assert!(rd.execute(json!({"path": "n"})).await.content.contains("a.txt"));
        std::fs::write(d.join("bin"), [0u8, 1, 2]).unwrap();
        assert!(rd.execute(json!({"path": "bin"})).await.is_error);
    }

    #[tokio::test]
    async fn shell_runs_in_cwd_without_secrets_and_times_out() {
        let d = temp("sh");
        let s = Shell { roots: Roots::new(d.clone(), &[]), bench: bench(&d), session_id: None };
        let ok = s.execute(json!({"command": "pwd; echo err >&2"})).await;
        assert!(
            !ok.is_error && ok.content.contains(&d.display().to_string()) && ok.content.contains("[stderr]\nerr"),
            "{}",
            ok.content
        );
        let fail = s.execute(json!({"command": "exit 3"})).await;
        assert!(fail.is_error && fail.content.starts_with("exit code 3"));
        let slow = s.execute(json!({"command": "sleep 5", "timeout_secs": 1})).await;
        assert!(slow.is_error && slow.content.contains("timed out"));
        assert!(secret_env("OPENAI_API_KEY") && secret_env("gh_token") && !secret_env("PATH"));
    }

    /* 셸 자식의 XITA_SESSION_ID (새, 2026-12-07): 세션이 정해 준 id 만 자식 env 에 들어간다. */
    #[tokio::test]
    async fn shell_child_sees_xita_session_id_when_set() {
        let d = temp("sh-sid");
        let s = Shell { roots: Roots::new(d.clone(), &[]), bench: bench(&d), session_id: Some("sess-42".into()) };
        let ok = s.execute(json!({"command": "echo sid=$XITA_SESSION_ID"})).await;
        assert!(!ok.is_error && ok.content.contains("sid=sess-42"), "{}", ok.content);
        // 안 정했으면 데몬 프로세스 env 를 그대로 물려받는다 (테스트 프로세스에 없으면 빈 값)
        let s2 = Shell { roots: Roots::new(d.clone(), &[]), bench: bench(&d), session_id: None };
        let expect = std::env::var("XITA_SESSION_ID").unwrap_or_default();
        let ok2 = s2.execute(json!({"command": "echo sid=[$XITA_SESSION_ID]"})).await;
        assert!(ok2.content.contains(&format!("sid=[{expect}]")), "{}", ok2.content);
    }
}

#[cfg(test)]
mod safety_tests {
    use super::*;

    #[tokio::test]
    async fn edits_need_a_fresh_read_and_can_be_rewound() {
        let d = std::env::temp_dir().join(format!("xita-fs-safety-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let d = d.canonicalize().unwrap();
        std::fs::write(d.join("a.txt"), "hello\n").unwrap();
        let roots = Roots::new(d.clone(), &[]);
        let b = Arc::new(Workbench::new(&d.join(".session")));
        let e = EditFile { roots: roots.clone(), bench: b.clone() };
        let w = WriteFile { roots: roots.clone(), bench: b.clone() };
        let r = ReadFile { roots: roots.clone(), bench: b.clone() };
        let edit = json!({"path": "a.txt", "old_string": "hello", "new_string": "hi"});
        assert!(e.execute(edit.clone()).await.content.contains("read it with read_file first"));
        assert!(w.execute(json!({"path": "a.txt", "content": "x"})).await.is_error, "덮어쓰기도 읽은 뒤에만");
        r.execute(json!({"path": "a.txt"})).await;
        std::fs::write(d.join("a.txt"), "hello world\n").unwrap();
        // 같은 크기·같은 초 안의 변경도 잡히도록 크기를 바꿨다
        assert!(e.execute(edit.clone()).await.content.contains("changed since"));
        r.execute(json!({"path": "a.txt"})).await;
        b.checkpoints.set_turn(1);
        assert!(!e.execute(edit.clone()).await.is_error);
        assert!(
            !e.execute(json!({"path": "a.txt", "old_string": "hi", "new_string": "yo"})).await.is_error,
            "직접 고친 뒤엔 다시 안 읽어도 된다"
        );
        assert!(!w.execute(json!({"path": "new.txt", "content": "n"})).await.is_error, "새 파일은 바로");
        b.checkpoints.rewind(None).unwrap();
        assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "hello world\n");
        assert!(!d.join("new.txt").exists());
    }

    #[tokio::test]
    async fn background_job_runs_and_reports_output() {
        let d = std::env::temp_dir();
        let b = Arc::new(Workbench::new(&d.join("xita-job-session")));
        let s = Shell { roots: Roots::new(d.clone(), &[]), bench: b.clone(), session_id: None };
        let started = s.execute(json!({"command": "echo first; sleep 0.3; echo second", "background": true})).await;
        assert!(started.content.contains("started background job 1"), "{}", started.content);
        let out = crate::jobs::JobOutput { bench: b.clone() };
        let mut seen = String::new();
        for _ in 0..20 {
            let o = out.execute(json!({"id": 1, "wait_secs": 1})).await.content;
            seen.push_str(&o);
            if o.contains("exit code 0") {
                break;
            }
        }
        assert!(seen.contains("first") && seen.contains("second") && seen.contains("exit code 0"), "{seen}");
        let again = out.execute(json!({"id": 1})).await.content;
        assert!(again.contains("(no new output)"), "{again}");
        let long = s.execute(json!({"command": "sleep 30", "background": true})).await;
        assert!(long.content.contains("job 2"));
        let k = crate::jobs::JobKill { bench: b.clone() };
        assert!(k.execute(json!({"id": 2})).await.content.contains("stopped"));
    }
}
