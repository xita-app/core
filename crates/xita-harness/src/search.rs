//! 검색 도구: `grep`(내용, 정규식), `glob`(파일 이름 패턴). `.gitignore`·숨김 파일은 ripgrep 처럼 건너뛴다.
//!
//! ## Model Experience
//! - What the model sees: 두 도구 스키마 (약 350 토큰). 결과는 작업 폴더 기준 상대 경로.
//! - Token effect: 기본은 파일 목록만 (최대 200개). 줄 내용은 `output_mode: "content"` 일 때만, 최대 300줄·줄당 300자.
//! - KV Cache effect: 스키마 고정.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ignore::overrides::{Override, OverrideBuilder};
use ignore::{WalkBuilder, WalkState};
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};
use xita_llm::{BoxFuture, ToolSpec};
use xita_tools::{Concurrency, Registry, Tool, ToolOutput};

use crate::fs_tools::Roots;

const MAX_FILES: usize = 200;
const MAX_LINES: usize = 300;
const LINE_CHARS: usize = 300;
/// 이보다 큰 파일은 내용 검색에서 뺀다
const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// 검색 한 번에 쓰는 최대 시간. 넘기면 그때까지 찾은 것만 돌려준다
const TIME_LIMIT: Duration = Duration::from_secs(30);

/*
 * 변경 전 정책: grep·glob 은 시간 한도 없이 트리 끝까지 돌았다. 턴을 취소해도 검색 스레드는 계속 돌았고,
 *   grep 은 코어 수만큼 스레드를 써서 디스크·CPU 를 다 잡았다.
 * 변경 후 정책: 30초가 지나거나 도구가 취소되면(future drop) 순회를 멈추고, 그때까지 찾은 결과에 "중간에 멈춤" 을 붙인다.
 *   grep 스레드는 코어의 절반(1~8개)만 쓴다.
 * 변경 이유: 큰 폴더(~/workspace 전체 등)를 검색하면 몇 분씩 멈춘 것처럼 보이고, 취소해도 뒤에서 기계를 붙잡았다 (사용자 지적: 실행 중 프리징).
 * 영향 범위: grep·glob 도구. 30초 안에 끝나는 검색은 결과가 그대로다.
 */
/// 검색을 멈추는 신호: 도구가 취소되거나 시간 한도가 지나면 선다
struct Stop {
    flag: Arc<AtomicBool>,
    until: Instant,
}

impl Stop {
    fn new(flag: Arc<AtomicBool>) -> Self {
        Self { flag, until: Instant::now() + TIME_LIMIT }
    }
    fn hit(&self) -> bool {
        self.flag.load(Ordering::Relaxed) || Instant::now() >= self.until
    }
}

/// 도구 future 가 끝나거나 취소돼 drop 되면 검색 스레드에 멈추라고 알린다
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// 검색을 스레드에서 돌리고, 이 future 가 drop 되면 검색도 멈춘다
async fn run_stoppable(f: impl FnOnce(&Stop) -> Result<String, String> + Send + 'static) -> ToolOutput {
    let flag = Arc::new(AtomicBool::new(false));
    let _guard = StopOnDrop(flag.clone());
    let stop = Stop::new(flag);
    match tokio::task::spawn_blocking(move || f(&stop)).await {
        Ok(Ok(s)) => ToolOutput::ok(s),
        Ok(Err(e)) => ToolOutput::error(e),
        Err(e) => ToolOutput::error(e.to_string()),
    }
}

/// 다 못 본 폴더를 이만큼까지 이름으로 알린다
const MAX_LEFT: usize = 20;

/// 검색이 멈췄을 때 붙이는 안내. `left` 는 못 봤거나 일부만 본 폴더 (이름순)
fn stopped_note(cwd: &Path, left: &[PathBuf]) -> String {
    let mut note = format!("search stopped after {}s, results are partial", TIME_LIMIT.as_secs());
    if left.is_empty() {
        note.push_str(": narrow with path/glob");
        return note;
    }
    let names: Vec<String> = left.iter().take(MAX_LEFT).map(|p| format!("{}/", shown(cwd, p))).collect();
    note.push_str(&format!(". Not searched (first one only partly): {}", names.join(", ")));
    if left.len() > MAX_LEFT {
        note.push_str(&format!(" and {} more", left.len() - MAX_LEFT));
    }
    note.push_str(". Search those with path set to one of them");
    note
}

