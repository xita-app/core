//! 백그라운드 셸: `shell` 에 `background: true` 로 띄우고 `job_output` 으로 출력을 읽고 `job_kill` 로 끝낸다.
//!
//! 개발 서버·watch·긴 빌드를 띄워 둔 채 다른 일을 하게 한다. 출력은 job 마다 최근 4MB 만 들고 있다.
//!
//! 수명 (변경 후 정책은 [`Jobs::open`]):
//! - 세션이 바뀌거나(Workbench 교체) 화면을 닫으면(TUI 종료, 데몬 세션 close) 남은 job 을 프로세스 그룹째 끝낸다.
//! - 띄운 job 의 pid·명령을 세션 폴더 `jobs.json` 에 적어 두고, 비정상 종료 뒤 같은 세션을 다시 열면 그 명령이
//!   아직 돌고 있는 pid 만 골라 끝낸다 (pid 재사용으로 남의 프로세스를 끝내지 않게 명령을 대조한다).
//! - job 이 끝나면 다음 사용자 메시지 앞에 "job N 이 exit code X 로 끝났다" 를 붙여 모델이 알게 한다.
//!
//! ## Model Experience
//! - What the model sees: `job_output`·`job_kill` 스키마 (약 150 토큰). 결과는 상태 한 줄 + 지난번 이후 새 출력.
//! - Token effect: 새 출력만 돌려준다 (최대 50,000자, 넘으면 끝부분).
//! - KV Cache effect: 스키마 고정.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use xita_llm::{BoxFuture, ToolSpec};
use xita_tools::{Concurrency, Tool, ToolOutput};

use crate::workbench::Workbench;

/// job 하나가 들고 있는 출력 최대 크기 (넘으면 앞부분을 버린다)
const KEEP: usize = 4 * 1024 * 1024;
/// job_output 한 번에 돌려주는 최대 글자
const SHOW: usize = 50_000;
const WAIT_MAX: u64 = 60;

#[derive(Default)]
struct Buffer {
    bytes: Vec<u8>,
    /// 버린 앞부분 크기 (읽은 위치를 맞추는 데 쓴다)
    dropped: usize,
    /// 모델이 마지막으로 읽은 위치 (전체 기준)
    read: usize,
    status: Option<String>,
}

struct Job {
    command: String,
    pid: Option<u32>,
    started: Instant,
    buf: Arc<Mutex<Buffer>>,
    /// 끝났다고 모델에게 알렸다
    reported: bool,
    /// 프로세스 시작 시각 (다시 열 때 남은 job 이 우리 것인지 대조)
    started_at: Option<String>,
}

#[derive(Default)]
pub struct Jobs {
    next: AtomicU32,
    jobs: Mutex<BTreeMap<u32, Job>>,
    /// 띄운 job 기록 (`<세션>/jobs.json`). 없으면 기록하지 않는다 (테스트).
    record: Option<std::path::PathBuf>,
}

impl Drop for Jobs {
    fn drop(&mut self) {
        for job in self.jobs.lock().map(|j| j.values().filter_map(|j| j.pid).collect::<Vec<_>>()).unwrap_or_default() {
            kill_group(job);
        }
    }
}

fn kill_group(pid: u32) {
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &format!("-{pid}")])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// 프로세스 시작 시각 (`ps -o lstart=`). 없으면 None.
fn started_at(pid: u32) -> Option<String> {
    let o = std::process::Command::new("ps").args(["-o", "lstart=", "-p", &pid.to_string()]).output().ok()?;
    let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// 우리가 띄운 프로세스 그룹이 아직 살아 있나 (pid 재사용 대비).
/// 그룹 리더가 있으면 시작 시각이 같아야 하고, 리더가 끝났으면 그 그룹 번호를 쓰는 프로세스가 남아 있어야 한다
/// (그룹이 남아 있는 동안 그 번호는 다른 프로세스가 받지 못한다).
fn still_ours(pgid: u32, started: &str) -> bool {
    if let Some(now) = started_at(pgid) {
        return now == started;
    }
    std::process::Command::new("ps")
        .args(["-A", "-o", "pgid="])
        .output()
        .ok()
        .is_some_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l.trim() == pgid.to_string()))
}

