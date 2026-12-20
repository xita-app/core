//! 문서 저장소. TS `markdown_store.ts` · `workspace.ts` 와 같은 규칙.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value as Json, json};
use serde_yaml_ng::Value;

use crate::doc::{self, Doc};

#[derive(Debug, thiserror::Error)]
pub enum DomainError {
    #[error("{0} not found: {1}")]
    NotFound(&'static str, String),
    #[error("{0}")]
    Invalid(String),
    #[error("{path}: {source}")]
    Io { path: String, source: std::io::Error },
}

pub type Result<T> = std::result::Result<T, DomainError>;

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> DomainError + '_ {
    move |source| DomainError::Io { path: path.display().to_string(), source }
}

/// 문서 종류 → 폴더 (TS `DIRS` 와 같다)
pub fn dir_of(kind: &str) -> Result<&'static str> {
    Ok(match kind {
        "product" => "products",
        "change" => "changes",
        "decision" => "decisions",
        "artifact" => "artifacts",
        "workbench" => "workbench",
        "release" => "releases",
        "capability" => "capabilities",
        "readiness" => "readiness",
        "proposal" => "proposals",
        "review" => "reviews",
        "reference" => "references",
        "dispatch" => "dispatches",
        "patch" => "patches",
        "milestone" => "milestones",
        "insight" => "insights",
        other => return Err(DomainError::Invalid(format!("unknown document kind: {other}"))),
    })
}

#[derive(Debug, Clone)]
pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    pub fn open(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `XITA_WORKSPACE` 또는 `~/.xita-workspace` (TS 서버와 같은 기본값)
    pub fn default_root() -> PathBuf {
        std::env::var_os("XITA_WORKSPACE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".xita-workspace"))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn meta_dir(&self) -> PathBuf {
        self.root.join(".xita")
    }

    pub fn path(&self, kind: &str, id: &str) -> Result<PathBuf> {
        if id.is_empty() || id.contains('/') || id.contains("..") {
            return Err(DomainError::Invalid(format!("bad id: {id:?}")));
        }
        Ok(self.root.join(dir_of(kind)?).join(format!("{id}.md")))
    }

    pub fn raw(&self, kind: &str, id: &str) -> Result<Option<String>> {
        let p = self.path(kind, id)?;
        match fs::read_to_string(&p) {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io(&p)(e)),
        }
    }

    pub fn read(&self, kind: &str, id: &str) -> Result<Option<Doc>> {
        Ok(self.raw(kind, id)?.map(|r| doc::parse(&r)))
    }

    /// id 순 정렬
    pub fn list(&self, kind: &str) -> Result<Vec<Doc>> {
        let dir = self.root.join(dir_of(kind)?);
        let mut out = Vec::new();
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(io(&dir)(e)),
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "md") {
                let mut d = doc::parse(&fs::read_to_string(&p).map_err(io(&p))?);
                if d.get_str("id").is_none() {
                    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                    d.set("id", stem);
                }
                out.push(d);
            }
        }
        out.sort_by(|a, b| a.id().cmp(b.id()));
        Ok(out)
    }

    /// 만들기·고치기. revision +1, ws_rev·updated_at 각인, created_at 유지 (TS upsert 와 같은 규칙).
    pub fn upsert(&self, kind: &str, id: &str, mut doc: Doc) -> Result<Doc> {
        let existing = self.read(kind, id)?;
        let revision = existing.as_ref().and_then(|d| d.get_u64("revision")).unwrap_or(0) + 1;
        let ws_rev = self.bump_revision()?;
        let now = now_iso();
        let created = existing
            .as_ref()
            .and_then(|d| d.get_str("created_at").map(str::to_string))
            .or_else(|| doc.get_str("created_at").map(str::to_string))
            .unwrap_or_else(|| now.clone());
        doc.set("id", id);
        doc.set("type", kind);
        doc.set("revision", revision);
        doc.set("ws_rev", ws_rev);
        doc.set("updated_at", now);
        doc.set("created_at", created);
        let p = self.path(kind, id)?;
        atomic_write(&p, &doc::serialize(&doc))?;
        Ok(doc)
    }

    pub fn remove(&self, kind: &str, id: &str) -> Result<bool> {
        let p = self.path(kind, id)?;
        match fs::remove_file(&p) {
            Ok(()) => {
                self.bump_revision()?;
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(io(&p)(e)),
        }
    }

    /// `.xita/workspace.json` 의 `workspace_revision` +1. 다른 프로세스(TS 서버)와 겹쳐도 다시 확인해 맞춘다.
    pub fn bump_revision(&self) -> Result<u64> {
        let dir = self.meta_dir();
        fs::create_dir_all(&dir).map_err(io(&dir))?;
        let file = dir.join("workspace.json");
        let _lock = Lock::acquire(&dir.join("workspace.lock"));
        for _ in 0..5 {
            let current = read_revision(&file);
            let next = current + 1;
            let payload = json!({"workspace_revision": next, "last_updated": now_iso()});
            atomic_write(&file, &serde_json::to_string_pretty(&payload).expect("json"))?;
            if read_revision(&file) == next {
                return Ok(next);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Err(DomainError::Invalid("could not bump workspace revision (concurrent writers)".into()))
    }

    /// `.xita/events.jsonl` 에 한 줄 (TS `recordEvent` 형식)
    pub fn record_event(
        &self,
        event_type: &str,
        product: Option<&str>,
        change: Option<&str>,
        title: &str,
        summary: Option<&str>,
    ) -> Result<()> {
        let dir = self.meta_dir();
        fs::create_dir_all(&dir).map_err(io(&dir))?;
        let mut line = json!({"eventType": event_type, "title": title, "ts": now_iso(), "actor": "xita-agent"});
        if let Some(p) = product {
            line["product"] = Json::String(p.into());
        }
        if let Some(c) = change {
            line["change"] = Json::String(c.into());
        }
        if let Some(s) = summary {
            line["summary"] = Json::String(s.into());
        }
        let file = dir.join("events.jsonl");
        let mut f = fs::OpenOptions::new().create(true).append(true).open(&file).map_err(io(&file))?;
        writeln!(f, "{line}").map_err(io(&file))
    }
}

fn read_revision(file: &Path) -> u64 {
    fs::read_to_string(file)
        .ok()
        .and_then(|s| serde_json::from_str::<Json>(&s).ok())
        .and_then(|v| v["workspace_revision"].as_u64())
        .unwrap_or(0)
}

/// 같은 폴더 임시 파일에 쓴 뒤 rename
pub fn atomic_write(path: &Path, content: &str) -> Result<()> {
    let dir = path.parent().ok_or_else(|| DomainError::Invalid(format!("no parent: {}", path.display())))?;
    fs::create_dir_all(dir).map_err(io(dir))?;
    let tmp = dir.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
    ));
    fs::write(&tmp, content).map_err(io(&tmp))?;
    fs::rename(&tmp, path).map_err(io(path))
}

