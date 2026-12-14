//! Canonical Storage + Revision (v0.5 §11-§12; Storage First).
//!
//! - atomic write: temp 파일에 쓴 뒤 rename (parse-before-overwrite). `§11`
//! - entity revision: 파일 frontmatter `revision` 에서 optimistic concurrency.
//!   stale base revision 유입 시 `RevisionConflict`(v0.5 §13 은 Operation 단계지만
//!   저장 계층에서 min guard 를 둔다).
//! - workspace revision: `.xita/workspace.json` 에 atomic 으로 누적 (sync cursor).
//!
//! 구조는 v0.4/§19 를 따른다:
//! ```text
//! <root>/products/<id>.md
//! <root>/changes/<id>.md
//! <root>/<type>/<id>.md ...
//! <root>/.xita/workspace.json
//! ```

use std::fs;
use std::path::{Path, PathBuf};

use crate::doc::{self, Doc};
use crate::error::{CoreError, Result};

/// canonical entity 유형. 디렉토리 이름과 1:1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityType {
    Product,
    Change,
    Decision,
    Artifact,
    Workbench,
    Release,
    Capability,
    Readiness,
    Proposal,
    Review,
    Reference,
    Dispatch,
    Patch,
    Milestone,
    Insight,
}

impl EntityType {
    pub fn dir(self) -> &'static str {
        match self {
            Self::Product => "products",
            Self::Change => "changes",
            Self::Decision => "decisions",
            Self::Artifact => "artifacts",
            Self::Workbench => "workbench",
            Self::Release => "releases",
            Self::Capability => "capabilities",
            Self::Readiness => "readiness",
            Self::Proposal => "proposals",
            Self::Review => "reviews",
            Self::Reference => "references",
            Self::Dispatch => "dispatches",
            Self::Patch => "patches",
            Self::Milestone => "milestones",
            Self::Insight => "insights",
        }
    }
}

/// Workspace revision holder (`.xita/workspace.json` 의 부분).
#[derive(Debug, Clone, Copy)]
pub struct WorkspaceMeta {
    pub revision: u64,
}

/// canonical workspace 의 root.
#[derive(Debug, Clone)]
pub struct Workspace {
    root: PathBuf,
}

/// canonical workspace format schema version (v0.5 §20).
pub const SCHEMA_VERSION: u32 = 1;

impl Workspace {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        if !root.is_dir() {
            return Err(CoreError::WorkspaceNotFound);
        }
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// canonical workspace 의 `.xita` 메타 디렉토리 (ledger 등).
    pub fn meta_dir(&self) -> PathBuf {
        self.root.join(".xita")
    }

    fn entity_dir(&self, ty: EntityType) -> PathBuf {
        self.root.join(ty.dir())
    }

    fn entity_path(&self, ty: EntityType, id: &str) -> PathBuf {
        let safe: String = id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' })
            .collect();
        self.entity_dir(ty).join(format!("{}.md", safe))
    }

    /// (test) entity 파일 경로 노출.
    #[cfg(test)]
    pub(crate) fn entity_path_for_test(&self, ty: EntityType, id: &str) -> PathBuf {
        self.entity_path(ty, id)
    }

    // ---- workspace revision ---------------------------------------------
    pub fn workspace_revision(&self) -> Result<u64> {
        let path = self.meta_dir().join("workspace.json");
        let raw = match fs::read_to_string(&path) {
            Ok(r) => r,
            // 아직 없는 workspace → revision 0
            Err(_) => return Ok(0),
        };
        // workspace.json = {"workspace_revision": N, "last_updated": "..."}
        // 최소 파싱: `"workspace_revision": <num>` 탐색.
        let key = "\"workspace_revision\"";
        match raw.find(key) {
            Some(i) => {
                let after = &raw[i + key.len()..];
                let colon = after.find(':').ok_or(CoreError::InvalidFrontmatter)?;
                let num_part =
                    after[colon + 1..].trim_start().split(|c: char| !c.is_ascii_digit()).next().unwrap_or("");
                let n: u64 = num_part.parse().map_err(|_| CoreError::InvalidFrontmatter)?;
                Ok(n)
            }
            None => Ok(0),
        }
    }