impl Jobs {
    /*
     * 변경 전 정책: job 은 Workbench 가 버려질 때(Drop)만 끝냈다. `std::process::exit` 는 Drop 을 거치지 않고, 데몬 세션은
     *   닫히지 않아 job 이 남았으며, xita 가 죽으면 띄운 서버가 고아로 남았다. job 이 끝나도 모델은 몰랐다.
     * 변경 후 정책: 세션 폴더 jobs.json 에 pid·명령을 남기고, 세션을 열 때 이전 실행이 남긴 job 중 아직 같은 명령으로 도는 것만
     *   끝낸다. TUI 종료·데몬 세션 close·세션 교체 때 kill_all. 끝난 job 은 다음 메시지에 한 번 알린다.
     * 변경 이유: 백그라운드 job 을 올바르게 거두기 (사용자 요청).
     * 영향 범위: shell(background) 로 띄운 job. 다른 프로세스는 명령이 같을 때만 건드린다.
     */
    pub fn open(session_dir: &std::path::Path) -> Self {
        let record = session_dir.join("jobs.json");
        if let Ok(text) = std::fs::read_to_string(&record) {
            let stale: Vec<(u32, String, String)> = serde_json::from_str(&text).unwrap_or_default();
            for (pid, started, _command) in stale {
                if still_ours(pid, &started) {
                    kill_group(pid);
                }
            }
            let _ = std::fs::remove_file(&record);
        }
        Self { next: AtomicU32::new(0), jobs: Mutex::new(BTreeMap::new()), record: Some(record) }
    }

    fn save_record(&self, jobs: &BTreeMap<u32, Job>) {
        let Some(path) = &self.record else { return };
        let live: Vec<(u32, &str, &str)> = jobs
            .values()
            .filter(|j| j.buf.lock().unwrap_or_else(std::sync::PoisonError::into_inner).status.is_none())
            .filter_map(|j| Some((j.pid?, j.started_at.as_deref()?, j.command.as_str())))
            .collect();
        if live.is_empty() {
            let _ = std::fs::remove_file(path);
        } else if let Ok(text) = serde_json::to_string(&live) {
            let _ = std::fs::write(path, text);
        }
    }

    /// 끝났는데 아직 알리지 않은 job (한 번만 돌려준다)
    pub fn finished_notes(&self) -> Vec<String> {
        let mut jobs = self.jobs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out = Vec::new();
        for (id, j) in jobs.iter_mut() {
            if j.reported {
                continue;
            }
            if let Some(status) = j.buf.lock().unwrap_or_else(std::sync::PoisonError::into_inner).status.clone() {
                j.reported = true;
                out.push(format!(
                    "Background job {id} ({}) ended: {status}. Read its last output with job_output.",
                    j.command
                ));
            }
        }
        if !out.is_empty() {
            self.save_record(&jobs);
        }
        out
    }

    /// 띄우고 job 번호를 돌려준다
    pub fn spawn(&self, mut cmd: tokio::process::Command, command: &str) -> Result<(u32, Option<u32>), String> {
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(false);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().map_err(|e| format!("cannot run bash: {e}"))?;
        let pid = child.id();
        let buf = Arc::new(Mutex::new(Buffer::default()));
        if let Some(out) = child.stdout.take() {
            tokio::spawn(pump(out, buf.clone()));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(pump(err, buf.clone()));
        }
        let waiter = buf.clone();
        tokio::spawn(async move {
            let status = match child.wait().await {
                Ok(s) => s.code().map_or_else(|| "killed by signal".to_string(), |c| format!("exit code {c}")),
                Err(e) => e.to_string(),
            };
            waiter.lock().unwrap_or_else(std::sync::PoisonError::into_inner).status = Some(status);
        });
        let id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let mut jobs = self.jobs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let started_at = pid.and_then(started_at);
        jobs.insert(
            id,
            Job { command: command.to_string(), pid, started: Instant::now(), buf, reported: false, started_at },
        );
        self.save_record(&jobs);
        Ok((id, pid))
    }

