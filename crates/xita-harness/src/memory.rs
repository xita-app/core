//! 세션을 넘어 남는 기억. 사용자의 선호·교정, 코드로는 알 수 없는 프로젝트 사정, 외부 자료 위치를
//! 파일 하나에 하나씩 적어 두고, 다음 세션이 목록을 보고 필요한 것만 읽는다.
//!
//! 저장 위치: `$XITA_HOME/memory/projects/<프로젝트 키>/` (git 저장소면 맨 위 폴더 기준, 아니면 작업 폴더) 와
//! `$XITA_HOME/memory/global/` (모든 프로젝트). 기억 하나 = `<name>.md` (frontmatter `name`·`description`·`type` + 본문).
//! 폴더마다 `MEMORY.md` 목록을 도구가 다시 만든다 (사람이 열어 볼 때용, 모델은 도구로 읽는다).
//!
//! ## Model Experience
//! - What the model sees: `memory_write`·`memory_read`·`memory_delete` 스키마 (약 450 토큰), 그리고 새 세션 system 맨 끝의
//!   `# Memory` 목록 (기억마다 한 줄: 이름·종류·설명). 본문은 `memory_read` 로 필요할 때만 읽는다.
//! - Token effect: 목록 크기만큼 (`[memory] index_max_chars`, 기본 25,000자에서 자른다). 기억이 없으면 0.
//! - KV Cache effect: 목록은 세션 첫 system 메시지에 한 번 기록되고 그 세션 동안 바뀌지 않는다 (세션 중 저장은 다음 세션부터 목록에 보인다).
//!   실행 환경 뒤 맨 끝에 붙어 그 앞의 공유 부분(persona·하네스·도구)은 모든 세션이 그대로 나눈다.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use xita_llm::{BoxFuture, ToolSpec};
use xita_tools::{Concurrency, Registry, Tool, ToolOutput};

/// 기억 종류. 무엇을 남길지는 도구 설명이 모델에게 알려 준다.
const TYPES: [&str; 4] = ["user", "feedback", "project", "reference"];
const SCOPES: [&str; 2] = ["project", "global"];
const INDEX: &str = "MEMORY.md";
/// 이름 최대 길이 (파일 이름이 된다)
const NAME_MAX: usize = 64;

#[derive(Debug, Clone)]
pub struct Store {
    project: PathBuf,
    global: PathBuf,
    /// 프로젝트 폴더 (작업 폴더로 연 경우). 저장할 때 `source` 파일로 남겨 xita 데스크탑이 보여 준다
    source: Option<PathBuf>,
}

/// 프로젝트 기억 폴더 안에 원래 프로젝트 경로를 적어 두는 파일
const SOURCE: &str = "source";

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub name: String,
    pub kind: String,
    pub description: String,
}

impl Store {
    pub fn new(home: &Path, cwd: &Path) -> Self {
        let root = project_root(cwd);
        let mut s = Self::for_key(home, &key_of(&root));
        s.source = Some(root);
        s
    }

    /* 기억 폴더 경로를 한 곳에서 정한다 (새)
     * 변경 전 정책: `$XITA_HOME/memory` 경로를 for_key 와 project_keys 가 각자 home.join("memory") 로 만들었다.
     * 변경 후 정책: `folder(home)` 하나가 그 경로를 만들고, 파일 도구의 기본 허용 폴더(lib.rs tool_roots)도 이 함수를 쓴다.
     * 변경 이유: 기억은 memory_write 가 이미 직접 쓰는 xita 자기 자료인데 파일 도구만 막혀 있어, 다른 프로젝트 기억의
     *   오타를 고치려 하면 "outside the allowed folders" 로 끊겼다 (소유자 2026-11-19). 허용 목록과 실제 위치가 어긋나지 않게 한다.
     * 영향 범위: 경로 값은 전과 같다. 이 폴더를 파일 도구가 기본으로 열게 되는 것만 달라진다.
     */
    /// 기억이 사는 폴더 (`$XITA_HOME/memory`). 파일 도구 기본 허용에도 쓴다.
    pub fn folder(home: &Path) -> PathBuf {
        home.join("memory")
    }

    /// 프로젝트 키(`projects/` 아래 폴더 이름)로 연다 (xita 데스크탑이 프로젝트별로 볼 때)
    pub fn for_key(home: &Path, key: &str) -> Self {
        let root = Self::folder(home);
        Self { project: root.join("projects").join(key), global: root.join("global"), source: None }
    }

