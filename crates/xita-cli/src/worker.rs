//! headless 턴 워커 (`xita turn-worker`) — 턴 실행 CLI 통일 계획 작업 1.
//!
//! 데몬이 이 프로세스를 spawn해 한 턴을 돌린다. 이벤트는 NDJSON 파일로(데몬이 tail해 웹 SSE로 중계),
//! 승인/질문/steer/cancel은 unix domain socket으로 받는다. 모델 세션 로그는 하네스가 그대로 남긴다.
//! 워커는 attended라 승인을 즉시 거절하지 않고 소켓 답을 기다린다. 데몬과 별도 프로세스라 데몬 재시작에 죽지 않는다.
//!
//! What the model sees: 기존 Runner::turn과 동일(로그에서 재현). 이벤트 파일은 UI 중계용이라 모델 요청에 안 섞인다.
//! Token effect: 없음(턴 실행만 프로세스 경계 밖으로). KV Cache effect: 없음.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};

use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixListener;
use xita_harness::config::Layers;
use xita_harness::permissions::Decision;
use xita_harness::questions::{Answer, Reply};
use xita_loop::{AgentEvent, Cancel, SharedEmit};

use crate::Opts;
use crate::backend::Backend;

/// 데몬 → 워커 제어 메시지 (NDJSON 한 줄). 채팅 API의 approve/answer/steer/cancel과 같은 모양.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Control {
    Approve {
        id: String,
        decision: Decision,
        #[serde(default)]
        note: Option<String>,
    },
    Answer {
        id: String,
        #[serde(default)]
        answers: Vec<Answer>,
        #[serde(default)]
        dismiss: bool,
    },
    Steer {
        text: String,
    },
    Cancel,
}

