//! 클립보드: 그림 읽기와 글 복사 (새 의존성 없음).
//! macOS 는 `osascript`·`pbcopy`, 리눅스는 Wayland `wl-paste`·`wl-copy`, X11 `xclip`(글은 `xsel` 도) 을 부른다.

use std::io::{Read as _, Write as _};
use std::process::{Command, Stdio};
use std::time::Duration;

use xita_harness::tr;

/// 클립보드 도구가 답하기를 기다리는 시간 (클립보드를 쥔 앱이 응답하지 않으면 끊는다)
const WAIT: Duration = Duration::from_secs(3);

/*
 * 변경 전 정책: TUI 입력은 글만 받았다 (Cmd+V 는 터미널이 글만 붙여 넣는다).
 * 변경 후 정책: Ctrl+V 를 누르면 클립보드에 든 그림(스크린샷·복사한 이미지)을 PNG 로 읽어 다음 메시지에 붙인다.
 * 변경 이유: 화면 캡처를 바로 보여 주며 묻게 (사용자 요청 — 클립보드 그림 첨부).
 * 영향 범위: TUI Ctrl+V. 클립보드에 그림이 없으면 안내만 띄운다. macOS 가 아니면 쓸 수 없다고 알린다.
 */
/* 리눅스 클립보드 그림 (변경, 2026-11-15)
 * 변경 전 정책: macOS 가 아니면 "clipboard images need macOS" 로 끝났다.
 * 변경 후 정책: 리눅스(그 밖의 유닉스)는 그래픽 세션을 보고 Wayland(`wl-paste`) → X11(`xclip`) 차례로 클립보드 형식 목록을 읽어
 *   image/png 를, 없으면 다른 image 형식을 받는다. 도구마다 3초가 넘으면 끊는다. 그래픽 세션이 아니면(SSH 등) 그렇다고,
 *   도구가 하나도 없으면 무엇을 깔아야 하는지 알린다. macOS 는 그대로 `osascript`.
 * 변경 이유: 리눅스에서도 클립보드 그림을 붙이게 (소유자 2026-11-15).
 * 영향 범위: TUI Ctrl+V 의 그림 읽기. 큰 그림 줄이기는 attach (리눅스는 ImageMagick).
 */
pub fn image() -> Result<Vec<u8>, String> {
    if cfg!(target_os = "macos") {
        return mac_image();
    }
    let sessions = sessions(env_set("WAYLAND_DISPLAY"), env_set("DISPLAY"));
    if sessions.is_empty() {
        return Err(tr!(
            "그래픽 세션이 아니라 클립보드 그림을 읽을 수 없습니다 (SSH 접속 등)",
            "no graphical session here, so there is no clipboard image to read (SSH?)"
        ));
    }
    let mut found_tool = false;
    for s in sessions {
        let (tool, list) = match s {
            Session::Wayland => ("wl-paste", vec!["--list-types"]),
            Session::X11 => ("xclip", vec!["-selection", "clipboard", "-target", "TARGETS", "-out"]),
        };
        let types = match capture(tool, &list, WAIT) {
            Ok(out) => String::from_utf8_lossy(&out).into_owned(),
            Err(Run::Missing) => continue,
            Err(Run::Failed) => {
                // 도구는 있는데 클립보드가 비었거나 형식 목록을 못 줬다
                found_tool = true;
                continue;
            }
        };
        found_tool = true;
        let Some(mime) = pick_image_type(&types) else { continue };
        let get = match s {
            Session::Wayland => vec!["--no-newline", "--type", mime.as_str()],
            Session::X11 => vec!["-selection", "clipboard", "-target", mime.as_str(), "-out"],
        };
        if let Ok(bytes) = capture(tool, &get, WAIT)
            && !bytes.is_empty()
        {
            return Ok(bytes);
        }
    }
    if !found_tool {
        return Err(tr!(
            "리눅스에서 클립보드 그림을 읽으려면 wl-clipboard(wl-paste, Wayland) 또는 xclip(X11) 이 필요합니다",
            "reading clipboard images on Linux needs wl-clipboard (wl-paste, Wayland) or xclip (X11)"
        ));
    }
    Err(tr!("클립보드에 그림이 없습니다", "no image in the clipboard"))
}

fn mac_image() -> Result<Vec<u8>, String> {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let path = std::env::temp_dir().join(format!("xita-clip-{}-{n}.png", std::process::id()));
    let script = format!(
        "set f to (open for access POSIX file \"{}\" with write permission)\n\
         try\n  set eof f to 0\n  write (the clipboard as «class PNGf») to f\n  close access f\n\
         on error errMsg\n  close access f\n  error errMsg\nend try",
        path.display()
    );
    let out =
        Command::new("osascript").arg("-e").arg(&script).stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
    let bytes = std::fs::read(&path).unwrap_or_default();
    let _ = std::fs::remove_file(&path);
    if !out.status.success() || bytes.is_empty() {
        return Err(tr!("클립보드에 그림이 없습니다", "no image in the clipboard"));
    }
    Ok(bytes)
}

