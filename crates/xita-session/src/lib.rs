//! xita-session — append-only 세션 로그. 유일한 진실.
//!
//! 설계 원칙:
//! - **Model-visible ⟺ logged.** 모델에 보낸 요청은 이 로그만으로 다시 만들 수 있어야 한다.
//!   메시지는 이벤트마다 순수 함수 [`derive`] 로 한 번만 만들고, 이후엔 그대로 재사용한다.
//! - 요청 헤더(provider·model·tool 스키마)는 **바뀔 때만** 기록한다.
//! - 포맷 버전은 정수 하나. 파일명 `session.vN.jsonl`. 미래 버전은 거부하고, 과거 버전은
//!   인접 migration 을 차례로 적용한다. 이벤트 종류 추가는 `"ignorable": true` 로 흡수한다.
//!
//! ## Model Experience
//! - What the model sees: [`Session::messages`] — system, user, assistant(+tool_calls, 추론), tool 결과뿐.
//!   turn/step/header/attempt 이벤트는 모델에 보이지 않는다. `context/compaction` 이 있으면 그 앞부분은
//!   system 메시지 + 요약 1개로 바뀌고, `context/prune` 이 있으면 지정된 오래된 tool 결과만 짧은 안내로 치환된다.
//! - Token effect: 압축·프루닝 이벤트가 없으면 없음. 압축·프루닝은 하네스가 기록할 때만 일어난다.
//! - KV Cache effect: 메시지는 append 만 되므로 직전 요청이 다음 요청의 prefix 가 된다. 압축·프루닝 직후 한 번
//!   prefix 가 바뀐다.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use xita_llm::{Image, Message, Reasoning, ToolCall, ToolSpec, Usage};

pub const FORMAT_VERSION: u32 = 1;

