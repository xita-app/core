//! 데몬의 턴 워커 감독·중계 (turn-cli-worker 계획 작업 3).
//!
//! `[turn] worker = true` 면 채팅 턴을 데몬 내부 하네스 대신 별도 `xita turn-worker` 프로세스로 돌린다.
//! 데몬은 워커를 detached로 띄우고(데몬 재시작에 죽지 않음), 이벤트 NDJSON 파일을 tail해 웹 SSE로 중계하며,
//! 승인/질문/steer/cancel을 워커의 unix socket으로 전달한다. 모델 세션 로그는 워커가 남긴다(정본).
//!
//! What the model sees: 워커의 Runner::turn과 동일. Token/KV Cache effect: 없음.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use crate::Live;

/// 살아있는 워커의 제어·이벤트 경로와 PID. 재시작 복구가 이걸로 재연결한다(작업 4).
#[derive(Clone)]
pub struct WorkerHandle {
    pub control: PathBuf,
    pub events: PathBuf,
    pub pid: u32,
}

impl WorkerHandle {
    /// 제어 메시지 한 줄을 워커 소켓으로 보낸다. 성공하면 true.
    pub async fn send_control(&self, msg: Value) -> bool {
        let Ok(mut sock) = UnixStream::connect(&self.control).await else { return false };
        let line = format!("{msg}\n");
        sock.write_all(line.as_bytes()).await.is_ok()
    }
}

/// 데몬 옆의 xita 바이너리 (앱 번들 Helpers/xita). 테스트는 `XITA_WORKER_BIN`으로 경로를 준다.
fn xita_bin() -> PathBuf {
    if let Ok(p) = std::env::var("XITA_WORKER_BIN") {
        return PathBuf::from(p);
    }
    std::env::current_exe().ok().map(|p| p.with_file_name("xita")).unwrap_or_else(|| PathBuf::from("xita"))
}

/// 워커를 detached로 띄운다. 세션 폴더에 events/control 파일을 둔다. `home`은 데몬의 XITA_HOME(워커가 같은 홈을 쓰게).
/// `terminal` = 턴을 보낸 터미널의 식별 변수. 워커가 훅 환경에만 넣도록 `XITA_CLIENT_TERMINAL` 로 넘긴다 (kit.rs 주석).
pub fn spawn(
    home: &std::path::Path,
    session_dir: &std::path::Path,
    session_id: &str,
    input: &str,
    images: &[xita_llm::Image],
    sel: &xita_harness::Selection,
    terminal: &xita_harness::kit::TerminalEnv,
) -> Result<WorkerHandle, String> {
    let events = session_dir.join("turn-events.ndjson");
    // 소켓은 짧은 경로로 — unix sockaddr_un SUN_LEN(104자) 제한. 세션 폴더가 길면 바인드가 실패한다.
    let control = PathBuf::from(format!("/tmp/xita-turn-{session_id}.sock"));
    let _ = std::fs::remove_file(&events);
    let _ = std::fs::remove_file(&control);
    let _ = std::fs::remove_file(events.with_file_name(ANSWERED_FILE));
    let mut cmd = std::process::Command::new(xita_bin());
    // 그림은 인자가 아니라 세션 폴더의 파일로 넘긴다 (인자 길이 한도·ps 노출). 워커가 읽고 지운다.
    let images_file = if images.is_empty() {
        None
    } else {
        let path = session_dir.join("turn-images.json");
        let text = serde_json::to_string(images).map_err(|e| format!("worker images: {e}"))?;
        std::fs::write(&path, text).map_err(|e| format!("worker images: {e}"))?;
        Some(path)
    };
    cmd.env("XITA_HOME", home)
        .arg("turn-worker")
        .arg("--session")
        .arg(session_id)
        .arg("--input")
        .arg(input)
        .arg("--events")
        .arg(&events)
        .arg("--control")
        .arg(&control)
        .arg("--provider")
        .arg(&sel.provider)
        .arg("--model")
        .arg(&sel.model)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(
            std::fs::File::create(session_dir.join("worker-stderr.log"))
                .map(std::process::Stdio::from)
                .unwrap_or(std::process::Stdio::null()),
        );
    if let Some(e) = sel.effort {
        cmd.arg("--effort").arg(e.as_str());
    }
    if let Some(p) = &images_file {
        cmd.arg("--images").arg(p);
    }
    if terminal.is_empty() {
        cmd.env_remove(xita_harness::kit::CLIENT_TERMINAL_VAR);
    } else {
        cmd.env(xita_harness::kit::CLIENT_TERMINAL_VAR, serde_json::to_string(terminal).unwrap_or_default());
    }
    // 데몬과 별도 세션으로 — 데몬 재시작(터미널 신호)이 워커를 죽이지 않는다.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let child = cmd.spawn().map_err(|e| format!("worker spawn: {e}"))?;
    Ok(WorkerHandle { control, events, pid: child.id() })
}

