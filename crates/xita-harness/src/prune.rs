//! 자동 압축 전 무비용 로컬 2단계 프루닝.
//!
//! LLM 요약 호출을 피하기 위해 압축 임계치 도달 시 먼저 로컬에서 두 단계를 시도한다:
//! 1. **중복 읽기 제거 (`stale_reads`)**: 같은 파일 버전을 뒤에서 더 넓은 범위로 다시 읽었으면
//!    앞선 읽기 결과를 짧은 안내로 치환한다. 현재 세션에서 기록한 파일 해시가 있으면 해시로 버전 일치
//!    여부를 판정하고, 재개 세션 등 해시가 없으면 중간에 수정 도구(`edit_file`·`write_file`·`shell`)가
//!    없었을 때만 동일 버전으로 본다.
//! 2. **오래된 대형 출력 오프로드 (`tool_output_offload`)**: 최근 N개 호출과 마지막 배치를 제외한
//!    오래된 읽기/검색 도구(`read_file`·`grep`·`glob`·`web_fetch`)의 대형 출력을 비밀값 마스킹 후
//!    `<session_dir>/pages/prune-<seq>.txt` 에 저장하고 앞 15줄(최대 500자) 미리보기 + `context_recall` 포인터로 바꾼다.
//!
//! ## Model Experience
//! - What the model sees: 중복된 옛 `read_file` 은 한 줄 안내로, 오래된 대형 읽기/검색 결과는 앞 15줄 미리보기 +
//!   `context_recall` 페이지 포인터로 보인다.
//! - Token effect: 요약 LLM 호출 없이 30% 이상 컨텍스트를 줄일 수 있을 때만 적용된다.
//! - KV Cache effect: 자동 압축 임계치에 도달했을 때만 실행되므로 평상시 prefix cache 를 깨지 않는다.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use xita_session::{Event, Outcome, Session};

use crate::compact;
use crate::hooks::pages_dir;
use crate::leak;

const STALE_READ_NOTICE: &str = "[pruned: superseded by a later wider read of the same file version]";
const ARCHIVED_MARKER: &str = "[archived tool output:";
const PAGED_MARKER: &str = "[paged out:";
const OFFLOAD_TOOLS: &[&str] = &["read_file", "grep", "glob", "web_fetch"];
const DEFAULT_READ_LIMIT: usize = 2000;

#[derive(Debug, Clone, Copy)]
pub struct PrunePolicy {
    pub enabled: bool,
    pub keep_recent_calls: usize,
    pub offload_min_bytes: usize,
    pub min_savings_ratio: f64,
    pub target_threshold_ratio: f64,
    pub preview_lines: usize,
    pub preview_chars: usize,
}

impl Default for PrunePolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            keep_recent_calls: 12,
            offload_min_bytes: 4096,
            min_savings_ratio: 0.30,
            target_threshold_ratio: 0.85,
            preview_lines: 15,
            preview_chars: 500,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneReport {
    pub pruned_count: usize,
    pub offloaded_count: usize,
    pub before_tokens: u64,
    pub after_tokens: u64,
}

#[derive(Debug, Clone)]
struct CallRecord {
    call_index: usize,
    batch_index: usize,
    result_seq: u64,
    name: String,
    arguments: String,
    outcome: Outcome,
    current_content: String,
}

#[derive(Debug, Clone)]
struct ReadSpan {
    seq: u64,
    version_key: String,
    offset: usize,
    end: usize,
    truncated: bool,
    current_len: usize,
}

/*
 * 변경 전 정책: 자동 압축 임계치에 도달하면 즉시 LLM 요약 압축(`compact`)을 호출했다.
 * 변경 후 정책: LLM 요약 전에 무비용 로컬 2단계 프루닝(1단계 중복 읽기 제거, 2단계 오래된 대형 읽기/검색 출력
 *   미리보기+`pages/prune-<seq>.txt` 오프로드)을 먼저 시도한다. 이전 대비 `min_savings_ratio` 이상 절감되고
 *   임계치의 `target_threshold_ratio` 미만일 때만 `Event::Prune` 을 기록하며, 미달·실패 시 임시 파일을 전부
 *   롤백하고 기존 LLM 요약 압축으로 폴백한다.
 * 변경 이유: 불필요한 요약 LLM 호출과 문맥 손실을 줄이면서 기존 `context_recall` 인프라로 무손실 복구를 지원하기 위함.
 * 영향 범위: `auto_compact` 및 `local_prune` 이 켜진 세션의 자동 압축 시점. 임계치 미만 턴·수동 `/compact` 에는 영향 없음.
 */