/// 도구 결과의 결말. 실패·취소에도 call/result 짝은 항상 맞춘다.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Outcome {
    Ok,
    Error,
    /// 실행은 시작됐지만 결과를 모른다 (자동 재시도 금지)
    ToolOutcomeUnknown,
    /// 시작 전에 취소됨
    AbortedBeforeDispatch,
    /// 이전 단계 실패로 시작하지 못함
    ToolNotStarted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneReplacement {
    pub seq: u64,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Event {
    #[serde(rename = "request/header")]
    Header {
        provider: String,
        model: String,
        tools: Vec<ToolSpec>,
        /// api 형식·effort·max_tokens 등 요청에 영향을 주는 값
        #[serde(default)]
        params: Value,
    },
    #[serde(rename = "system/message")]
    System { text: String },
    #[serde(rename = "user/message")]
    User {
        text: String,
        /// 붙인 그림 (base64). 옛 로그에는 없다.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<Image>,
    },
    #[serde(rename = "assistant/message")]
    Assistant {
        text: String,
        #[serde(default)]
        tool_calls: Vec<ToolCall>,
        #[serde(default)]
        usage: Usage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<Reasoning>,
        /// 실제로 보낸 effort (요청값과 다르면 provider 가 낮춰 받은 것)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
    /// 앞부분 대화를 요약으로 바꾼다. `retained_from_seq` 이후 기록은 그대로 남는다.
    #[serde(rename = "context/compaction")]
    Compaction { summary: String, retained_from_seq: u64 },
    /// 앞부분의 오래된 도구 결과만 선별 치환한다 (LLM 요약 없이 로컬 프루닝).
    /// 구버전 세션 리더가 안전하게 건너뛸 수 있도록 항상 `ignorable: true` 로 기록한다.
    #[serde(rename = "context/prune")]
    Prune {
        replacements: Vec<PruneReplacement>,
        #[serde(default = "always_true")]
        ignorable: bool,
    },
    #[serde(rename = "tool/result")]
    ToolResult { call_id: String, name: String, content: String, outcome: Outcome },
    #[serde(rename = "assistant/attempt")]
    Attempt { attempt: u32, failure: String },
    #[serde(rename = "turn/start")]
    TurnStart { turn: u64 },
    #[serde(rename = "turn/end")]
    TurnEnd { turn: u64, reason: String },
    #[serde(rename = "step/start")]
    StepStart { turn: u64, step: u64 },
    #[serde(rename = "step/end")]
    StepEnd { turn: u64, step: u64 },
}

fn always_true() -> bool {
    true
}

impl Event {
    /// 로컬 프루닝 이벤트를 생성한다 (`ignorable: true` 고정).
    pub fn prune(replacements: BTreeMap<u64, String>) -> Self {
        let replacements = replacements.into_iter().map(|(seq, content)| PruneReplacement { seq, content }).collect();
        Self::Prune { replacements, ignorable: true }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub seq: u64,
    pub ts_ms: u64,
    #[serde(flatten)]
    pub event: Event,
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("session format v{found} is newer than supported v{supported}")]
    Unsupported { found: u32, supported: u32 },
    #[error("line {line}: {message}")]
    Corrupt { line: usize, message: String },
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// 이벤트 하나 → 모델에 보일 메시지. 순수 함수.
pub fn derive(event: &Event) -> Option<Message> {
    match event {
        Event::System { text } => Some(Message::system(text.clone())),
        Event::User { text, images } => Some(Message::user(text.clone()).with_images(images.clone())),
        Event::Assistant { text, tool_calls, reasoning, .. } => {
            Some(Message::assistant(text.clone(), tool_calls.clone()).with_reasoning(reasoning.clone()))
        }
        Event::ToolResult { call_id, content, .. } => Some(Message::tool(call_id.clone(), content.clone())),
        _ => None,
    }
}

pub struct Session {
    pub id: String,
    dir: PathBuf,
    file: File,
    records: Vec<Record>,
    messages: Vec<Message>,
    /// messages[i] 를 만든 record 의 seq
    message_seqs: Vec<u64>,
    header: Option<(String, String, Vec<ToolSpec>, Value)>,
    turns: u64,
}

/// 턴 배타 잠금 손잡이. drop하면 fd가 닫혀 flock이 풀린다(프로세스 죽음도 커널이 해제). [`Session::lock`] 참고.
pub struct SessionLock {
    _file: File,
}

impl Session {
    /// `<root>/<id>/session.v1.jsonl` 을 새로 만든다.
    pub fn create(root: &Path) -> Result<Self, SessionError> {
        let id = new_id();
        let dir = root.join(&id);
        fs::create_dir_all(&dir)?;
        let file = OpenOptions::new().create_new(true).append(true).open(dir.join(file_name(FORMAT_VERSION)))?;
        Ok(Self { id, dir, file, records: vec![], messages: vec![], message_seqs: vec![], header: None, turns: 0 })
    }

    /// 기존 세션을 연다. 과거 버전이면 메모리에서 migration 하고, 새 버전 파일을 후속으로 발행한다
    /// (기존 파일은 이름 변경·덮어쓰기·삭제하지 않는다).
    pub fn open(dir: &Path) -> Result<Self, SessionError> {
        let found = latest_version(dir)?;
        if found > FORMAT_VERSION {
            return Err(SessionError::Unsupported { found, supported: FORMAT_VERSION });
        }
        let mut records = read_records(&dir.join(file_name(found)), found)?;
        for r in &mut records {
            load_images(dir, &mut r.event);
        }
        let path = dir.join(file_name(FORMAT_VERSION));
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        if found < FORMAT_VERSION {
            for r in &records {
                writeln!(file, "{}", serde_json::to_string(&store_images(dir, r)?).expect("record json"))?;
            }
        }
        let id = dir.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let mut s = Self {
            id,
            dir: dir.to_path_buf(),
            file,
            records: vec![],
            messages: vec![],
            message_seqs: vec![],
            header: None,
            turns: 0,
        };
        for r in records {
            s.index(r);
        }
        Ok(s)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /* 턴 단일 writer 잠금 (새, 2026-12-04, turn-cli-worker 계획 작업 2)
     * 변경 전 정책: 세션에 프로세스 간 잠금이 없어 단일 writer를 데몬의 Runner mutex(프로세스 내)로만 보장했다.
     *   CLI --local과 데몬 워커가 같은 세션을 동시에 열면 seq가 각자 메모리 기준으로 매겨져 충돌할 수 있었다.
     * 변경 후 정책: 세션 폴더 turn.lock에 flock 배타 잠금. 턴 실행(Runner::turn)이 잡고 끝내면 놓는다.
     *   프로세스가 죽으면 커널이 fd를 닫아 자동 해제되므로 크래시 stale lock이 없다.
     * 변경 이유: 턴을 별도 CLI 워커 프로세스로 빼내면서 프로세스 간 단일 writer 보장 필요.
     * 영향 범위: 턴 실행의 세션 쓰기만. 읽기(view)는 잠금 없음. unix 전용(flock), 그 밖은 잠금 없이 동작. */
    pub fn lock(&self) -> Result<SessionLock, SessionError> {
        let file = OpenOptions::new().create(true).write(true).truncate(false).open(self.dir.join("turn.lock"))?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
                return Err(SessionError::Io(std::io::Error::last_os_error()));
            }
        }
        Ok(SessionLock { _file: file })
    }

    /*
     * 변경 전 정책: 대화를 갈라 다른 방향으로 이어 갈 방법이 없었다 (새 세션은 빈 대화).
     * 변경 후 정책: 지금까지의 기록을 새 세션(`root` 아래 새 id)에 그대로 복사한다. 원래 세션은 건드리지 않는다.
     * 변경 이유: 같은 맥락에서 다른 접근을 시험해 보게 (사용자 요청 — 빠진 기본기 /fork).
     * 영향 범위: 새 세션 폴더 하나. 파일 체크포인트·spill 페이지는 복사하지 않는다.
     */
    pub fn fork(&self, root: &Path) -> Result<Session, SessionError> {
        let mut s = Session::create(root)?;
        for r in &self.records {
            s.append(r.event.clone())?;
        }
        Ok(s)
    }

    /// 앞의 `len` 개 기록만 새 세션으로 복사한다 (대화 되감기)
    pub fn fork_prefix(&self, root: &Path, len: usize) -> Result<Session, SessionError> {
        let mut s = Session::create(root)?;
        for r in self.records.iter().take(len) {
            s.append(r.event.clone())?;
        }
        Ok(s)
    }

    pub fn records(&self) -> &[Record] {
        &self.records
    }

    /// 모델에 보낼 메시지. 이벤트마다 한 번 만든 값을 재사용한다.
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub fn turns(&self) -> u64 {
        self.turns
    }

    /// 마지막으로 기록된 (provider, model)
    pub fn current_model(&self) -> Option<(&str, &str)> {
        self.header.as_ref().map(|(p, m, _, _)| (p.as_str(), m.as_str()))
    }

    /// 가장 최근 assistant 응답의 usage (= 직전 요청의 컨텍스트 크기)
    pub fn last_usage(&self) -> Option<&Usage> {
        self.records.iter().rev().find_map(|r| match &r.event {
            Event::Assistant { usage, .. } if usage.input_tokens > 0 => Some(usage),
            _ => None,
        })
    }

    /// 모델에 보이는 assistant 도구 호출 중 결과(tool 메시지)가 없는 것 — 턴 도중 프로세스가 죽으면 남는다.
    /// 다음 턴이 그대로 보내면 provider 가 "tool_call without result" 로 거절하므로 루프가 결과를 합성해 짝을 맞춘다.
    pub fn unpaired_tool_calls(&self) -> Vec<ToolCall> {
        let answered: std::collections::HashSet<&str> =
            self.messages.iter().filter_map(|m| m.tool_call_id.as_deref()).collect();
        self.messages
            .iter()
            .flat_map(|m| m.tool_calls.iter())
            .filter(|c| !answered.contains(c.id.as_str()))
            .cloned()
            .collect()
    }

    /// 지금 모델에 보이는 메시지 각각의 출처 seq
    pub fn message_seqs(&self) -> &[u64] {
        &self.message_seqs
    }

    pub fn append(&mut self, event: Event) -> Result<&Record, SessionError> {
        let seq = self.records.last().map_or(0, |r| r.seq + 1);
        let record = Record { seq, ts_ms: now_ms(), event };
        writeln!(self.file, "{}", serde_json::to_string(&store_images(&self.dir, &record)?).expect("record json"))?;
        self.file.flush()?;
        self.index(record);
        Ok(self.records.last().expect("just pushed"))
    }

    /// 마지막으로 기록된 요청 헤더의 (provider, model, params)
    pub fn last_header(&self) -> Option<(&str, &str, &Value)> {
        self.header.as_ref().map(|(p, m, _, x)| (p.as_str(), m.as_str(), x))
    }

    /// 헤더가 바뀌었을 때만 기록한다. 기록했으면 true.
    pub fn ensure_header(
        &mut self,
        provider: &str,
        model: &str,
        tools: &[ToolSpec],
        params: &Value,
    ) -> Result<bool, SessionError> {
        if let Some((p, m, t, x)) = &self.header
            && p == provider
            && m == model
            && t.as_slice() == tools
            && x == params
        {
            return Ok(false);
        }
        self.append(Event::Header {
            provider: provider.into(),
            model: model.into(),
            tools: tools.to_vec(),
            params: params.clone(),
        })?;
        Ok(true)
    }

    fn index(&mut self, record: Record) {
        if let Some(m) = derive(&record.event) {
            self.messages.push(m);
            self.message_seqs.push(record.seq);
        }
        match &record.event {
            Event::Compaction { summary, retained_from_seq } => {
                let mut messages = Vec::new();
                let mut seqs = Vec::new();
                for (m, &seq) in self.messages.iter().zip(&self.message_seqs) {
                    if m.role == xita_llm::Role::System {
                        messages.push(m.clone());
                        seqs.push(seq);
                    }
                }
                messages.push(Message::user(format!("[Summary of the earlier conversation]\n{summary}")));
                seqs.push(record.seq);
                for (m, &seq) in self.messages.iter().zip(&self.message_seqs) {
                    if seq >= *retained_from_seq && m.role != xita_llm::Role::System {
                        // 앞부분이 바뀐 대화의 추론 블록은 무효다 (Claude preserved thinking 검사) — 빼고 보낸다
                        messages.push(m.clone().with_reasoning(None));
                        seqs.push(seq);
                    }
                }
                self.messages = messages;
                self.message_seqs = seqs;
            }
            /*
             * 변경 전 정책: 컨텍스트 축소는 앞부분 전체를 요약문으로 바꾸는 `context/compaction` 만 지원했다.
             * 변경 후 정책: `context/prune` 이벤트로 지정된 seq 의 오래된 Tool 결과만 치환하고, 변경 지점 이후
             *   메시지의 추론 블록(`reasoning`)을 제거해 preserved thinking 검증 충돌을 막는다.
             * 변경 이유: 자동 압축 임계치에서 LLM 요약 호출 없이 로컬 프루닝만으로 컨텍스트를 안전하게 줄이고,
             *   세션 로그만으로 모델 입력을 바이트 단위 재현하기 위함.
             * 영향 범위: `context/prune` 이 기록된 세션의 메시지 복원. 구버전 리더는 `ignorable: true` 로 건너뛴다.
             */
            Event::Prune { replacements, .. } => {
                let map: BTreeMap<u64, &str> = replacements.iter().map(|r| (r.seq, r.content.as_str())).collect();
                let mut changed = false;
                for (m, &seq) in self.messages.iter_mut().zip(&self.message_seqs) {
                    if m.role == xita_llm::Role::Tool
                        && let Some(&text) = map.get(&seq)
                    {
                        m.content = text.to_string();
                        changed = true;
                    }
                    if changed && m.reasoning.is_some() {
                        m.reasoning = None;
                    }
                }
            }
            Event::Header { provider, model, tools, params } => {
                self.header = Some((provider.clone(), model.clone(), tools.clone(), params.clone()))
            }
            Event::TurnStart { turn } => self.turns = self.turns.max(*turn),
            _ => {}
        }
        self.records.push(record);
    }
}

/// 로그 안 그림 자리: `file:images/<hash>.<ext>` (base64 에는 `:` 가 없어 헷갈리지 않는다)
const IMAGE_REF: &str = "file:";

/*
 * 변경 전 정책: 사용자 메시지의 그림을 base64 그대로 세션 로그(jsonl) 한 줄에 넣었다. 스크린샷 몇 장이면 로그가 수 MB 가 되어
 *   열기·목록(첫 줄 읽기)·복사가 무거웠다.
 * 변경 후 정책: 그림은 세션 폴더 `images/<내용 해시>.<확장자>` 에 원본 바이트로 두고, 로그에는 `file:images/…` 자리만 남긴다.
 *   세션을 열 때 다시 읽어 메모리의 메시지는 예전과 같다 (모델에 보내는 요청도 같다). 같은 그림은 파일 하나를 같이 쓴다.
 * 변경 이유: 로그를 작게, 그림은 사람이 바로 열어 볼 수 있게 (사용자 요청 — 그림 로그 문제).
 * 영향 범위: 새로 쓰는 그림 기록. 예전 로그의 base64 그림은 그대로 읽힌다. 그림 파일을 지우면 그 그림은 "[missing image]" 가 된다.
 */
fn store_images(dir: &Path, r: &Record) -> Result<Record, SessionError> {
    let Event::User { text, images } = &r.event else { return Ok(r.clone()) };
    if images.iter().all(|i| i.data.starts_with(IMAGE_REF)) {
        return Ok(r.clone());
    }
    use base64::Engine;
    let mut stored = Vec::with_capacity(images.len());
    for img in images {
        if img.data.starts_with(IMAGE_REF) {
            stored.push(img.clone());
            continue;
        }
        let name = format!("images/{:016x}.{}", fnv(img.data.as_bytes()), img.extension());
        let path = dir.join(&name);
        if !path.exists() {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&img.data)
                .map_err(|e| SessionError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))?;
            fs::create_dir_all(dir.join("images"))?;
            fs::write(&path, bytes)?;
        }
        stored.push(Image { media_type: img.media_type.clone(), data: format!("{IMAGE_REF}{name}") });
    }
    Ok(Record { seq: r.seq, ts_ms: r.ts_ms, event: Event::User { text: text.clone(), images: stored } })
}