/*
 * 변경 전 정책: 검색이 멈췄다는 안내를 결과 맨 끝에 붙였다.
 * 변경 후 정책: 안내를 결과 맨 앞에 둔다.
 * 변경 이유: 컨텍스트 압축 때 긴 도구 결과는 앞 2,000자만 요약 모델에 넘어가서, 끝의 안내가 잘리면
 *   다음 턴들이 부분 결과를 전체 결과로 믿었다 (사용자 지적).
 * 영향 범위: 시간 한도에 걸린 grep·glob 결과의 줄 순서. 다 돈 검색은 그대로.
 */
/// 멈춘 검색이면 결과 앞에 안내를 붙인다
fn with_note(cwd: &Path, left: Option<&[PathBuf]>, text: String) -> String {
    match left {
        Some(left) => format!("{}\n{text}", stopped_note(cwd, left)),
        None => text,
    }
}

fn search_threads() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get() / 2).clamp(1, 8)
}

fn overrides(root: &Path, glob: Option<&str>) -> Result<Option<Override>, String> {
    let Some(g) = glob.filter(|g| !g.trim().is_empty()) else { return Ok(None) };
    let mut o = OverrideBuilder::new(root);
    o.add(g).map_err(|e| format!("bad glob {g}: {e}"))?;
    o.build().map(Some).map_err(|e| format!("bad glob {g}: {e}"))
}

fn walker(dir: &Path, over: Option<&Override>) -> WalkBuilder {
    let mut b = WalkBuilder::new(dir);
    b.hidden(true).git_ignore(true).git_global(true).git_exclude(true).parents(true).require_git(false);
    if let Some(o) = over {
        b.overrides(o.clone());
    }
    b
}

/*
 * 변경 전 정책: 트리 전체를 한 번에 병렬로 돌다가 시간 한도에 걸리면 "일부 결과" 라고만 알렸다. 어느 파일을 못 봤는지는
 *   실행마다 달랐고 알 수 없었다.
 * 변경 후 정책: 맨 위 파일을 먼저 보고, 맨 위 폴더를 이름순으로 하나씩(폴더 안은 병렬로) 돈다. 멈추면 아직 못 본 폴더와
 *   돌던 폴더를 이름으로 돌려준다.
 * 변경 이유: 부분 결과만으로는 정확도가 떨어진다 (사용자 지적). 빠진 곳을 알면 모델이 그 폴더만 골라 이어서 찾을 수 있다.
 * 영향 범위: grep·glob 의 순회 순서 (결과는 따로 정렬하므로 그대로)와 멈췄을 때의 안내 문구.
 */
/// `root` 아래 파일마다 `visit` 를 부른다. 다 돌면 None, 멈추면 못 봤거나 일부만 본 폴더 목록을 돌려준다
fn walk(
    root: &Path,
    glob: Option<&str>,
    stop: &Stop,
    visit: &(dyn Fn(&Path) + Sync),
) -> Result<Option<Vec<PathBuf>>, String> {
    let over = overrides(root, glob)?;
    let (mut files, mut dirs) = (Vec::new(), Vec::new());
    for entry in walker(root, over.as_ref()).max_depth(Some(1)).sort_by_file_name(|a, b| a.cmp(b)).build() {
        let Ok(entry) = entry else { continue };
        let Some(t) = entry.file_type() else { continue };
        if t.is_file() {
            files.push(entry.into_path());
        } else if t.is_dir() && entry.depth() == 1 {
            dirs.push(entry.into_path());
        }
    }
    for f in &files {
        if stop.hit() {
            return Ok(Some(dirs));
        }
        visit(f);
    }
    for (i, dir) in dirs.iter().enumerate() {
        let stopped = AtomicBool::new(false);
        if !stop.hit() {
            walker(dir, over.as_ref()).threads(search_threads()).build_parallel().run(|| {
                let stopped = &stopped;
                Box::new(move |entry| {
                    if stop.hit() {
                        stopped.store(true, Ordering::Relaxed);
                        return WalkState::Quit;
                    }
                    if let Ok(entry) = entry
                        && entry.file_type().is_some_and(|t| t.is_file())
                    {
                        visit(entry.path());
                    }
                    WalkState::Continue
                })
            });
        }
        if stop.hit() || stopped.into_inner() {
            return Ok(Some(dirs[i..].to_vec()));
        }
    }
    Ok(None)
}