pub fn try_local_prune(
    session: &mut Session,
    threshold: u64,
    policy: PrunePolicy,
    read_hashes: Option<&HashMap<PathBuf, Vec<String>>>,
) -> Option<PruneReport> {
    if !policy.enabled || threshold == 0 {
        return None;
    }
    let before_tokens: u64 = session.messages().iter().map(compact::estimate).sum();
    if before_tokens == 0 {
        return None;
    }
    let calls = collect_calls(session);
    if calls.is_empty() {
        return None;
    }

    let stale = plan_stale_reads(&calls, read_hashes);
    if !stale.is_empty() {
        let after = estimate_after(session, &stale);
        if accepts(before_tokens, after, threshold, policy) {
            let pruned_count = stale.len();
            if session.append(Event::prune(stale)).is_ok() {
                let actual_after = session.messages().iter().map(compact::estimate).sum();
                return Some(PruneReport {
                    pruned_count,
                    offloaded_count: 0,
                    before_tokens,
                    after_tokens: actual_after,
                });
            }
            return None;
        }
    }

    let offload_targets = select_offload_targets(&calls, &stale, policy);
    if offload_targets.is_empty() {
        return None;
    }
    let mut combined = stale;
    let mut to_archive: Vec<(u64, String)> = Vec::with_capacity(offload_targets.len());
    for call in offload_targets {
        let page_id = format!("prune-{}", call.result_seq);
        let placeholder = build_offload_placeholder(&call.current_content, &page_id, policy);
        if placeholder.len() >= call.current_content.len() {
            continue;
        }
        combined.insert(call.result_seq, placeholder);
        to_archive.push((call.result_seq, call.current_content));
    }
    if to_archive.is_empty() {
        return None;
    }

    let after = estimate_after(session, &combined);
    if !accepts(before_tokens, after, threshold, policy) {
        return None;
    }

    let dir = pages_dir(session.dir());
    if fs::create_dir_all(&dir).is_err() {
        return None;
    }
    let mut written: Vec<PathBuf> = Vec::with_capacity(to_archive.len());
    for (seq, content) in &to_archive {
        let path = dir.join(format!("prune-{seq}.txt"));
        let (safe, _) = leak::redact(content);
        if write_private(&path, &safe).is_err() {
            cleanup(&written);
            return None;
        }
        written.push(path);
    }

    let pruned_count = combined.len();
    let offloaded_count = written.len();
    if session.append(Event::prune(combined)).is_err() {
        cleanup(&written);
        return None;
    }
    let actual_after = session.messages().iter().map(compact::estimate).sum();
    Some(PruneReport { pruned_count, offloaded_count, before_tokens, after_tokens: actual_after })
}

fn accepts(before: u64, after: u64, threshold: u64, policy: PrunePolicy) -> bool {
    if after >= before {
        return false;
    }
    let savings = (before - after) as f64 / before as f64;
    let max_after = (threshold as f64 * policy.target_threshold_ratio) as u64;
    savings >= policy.min_savings_ratio && after < max_after
}

fn estimate_after(session: &Session, replacements: &BTreeMap<u64, String>) -> u64 {
    session
        .messages()
        .iter()
        .zip(session.message_seqs())
        .map(|(m, &seq)| {
            if m.role == xita_llm::Role::Tool
                && let Some(text) = replacements.get(&seq)
            {
                let mut cloned = m.clone();
                cloned.content = text.clone();
                compact::estimate(&cloned)
            } else {
                compact::estimate(m)
            }
        })
        .sum()
}

fn collect_calls(session: &Session) -> Vec<CallRecord> {
    let current_by_seq: HashMap<u64, &str> = session
        .messages()
        .iter()
        .zip(session.message_seqs())
        .filter(|(m, _)| m.role == xita_llm::Role::Tool)
        .map(|(m, &seq)| (seq, m.content.as_str()))
        .collect();

    let records = session.records();
    let start = records.iter().rposition(|r| matches!(r.event, Event::Compaction { .. })).map_or(0, |i| i + 1);

    let mut pending: HashMap<String, VecDeque<(usize, usize, String, String)>> = HashMap::new();
    let mut out = Vec::new();
    let mut call_index = 0usize;
    let mut batch_index = 0usize;

    for rec in &records[start..] {
        match &rec.event {
            Event::Assistant { tool_calls, .. } if !tool_calls.is_empty() => {
                batch_index += 1;
                for c in tool_calls {
                    call_index += 1;
                    pending.entry(c.id.clone()).or_default().push_back((
                        call_index,
                        batch_index,
                        c.name.clone(),
                        c.arguments.clone(),
                    ));
                }
            }
            Event::ToolResult { call_id, name, outcome, .. } => {
                let Some(entry) = pending.get_mut(call_id).and_then(VecDeque::pop_front) else {
                    continue;
                };
                let Some(&current_content) = current_by_seq.get(&rec.seq) else {
                    continue;
                };
                out.push(CallRecord {
                    call_index: entry.0,
                    batch_index: entry.1,
                    result_seq: rec.seq,
                    name: if entry.2.is_empty() { name.clone() } else { entry.2 },
                    arguments: entry.3,
                    outcome: *outcome,
                    current_content: current_content.to_string(),
                });
            }
            _ => {}
        }
    }
    out
}