/// 한 턴을 돌리고 이벤트 파일에 NDJSON으로 남긴다. 제어 소켓으로 승인/답/steer/cancel을 받는다.
pub async fn run(
    opts: &Opts,
    layers: &Layers,
    input: &str,
    events: PathBuf,
    control: PathBuf,
    images: Option<PathBuf>,
) -> Result<i32, xita_harness::Error> {
    /*
     * 그림 받기 (새, 2026-12-05)
     * 변경 전 정책: 워커는 글만 받았다. 그림이 붙은 턴은 데몬이 자기 안에서 돌려(in-daemon), 데몬 재시작에 같이 끊겼고
     *   그 턴이 도는 동안 `xita update`·앱이 데몬 재시작을 미뤄 전체 디스크 접근이 꺼져 보였다.
     * 변경 후 정책: 데몬이 세션 폴더에 쓴 그림 파일(`--images`)을 읽고 지운 뒤 턴에 싣는다. 그림만 있는 턴도 받는다.
     * 변경 이유: 데몬 안 턴을 없애 재시작을 미룰 일을 없앤다 (사용자 2026-12-05).
     * 영향 범위: 그림이 붙은 데몬 턴. 그림 없는 턴은 그대로. 모델이 받는 요청은 in-daemon 과 같다(같은 Runner::turn).
     */
    let images: Vec<xita_llm::Image> = match &images {
        Some(p) => {
            let text = std::fs::read_to_string(p)?;
            let _ = std::fs::remove_file(p);
            serde_json::from_str(&text)?
        }
        None => vec![],
    };
    if input.trim().is_empty() && images.is_empty() {
        return Err("input is empty".into());
    }
    // 이벤트 파일: append + flush. 데몬이 tail해 웹/앱 SSE로 중계한다(모델 로그와 별도). 먼저 만들어 tail 레이스를 없앤다.
    let file =
        Arc::new(StdMutex::new(std::fs::OpenOptions::new().create(true).append(true).truncate(false).open(&events)?));
    // 워커는 항상 이 프로세스에서(Local) 돈다. 데몬이 감독·중계한다. 실패도 이벤트 파일에 남겨 데몬이 알게 한다.
    let backend = match Backend::connect(opts, layers, true).await {
        Ok(b) => Arc::new(b),
        Err(e) => {
            if let Ok(mut fh) = file.lock() {
                let _ = writeln!(fh, "{}", json!({"type": "error", "message": e.to_string()}));
                let _ = fh.flush();
            }
            return Err(e);
        }
    };
    backend.set_attended();
    // 턴을 보낸 터미널 (데몬이 `XITA_CLIENT_TERMINAL` 로 넘김). 훅 환경에만 넣는다 — 워커 자신의 환경은 데몬 것 그대로
    if let Some(env) =
        std::env::var(xita_harness::kit::CLIENT_TERMINAL_VAR).ok().and_then(|s| serde_json::from_str(&s).ok())
    {
        backend.set_client_env(env);
    }
    let cancel = Cancel::default();
    let f = file.clone();
    let emit: SharedEmit = Arc::new(move |e: AgentEvent| {
        let line = serde_json::to_string(&e.to_json()).unwrap_or_default();
        if let Ok(mut fh) = f.lock() {
            let _ = writeln!(fh, "{line}");
            let _ = fh.flush();
        }
    });

    // 제어 소켓: 데몬이 붙어 approve/answer/steer/cancel을 보낸다. 경로가 세션 폴더에 고정이라 재시작 후 재연결 가능.
    let _ = std::fs::remove_file(&control);
    let listener = UnixListener::bind(&control)?;
    let ctl_backend = backend.clone();
    let ctl_cancel = cancel.clone();
    let ctl = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { break };
            let b = ctl_backend.clone();
            let c = ctl_cancel.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stream).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(msg) = serde_json::from_str::<Control>(&line) else { continue };
                    match msg {
                        Control::Approve { id, decision, note } => b.approve(&id, decision, note.as_deref()).await,
                        Control::Answer { id, answers, dismiss } => {
                            let reply = if dismiss { Reply::Dismissed } else { Reply::Answers(answers) };
                            let _ = b.answer(&id, reply).await;
                        }
                        Control::Steer { text } => b.steer(&text).await,
                        Control::Cancel => c.cancel(),
                    }
                }
            });
        }
    });

    let started = std::time::Instant::now();
    let result = backend.turn(input, images, emit, &cancel).await;
    ctl.abort();
    let _ = std::fs::remove_file(&control);

    // 마지막 줄: summary(성공) 또는 error(실패). 데몬이 턴 끝을 안다.
    // summary는 데몬 in-daemon 경로와 같은 commands::Summary 직렬화 포맷이어야 한다(CLI Remote가 Summary로 파싱).
    let last = match &result {
        Ok(s) => {
            let mut v = serde_json::to_value(s).unwrap_or_default();
            v["type"] = json!("summary");
            v["via"] = json!("worker");
            v["elapsed_ms"] = json!(started.elapsed().as_millis());
            v
        }
        Err(e) => json!({"type": "error", "message": e.to_string()}),
    };
    if let Ok(mut fh) = file.lock() {
        let _ = writeln!(fh, "{last}");
        let _ = fh.flush();
    }
    backend.shutdown().await;
    Ok(match result {
        Ok(s) if s.reason == "Completed" => 0,
        Ok(_) => 2,
        Err(_) => 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    /// 제어 메시지 역직렬화 (채팅 API 모양과 일치)
    #[test]
    fn control_messages_deserialize() {
        let a: Control = serde_json::from_str(r#"{"type":"approve","id":"c1","decision":"allow"}"#).unwrap();
        assert!(matches!(a, Control::Approve { id, decision: Decision::Allow, .. } if id == "c1"));
        let d: Control =
            serde_json::from_str(r#"{"type":"approve","id":"c2","decision":"deny","note":"말고"}"#).unwrap();
        assert!(matches!(d, Control::Approve { note: Some(n), .. } if n == "말고"));
        let q: Control =
            serde_json::from_str(r#"{"type":"answer","id":"c3","answers":[{"selected":["A"],"text":null}]}"#).unwrap();
        assert!(matches!(q, Control::Answer { answers, .. } if answers.len() == 1));
        let qd: Control = serde_json::from_str(r#"{"type":"answer","id":"c4","dismiss":true}"#).unwrap();
        assert!(matches!(qd, Control::Answer { dismiss: true, .. }));
        let s: Control = serde_json::from_str(r#"{"type":"steer","text":"끼워"}"#).unwrap();
        assert!(matches!(s, Control::Steer { text } if text == "끼워"));
        let c: Control = serde_json::from_str(r#"{"type":"cancel"}"#).unwrap();
        assert!(matches!(c, Control::Cancel));
    }

    /// mock openai-chat provider: 첫 요청은 shell 도구 호출(ask 모드라 승인 대기), 둘째는 최종 답.
    async fn mock_provider() -> (u16, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let c = c.clone();
                tokio::spawn(async move {
                    {
                        // 요청 헤더+본문을 읽는다
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        let header_end = loop {
                            let Ok(n) = sock.read(&mut tmp).await else { return };
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break p + 4;
                            }
                        };
                        let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                        let len: usize = headers
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        while buf.len() < header_end + len {
                            let Ok(n) = sock.read(&mut tmp).await else { return };
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        }
                        let n = c.fetch_add(1, Ordering::SeqCst);
                        let body = if n == 0 {
                            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"shell\",\"arguments\":\"{\\\"command\\\":\\\"echo hi\\\"}\"}}]}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n"
                        } else {
                            "data: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        if sock.write_all(resp.as_bytes()).await.is_err() {
                            return;
                        }
                        let _ = sock.shutdown().await;
                    }
                });
            }
        });
        (port, calls)
    }

    #[tokio::test]
    async fn worker_emits_events_and_takes_approval_over_socket() {
        let root = std::env::temp_dir().join(format!("xita-worker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let (port, _calls) = mock_provider().await;
        std::fs::write(
            root.join("config.toml"),
            format!("default_provider = \"mock\"\n\n[[providers]]\nid = \"mock\"\napi = \"openai-chat\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nmodels = [\"m\"]\ntimeout_secs = 10\n"),
        ).unwrap();
        let layers = Layers { home: root.clone(), profile: None, patches: vec![] };
        let opts = Opts { mode: Some("ask".into()), ..Default::default() };
        let events = root.join("events.ndjson");
        let control = root.join("control.sock");

        let (e, c) = (events.clone(), control.clone());
        let worker = tokio::spawn(async move { run(&opts, &layers, "echo 해줘", e, c, None).await });

        // 이벤트 파일에서 approval/request 가 올 때까지 기다린다
        let id = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                if let Ok(txt) = std::fs::read_to_string(&events) {
                    for line in txt.lines() {
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
                        if v["type"] == "approval/request" {
                            return v["id"].as_str().unwrap().to_string();
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("approval/request 이벤트");

        // 소켓으로 승인 → 턴이 이어져 완료
        let mut sock = UnixStream::connect(&control).await.unwrap();
        sock.write_all(format!("{{\"type\":\"approve\",\"id\":\"{id}\",\"decision\":\"allow\"}}\n").as_bytes())
            .await
            .unwrap();
        let code = tokio::time::timeout(std::time::Duration::from_secs(20), worker).await.unwrap().unwrap().unwrap();
        assert_eq!(code, 0, "승인 후 완료");

        let txt = std::fs::read_to_string(&events).unwrap();
        assert!(txt.lines().any(|l| l.contains("\"summary\"") && l.contains("Completed")), "summary 줄: {txt}");
        // summary는 CLI Remote가 파싱하는 commands::Summary 포맷이어야 한다(compacted 3-튜플 등).
        let summary_line = txt.lines().find(|l| l.contains("\"type\":\"summary\"")).unwrap();
        let parsed: xita_harness::commands::Summary =
            serde_json::from_str(summary_line).expect("summary가 Summary로 파싱된다");
        assert_eq!(parsed.reason, "Completed");
        assert!(txt.lines().any(|l| l.contains("tool/call")), "도구 호출 이벤트");
        assert!(!control.exists(), "끝나면 소켓 정리");
        let _ = std::fs::remove_dir_all(&root);
    }
}