    /// 기억이 있는 프로젝트 키 (이름순)
    pub fn project_keys(home: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(Self::folder(home).join("projects"))
            .map(|it| {
                it.filter_map(|e| e.ok())
                    .filter(|e| e.path().is_dir())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    /// 이 프로젝트 기억이 어느 폴더 것인지 (`source` 파일)
    pub fn source(&self) -> Option<String> {
        std::fs::read_to_string(self.project.join(SOURCE)).ok().map(|s| s.trim().to_string())
    }

    /// 본문만 (frontmatter 뺀 것)
    pub fn body(&self, scope: &str, name: &str) -> Option<String> {
        parse(&self.read(scope, name)?).map(|(_, b)| b)
    }

    /// 검사하고 저장한다 (도구·데몬 공용). 바꿨으면 true.
    pub fn put(&self, scope: &str, name: &str, kind: &str, description: &str, content: &str) -> Result<bool, String> {
        if !SCOPES.contains(&scope) {
            return Err(format!("unknown scope {scope:?} (project, global)"));
        }
        let name = valid_name(name.trim())?;
        if !TYPES.contains(&kind) {
            return Err(format!("unknown type {kind:?} (user, feedback, project, reference)"));
        }
        if description.trim().is_empty() || content.trim().is_empty() {
            return Err("description and content must not be empty".into());
        }
        self.write(
            scope,
            &Entry { name: name.into(), kind: kind.into(), description: description.trim().into() },
            content,
        )
    }

    /// 이름을 검사하고 지운다
    pub fn remove(&self, scope: &str, name: &str) -> Result<(), String> {
        if !SCOPES.contains(&scope) {
            return Err(format!("unknown scope {scope:?} (project, global)"));
        }
        let name = valid_name(name.trim())?;
        self.delete(scope, name).map_err(|_| format!("no {scope} memory named {name:?}"))
    }

    /// 범위의 폴더 (`project`·`global`)
    pub fn dir(&self, scope: &str) -> &Path {
        if scope == "global" { &self.global } else { &self.project }
    }

    /// 한 범위의 기억 (이름순)
    pub fn entries(&self, scope: &str) -> Vec<Entry> {
        let mut out: Vec<Entry> = std::fs::read_dir(self.dir(scope))
            .map(|it| {
                it.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|x| x == "md") && p.file_name().is_some_and(|n| n != INDEX))
                    .filter_map(|p| parse(&std::fs::read_to_string(&p).ok()?).map(|(e, _)| e))
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub fn read(&self, scope: &str, name: &str) -> Option<String> {
        std::fs::read_to_string(self.dir(scope).join(format!("{name}.md"))).ok()
    }

    /// 만들거나 통째로 바꾼다. 바꿨으면 true.
    /*
     * 변경 전 정책: 본문 앞에 무조건 frontmatter 를 붙였다. 읽은 노트 원문(frontmatter 포함)을 그대로
     *   content 로 넣으면 머리말이 두 번 저장됐고, parse 는 첫 블록만 읽어 목록·읽기는 멀쩡해 보여 조용히 남았다.
     * 변경 후 정책: 본문 맨 앞에 이미 frontmatter 블록(name 줄이 있는)이 있으면 벗기고 붙인다. 없으면 그대로 둔다.
     * 변경 이유: memory_write 로 노트를 고칠 때 원문을 그대로 넣는 입력 실수로 실제 노트 2건이 중복 저장됐다 (2026-11-19).
     * 영향 범위: memory_write 도구와 데몬 PUT /v1/memory 의 저장 결과. 데몬은 본문만 주므로 동작이 그대로다.
     *   본문이 정말 `---` 가로줄로 시작하는 글은 name 줄이 없어 벗기지 않는다.
     */
    pub fn write(&self, scope: &str, e: &Entry, body: &str) -> Result<bool, String> {
        let dir = self.dir(scope);
        std::fs::create_dir_all(dir).map_err(|err| err.to_string())?;
        let path = dir.join(format!("{}.md", e.name));
        let existed = path.exists();
        let text = format!(
            "---\nname: {}\ndescription: {}\ntype: {}\n---\n\n{}\n",
            e.name,
            one_line(&e.description),
            e.kind,
            without_frontmatter(body).trim()
        );
        std::fs::write(&path, text).map_err(|err| err.to_string())?;
        if scope == "project"
            && let Some(src) = &self.source
        {
            let _ = std::fs::write(dir.join(SOURCE), src.display().to_string());
        }
        self.reindex(scope);
        Ok(existed)
    }

    pub fn delete(&self, scope: &str, name: &str) -> Result<(), String> {
        std::fs::remove_file(self.dir(scope).join(format!("{name}.md"))).map_err(|e| e.to_string())?;
        self.reindex(scope);
        Ok(())
    }

    /// 사람이 열어 볼 `MEMORY.md` (모델이 보는 목록과 같은 줄)
    fn reindex(&self, scope: &str) {
        let lines: Vec<String> = self.entries(scope).iter().map(line).collect();
        let path = self.dir(scope).join(INDEX);
        let _ = if lines.is_empty() {
            std::fs::remove_file(path)
        } else {
            std::fs::write(path, format!("{}\n", lines.join("\n")))
        };
    }

    /// 새 세션 system 끝에 붙일 목록. 기억이 없으면 None.
    pub fn index_text(&self, max_chars: usize) -> Option<String> {
        let project = self.entries("project");
        let global = self.entries("global");
        if project.is_empty() && global.is_empty() {
            return None;
        }
        let mut text = String::from(
            "# Memory\nNotes saved in earlier sessions (one line each). Read one with memory_read before you rely on its details, \
             and check it is still true when it names a file, function or flag. Save or update notes with memory_write.",
        );
        for (title, list) in [("This project (scope project)", &project), ("All projects (scope global)", &global)] {
            if list.is_empty() {
                continue;
            }
            text.push_str(&format!("\n\n## {title}"));
            for e in list.iter() {
                text.push('\n');
                text.push_str(&line(e));
            }
        }
        if text.chars().count() > max_chars {
            text = text.chars().take(max_chars).collect();
            text.push_str("\n… (list cut; memory_read without a name lists everything)");
        }
        Some(text)
    }
}

fn line(e: &Entry) -> String {
    format!("- {} ({}) — {}", e.name, e.kind, e.description)
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 본문 맨 앞에 이미 붙어 온 frontmatter 블록을 벗긴다. 닫는 `---` 와 `name:` 줄이 있을 때만 머리말로 본다.
fn without_frontmatter(body: &str) -> &str {
    let trimmed = body.trim_start();
    let Some(rest) = trimmed.strip_prefix("---\n") else { return trimmed };
    let mut end = 0;
    for line in rest.split_inclusive('\n') {
        let next = end + line.len();
        if line.trim_end() == "---" {
            let head = &rest[..end];
            return if head.lines().any(|l| l.trim_start().starts_with("name:")) {
                rest[next..].trim_start()
            } else {
                trimmed
            };
        }
        end = next;
    }
    trimmed
}

/// frontmatter → (항목, 본문)
fn parse(text: &str) -> Option<(Entry, String)> {
    let rest = text.strip_prefix("---\n")?;
    let (head, body) = rest.split_once("\n---")?;
    let field = |k: &str| head.lines().find_map(|l| l.strip_prefix(&format!("{k}:")).map(|v| v.trim().to_string()));
    Some((
        Entry {
            name: field("name")?,
            kind: field("type").unwrap_or_default(),
            description: field("description").unwrap_or_default(),
        },
        body.trim_start_matches('\n').trim().to_string(),
    ))
}

/// git 저장소면 맨 위 폴더, 아니면 작업 폴더
fn project_root(cwd: &Path) -> PathBuf {
    let root = std::process::Command::new("git")
        .args(["-C", &cwd.display().to_string(), "rev-parse", "--show-toplevel"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()));
    let dir = root.unwrap_or_else(|| cwd.to_path_buf());
    dir.canonicalize().unwrap_or(dir)
}

/// 폴더 경로의 구분자를 `-` 로 바꾼 이름
fn key_of(dir: &Path) -> String {
    dir.display().to_string().chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' { c } else { '-' }).collect()
}

fn valid_name(name: &str) -> Result<&str, String> {
    let ok = !name.is_empty()
        && name.len() <= NAME_MAX
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-');
    if ok { Ok(name) } else { Err(format!("name must be lowercase kebab-case (a-z, 0-9, -), up to {NAME_MAX} chars")) }
}

fn scope_of(args: &Value) -> Result<&str, String> {
    match args["scope"].as_str().unwrap_or("project") {
        s if SCOPES.contains(&s) => Ok(s),
        s => Err(format!("unknown scope {s:?} (project, global)")),
    }
}

fn text<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args[key].as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| format!("missing argument: {key}"))
}

/*
 * 변경 전 정책: 세션을 넘어 남는 기억이 없었다. 하네스(AGENTS.md·rules)는 사람이 미리 쓴 고정 규칙이고,
 *   대화 중에 받은 교정·선호·프로젝트 사정은 그 세션 로그에만 남아 새 세션은 몰랐다.
 * 변경 후 정책: 모델이 `memory_write` 로 기억을 파일에 남기고, 새 세션은 system 끝의 목록을 보고 `memory_read` 로 읽는다.
 *   범위는 프로젝트(기본)와 global. 권한 모드와 상관없이 묻지 않는다 (xita 안의 기록이고 작업 폴더를 바꾸지 않는다).
 *   서브에이전트에게는 주지 않는다 (사용자와 대화한 메인 세션만 무엇을 기억할지 안다).
 * 변경 이유: 다른 코딩 에이전트처럼 같은 교정을 세션마다 반복하지 않게 (사용자 요청).
 * 영향 범위: 도구 목록(약 450 토큰), 새 세션 system 끝의 목록, `$XITA_HOME/memory/`. `[memory] enabled = false` 면 모두 없다.
 */
pub fn register(r: &mut Registry, store: &Store) {
    r.register(std::sync::Arc::new(MemoryWrite(store.clone()))).expect("unique memory_write");
    r.register(std::sync::Arc::new(MemoryRead(store.clone()))).expect("unique memory_read");
    r.register(std::sync::Arc::new(MemoryDelete(store.clone()))).expect("unique memory_delete");
}

fn scope_param() -> Value {
    json!({"type": "string", "enum": SCOPES, "description": "project (default): this repository/folder only. global: every project (the owner's general preferences)."})
}

struct MemoryWrite(Store);
struct MemoryRead(Store);
struct MemoryDelete(Store);

impl Tool for MemoryWrite {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "memory_write".into(),
            description: "Save a note that later sessions should know, or replace one with the same name. One fact per note. \
                Save when the owner asks you to remember something, when they correct how you work or confirm an approach \
                (type feedback: the rule, then why and how to apply it), when you learn who they are or how they like to work \
                (type user), project goals, constraints or decisions you can't get from the code or git history (type project, \
                with absolute dates), or where outside resources live (type reference). Don't save what the repository already \
                records, secrets, or things that only matter to this conversation. If a note on the topic exists, update it \
                instead of adding another; delete notes that turned out wrong. Saved notes show up in the memory list from the next session."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "short kebab-case id, e.g. prefers-small-commits"},
                    "description": {"type": "string", "description": "one line used to judge relevance from the list"},
                    "type": {"type": "string", "enum": TYPES},
                    "content": {"type": "string", "description": "the note itself (markdown)"},
                    "scope": scope_param()
                },
                "required": ["name", "description", "type", "content"],
                "additionalProperties": false
            }),
        }
    }
    fn concurrency(&self, _args: &Value) -> Concurrency {
        Concurrency::Exclusive
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let run = || -> Result<String, String> {
                let scope = scope_of(&args)?;
                let name = text(&args, "name")?;
                let replaced = self.0.put(
                    scope,
                    name,
                    text(&args, "type")?,
                    text(&args, "description")?,
                    text(&args, "content")?,
                )?;
                Ok(format!("{} {scope} memory `{name}`.", if replaced { "Updated" } else { "Saved" }))
            };
            match run() {
                Ok(s) => ToolOutput::ok(s),
                Err(e) => ToolOutput::error(e),
            }
        })
    }
}