fn plan_stale_reads(
    calls: &[CallRecord],
    read_hashes: Option<&HashMap<PathBuf, Vec<String>>>,
) -> BTreeMap<u64, String> {
    let mut read_counts: HashMap<String, usize> = HashMap::new();
    for c in calls {
        if c.name == "read_file"
            && c.outcome == Outcome::Ok
            && let Some((path, _, _)) = parse_read_args(&c.arguments)
        {
            *read_counts.entry(path).or_default() += 1;
        }
    }

    let mut seen_per_path: HashMap<String, usize> = HashMap::new();
    let mut epochs: HashMap<String, u64> = HashMap::new();
    let mut global_shell_epoch = 0u64;
    let mut spans: Vec<ReadSpan> = Vec::new();

    for c in calls {
        match c.name.as_str() {
            "edit_file" | "write_file" => {
                if let Some(p) = parse_path_arg(&c.arguments) {
                    *epochs.entry(p).or_default() += 1;
                }
            }
            "shell" => {
                global_shell_epoch += 1;
            }
            "read_file" if c.outcome == Outcome::Ok => {
                let Some((path, offset, limit)) = parse_read_args(&c.arguments) else {
                    continue;
                };
                if c.current_content.starts_with("directory ") {
                    continue;
                }
                let idx = *seen_per_path.entry(path.clone()).or_default();
                *seen_per_path.get_mut(&path).unwrap() += 1;

                let hash_key = read_hashes.and_then(|map| {
                    let list = find_hash_list(map, &path)?;
                    if list.len() == *read_counts.get(&path)? {
                        list.get(idx).map(|h| format!("hash:{path}\0{h}"))
                    } else {
                        None
                    }
                });
                let version_key = hash_key.unwrap_or_else(|| {
                    let file_epoch = epochs.get(&path).copied().unwrap_or(0);
                    format!("epoch:{path}\0{file_epoch}\0{global_shell_epoch}")
                });
                let truncated = is_truncated_read(&c.current_content);
                spans.push(ReadSpan {
                    seq: c.result_seq,
                    version_key,
                    offset,
                    end: offset.saturating_add(limit),
                    truncated,
                    current_len: c.current_content.len(),
                });
            }
            _ => {}
        }
    }

    let mut known: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
    let mut replacements = BTreeMap::new();

    for span in spans.into_iter().rev() {
        let covered = known
            .get(&span.version_key)
            .is_some_and(|ranges| ranges.iter().any(|&(o, e)| o <= span.offset && e >= span.end));
        if covered && span.current_len > STALE_READ_NOTICE.len() {
            replacements.insert(span.seq, STALE_READ_NOTICE.to_string());
        }
        if !span.truncated {
            known.entry(span.version_key).or_default().push((span.offset, span.end));
        }
    }
    replacements
}

fn find_hash_list<'a>(map: &'a HashMap<PathBuf, Vec<String>>, raw_path: &str) -> Option<&'a Vec<String>> {
    if let Some(v) = map.get(Path::new(raw_path)) {
        return Some(v);
    }
    let target = Path::new(raw_path);
    map.iter().find(|(k, _)| k.ends_with(target)).map(|(_, v)| v)
}