    /// workspace revision 을 1 증가시키며 atomic 저장 (+ schema_version, §20).
    /*
     * 변경 전 정책: 잠금 없이 읽고 +1 해 썼다.
     * 변경 후 정책: xita-domain(에이전트 도구)과 같은 `.xita/workspace.lock` 을 잡고 올린다.
     * 변경 이유: 같은 xitad 안에서 xita 데스크탑(xita-ws)과 xita cli(xita-domain)가 동시에 쓰면 번호가 겹쳤다.
     * 영향 범위: workspace_revision 갱신. 잠금은 O_EXCL 파일이고 2초 넘게 못 잡으면 오래된 잠금으로 보고 지운다.
     */
    pub fn bump_workspace_revision(&self) -> Result<u64> {
        let _lock = RevLock::acquire(&self.meta_dir().join("workspace.lock"));
        let next = self.workspace_revision()? + 1;
        let payload = format!(
            "{{\n  \"schema_version\": {},\n  \"workspace_revision\": {},\n  \"last_updated\": \"{}\"\n}}\n",
            SCHEMA_VERSION,
            next,
            crate::now_iso()
        );
        let meta = self.meta_dir();
        fs::create_dir_all(&meta).map_err(|_| CoreError::PermissionDenied)?;
        atomic_write(&meta.join("workspace.json"), &payload)?;
        Ok(next)
    }

    /// workspace.json 의 schema_version. 없으면 현재 SCHEMA_VERSION.
    pub fn schema_version(&self) -> Result<u32> {
        let path = self.meta_dir().join("workspace.json");
        let raw = match fs::read_to_string(&path) {
            Ok(r) => r,
            Err(_) => return Ok(SCHEMA_VERSION),
        };
        let key = "\"schema_version\"";
        match raw.find(key) {
            Some(i) => {
                let after = &raw[i + key.len()..];
                let colon = after.find(':').ok_or(CoreError::InvalidFrontmatter)?;
                let num: u32 = after[colon + 1..]
                    .trim_start()
                    .split(|c: char| !c.is_ascii_digit())
                    .next()
                    .unwrap_or("1")
                    .parse()
                    .map_err(|_| CoreError::InvalidFrontmatter)?;
                Ok(num)
            }
            None => Ok(SCHEMA_VERSION),
        }
    }

    // ---- entity read/write ----------------------------------------------
    pub fn read_entity(&self, ty: EntityType, id: &str) -> Result<Doc> {
        let raw = fs::read_to_string(self.entity_path(ty, id)).map_err(|_| CoreError::StorageReadFailed)?;
        doc::parse(&raw)
    }

    /// canonical mutation. base_revision 를 주면 mismatch 시 `RevisionConflict`.
    /// 다음 revision 을 반환한다.
    ///
    /// 동시에 frontmatter `ws_rev` 에 이 쓰기가 속한 워크스페이스 리비전을 각인한다.
    /// sync incremental pull 의 커서는 이 전역 값과 비교해야 한다 — 엔티티 `revision` 은
    /// 문서별 카운터라 커서(전역)와 비교하면 변경이 유실된다(§14 결함 수정).
    pub fn write_entity(&self, ty: EntityType, id: &str, doc: &Doc, base_revision: Option<u64>) -> Result<u64> {
        let path = self.entity_path(ty, id);
        // Parse-before-overwrite(§11): 기존 파일이 망가진 frontmatter 면
        // 조용히 덮어쓰지 않고 오류를 전파한다(§22 알 수 없는 필드 보존/손상 금지).
        let existing = match self.read_entity(ty, id) {
            Ok(existing) => Some(existing),
            Err(CoreError::InvalidFrontmatter) => return Err(CoreError::InvalidFrontmatter),
            Err(CoreError::StorageReadFailed) => None, // 신규
            Err(e) => return Err(e),
        };
        let current = existing.as_ref().and_then(|d| field_int(d, "revision")).unwrap_or(0);
        if let Some(base) = base_revision {
            if base != 0 && base != current {
                return Err(CoreError::RevisionConflict);
            }
        }
        let next = current + 1;
        let ws_next = self.bump_workspace_revision()?;
        // canonical: frontmatter 의 revision/ws_rev 을 갱신한 복사본을 쓴다.
        let mut updated = doc.clone();
        set_field(&mut updated, "revision", format!("{}", next));
        set_field(&mut updated, "ws_rev", format!("{}", ws_next));
        // 최근 수정일시 각인 — xita-domain upsert 와 같은 규칙(있는 created_at 은 지킨다).
        let now = crate::now_iso8601();
        let created = existing
            .as_ref()
            .and_then(|d| field_text(d, "created_at"))
            .or_else(|| field_text(&updated, "created_at"))
            .unwrap_or_else(|| now.clone());
        set_text(&mut updated, "updated_at", now);
        set_text(&mut updated, "created_at", created);
        let dir = self.entity_dir(ty);
        fs::create_dir_all(&dir).map_err(|_| CoreError::PermissionDenied)?;
        atomic_write(&path, &doc::serialize(&updated))?;
        Ok(next)
    }