/// 이벤트 파일을 tail해 비종료 이벤트를 중계하고, 종료 이벤트(summary/error)를 반환한다.
/// 워커가 크래시해 summary 없이 죽으면 PID 감시로 보정해 Err를 낸다.
/// `skip` 바이트(재시작 복구가 [`prescan`] 으로 이미 읽은 앞부분)는 중계하지 않는다.
/*
 * 앞부분 건너뛰기·기동 대기 (변경, 2026-12-05)
 * 변경 전 정책: (1) 재시작 복구도 파일 처음부터 읽어 그 턴의 지난 이벤트(글 조각·도구 줄)를 전부 지켜보기로 다시 방송했다.
 *   이미 붙은 화면은 중복으로 그렸고, 1024개를 넘으면 lagged 로 실시간 표시가 끊겼다. (2) 이벤트 파일이 2초 안에 안 생기면
 *   오류로 끝내 데몬이 손잡이·레지스트리를 버렸고, 계속 도는 워커가 잠금을 쥔 채 영구 409 가 났다.
 * 변경 후 정책: (1) 복구는 [`prescan`] 으로 앞부분에서 카드·handoff 만 되살리고, tail 은 그 뒤부터 중계한다.
 *   (2) 파일이 없으면 워커가 살아 있는 동안 계속 기다리고, 워커가 죽었을 때만 오류다.
 * 변경 이유: 사용자 2026-12-05 — 재시작마다 다른 경로로 끊김, 근본 점검 (감사 D1·D7).
 * 영향 범위: 워커 턴의 이벤트 중계. 새 턴(`skip=0`)의 중계 내용은 같다.
 */