fn shown(cwd: &Path, p: &Path) -> String {
    p.strip_prefix(cwd).unwrap_or(p).display().to_string()
}

fn is_text(bytes: &[u8]) -> bool {
    !bytes[..bytes.len().min(8192)].contains(&0)
}

pub struct Grep {
    pub roots: Roots,
}

/// 한 파일의 검색 결과: 경로, 맞은 줄 수, (content 모드) 보여 줄 줄과 그 파일에서 못 담은 줄 수
type FileHits = (PathBuf, usize, Vec<String>, usize);

impl Grep {
    /*
     * 변경 전 정책: 한 스레드로 파일을 하나씩 열어 모든 줄에 정규식을 돌렸다.
     * 변경 후 정책: ripgrep 처럼 여러 스레드로 순회하고, 파일 전체에 먼저 한 번 정규식을 돌려 안 맞는 파일은 줄로 나누지 않는다.
     *   (선검사는 multi_line·crlf 로 줄 단위 검사보다 넓게 잡으므로 놓치는 파일이 없다.) 결과는 경로 순으로 정렬한다.
     * 변경 이유: 같은 트리에서 rg 보다 3~8배 느렸다 (사용자 지적).
     * 영향 범위: grep 도구의 속도와 content 모드의 파일 순서 (이제 경로 순). 걸러내는 파일·잘라내는 한도는 그대로.
     */
    fn run(&self, stop: &Stop, args: &Value) -> Result<String, String> {
        let pattern = args["pattern"].as_str().unwrap_or_default();
        if pattern.is_empty() {
            return Err("missing argument: pattern".into());
        }
        let ci = args["case_insensitive"].as_bool().unwrap_or(false);
        let re = RegexBuilder::new(pattern).case_insensitive(ci).build().map_err(|e| format!("bad regex: {e}"))?;
        let pre = RegexBuilder::new(pattern)
            .case_insensitive(ci)
            .multi_line(true)
            .crlf(true)
            .build()
            .map_err(|e| format!("bad regex: {e}"))?;
        let root = self.roots.resolve_read(args["path"].as_str().unwrap_or("."))?;
        let mode = args["output_mode"].as_str().unwrap_or("files_with_matches");
        let content = mode == "content";
        let ctx = args["context"].as_u64().unwrap_or(0).min(10) as usize;
        let cwd = self.roots.cwd().to_path_buf();
        let found: Mutex<Vec<FileHits>> = Mutex::new(Vec::new());
        let left = walk(&root, args["glob"].as_str(), stop, &|path| {
            if let Some(hit) = search_file(path, &re, &pre, content.then_some((cwd.as_path(), ctx))) {
                found.lock().unwrap_or_else(|e| e.into_inner()).push(hit);
            }
        })?;
        let mut files = found.into_inner().unwrap_or_else(|e| e.into_inner());
        if files.is_empty() {
            return Ok(if let Some(left) = &left {
                format!("no matches for /{pattern}/ yet; {}", stopped_note(&cwd, left))
            } else {
                format!("no matches for /{pattern}/")
            });
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let total: usize = files.iter().map(|f| f.1).sum();
        let head = format!("{total} matches in {} files", files.len());
        let body = match mode {
            "content" => {
                let mut lines_out: Vec<String> = Vec::new();
                let mut more_lines = 0usize;
                for (_, _, lines, more) in &files {
                    more_lines += more;
                    for l in lines {
                        if lines_out.len() >= MAX_LINES {
                            more_lines += 1;
                        } else {
                            lines_out.push(l.clone());
                        }
                    }
                }
                let mut b = lines_out.join("\n");
                if more_lines > 0 {
                    b.push_str(&format!(
                        "\n… {more_lines} more lines (narrow with path/glob or use files_with_matches)"
                    ));
                }
                b
            }
            "count" => files.iter().map(|f| format!("{}:{}", shown(&cwd, &f.0), f.1)).collect::<Vec<_>>().join("\n"),
            _ => {
                let mut b = files.iter().take(MAX_FILES).map(|f| shown(&cwd, &f.0)).collect::<Vec<_>>().join("\n");
                if files.len() > MAX_FILES {
                    b.push_str(&format!("\n… {} more files", files.len() - MAX_FILES));
                }
                b
            }
        };
        Ok(with_note(&cwd, left.as_deref(), format!("{head}\n{body}")))
    }
}

/// 파일 하나를 검사한다. 안 맞거나 크거나 바이너리면 None. `content` 가 있으면 (작업 폴더, 앞뒤 줄 수) 로 보여 줄 줄을 만든다
fn search_file(path: &Path, re: &Regex, pre: &Regex, content: Option<(&Path, usize)>) -> Option<FileHits> {
    if std::fs::metadata(path).map_or(true, |m| m.len() > MAX_FILE_BYTES) {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if !is_text(&bytes) {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes);
    if !pre.is_match(&text) {
        return None;
    }
    let all: Vec<&str> = text.lines().collect();
    let hits: Vec<usize> = all.iter().enumerate().filter(|(_, l)| re.is_match(l)).map(|(i, _)| i).collect();
    if hits.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    let mut more = 0usize;
    if let Some((cwd, ctx)) = content {
        let name = shown(cwd, path);
        let mut last: Option<usize> = None;
        for &h in &hits {
            let from = h.saturating_sub(ctx);
            let to = (h + ctx).min(all.len() - 1);
            if let Some(l) = last
                && from > l + 1
                && out.len() < MAX_LINES
            {
                out.push("--".into());
            }
            let start = from.max(last.map_or(0, |l| l + 1));
            for (i, line) in all.iter().enumerate().take(to + 1).skip(start) {
                // 다른 파일과 합쳐도 MAX_LINES 를 넘겨 보여 줄 일은 없다
                if out.len() >= MAX_LINES {
                    more += 1;
                    continue;
                }
                let sep = if i == h || re.is_match(line) { ':' } else { '-' };
                let body: String = line.chars().take(LINE_CHARS).collect();
                out.push(format!("{name}{sep}{}{sep}{body}", i + 1));
            }
            last = Some(to);
        }
    }
    Some((path.to_path_buf(), hits.len(), out, more))
}

impl Tool for Grep {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grep".into(),
            description: "Search file contents with a regex (Rust regex syntax), skipping .gitignored and hidden files. Default output lists matching files; use output_mode \"content\" for matching lines (with optional context) or \"count\".".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string"},
                    "path": {"type": "string", "description": "file or folder, default the working folder"},
                    "glob": {"type": "string", "description": "only files matching this glob, e.g. *.rs or src/**/*.ts"},
                    "output_mode": {"type": "string", "enum": ["files_with_matches", "content", "count"]},
                    "context": {"type": "integer", "minimum": 0, "maximum": 10, "description": "lines around each match (content mode)"},
                    "case_insensitive": {"type": "boolean"}
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        }
    }
    fn concurrency(&self, _args: &Value) -> Concurrency {
        Concurrency::Safe
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        let me = Grep { roots: self.roots.clone() };
        Box::pin(run_stoppable(move |stop| me.run(stop, &args)))
    }
}