    /// canonical entity 삭제 (atomic 한 파일 제거 + workspace revision bump).
    pub fn delete_entity(&self, ty: EntityType, id: &str) -> Result<bool> {
        let path = self.entity_path(ty, id);
        if !path.exists() {
            return Ok(false);
        }
        fs::remove_file(&path).map_err(|_| CoreError::StorageWriteFailed)?;
        self.bump_workspace_revision()?;
        Ok(true)
    }

    pub fn list_ids(&self, ty: EntityType) -> Result<Vec<String>> {
        let dir = self.entity_dir(ty);
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => return Ok(Vec::new()),
        };
        let mut out = Vec::new();
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(stripped) = name.strip_suffix(".md") {
                out.push(stripped.to_string());
            }
        }
        out.sort();
        Ok(out)
    }
}

fn field_int(doc: &Doc, key: &str) -> Option<u64> {
    for (k, v) in &doc.fields {
        if k == key {
            return v.as_int().map(|n| n as u64);
        }
    }
    None
}

fn set_field(doc: &mut Doc, key: &str, value: String) {
    for (k, v) in doc.fields.iter_mut() {
        if k == key {
            *v = crate::doc::FmValue::Integer(value.parse().unwrap_or(0));
            return;
        }
    }
    doc.fields.push((key.to_string(), crate::doc::FmValue::Scalar(value)));
}

/// 글자 필드 읽기 (시각 각인용). 정수로 든 옛 값은 글자로 보지 않는다
fn field_text(doc: &Doc, key: &str) -> Option<String> {
    doc.fields.iter().find(|(k, _)| k == key).and_then(|(_, v)| v.as_str()).map(str::to_string)
}

/// 글자 필드 각인. `set_field` 는 있는 값을 정수로 바꾸므로 시각에는 이쪽을 쓴다
fn set_text(doc: &mut Doc, key: &str, value: String) {
    for (k, v) in doc.fields.iter_mut() {
        if k == key {
            *v = crate::doc::FmValue::Scalar(value);
            return;
        }
    }
    doc.fields.push((key.to_string(), crate::doc::FmValue::Scalar(value)));
}

/// temp 쓰기 → rename 원자 교체 (v0.5 §11).
pub fn atomic_write(path: &Path, content: &str) -> Result<()> {
    let dir = path.parent().ok_or(CoreError::StorageWriteFailed)?;
    fs::create_dir_all(dir).map_err(|_| CoreError::PermissionDenied)?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default(),
        // 같은 초·같은 밀리초의 연속 쓰기도 임시 파일이 겹치지 않게 (옛 now_iso 는 초 단위였다)
        crate::uniq_suffix()
    ));
    fs::write(&tmp, content).map_err(|_| CoreError::StorageWriteFailed)?;
    fs::rename(&tmp, path).map_err(|_| CoreError::StorageWriteFailed)?;
    Ok(())
}

/// workspace 리비전 잠금 — xita-domain `store::Lock` 과 같은 규약(O_EXCL 파일, 2초 뒤 오래된 잠금 제거)
struct RevLock(PathBuf);