pub async fn tail<F: Fn(String, Value)>(handle: &WorkerHandle, skip: u64, relay: F) -> Result<(String, Value), String> {
    use tokio::io::AsyncSeekExt;
    let mut file = loop {
        match tokio::fs::File::open(&handle.events).await {
            Ok(h) => break h,
            Err(_) if pid_alive(handle.pid) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
            Err(_) => return Err("worker exited before writing events".into()),
        }
    };
    let mut pos = skip;
    let mut buf = String::new();
    loop {
        file.seek(std::io::SeekFrom::Start(pos)).await.map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(&mut file);
        loop {
            buf.clear();
            let n = reader.read_line(&mut buf).await.map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            pos += n as u64;
            let line = buf.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
            let name = v["type"].as_str().unwrap_or("event").to_string();
            if name == "summary" || name == "error" {
                return Ok((name, v));
            }
            relay(name, v);
        }
        if !pid_alive(handle.pid) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            file.seek(std::io::SeekFrom::Start(pos)).await.ok();
            let mut reader = BufReader::new(&mut file);
            loop {
                buf.clear();
                let Ok(n) = reader.read_line(&mut buf).await else { break };
                if n == 0 {
                    break;
                }
                let line = buf.trim();
                if line.is_empty() {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(line) {
                    let name = v["type"].as_str().unwrap_or("event").to_string();
                    if name == "summary" || name == "error" {
                        return Ok((name, v));
                    }
                    relay(name, v);
                }
            }
            return Err("worker exited without summary".into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    }
}

/// 재시작 복구용: 이벤트 파일에서 끝(summary·error) 앞까지의 완결된 줄과 그 바이트 수. 그 뒤는 [`tail`] 이 `skip` 으로 이어 읽는다.
pub fn prescan(handle: &WorkerHandle) -> (Vec<(String, Value)>, u64) {
    // 바이트로 읽는다: 워커가 줄을 쓰는 중이라 끝이 잘린 글자가 있어도 앞의 완결된 줄은 읽는다
    let bytes = std::fs::read(&handle.events).unwrap_or_default();
    let mut out = vec![];
    let mut used = 0u64;
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        if line.last() != Some(&b'\n') {
            break;
        }
        let v = serde_json::from_slice::<Value>(line).ok();
        let name = v.as_ref().and_then(|v| v["type"].as_str()).unwrap_or("event").to_string();
        if name == "summary" || name == "error" {
            break;
        }
        used += line.len() as u64;
        if let Some(v) = v {
            out.push((name, v));
        }
    }
    (out, used)
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        /*
         * 변경 전 정책: kill(pid, 0) 만으로 생존을 판정했다. 데몬이 띄운 워커는 Child를 거두지 않아(drop),
         *   SIGKILL·크래시로 죽으면 좀비로 남아 kill(0) 이 계속 성공 — 요약 없이 죽은 워커의 tail 이
         *   영원히 안 끝나 세션 잠금이 안 풀리고 새 턴이 409 를 받았다.
         * 변경 후 정책: waitpid(WNOHANG) 로 우리 자식의 좀비를 거두며 죽음을 판정한다. 거둬들였으면 죽음,
         *   아직 돌면(0) 생존, 우리 자식이 아니면(ECHILD — 재시작 복구로 이전 데몬이 띄운 워커) kill(0) 으로 판정.
         * 변경 이유: 취소 에스컬레이션(SIGTERM→SIGKILL) 뒤 잠금 해제 경로가 좀비에 막히는 결함 (2026-12-04, 사망 경로 테스트에서 발견).
         * 영향 범위: 워커 pid 판정 전부(tail 사망 감지·cancel 에스컬레이션·레지스트리 정리). 워커 외의 자식은
         *   pid_alive 를 쓰지 않아 무영향.
         */
        unsafe {
            let mut status: i32 = 0;
            let r = libc::waitpid(pid as i32, &mut status, libc::WNOHANG);
            if r == pid as i32 {
                return false;
            }
            if r == 0 {
                return true;
            }
            libc::kill(pid as i32, 0) == 0
        }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// cancel 제어를 워커로 보낸다. cancel 이 안 먹혀 워커가 안 죽으면(행 모델 요청 등) 강제 종료해 세션 잠금을 푼다.
pub async fn cancel(handle: &WorkerHandle) -> bool {
    let sent = handle.send_control(json!({"type": "cancel"})).await;
    /*
     * 변경 전 정책: cancel 제어만 보내고 끝냈다. 워커가 취소 불가 상태(행 요청)면 계속 살아 세션 잠금을 쥐어 409 가 계속 났다.
     * 변경 후 정책: 정상 취소를 잠깐 기다린 뒤, 아직 살아있으면 SIGTERM→SIGKILL 로 강제 종료한다. tail 이 사망을 감지해 잠금을 푼다.
     * 변경 이유: 멈춘 워커가 데몬 재시작에도 살아남아 세션을 영원히 잠금 (소유자 409 지적 2026-12-04).
     * 영향 범위: 사용자가 취소를 누른 워커 턴. 정상 취소가 먹히면 강제 종료는 일어나지 않는다.
     */
    for _ in 0..50 {
        if !pid_alive(handle.pid) {
            return sent;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    #[cfg(unix)]
    unsafe {
        libc::kill(handle.pid as i32, libc::SIGTERM);
    }
    for _ in 0..20 {
        if !pid_alive(handle.pid) {
            return sent;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    #[cfg(unix)]
    unsafe {
        libc::kill(handle.pid as i32, libc::SIGKILL);
    }
    sent
}

/// 워커 바이너리가 준비됐나 (없으면 in-daemon 폴백). 기본 on 전환의 안전장치.
pub fn available() -> bool {
    xita_bin().is_file()
}

/// 세션 턴 flock이 이미 잡혀 있는지 논블로킹으로 확인한다. 데몬 재시작 뒤 추적 못 하는
/// 멈춘 워커가 잠금을 쥐고 있으면 새 턴이 조용히 멈추므로, 먼저 거절(409)하는 데 쓴다.
pub fn turn_lock_held(session_dir: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let Ok(f) = std::fs::OpenOptions::new().write(true).open(session_dir.join("turn.lock")) else {
            return false;
        };
        let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
            false
        } else {
            true
        }
    }
    #[cfg(not(unix))]
    {
        let _ = session_dir;
        false
    }
}

/// 워커 레지스트리 파일 ($XITA_HOME/workers/<sid>.json). 데몬 재시작이 생존 워커를 찾는 데 쓴다(작업 4).
pub fn registry_path(home: &std::path::Path, sid: &str) -> PathBuf {
    home.join("workers").join(format!("{sid}.json"))
}

/// 레지스트리에 적는 턴 정보: 사용자 말·시작 시각(epoch ms)·보낸 화면·그림 수
pub struct TurnInfo<'a> {
    pub input: &'a str,
    pub t: u64,
    pub origin: &'a Option<String>,
    pub images: usize,
}

/* 레지스트리에 보낸 화면·그림 수 (변경, 2026-12-05)
 * 변경 전 정책: pid·경로·사용자 말·시각만 적어, 재시작 복구 턴은 origin 이 null·그림 0 으로 보였다. 턴을 보낸 화면은
 *   다시 붙은 턴이 자기 것인지 몰랐다(데스크탑은 같은 origin 을 거르는데 null 이라 남의 턴처럼 그렸다).
 * 변경 후 정책: origin·images 도 적고 복구가 그대로 쓴다. 옛 레지스트리는 null·0 으로 읽는다.
 * 변경 이유: 사용자 2026-12-05 근본 점검 (감사 D3).
 * 영향 범위: 워커 레지스트리 파일 형식(필드 추가)과 복구 턴의 watch/turn·이벤트 origin. */
pub fn write_registry(home: &std::path::Path, sid: &str, handle: &WorkerHandle, turn: &TurnInfo<'_>) {
    let p = registry_path(home, sid);
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let v = json!({
        "pid": handle.pid, "events": handle.events, "control": handle.control,
        "input": turn.input, "t": turn.t, "origin": turn.origin, "images": turn.images,
    });
    let _ = std::fs::write(p, v.to_string());
}

/// 답을 받은 카드 id 를 적는 파일 (이벤트 파일 옆). 재시작 복구가 이미 답한 카드를 다시 열지 않게 한다.
const ANSWERED_FILE: &str = "turn-answered";

/* 답한 카드 기록 (새, 2026-12-05)
 * 변경 전 정책: 답했다는 사실은 데몬 메모리(OpenCards)에만 있었다. 재시작 복구가 이벤트 파일을 다시 읽으면 도구 결과가 아직 없는
 *   카드(승인을 보냈고 도구가 도는 중)를 다시 열어, 화면에 유령 카드가 떴다.
 * 변경 후 정책: 답이 받아지면 그 id 를 세션 폴더 파일에 한 줄 적고, 복구는 그 id 의 카드를 열지 않는다. 새 턴을 띄울 때 지운다.
 * 변경 이유: 사용자 2026-12-05 근본 점검 (감사 D2).
 * 영향 범위: 워커 턴의 answer·approve 와 재시작 복구의 카드 다시 보내기. */
pub fn note_answered(handle: &WorkerHandle, id: &str) {
    use std::io::Write;
    if let Ok(mut f) =
        std::fs::OpenOptions::new().create(true).append(true).open(handle.events.with_file_name(ANSWERED_FILE))
    {
        let _ = writeln!(f, "{id}");
    }
}

pub fn answered_ids(handle: &WorkerHandle) -> std::collections::HashSet<String> {
    std::fs::read_to_string(handle.events.with_file_name(ANSWERED_FILE))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// 워커가 세션 잠금을 잡기 전 기동(설정·provider 연결)에 쓰는 여유. 이 안에서는 잠금이 없어도 산 것으로 본다
const LOCK_GRACE_MS: u64 = 60_000;

pub fn clear_registry(home: &std::path::Path, sid: &str) {
    let _ = std::fs::remove_file(registry_path(home, sid));
}

/// 이 워커(pid)의 레지스트리를 모두 지운다 (handoff 로 옛·새 id 둘에 적혀 있을 수 있다)
pub fn clear_registry_pid(home: &std::path::Path, pid: u32) {
    let Ok(rd) = std::fs::read_dir(home.join("workers")) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let same = std::fs::read_to_string(&p)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .is_some_and(|v| v["pid"].as_u64() == Some(u64::from(pid)));
        if same {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// 레지스트리 항목 (재시작 복구용).
pub struct RegistryEntry {
    pub sid: String,
    pub handle: WorkerHandle,
    pub input: String,
    pub t: u64,
    pub origin: Option<String>,
    pub images: usize,
}

/// 살아있는 워커의 레지스트리 항목들. 죽은 워커 항목은 지운다.
pub fn live_registrations(home: &std::path::Path) -> Vec<RegistryEntry> {
    let dir = home.join("workers");
    let Ok(rd) = std::fs::read_dir(&dir) else { return vec![] };
    let mut out = vec![];
    for e in rd.flatten() {
        let path = e.path();
        let Ok(txt) = std::fs::read_to_string(&path) else { continue };
        let Ok(v) = serde_json::from_str::<Value>(&txt) else { continue };
        let sid = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let pid = v["pid"].as_u64().unwrap_or(0) as u32;
        let handle = WorkerHandle {
            pid,
            events: PathBuf::from(v["events"].as_str().unwrap_or_default()),
            control: PathBuf::from(v["control"].as_str().unwrap_or_default()),
        };
        let t = v["t"].as_u64().unwrap_or(0);
        /* pid 재사용 거르기 (변경, 2026-12-05)
         * 변경 전 정책: kill(pid,0) 이 성공하면 산 워커로 봤다. 워커가 죽은 뒤 같은 pid 를 다른 프로세스가 쓰면 영원히 산 것으로 보여
         *   세션이 영구 busy·409 였고, 취소의 SIGKILL 이 남의 프로세스로 갈 수 있었다.
         * 변경 후 정책: 기동 여유(LOCK_GRACE_MS)가 지났으면 그 세션 폴더의 턴 잠금(워커가 턴 내내 쥔다)이 잡혀 있어야 산 것으로 본다.
         * 변경 이유: 사용자 2026-12-05 근본 점검 (감사 D6).
         * 영향 범위: 재시작 복구·세션 열기의 생존 워커 판정. 정상 워커는 잠금을 쥐고 있어 그대로다. */
        let started_long_ago = now_ms().saturating_sub(t) > LOCK_GRACE_MS;
        let lock_free = handle.events.parent().is_some_and(|d| !turn_lock_held(d));
        let alive = pid != 0 && pid_alive(pid);
        if !alive || (started_long_ago && lock_free) {
            // 워커를 잊는 판정은 흔적을 남긴다 (2026-12-10: 재시작 뒤 화면이 턴을 놓친 원인을 남은 기록으로 가리려고)
            log(&format!("worker registry dropped: session {sid} pid {pid} alive={alive} lock_free={lock_free}"));
            let _ = std::fs::remove_file(&path);
            continue;
        }
        out.push(RegistryEntry {
            sid,
            handle,
            input: v["input"].as_str().unwrap_or_default().to_string(),
            t,
            origin: v["origin"].as_str().map(str::to_string),
            images: v["images"].as_u64().unwrap_or(0) as usize,
        });
    }
    out
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// 워커 붙기·잊기 기록 한 줄 (데몬 stderr = xitad.err.log). 앞에 UTC 시각을 붙인다
pub fn log(msg: &str) {
    let ms = now_ms();
    let s = ms / 1000;
    eprintln!("{:02}:{:02}:{:02}.{:03}Z xitad {msg}", (s / 3600) % 24, (s / 60) % 60, s % 60, ms % 1000);
}

/// Live의 워커 손잡이를 꺼낸다 (없으면 None).
pub fn handle(live: &Arc<Live>) -> Option<WorkerHandle> {
    live.worker.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancel_escalates_to_kill_when_worker_ignores_cancel() {
        // 제어 소켓이 없어 정상 취소가 안 먹히는 프로세스를 띄워, cancel 이 강제 종료로 세션을 푸는지 확인한다.
        let mut child = std::process::Command::new("sleep").arg("300").spawn().unwrap();
        let handle = WorkerHandle {
            pid: child.id(),
            events: std::env::temp_dir().join(format!("xita-cancel-test-{}.ndjson", child.id())),
            control: std::env::temp_dir().join(format!("xita-cancel-test-{}.sock", child.id())),
        };
        let _ = cancel(&handle).await;
        // pid_alive 가 waitpid 로 좀비를 거두므로 child.wait() 가 ECHILD 일 수 있다 — 이미 거둬졌으면 죽은 것이다.
        match child.wait() {
            Ok(status) => assert!(!status.success(), "취소 불가 워커는 강제 종료돼야 한다"),
            Err(e) => assert_eq!(e.raw_os_error(), Some(libc::ECHILD), "거둬진 자식은 죽은 것: {e}"),
        }
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xita-worker-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn prescan_stops_before_the_end_and_a_half_written_line() {
        let dir = scratch("prescan");
        let h = WorkerHandle { pid: 1, events: dir.join("turn-events.ndjson"), control: dir.join("c.sock") };
        let a = "{\"type\":\"text\",\"text\":\"가\"}\n";
        let b = "{\"type\":\"tool/call\",\"id\":\"q1\",\"name\":\"ask_user\"}\n";
        std::fs::write(&h.events, format!("{a}{b}{{\"type\":\"te")).unwrap();
        let (past, used) = prescan(&h);
        assert_eq!(past.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["text", "tool/call"]);
        assert_eq!(used, (a.len() + b.len()) as u64, "덜 쓰인 끝 줄은 tail 몫으로 남긴다");
        std::fs::write(&h.events, format!("{a}{{\"type\":\"summary\"}}\n{b}")).unwrap();
        let (past, used) = prescan(&h);
        assert_eq!((past.len(), used), (1, a.len() as u64), "끝(summary)은 tail 이 돌려주게 그 앞에서 멈춘다");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn answered_cards_survive_in_the_session_folder() {
        let dir = scratch("answered");
        let h = WorkerHandle { pid: 1, events: dir.join("turn-events.ndjson"), control: dir.join("c.sock") };
        assert!(answered_ids(&h).is_empty());
        note_answered(&h, "q1");
        note_answered(&h, "c2");
        assert_eq!(answered_ids(&h), ["q1", "c2"].iter().map(|s| s.to_string()).collect());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_registration_without_the_turn_lock_is_not_a_live_worker() {
        let home = scratch("registry");
        let sess = home.join("sessions").join("s1");
        std::fs::create_dir_all(&sess).unwrap();
        // 살아 있는 pid(이 테스트 프로세스)지만 턴 잠금이 없다 = 워커가 죽고 pid 가 다시 쓰인 경우
        let h =
            WorkerHandle { pid: std::process::id(), events: sess.join("turn-events.ndjson"), control: sess.join("c") };
        let origin = Some("screen-a".to_string());
        let old = TurnInfo { input: "말", t: now_ms() - LOCK_GRACE_MS - 1_000, origin: &origin, images: 2 };
        write_registry(&home, "s1", &h, &old);
        assert!(live_registrations(&home).is_empty(), "기동 여유가 지났는데 잠금이 없으면 거른다");
        assert!(!registry_path(&home, "s1").exists(), "걸러 낸 등록은 지운다");
        // 막 띄운 워커(잠금을 잡기 전)는 산 것으로 본다. origin·그림 수도 읽힌다
        let fresh = TurnInfo { t: now_ms(), ..old };
        write_registry(&home, "s1", &h, &fresh);
        let got = live_registrations(&home);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].origin.as_deref(), got[0].images), (Some("screen-a"), 2));
        clear_registry_pid(&home, std::process::id());
        assert!(!registry_path(&home, "s1").exists(), "pid 로 지우면 그 워커의 등록이 다 지워진다");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn turn_lock_held_detects_a_held_flock() {
        use std::os::unix::io::AsRawFd;
        let dir = std::env::temp_dir().join(format!("xita-lockheld-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!turn_lock_held(&dir), "잠금 파일이 없으면 안 잡힌 것");
        let f =
            std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("turn.lock")).unwrap();
        assert!(!turn_lock_held(&dir), "아무도 안 잡았으면 false");
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
        assert!(turn_lock_held(&dir), "잡혀 있으면 true");
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
        assert!(!turn_lock_held(&dir), "풀렸으면 false");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