fn select_offload_targets(
    calls: &[CallRecord],
    already_pruned: &BTreeMap<u64, String>,
    policy: PrunePolicy,
) -> Vec<CallRecord> {
    let max_call = calls.iter().map(|c| c.call_index).max().unwrap_or(0);
    let recent_cutoff = max_call.saturating_sub(policy.keep_recent_calls);
    let latest_batch = calls.iter().map(|c| c.batch_index).max().unwrap_or(0);

    calls
        .iter()
        .filter(|c| {
            !already_pruned.contains_key(&c.result_seq)
                && c.outcome == Outcome::Ok
                && OFFLOAD_TOOLS.contains(&c.name.as_str())
                && c.call_index <= recent_cutoff
                && c.batch_index < latest_batch
                && c.current_content.len() > policy.offload_min_bytes
                && !c.current_content.contains(PAGED_MARKER)
                && !c.current_content.contains(ARCHIVED_MARKER)
        })
        .cloned()
        .collect()
}

fn build_offload_placeholder(content: &str, page_id: &str, policy: PrunePolicy) -> String {
    let total_chars = content.chars().count();
    let total_lines = content.lines().count();
    let mut preview = String::new();
    let mut char_count = 0usize;
    for (i, line) in content.lines().enumerate() {
        if i >= policy.preview_lines || char_count >= policy.preview_chars {
            break;
        }
        if i > 0 {
            preview.push('\n');
            char_count += 1;
        }
        let remain = policy.preview_chars.saturating_sub(char_count);
        let chunk: String = line.chars().take(remain).collect();
        char_count += chunk.chars().count();
        preview.push_str(&chunk);
    }
    format!(
        "{preview}\n…\n{ARCHIVED_MARKER} {total_chars} chars, {total_lines} lines. page id: {page_id}. Read more with context_recall {{\"page\": \"{page_id}\", \"start_line\": 1, \"end_line\": 100}} or {{\"page\": \"{page_id}\", \"query\": \"text\"}}]"
    )
}

fn parse_read_args(arguments: &str) -> Option<(String, usize, usize)> {
    let v: serde_json::Value = serde_json::from_str(arguments).ok()?;
    let path = v.get("path")?.as_str()?.to_string();
    let offset = v.get("offset").and_then(|x| x.as_u64()).unwrap_or(1).max(1) as usize;
    let limit = v.get("limit").and_then(|x| x.as_u64()).map_or(DEFAULT_READ_LIMIT, |n| n as usize).max(1);
    Some((path, offset, limit))
}

fn parse_path_arg(arguments: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(arguments).ok()?;
    v.get("path").and_then(|x| x.as_str()).map(ToString::to_string)
}

fn is_truncated_read(content: &str) -> bool {
    content.contains(PAGED_MARKER) || content.contains(ARCHIVED_MARKER) || content.contains(" …\n")
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(text.as_bytes())
}