pub struct Glob {
    pub roots: Roots,
}

impl Glob {
    fn run(&self, stop: &Stop, args: &Value) -> Result<String, String> {
        let pattern = args["pattern"].as_str().unwrap_or_default();
        if pattern.is_empty() {
            return Err("missing argument: pattern".into());
        }
        let root = self.roots.resolve_read(args["path"].as_str().unwrap_or("."))?;
        let cwd = self.roots.cwd().to_path_buf();
        let found: Mutex<Vec<(SystemTime, PathBuf)>> = Mutex::new(Vec::new());
        let left = walk(&root, Some(pattern), stop, &|path| {
            let m = std::fs::metadata(path).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
            found.lock().unwrap_or_else(|e| e.into_inner()).push((m, path.to_path_buf()));
        })?;
        let mut found = found.into_inner().unwrap_or_else(|e| e.into_inner());
        if found.is_empty() {
            return Ok(if let Some(left) = &left {
                format!("no files match {pattern} yet; {}", stopped_note(&cwd, left))
            } else {
                format!("no files match {pattern}")
            });
        }
        // 최근에 바뀐 파일이 먼저
        found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let mut out = format!("{} files (newest first)\n", found.len());
        out.push_str(&found.iter().take(MAX_FILES).map(|(_, p)| shown(&cwd, p)).collect::<Vec<_>>().join("\n"));
        if found.len() > MAX_FILES {
            out.push_str(&format!("\n… {} more files", found.len() - MAX_FILES));
        }
        Ok(with_note(&cwd, left.as_deref(), out))
    }
}