/// 프로세스 간 단순 잠금 (O_EXCL 파일). 2초 넘게 못 잡으면 오래된 잠금으로 보고 지운다.
pub(crate) struct Lock(PathBuf);

impl Lock {
    pub(crate) fn acquire(path: &Path) -> Option<Self> {
        for i in 0..200 {
            match fs::OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(_) => return Some(Self(path.to_path_buf())),
                Err(_) if i == 199 => {
                    let _ = fs::remove_file(path);
                }
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        fs::OpenOptions::new().write(true).create_new(true).open(path).ok().map(|_| Self(path.to_path_buf()))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// `2026-10-22T05:43:22.613Z` (JS `toISOString` 과 같은 모양)
pub fn now_iso() -> String {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    iso_from_millis(d.as_millis() as u64)
}

pub fn iso_from_millis(ms: u64) -> String {
    let secs = ms / 1000;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let dd = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{dd:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3600, rem % 3600 / 60, rem % 60, ms % 1000)
}

/// TS `utils/slug.ts` 와 같다 (영문·숫자 외는 `-`, 비면 `item`)
pub fn slugify(input: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in input.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    let s = out.trim_end_matches('-').to_string();
    if s.is_empty() { "item".into() } else { s }
}

/// 같은 밀리초에 여러 개를 만들어도 겹치지 않는 접미사 (base36 시각 + 3자)
pub fn uniq_suffix() -> String {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let mix = (u128::from(n) * 7919 + u128::from(std::process::id())) % 46_656;
    format!("{}{:0>3}", base36(ms), base36(mix))
}

fn base36(mut n: u128) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".into();
    }
    let mut s = Vec::new();
    while n > 0 {
        s.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    s.reverse();
    String::from_utf8(s).expect("ascii")
}

pub fn yaml_str(s: &str) -> Value {
    Value::String(s.to_string())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn tmp_ws() -> Workspace {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("xita-ws-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        Workspace::open(p)
    }

    #[test]
    fn upsert_stamps_revision_ws_rev_and_keeps_created() {
        let ws = tmp_ws();
        let mut d = Doc::default();
        d.set("name", "할 일");
        let a = ws.upsert("change", "c1", d.clone()).unwrap();
        assert_eq!(a.get_u64("revision"), Some(1));
        assert_eq!(a.get_u64("ws_rev"), Some(1));
        let created = a.get_str("created_at").unwrap().to_string();
        let b = ws.upsert("change", "c1", a.clone()).unwrap();
        assert_eq!(b.get_u64("revision"), Some(2));
        assert_eq!(b.get_u64("ws_rev"), Some(2));
        assert_eq!(b.get_str("created_at"), Some(created.as_str()));
        assert_eq!(ws.read("change", "c1").unwrap().unwrap(), b);
        assert_eq!(ws.list("change").unwrap().len(), 1);
        assert!(ws.path("change", "../x").is_err());
    }

    #[test]
    fn helpers_match_ts() {
        assert_eq!(slugify("Dark Mode!"), "dark-mode");
        assert_eq!(slugify("다크 모드"), "item");
        assert_eq!(iso_from_millis(1_792_540_800_123), "2026-10-21T00:00:00.123Z");
        assert_ne!(uniq_suffix(), uniq_suffix());
    }

    #[test]
    fn events_append_jsonl() {
        let ws = tmp_ws();
        ws.record_event("CHANGE_CREATED", Some("sample-app"), Some("c1"), "할 일 추가", None).unwrap();
        let text = fs::read_to_string(ws.meta_dir().join("events.jsonl")).unwrap();
        let v: Json = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(v["eventType"], "CHANGE_CREATED");
        assert_eq!(v["product"], "sample-app");
    }
}