impl Tool for MemoryRead {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "memory_read".into(),
            description:
                "Read a saved memory note by name. Without a name, list every note in both scopes (the list in the \
                system message was taken when this session started)."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {"name": {"type": "string"}, "scope": scope_param()},
                "additionalProperties": false
            }),
        }
    }
    fn concurrency(&self, _args: &Value) -> Concurrency {
        Concurrency::Safe
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(name) = args["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return ToolOutput::ok(self.0.index_text(usize::MAX).unwrap_or_else(|| "No memory notes yet.".into()));
            };
            let scope = match scope_of(&args) {
                Ok(s) => s,
                Err(e) => return ToolOutput::error(e),
            };
            match self.0.read(scope, name) {
                Some(t) => ToolOutput::ok(t),
                None => ToolOutput::error(format!(
                    "no {scope} memory named {name:?} (memory_read without a name lists them)"
                )),
            }
        })
    }
}

impl Tool for MemoryDelete {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "memory_delete".into(),
            description: "Delete a memory note that turned out wrong or is no longer needed.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"name": {"type": "string"}, "scope": scope_param()},
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }
    fn concurrency(&self, _args: &Value) -> Concurrency {
        Concurrency::Exclusive
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let run = || -> Result<String, String> {
                let scope = scope_of(&args)?;
                let name = text(&args, "name")?;
                self.0.remove(scope, name)?;
                Ok(format!("Deleted {scope} memory `{name}`."))
            };
            match run() {
                Ok(s) => ToolOutput::ok(s),
                Err(e) => ToolOutput::error(e),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(tag: &str) -> (Store, PathBuf) {
        let d = std::env::temp_dir().join(format!("xita-mem-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let cwd = d.join("proj");
        std::fs::create_dir_all(&cwd).unwrap();
        (Store::new(&d.join("home"), &cwd), d)
    }

    async fn call(t: &dyn Tool, args: Value) -> ToolOutput {
        t.execute(args).await
    }

    #[tokio::test]
    async fn write_read_list_delete() {
        let (s, d) = store("rw");
        assert_eq!(s.index_text(1000), None, "기억이 없으면 system 에 아무것도 붙이지 않는다");
        let w = MemoryWrite(s.clone());
        let out = call(&w, json!({"name": "small-commits", "description": "prefers  small\ncommits", "type": "feedback", "content": "Keep commits small.\n**Why:** review"})).await;
        assert!(!out.is_error && out.content.starts_with("Saved project"), "{}", out.content);
        call(&w, json!({"name": "korean", "description": "answer in Korean", "type": "user", "content": "x", "scope": "global"})).await;

        let idx = s.index_text(10_000).unwrap();
        assert!(idx.contains("- small-commits (feedback) — prefers small commits"), "{idx}");
        assert!(idx.find("This project").unwrap() < idx.find("All projects").unwrap());
        assert!(std::fs::read_to_string(s.project.join(INDEX)).unwrap().contains("small-commits"), "사람용 목록");

        let r = MemoryRead(s.clone());
        assert!(call(&r, json!({"name": "small-commits"})).await.content.contains("**Why:** review"));
        assert!(call(&r, json!({"name": "korean"})).await.is_error, "범위가 다르면 없다");
        assert!(call(&r, json!({})).await.content.contains("korean (user)"), "이름 없이 부르면 전부");

        let out =
            call(&w, json!({"name": "small-commits", "description": "d", "type": "feedback", "content": "v2"})).await;
        assert!(out.content.starts_with("Updated"), "같은 이름은 바꾼다");
        assert_eq!(s.entries("project").len(), 1);

        let del = MemoryDelete(s.clone());
        assert!(!call(&del, json!({"name": "small-commits"})).await.is_error);
        assert!(call(&del, json!({"name": "small-commits"})).await.is_error);
        assert!(!s.project.join(INDEX).exists(), "비면 목록 파일도 없앤다");
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn rejects_bad_names_types_and_scopes() {
        let (s, d) = store("bad");
        let w = MemoryWrite(s);
        for args in [
            json!({"name": "../etc", "description": "d", "type": "user", "content": "c"}),
            json!({"name": "Upper", "description": "d", "type": "user", "content": "c"}),
            json!({"name": "ok", "description": "d", "type": "secret", "content": "c"}),
            json!({"name": "ok", "description": "d", "type": "user", "content": "c", "scope": "team"}),
            json!({"name": "ok", "description": "d", "type": "user", "content": "  "}),
        ] {
            assert!(call(&w, args.clone()).await.is_error, "{args}");
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn a_note_pasted_with_its_frontmatter_is_stored_once() {
        let (s, d) = store("frontmatter");
        let w = MemoryWrite(s.clone());
        let pasted = "---\nname: pasted\ndescription: d\ntype: project\n---\n\n본문 한 줄\n";
        call(&w, json!({"name": "pasted", "description": "d", "type": "project", "content": pasted})).await;
        let text = s.read("project", "pasted").unwrap();
        assert_eq!(text.matches("\n---\n").count(), 1, "머리말은 한 번만 남아야 한다: {text}");
        assert_eq!(s.body("project", "pasted").unwrap(), "본문 한 줄");

        // 가로줄로 시작하는 본문은 머리말이 아니므로 그대로 둔다
        let ruled = "---\n\n# 제목\n\n---\n각주";
        call(&w, json!({"name": "ruled", "description": "d", "type": "project", "content": ruled})).await;
        assert_eq!(s.body("project", "ruled").unwrap(), ruled);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn long_lists_are_cut() {
        let (s, d) = store("cut");
        for i in 0..50 {
            let e = Entry { name: format!("note-{i:02}"), kind: "project".into(), description: "x".repeat(40) };
            s.write("project", &e, "body").unwrap();
        }
        let idx = s.index_text(500).unwrap();
        assert!(idx.chars().count() < 600 && idx.ends_with("lists everything)"), "{idx}");
        let _ = std::fs::remove_dir_all(d);
    }
}