fn cleanup(paths: &[PathBuf]) {
    for p in paths {
        let _ = fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xita_llm::{ToolCall, Usage};

    fn tmp_session() -> (PathBuf, Session) {
        let dir = std::env::temp_dir().join(format!(
            "xita-prune-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let s = Session::create(&dir).unwrap();
        (dir, s)
    }

    fn push_call(s: &mut Session, id: &str, name: &str, args: &str, content: &str, outcome: Outcome) -> u64 {
        s.append(Event::Assistant {
            text: String::new(),
            tool_calls: vec![ToolCall { id: id.into(), name: name.into(), arguments: args.into() }],
            usage: Usage::default(),
            reasoning: None,
            effort: None,
        })
        .unwrap();
        s.append(Event::ToolResult { call_id: id.into(), name: name.into(), content: content.into(), outcome })
            .unwrap()
            .seq
    }

    #[test]
    fn stale_reads_pruned_when_later_wider_read_has_same_hash_even_across_shell() {
        let (dir, mut s) = tmp_session();
        s.append(Event::System { text: "sys".into() }).unwrap();
        s.append(Event::User { text: "inspect".into(), images: vec![] }).unwrap();
        let big = "line of code\n".repeat(400);
        let r1 = push_call(&mut s, "c1", "read_file", r#"{"path":"a.rs","offset":1,"limit":50}"#, &big, Outcome::Ok);
        push_call(&mut s, "c2", "shell", r#"{"command":"git status"}"#, "clean", Outcome::Ok);
        let _r2 = push_call(&mut s, "c3", "read_file", r#"{"path":"a.rs","offset":1,"limit":200}"#, &big, Outcome::Ok);

        let mut hashes = HashMap::new();
        hashes.insert(PathBuf::from("a.rs"), vec!["samehash".into(), "samehash".into()]);

        let report = try_local_prune(
            &mut s,
            10_000,
            PrunePolicy { min_savings_ratio: 0.25, target_threshold_ratio: 0.9, ..PrunePolicy::default() },
            Some(&hashes),
        );
        assert!(report.is_some(), "같은 해시라면 중간 shell 이 있어도 중복 읽기를 정리해야 한다");
        let msg = s.messages().iter().zip(s.message_seqs()).find(|&(_, &seq)| seq == r1).unwrap().0;
        assert_eq!(msg.content, STALE_READ_NOTICE);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_reads_preserved_when_edited_in_between_without_hashes() {
        let (dir, mut s) = tmp_session();
        s.append(Event::System { text: "sys".into() }).unwrap();
        let big = "old content\n".repeat(400);
        let r1 = push_call(&mut s, "c1", "read_file", r#"{"path":"a.rs","offset":1,"limit":50}"#, &big, Outcome::Ok);
        push_call(&mut s, "c2", "edit_file", r#"{"path":"a.rs"}"#, "edited", Outcome::Ok);
        let _r2 = push_call(&mut s, "c3", "read_file", r#"{"path":"a.rs","offset":1,"limit":200}"#, &big, Outcome::Ok);

        let report = try_local_prune(
            &mut s,
            10_000,
            PrunePolicy { min_savings_ratio: 0.1, target_threshold_ratio: 0.99, ..PrunePolicy::default() },
            None,
        );
        assert!(report.is_none(), "중간에 edit_file 이 있으면 이전 읽기를 지우면 안 된다");
        let msg = s.messages().iter().zip(s.message_seqs()).find(|&(_, &seq)| seq == r1).unwrap().0;
        assert_eq!(msg.content, big);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn offload_archives_old_large_outputs_with_preview_and_keeps_recent_and_shell() {
        let (dir, mut s) = tmp_session();
        s.append(Event::System { text: "sys".into() }).unwrap();
        let huge = (1..=300).map(|i| format!("row {i:03} payload content here")).collect::<Vec<_>>().join("\n");
        let old_read = push_call(&mut s, "c1", "read_file", r#"{"path":"big.rs"}"#, &huge, Outcome::Ok);
        let old_shell = push_call(&mut s, "c2", "shell", r#"{"command":"cargo test"}"#, &huge, Outcome::Ok);
        let recent = push_call(&mut s, "c3", "grep", r#"{"pattern":"foo"}"#, "small", Outcome::Ok);

        let policy = PrunePolicy {
            keep_recent_calls: 1,
            offload_min_bytes: 1024,
            min_savings_ratio: 0.25,
            target_threshold_ratio: 0.95,
            ..PrunePolicy::default()
        };
        let rep = try_local_prune(&mut s, 20_000, policy, None).expect("오프로드 성공");
        assert_eq!(rep.offloaded_count, 1);

        let page_file = pages_dir(s.dir()).join(format!("prune-{old_read}.txt"));
        assert!(page_file.is_file(), "아카이브 파일이 생성돼야 한다");
        let archived = fs::read_to_string(&page_file).unwrap();
        assert_eq!(archived, huge);

        let old_read_msg = s.messages().iter().zip(s.message_seqs()).find(|&(_, &seq)| seq == old_read).unwrap().0;
        assert!(old_read_msg.content.contains("row 001"), "앞 15줄 미리보기가 포함돼야 한다");
        assert!(old_read_msg.content.contains(&format!("prune-{old_read}")));

        let old_shell_msg = s.messages().iter().zip(s.message_seqs()).find(|&(_, &seq)| seq == old_shell).unwrap().0;
        assert_eq!(old_shell_msg.content, huge, "shell 결과는 오프로드 대상이 아니다");

        let recent_msg = s.messages().iter().zip(s.message_seqs()).find(|&(_, &seq)| seq == recent).unwrap().0;
        assert_eq!(recent_msg.content, "small");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn offload_rolls_back_when_savings_below_threshold() {
        let (dir, mut s) = tmp_session();
        s.append(Event::System { text: "sys".into() }).unwrap();
        let huge = "a".repeat(6000);
        let old_read = push_call(&mut s, "c1", "read_file", r#"{"path":"big.rs"}"#, &huge, Outcome::Ok);
        push_call(&mut s, "c2", "shell", r#"{"command":"test"}"#, &"b".repeat(40_000), Outcome::Ok);

        let policy = PrunePolicy { keep_recent_calls: 1, offload_min_bytes: 1024, ..PrunePolicy::default() };
        assert!(try_local_prune(&mut s, 100_000, policy, None).is_none());
        assert!(!pages_dir(s.dir()).join(format!("prune-{old_read}.txt")).exists(), "미달 시 파일 미생성");
        let _ = fs::remove_dir_all(&dir);
    }
}