/* 리눅스 클립보드 글 복사 (변경, 2026-11-15 — tui 에서 옮김)
 * 변경 전 정책: 고른 글 복사는 `pbcopy` 만 불러 macOS 가 아니면 늘 실패했다.
 * 변경 후 정책: macOS 는 그대로 `pbcopy`. 리눅스는 그래픽 세션을 보고 `wl-copy`(Wayland) → `xclip`·`xsel`(X11) 차례로 하나가 받을 때까지.
 * 변경 이유: 리눅스 클립보드 작업 (소유자 2026-11-15) — 그림 붙이기와 같은 도구로 복사도 되게.
 * 영향 범위: TUI 의 고른 글 복사. 그래픽 세션이 없으면(SSH 등) 전처럼 실패로 알린다.
 */
pub fn copy_text(text: &str) -> bool {
    let cmds = if cfg!(target_os = "macos") {
        vec![("pbcopy", vec![])]
    } else {
        copy_commands(&sessions(env_set("WAYLAND_DISPLAY"), env_set("DISPLAY")))
    };
    cmds.iter().any(|(cmd, args)| pipe_in(cmd, args, text))
}

/// OSC 52 로 보낼 base64 의 최대 길이. 받는 터미널마다 한도가 달라 넘으면 버리거나 남은 글을 화면에 찍으므로
/// 아주 큰 선택은 보내지 않는다 (그때는 이 기계 클립보드에만 들어간다)
const OSC52_MAX: usize = 1 << 20;

/* 원격 터미널 복사 (OSC 52, 변경 2026-11-15)
 * 변경 전 정책: 고른 글은 xita 가 도는 기계의 클립보드(pbcopy 등)에만 넣었다.
 * 변경 후 정책: 그와 함께 표준 OSC 52(`ESC ] 52 ; c ; <base64> BEL`)를 터미널로 내보내, 화면을 그리는 쪽(SSH 클라이언트·tmux·
 *   원격 터미널 앱·브라우저 터미널)이 자기 기기 클립보드에 넣게 한다. base64 가 OSC52_MAX 를 넘으면 보내지 않는다.
 * 변경 이유: SSH 로 접속한 머신에서 xita 를 띄우면 드래그 복사가 그 머신 클립보드에만 들어가, 보고 있는 기기에서 붙여 넣을 수 없었다 (소유자 2026-11-15).
 * 영향 범위: TUI 의 고른 글 복사. OSC 52 를 모르는 터미널은 무시하고, 지원하는 로컬 터미널은 같은 글을 한 번 더 넣는다.
 */
pub fn osc52(text: &str) -> Option<String> {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(text);
    (b64.len() <= OSC52_MAX).then(|| format!("\x1b]52;c;{b64}\x07"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Session {
    Wayland,
    X11,
}

fn env_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty())
}

/// 쓸 그래픽 세션 차례 (XWayland 면 둘 다 있다 — Wayland 를 먼저)
fn sessions(wayland: bool, x11: bool) -> Vec<Session> {
    let mut v = Vec::new();
    if wayland {
        v.push(Session::Wayland);
    }
    if x11 {
        v.push(Session::X11);
    }
    v
}

/// 클립보드 형식 목록에서 받을 그림 형식: image/png 가 있으면 그것, 없으면 처음 나온 image/*
fn pick_image_type(types: &str) -> Option<String> {
    let list: Vec<&str> = types.lines().map(str::trim).filter(|t| !t.is_empty()).collect();
    list.iter()
        .find(|t| t.eq_ignore_ascii_case("image/png"))
        .or_else(|| list.iter().find(|t| t.to_ascii_lowercase().starts_with("image/")))
        .map(|t| t.to_string())
}

fn copy_commands(sessions: &[Session]) -> Vec<(&'static str, Vec<&'static str>)> {
    let mut v = Vec::new();
    for s in sessions {
        match s {
            Session::Wayland => v.push(("wl-copy", vec![])),
            Session::X11 => {
                v.push(("xclip", vec!["-selection", "clipboard", "-in"]));
                v.push(("xsel", vec!["--clipboard", "--input"]));
            }
        }
    }
    v
}

#[derive(Debug, PartialEq, Eq)]
enum Run {
    /// 그 명령이 없다
    Missing,
    /// 실패했거나 시간 안에 끝나지 않았다
    Failed,
}

/// 명령의 표준 출력 (stdin 은 막고 stderr 는 버린다). `wait` 가 넘으면 끊는다
fn capture(cmd: &str, args: &[&str], wait: Duration) -> Result<Vec<u8>, Run> {
    let mut child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { Run::Missing } else { Run::Failed })?;
    let Some(mut out) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(Run::Failed);
    };
    // 큰 그림은 파이프를 채우므로 따로 읽는다 (안 읽고 기다리면 서로 멈춘다)
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = tx.send(out.read_to_end(&mut buf).map(|_| buf));
    });
    match rx.recv_timeout(wait) {
        Ok(Ok(bytes)) => match child.wait() {
            Ok(s) if s.success() => Ok(bytes),
            _ => Err(Run::Failed),
        },
        _ => {
            let _ = child.kill();
            let _ = child.wait();
            Err(Run::Failed)
        }
    }
}