impl Tool for Glob {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "glob".into(),
            description: "Find files by name pattern (e.g. **/*.rs, src/**/test_*.py), skipping .gitignored and hidden files. Newest first.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string"},
                    "path": {"type": "string", "description": "folder to search, default the working folder"}
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        }
    }
    fn concurrency(&self, _args: &Value) -> Concurrency {
        Concurrency::Safe
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        let me = Glob { roots: self.roots.clone() };
        Box::pin(run_stoppable(move |stop| me.run(stop, &args)))
    }
}

/*
 * 변경 전 정책: 내용·파일 이름 검색은 셸의 rg·find 로 했다. 출력 크기·경로 제한이 없어 큰 저장소에서 토큰을 많이 썼고,
 *   셸이 꺼진 세션(데몬 기본)에서는 검색을 못 했다.
 * 변경 후 정책: 파일 도구가 켜져 있으면 `grep`·`glob` 을 넣는다. 어디든(인증 정보 파일은 권한 훅이 ask·plan 에서 막는다 — 2026-11-25),
 *   .gitignore·숨김 파일 제외,
 *   결과는 파일 200개·줄 300개까지 잘라 몇 개 더 있는지 알린다.
 * 변경 이유: 기본 검색 도구로 빠르고 안전하게 파일을 찾게 (사용자 요청).
 * 영향 범위: 파일 도구가 켜진 세션의 도구 목록 (+2개, 약 350 토큰).
 */