/// 로그의 `file:` 자리를 파일 내용(base64)으로 채운다
fn load_images(dir: &Path, event: &mut Event) {
    use base64::Engine;
    let Event::User { text, images } = event else { return };
    let mut missing = 0;
    images.retain_mut(|img| {
        let Some(rel) = img.data.strip_prefix(IMAGE_REF) else { return true };
        match fs::read(dir.join(rel)) {
            Ok(bytes) => {
                img.data = base64::engine::general_purpose::STANDARD.encode(bytes);
                true
            }
            Err(_) => {
                missing += 1;
                false
            }
        }
    });
    for _ in 0..missing {
        text.push_str("\n[missing image]");
    }
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3))
}

fn file_name(v: u32) -> String {
    format!("session.v{v}.jsonl")
}

fn latest_version(dir: &Path) -> Result<u32, SessionError> {
    let mut best = None;
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if let Some(v) =
            name.strip_prefix("session.v").and_then(|s| s.strip_suffix(".jsonl")).and_then(|s| s.parse::<u32>().ok())
        {
            best = Some(best.map_or(v, |b: u32| b.max(v)));
        }
    }
    best.ok_or_else(|| SessionError::Io(std::io::Error::new(std::io::ErrorKind::NotFound, "no session file")))
}

/// 인접 migration (vN → vN+1). v1 이 첫 버전이라 아직 비어 있다.
fn migrate(_from: u32, value: Value) -> Value {
    value
}