    /// 상태 + 지난번 이후 새 출력. `wait` 동안 새 출력이나 종료를 기다린다.
    pub async fn output(&self, id: u32, wait: Duration) -> Result<String, String> {
        let buf = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
            .map(|j| j.buf.clone())
            .ok_or(format!("no job {id}"))?;
        let deadline = Instant::now() + wait;
        loop {
            {
                let b = buf.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let total = b.dropped + b.bytes.len();
                if total > b.read || b.status.is_some() || Instant::now() >= deadline {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let mut b = buf.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let start = b.read.saturating_sub(b.dropped);
        let skipped = b.dropped.saturating_sub(b.read);
        let new = String::from_utf8_lossy(&b.bytes[start.min(b.bytes.len())..]).into_owned();
        b.read = b.dropped + b.bytes.len();
        let state = b.status.clone().unwrap_or_else(|| "running".into());
        let mut out = format!("job {id}: {state}\n");
        if skipped > 0 {
            out.push_str(&format!("[{skipped} bytes of older output were dropped]\n"));
        }
        let chars = new.chars().count();
        if chars > SHOW {
            out.push_str(&format!("[showing the last {SHOW} of {chars} new chars]\n"));
            out.extend(new.chars().skip(chars - SHOW));
        } else if new.is_empty() {
            out.push_str("(no new output)");
        } else {
            out.push_str(&new);
        }
        Ok(out)
    }

    pub fn kill(&self, id: u32) -> Result<String, String> {
        let jobs = self.jobs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let job = jobs.get(&id).ok_or(format!("no job {id}"))?;
        if job.buf.lock().unwrap_or_else(std::sync::PoisonError::into_inner).status.is_some() {
            return Ok(format!("job {id} already finished"));
        }
        if let Some(pid) = job.pid {
            kill_group(pid);
        }
        Ok(format!("job {id} stopped ({})", job.command))
    }

    /// 아직 도는 job 을 모두 끝낸다 (화면을 닫을 때. 프로세스 종료는 Drop 을 거치지 않는다)
    pub fn kill_all(&self) {
        let mut jobs = self.jobs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for job in jobs.values_mut() {
            if job.buf.lock().unwrap_or_else(std::sync::PoisonError::into_inner).status.is_none()
                && let Some(pid) = job.pid
            {
                kill_group(pid);
            }
            // 사람이 닫은 것이라 모델에게 따로 알리지 않는다
            job.reported = true;
        }
        if let Some(p) = &self.record {
            let _ = std::fs::remove_file(p);
        }
    }

    /// `/jobs` 표시용: (번호, 명령, 상태, 경과)
    pub fn list(&self) -> Vec<(u32, String, String, Duration)> {
        self.jobs
            .lock()
            .expect("jobs")
            .iter()
            .map(|(id, j)| {
                let status = j
                    .buf
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .status
                    .clone()
                    .unwrap_or_else(|| "running".into());
                (*id, j.command.clone(), status, j.started.elapsed())
            })
            .collect()
    }
}

/// 출력 하나(stdout 또는 stderr)를 끝까지 버퍼로 옮긴다
async fn pump(mut r: impl tokio::io::AsyncRead + Unpin + Send + 'static, buf: Arc<Mutex<Buffer>>) {
    let mut chunk = vec![0u8; 8192];
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => push(&buf, &chunk[..n]),
        }
    }
}

fn push(buf: &Mutex<Buffer>, bytes: &[u8]) {
    let mut b = buf.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    b.bytes.extend_from_slice(bytes);
    if b.bytes.len() > KEEP {
        let cut = b.bytes.len() - KEEP;
        b.bytes.drain(..cut);
        b.dropped += cut;
    }
}

pub struct JobOutput {
    pub bench: Arc<Workbench>,
}

impl Tool for JobOutput {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "job_output".into(),
            description: "Read new output of a background job started with shell(background: true), and whether it is still running. wait_secs waits for new output or exit (max 60).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "integer"},
                    "wait_secs": {"type": "integer", "minimum": 0, "maximum": WAIT_MAX}
                },
                "required": ["id"],
                "additionalProperties": false
            }),
        }
    }
    fn concurrency(&self, _args: &Value) -> Concurrency {
        Concurrency::Safe
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let id = args["id"].as_u64().unwrap_or(0) as u32;
            let wait = Duration::from_secs(args["wait_secs"].as_u64().unwrap_or(0).min(WAIT_MAX));
            match self.bench.jobs.output(id, wait).await {
                Ok(s) => ToolOutput::ok(s),
                Err(e) => ToolOutput::error(e),
            }
        })
    }
}

pub struct JobKill {
    pub bench: Arc<Workbench>,
}

impl Tool for JobKill {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "job_kill".into(),
            description: "Stop a background job (and the processes it started).".into(),
            parameters: json!({
                "type": "object",
                "properties": {"id": {"type": "integer"}},
                "required": ["id"],
                "additionalProperties": false
            }),
        }
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            match self.bench.jobs.kill(args["id"].as_u64().unwrap_or(0) as u32) {
                Ok(s) => ToolOutput::ok(s),
                Err(e) => ToolOutput::error(e),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn records_jobs_reaps_orphans_and_reports_exits() {
        let dir = std::env::temp_dir().join(format!("xita-jobs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let jobs = Jobs::open(&dir);
        let mut sleep = tokio::process::Command::new("/bin/bash");
        sleep.arg("-c").arg("sleep 30 # xita-orphan-test");
        let (_, pid) = jobs.spawn(sleep, "sleep 30 # xita-orphan-test").unwrap();
        let mut quick = tokio::process::Command::new("/bin/bash");
        quick.arg("-c").arg("exit 3");
        jobs.spawn(quick, "exit 3").unwrap();
        assert!(std::fs::read_to_string(dir.join("jobs.json")).unwrap().contains("xita-orphan-test"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let notes = jobs.finished_notes();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("Background job 2 (exit 3) ended: exit code 3"), "{notes:?}");
        assert!(jobs.finished_notes().is_empty(), "한 번만 알린다");
        // xita 가 죽은 것처럼: Drop 없이 버리고 같은 세션을 다시 연다
        std::mem::forget(jobs);
        let pid = pid.unwrap();
        let started = started_at(pid).unwrap();
        assert!(still_ours(pid, &started));
        assert!(!still_ours(pid, "Mon Jan  1 00:00:00 2001"), "시작 시각이 다르면 남의 프로세스");
        let _again = Jobs::open(&dir);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!still_ours(pid, &started), "남은 job 을 거뒀다");
        assert!(!dir.join("jobs.json").exists());
    }
}