/// 명령의 표준 입력으로 글을 넣는다 (출력은 버린다). 받았으면 true
fn pipe_in(cmd: &str, args: &[&str], text: &str) -> bool {
    let Ok(mut child) =
        Command::new(cmd).args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
    else {
        return false;
    };
    // 다 쓰고 닫아야(drop) 도구가 끝을 안다
    let ok = child.stdin.take().is_some_and(|mut i| i.write_all(text.as_bytes()).is_ok());
    child.wait().is_ok_and(|s| s.success()) && ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_first_then_x11() {
        assert_eq!(sessions(true, true), [Session::Wayland, Session::X11], "XWayland: Wayland 먼저");
        assert_eq!(sessions(false, true), [Session::X11]);
        assert!(sessions(false, false).is_empty(), "그래픽 세션 없음 (SSH)");
        let tools: Vec<&str> = copy_commands(&sessions(true, true)).into_iter().map(|(c, _)| c).collect();
        assert_eq!(tools, ["wl-copy", "xclip", "xsel"]);
    }

    #[test]
    fn picks_png_then_any_image() {
        assert_eq!(pick_image_type("TARGETS\ntext/plain\nimage/jpeg\nimage/png\n").as_deref(), Some("image/png"));
        assert_eq!(pick_image_type("text/plain\r\n  image/jpeg \r\n").as_deref(), Some("image/jpeg"));
        assert_eq!(pick_image_type("UTF8_STRING\ntext/plain"), None, "글만 있으면 그림 없음");
        assert_eq!(pick_image_type(""), None);
    }

    #[test]
    fn capture_reports_missing_failed_and_timeout() {
        let w = Duration::from_secs(5);
        assert_eq!(capture("xita-no-such-clipboard-tool", &[], w), Err(Run::Missing));
        assert_eq!(capture("sh", &["-c", "printf abc"], w), Ok(b"abc".to_vec()));
        assert_eq!(capture("sh", &["-c", "exit 3"], w), Err(Run::Failed));
        let t = std::time::Instant::now();
        assert_eq!(
            capture("sh", &["-c", "sleep 5"], Duration::from_millis(200)),
            Err(Run::Failed),
            "시간이 넘으면 끊는다"
        );
        assert!(t.elapsed() < Duration::from_secs(3));
        // 파이프보다 큰 출력도 다 받는다 (서로 기다리며 멈추지 않는다)
        let big = capture("sh", &["-c", "head -c 1000000 /dev/zero"], w).unwrap();
        assert_eq!(big.len(), 1_000_000);
        assert!(pipe_in("sh", &["-c", "cat >/dev/null"], "글"));
        assert!(!pipe_in("xita-no-such-clipboard-tool", &[], "글"));
    }

    #[test]
    fn osc52_carries_utf8_and_skips_huge_selections() {
        use base64::Engine as _;
        let seq = osc52("한글 abc\n둘째 줄").unwrap();
        let body = seq.strip_prefix("\x1b]52;c;").and_then(|s| s.strip_suffix('\x07')).expect("ESC ] 52 ; c ; … BEL");
        let back = base64::engine::general_purpose::STANDARD.decode(body).unwrap();
        assert_eq!(String::from_utf8(back).unwrap(), "한글 abc\n둘째 줄");
        // base64 는 3바이트마다 4글자: 한도 바로 밑은 보내고 넘으면 보내지 않는다
        assert!(osc52(&"a".repeat(OSC52_MAX / 4 * 3)).is_some());
        assert!(osc52(&"a".repeat(OSC52_MAX / 4 * 3 + 1)).is_none());
    }

    /// 실제 X11 클립보드 (리눅스 컨테이너에서 Xvfb·xclip 을 띄우고 `--ignored` 로 돌린다)
    #[test]
    #[ignore = "needs an X11 display with xclip (run in the Linux test container)"]
    fn reads_a_png_from_the_x11_clipboard() {
        let png = std::env::var("XITA_CLIP_TEST_PNG").expect("XITA_CLIP_TEST_PNG");
        let ok = Command::new("xclip")
            .args(["-selection", "clipboard", "-target", "image/png", "-in", &png])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "xclip could not take the clipboard");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(image().unwrap(), std::fs::read(&png).unwrap());
        assert!(copy_text("복사한 글"));
        std::thread::sleep(Duration::from_millis(300));
        let back = capture("xclip", &["-selection", "clipboard", "-out"], WAIT).unwrap();
        assert_eq!(String::from_utf8(back).unwrap(), "복사한 글");
    }
}