pub fn register(r: &mut Registry, roots: &Roots) {
    r.register(Arc::new(Grep { roots: roots.clone() })).expect("unique grep");
    r.register(Arc::new(Glob { roots: roots.clone() })).expect("unique glob");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn go() -> Stop {
        Stop::new(Arc::new(AtomicBool::new(false)))
    }

    fn tree(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xita-search-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src/deep")).unwrap();
        std::fs::create_dir_all(d.join("target")).unwrap();
        std::fs::write(d.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(d.join("src/main.rs"), "fn main() {\n    let answer = 42;\n    println!(\"{answer}\");\n}\n")
            .unwrap();
        std::fs::write(d.join("src/deep/lib.rs"), "pub fn answer() -> u8 { 42 }\n").unwrap();
        std::fs::write(d.join("notes.md"), "Answer later\n").unwrap();
        std::fs::write(d.join("target/out.rs"), "answer\n").unwrap();
        d.canonicalize().unwrap()
    }

    #[test]
    fn grep_modes_respect_gitignore_and_glob() {
        let d = tree("grep");
        let g = Grep { roots: Roots::new(d.clone(), &[]) };
        let files = g.run(&go(), &json!({"pattern": "answer"})).unwrap();
        assert!(files.starts_with("3 matches in 2 files"), "{files}");
        assert!(files.contains("src/main.rs") && !files.contains("target"), "{files}");
        let ci = g.run(&go(), &json!({"pattern": "answer", "case_insensitive": true, "glob": "*.md"})).unwrap();
        assert!(ci.contains("notes.md") && !ci.contains("main.rs"), "{ci}");
        let content = g
            .run(&go(), &json!({"pattern": "42", "output_mode": "content", "path": "src/main.rs", "context": 1}))
            .unwrap();
        assert!(
            content.contains("src/main.rs:2:    let answer = 42;") && content.contains("src/main.rs-1-fn main"),
            "{content}"
        );
        // 선검사는 줄 앞뒤 기호(^·$)와 CRLF 줄 끝에서도 줄 단위 검사와 같은 파일을 잡는다
        std::fs::write(d.join("src/crlf.rs"), "x\r\nuse answer\r\n").unwrap();
        let anchored = g.run(&go(), &json!({"pattern": "^use answer$", "output_mode": "count"})).unwrap();
        assert!(anchored.contains("src/crlf.rs:1"), "{anchored}");
        assert!(g.run(&go(), &json!({"pattern": "("})).is_err());
        assert!(g.run(&go(), &json!({"pattern": "localhost", "path": "/etc/hosts"})).is_ok(), "작업 폴더 밖도 찾는다");
        // 인증 정보(~/.ssh 등)를 ask·plan 에서 막는 건 권한 훅이다 — permissions 테스트 (도구는 막지 않는다, 2026-11-25)
    }

    #[test]
    fn glob_finds_files_by_pattern() {
        let d = tree("glob");
        let g = Glob { roots: Roots::new(d.clone(), &[]) };
        let out = g.run(&go(), &json!({"pattern": "**/*.rs"})).unwrap();
        assert!(out.starts_with("2 files") && out.contains("src/deep/lib.rs") && !out.contains("target"), "{out}");
        assert!(g.run(&go(), &json!({"pattern": "*.zig"})).unwrap().starts_with("no files"));
    }

    #[test]
    fn a_stopped_search_returns_partial_results_with_a_note() {
        let d = tree("stop");
        let halted = Stop::new(Arc::new(AtomicBool::new(true)));
        let g = Grep { roots: Roots::new(d.clone(), &[]) };
        let out = g.run(&halted, &json!({"pattern": "answer"})).unwrap();
        assert!(
            out.contains("search stopped after 30s") && out.contains("Not searched (first one only partly): src/"),
            "{out}"
        );
        assert!(!out.contains("target/"), "무시하는 폴더는 못 본 목록에도 넣지 않는다: {out}");
        let noted = with_note(&d, Some(&[d.join("src")]), "3 matches in 2 files\nsrc/main.rs".into());
        assert!(noted.starts_with("search stopped after 30s") && noted.ends_with("src/main.rs"), "{noted}");
        assert_eq!(with_note(&d, None, "x".into()), "x");
        let l = Glob { roots: Roots::new(d.clone(), &[]) };
        let out = l.run(&halted, &json!({"pattern": "**/*.rs"})).unwrap();
        assert!(out.contains("search stopped after 30s"), "{out}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_the_tool_future_stops_the_search() {
        let seen = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let s2 = seen.clone();
        let fut = run_stoppable(move |stop| {
            let _ = tx.send(());
            while !stop.hit() {
                std::thread::sleep(Duration::from_millis(5));
            }
            s2.store(true, Ordering::Relaxed);
            Ok(String::new())
        });
        let h = tokio::spawn(fut);
        rx.recv().unwrap();
        h.abort();
        for _ in 0..200 {
            if seen.load(Ordering::Relaxed) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the search thread kept running after the tool was cancelled");
    }

    #[test]
    fn a_walk_stopped_midway_names_the_folder_in_progress_and_the_rest() {
        let d = tree("midway");
        for name in ["a", "b", "c"] {
            std::fs::create_dir_all(d.join(name)).unwrap();
            std::fs::write(d.join(name).join("f.txt"), "x\n").unwrap();
        }
        let flag = Arc::new(AtomicBool::new(false));
        let stop = Stop::new(flag.clone());
        let left = walk(&d, None, &stop, &|p| {
            if p.starts_with(d.join("b")) {
                flag.store(true, Ordering::Relaxed);
            }
        })
        .unwrap()
        .unwrap();
        assert_eq!(left, vec![d.join("b"), d.join("c"), d.join("src")]);
        assert!(walk(&d, None, &go(), &|_| {}).unwrap().is_none(), "다 돌면 None");
    }
}