fn read_records(path: &Path, version: u32) -> Result<Vec<Record>, SessionError> {
    let mut out = Vec::new();
    for (i, line) in BufReader::new(File::open(path)?).lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let mut value: Value =
            serde_json::from_str(&line).map_err(|e| SessionError::Corrupt { line: i + 1, message: e.to_string() })?;
        for v in version..FORMAT_VERSION {
            value = migrate(v, value);
        }
        match serde_json::from_value::<Record>(value.clone()) {
            Ok(r) => out.push(r),
            Err(_) if value.get("ignorable").and_then(Value::as_bool) == Some(true) => continue,
            Err(e) => return Err(SessionError::Corrupt { line: i + 1, message: e.to_string() }),
        }
    }
    Ok(out)
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// 시간순으로 정렬되는 id. 같은 마이크로초에 여러 개가 생겨도 겹치지 않게 프로세스 카운터를 섞는다.
fn new_id() -> String {
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    format!("{:x}-{:04x}{:02x}", now_ms(), ((nanos / 1000) ^ std::process::id()) & 0xffff, n & 0xff)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp() -> PathBuf {
        let p = std::env::temp_dir().join(format!("xita-session-test-{}", new_id()));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn roundtrip_rebuilds_identical_messages() {
        let root = tmp();
        let mut s = Session::create(&root).unwrap();
        s.append(Event::System { text: "sys".into() }).unwrap();
        s.append(Event::TurnStart { turn: 1 }).unwrap();
        s.append(Event::User { text: "hi".into(), images: vec![] }).unwrap();
        let call = ToolCall { id: "c1".into(), name: "clock".into(), arguments: "{}".into() };
        s.append(Event::Assistant {
            text: String::new(),
            tool_calls: vec![call],
            usage: Usage::default(),
            reasoning: None,
            effort: None,
        })
        .unwrap();
        s.append(Event::ToolResult {
            call_id: "c1".into(),
            name: "clock".into(),
            content: "12:00".into(),
            outcome: Outcome::Ok,
        })
        .unwrap();
        let before = s.messages().to_vec();
        let reopened = Session::open(s.dir()).unwrap();
        assert_eq!(reopened.messages(), before.as_slice());
        assert_eq!(before.len(), 4, "turn/start 는 모델에 보이지 않는다");
        assert_eq!(reopened.turns(), 1);
    }

    /// 프로세스가 턴 도중 죽어 결과 없이 남은 호출만 짝 없는 것으로 본다
    #[test]
    fn unpaired_tool_calls_are_the_calls_without_a_result() {
        let root = tmp();
        let mut s = Session::create(&root).unwrap();
        s.append(Event::User { text: "hi".into(), images: vec![] }).unwrap();
        let call = |id: &str| ToolCall { id: id.into(), name: "ask_user".into(), arguments: "{}".into() };
        let assistant = |calls| Event::Assistant {
            text: String::new(),
            tool_calls: calls,
            usage: Usage::default(),
            reasoning: None,
            effort: None,
        };
        s.append(assistant(vec![call("done")])).unwrap();
        s.append(Event::ToolResult {
            call_id: "done".into(),
            name: "ask_user".into(),
            content: "A".into(),
            outcome: Outcome::Ok,
        })
        .unwrap();
        assert!(s.unpaired_tool_calls().is_empty(), "짝이 맞으면 없다");
        s.append(assistant(vec![call("q1"), call("q2")])).unwrap();
        s.append(Event::ToolResult {
            call_id: "q1".into(),
            name: "ask_user".into(),
            content: "A".into(),
            outcome: Outcome::Ok,
        })
        .unwrap();
        let ids: Vec<String> = s.unpaired_tool_calls().into_iter().map(|c| c.id).collect();
        assert_eq!(ids, vec!["q2"], "결과 없이 남은 호출만");
        let reopened = Session::open(s.dir()).unwrap();
        assert_eq!(reopened.unpaired_tool_calls().len(), 1, "다시 열어도 같다 (로그에서 계산)");
    }

    #[test]
    fn fork_copies_history_into_a_new_session() {
        let root = tmp();
        let mut s = Session::create(&root).unwrap();
        s.append(Event::System { text: "sys".into() }).unwrap();
        s.append(Event::TurnStart { turn: 1 }).unwrap();
        s.append(Event::User { text: "hi".into(), images: vec![] }).unwrap();
        let f = s.fork(&root).unwrap();
        assert_ne!(f.id, s.id);
        assert_eq!(f.messages(), s.messages());
        assert_eq!(f.turns(), 1);
        assert_eq!(Session::open(f.dir()).unwrap().messages(), s.messages(), "새 세션 파일에 남는다");
    }

    #[test]
    fn images_live_in_files_and_come_back_on_open() {
        let mut s = Session::create(&tmp()).unwrap();
        let img = Image { media_type: "image/png".into(), data: "iVBORw0KGgo=".into() };
        s.append(Event::User { text: "see".into(), images: vec![img.clone(), img.clone()] }).unwrap();
        let log = fs::read_to_string(s.dir().join("session.v1.jsonl")).unwrap();
        assert!(!log.contains("iVBORw0KGgo") && log.contains("file:images/"), "{log}");
        assert_eq!(fs::read_dir(s.dir().join("images")).unwrap().count(), 1, "같은 그림은 파일 하나");
        assert_eq!(s.messages()[0].images, vec![img.clone(), img.clone()], "메모리는 그대로");
        let reopened = Session::open(s.dir()).unwrap();
        assert_eq!(reopened.messages(), s.messages());
        let f = s.fork(&tmp()).unwrap();
        assert_eq!(Session::open(f.dir()).unwrap().messages()[0].images.len(), 2, "fork 도 그림을 옮긴다");
        fs::remove_dir_all(s.dir().join("images")).unwrap();
        let gone = Session::open(s.dir()).unwrap();
        assert!(gone.messages()[0].images.is_empty() && gone.messages()[0].content.contains("[missing image]"));
    }

    #[test]
    fn header_logged_only_on_change() {
        let mut s = Session::create(&tmp()).unwrap();
        let tools = vec![ToolSpec { name: "t".into(), description: "d".into(), parameters: json!({}) }];
        assert!(s.ensure_header("lite", "q", &tools, &json!({})).unwrap());
        assert!(!s.ensure_header("lite", "q", &tools, &json!({})).unwrap());
        assert!(s.ensure_header("lite", "q2", &tools, &json!({})).unwrap());
        let headers = s.records().iter().filter(|r| matches!(r.event, Event::Header { .. })).count();
        assert_eq!(headers, 2);
    }

    #[test]
    fn rejects_future_version_and_skips_ignorable() {
        let dir = tmp();
        fs::write(dir.join("session.v9.jsonl"), "").unwrap();
        assert!(matches!(Session::open(&dir), Err(SessionError::Unsupported { found: 9, .. })));

        let dir = tmp();
        let lines = [
            r#"{"seq":0,"ts_ms":1,"type":"user/message","text":"a"}"#,
            r#"{"seq":1,"ts_ms":2,"type":"future/thing","ignorable":true}"#,
        ];
        fs::write(dir.join("session.v1.jsonl"), lines.join("\n")).unwrap();
        let s = Session::open(&dir).unwrap();
        assert_eq!(s.messages().len(), 1);

        let dir = tmp();
        fs::write(dir.join("session.v1.jsonl"), r#"{"seq":0,"ts_ms":1,"type":"future/thing"}"#).unwrap();
        assert!(
            matches!(Session::open(&dir), Err(SessionError::Corrupt { .. })),
            "모르는 이벤트는 ignorable 이 아니면 크게 실패"
        );
    }

    #[test]
    fn compaction_replaces_prefix_and_survives_reopen() {
        let mut s = Session::create(&tmp()).unwrap();
        s.append(Event::System { text: "sys".into() }).unwrap();
        s.append(Event::User { text: "old question".into(), images: vec![] }).unwrap();
        s.append(Event::Assistant {
            text: "old answer".into(),
            tool_calls: vec![],
            usage: Usage::default(),
            reasoning: None,
            effort: None,
        })
        .unwrap();
        let keep = s.append(Event::User { text: "new question".into(), images: vec![] }).unwrap().seq;
        s.append(Event::Compaction { summary: "asked old, got old".into(), retained_from_seq: keep }).unwrap();
        let roles: Vec<_> = s.messages().iter().map(|m| (m.role, m.content.clone())).collect();
        assert_eq!(roles.len(), 3);
        assert_eq!(roles[0].1, "sys");
        assert!(roles[1].1.contains("asked old, got old"));
        assert_eq!(roles[2].1, "new question");
        let reopened = Session::open(s.dir()).unwrap();
        assert_eq!(reopened.messages(), s.messages(), "압축도 로그만으로 재구성된다");
    }

    #[test]
    fn prune_replaces_tool_results_clears_subsequent_reasoning_and_survives_reopen() {
        let mut s = Session::create(&tmp()).unwrap();
        s.append(Event::System { text: "sys".into() }).unwrap();
        s.append(Event::User { text: "inspect".into(), images: vec![] }).unwrap();
        let call1 = ToolCall { id: "c1".into(), name: "read_file".into(), arguments: r#"{"path":"a.rs"}"#.into() };
        s.append(Event::Assistant {
            text: String::new(),
            tool_calls: vec![call1],
            usage: Usage::default(),
            reasoning: Some(Reasoning { text: "before".into(), opaque: None, source: "test".into() }),
            effort: None,
        })
        .unwrap();
        let r1 = s
            .append(Event::ToolResult {
                call_id: "c1".into(),
                name: "read_file".into(),
                content: "very long file content".into(),
                outcome: Outcome::Ok,
            })
            .unwrap()
            .seq;
        let call2 = ToolCall { id: "c2".into(), name: "read_file".into(), arguments: r#"{"path":"b.rs"}"#.into() };
        s.append(Event::Assistant {
            text: String::new(),
            tool_calls: vec![call2],
            usage: Usage::default(),
            reasoning: Some(Reasoning { text: "after".into(), opaque: None, source: "test".into() }),
            effort: None,
        })
        .unwrap();
        s.append(Event::ToolResult {
            call_id: "c2".into(),
            name: "read_file".into(),
            content: "keep me".into(),
            outcome: Outcome::Ok,
        })
        .unwrap();

        let mut repl = BTreeMap::new();
        repl.insert(r1, "[archived]".into());
        s.append(Event::prune(repl)).unwrap();

        let raw = fs::read_to_string(s.dir().join(file_name(FORMAT_VERSION))).unwrap();
        assert!(raw.contains(r#""type":"context/prune""#));
        assert!(raw.contains(r#""ignorable":true"#), "구버전 하위 호환을 위해 ignorable:true 가 기록돼야 한다");
        assert_eq!(s.messages()[3].content, "[archived]");
        assert_eq!(s.messages()[5].content, "keep me");
        assert!(s.messages()[2].reasoning.is_some(), "변경 이전 추론은 유지");
        assert!(s.messages()[4].reasoning.is_none(), "변경 이후 추론은 제거");

        let reopened = Session::open(s.dir()).unwrap();
        assert_eq!(reopened.messages(), s.messages(), "프루닝도 로그만으로 바이트 단위 재구성된다");
    }

    #[cfg(unix)]
    #[test]
    fn turn_lock_is_exclusive_and_released_on_drop() {
        use std::os::unix::io::AsRawFd;
        let root = std::env::temp_dir().join(format!("xita-sess-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let s = Session::create(&root).unwrap();
        let guard = s.lock().unwrap();
        // 다른 손잡이에서 비배타 시도 → 잠금 중이라 실패해야 한다
        let f2 = std::fs::OpenOptions::new().write(true).open(s.dir().join("turn.lock")).unwrap();
        let rc = unsafe { libc::flock(f2.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_ne!(rc, 0, "잠금 중엔 다른 손잡이가 못 잡는다");
        drop(guard);
        let rc2 = unsafe { libc::flock(f2.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(rc2, 0, "drop 후엔 잡힌다");
        let _ = std::fs::remove_dir_all(&root);
    }
}