impl RevLock {
    fn acquire(path: &Path) -> Option<Self> {
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        for i in 0..200 {
            match fs::OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(_) => return Some(Self(path.to_path_buf())),
                Err(_) if i == 199 => {
                    let _ = fs::remove_file(path);
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
        fs::OpenOptions::new().write(true).create_new(true).open(path).ok().map(|_| Self(path.to_path_buf()))
    }
}

impl Drop for RevLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::FmValue;

    fn temp_ws() -> Workspace {
        let dir = std::env::temp_dir().join(format!("xita-core-test-{}", unique()));
        fs::create_dir_all(dir.join(".xita")).unwrap();
        Workspace { root: dir }
    }

    fn unique() -> String {
        crate::test_unique()
    }

    #[test]
    fn write_read_entity_and_sets_revision() {
        let ws = temp_ws();
        let d = Doc { fields: vec![("id".into(), FmValue::Scalar("novel".into()))], body: "# Novel".into() };
        let rev = ws.write_entity(EntityType::Product, "novel", &d, None).unwrap();
        assert_eq!(rev, 1);
        let read = ws.read_entity(EntityType::Product, "novel").unwrap();
        assert_eq!(field_int(&read, "revision"), Some(1));
        assert_eq!(read.body, "# Novel");
        // 재기록 → revision 2
        let rev2 = ws.write_entity(EntityType::Product, "novel", &read, None).unwrap();
        assert_eq!(rev2, 2);
    }

    #[test]
    fn write_stamps_updated_at_and_keeps_created_at() {
        let ws = temp_ws();
        let d = Doc { fields: vec![("name".into(), FmValue::Scalar("할 일".into()))], body: "x".into() };
        ws.write_entity(EntityType::Change, "c1", &d, None).unwrap();
        let first = ws.read_entity(EntityType::Change, "c1").unwrap();
        let created = field_text(&first, "created_at").expect("만든 시각이 각인된다");
        let updated = field_text(&first, "updated_at").expect("수정 시각이 각인된다");
        assert!(updated.contains('T') && updated.ends_with('Z'), "ISO 모양이어야 한다: {updated}");
        assert_eq!(created, updated, "새 기록은 만든 시각과 수정 시각이 같다");
        assert_eq!(crate::iso_from_millis(0), "1970-01-01T00:00:00.000Z");

        // 데스크탑 op 는 created_at 을 보내지 않는다 — 파일에 있는 만든 시각을 지키고, 낡은 updated_at 은 새로 각인한다
        let mut again = first.clone();
        again.fields.retain(|(k, _)| k != "created_at");
        set_text(&mut again, "updated_at", "2020-01-02T03:04:05.678Z".into());
        ws.write_entity(EntityType::Change, "c1", &again, None).unwrap();
        let second = ws.read_entity(EntityType::Change, "c1").unwrap();
        assert_eq!(field_text(&second, "created_at").as_deref(), Some(created.as_str()), "만든 시각은 그대로");
        let u2 = field_text(&second, "updated_at").expect("수정 시각은 글자로 남아야 한다");
        assert_ne!(u2, "2020-01-02T03:04:05.678Z", "고치면 수정 시각이 새로 각인된다");
        assert!(u2.contains('T'), "정수로 바뀌면 안 된다: {u2}");
    }

    #[test]
    fn stale_revision_is_rejected() {
        let ws = temp_ws();
        let d = Doc { fields: vec![], body: "# x".into() };
        ws.write_entity(EntityType::Change, "c1", &d, None).unwrap();
        // base_revision 5 는 canonical(1) 과 불일치
        let err = ws.write_entity(EntityType::Change, "c1", &d, Some(5)).unwrap_err();
        assert_eq!(err, CoreError::RevisionConflict);
    }

    #[test]
    fn schema_version_written_on_bump() {
        let ws = temp_ws();
        assert_eq!(ws.schema_version().unwrap(), SCHEMA_VERSION);
        let d = Doc { fields: vec![], body: "x".into() };
        ws.write_entity(EntityType::Product, "p1", &d, None).unwrap();
        assert_eq!(ws.schema_version().unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn parse_before_overwrite_rejects_corrupt_file() {
        let ws = temp_ws();
        let d = Doc { fields: vec![], body: "ok".into() };
        ws.write_entity(EntityType::Product, "p1", &d, None).unwrap();
        // 파일을 망가뜨린다 (frontmatter 시작했지만 종료 마커 없음)
        let p = ws.entity_path_for_test(EntityType::Product, "p1");
        fs::write(&p, "---\nnotkv\n").unwrap();
        let err = ws.write_entity(EntityType::Product, "p1", &d, None).unwrap_err();
        assert_eq!(err, CoreError::InvalidFrontmatter);
    }

    #[test]
    fn atomic_write_fails_when_parent_is_not_dir() {
        let ws = temp_ws();
        let blocker = ws.root().join("blocker");
        fs::write(&blocker, "x").unwrap();
        let path = blocker.join("x.md");
        let err = atomic_write(&path, "content").unwrap_err();
        assert!(err == CoreError::PermissionDenied || err == CoreError::StorageWriteFailed);
    }

    #[test]
    fn workspace_revision_monotonic() {
        let ws = temp_ws();
        let d = Doc { fields: vec![], body: "x".into() };
        assert_eq!(ws.workspace_revision().unwrap(), 0);
        ws.write_entity(EntityType::Decision, "d1", &d, None).unwrap();
        let r = ws.workspace_revision().unwrap();
        assert!(r >= 1, "workspace revision should increase");
    }
}
