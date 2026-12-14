//! xita-core — XITA shared core (v0.5)
//!
//! SwiftUI(Native UI) ↔ Rust Bridge ↔ xita-core(Rust). 이 crate 는 UI 를
//! 모르며 Platform UX 를 담당하지 않는다(v0.5 §6). v0.5 §23 Phase 3
//! "Storage First" 까지 구현: Markdown/YAML frontmatter, atomic write,
//! entity/workspace revision, typed error contract.
//!
//! 이후 Phase 4(Operation/Conflict), Phase 5(Sync), Phase 6(Git/Agent) 로
//! 확장한다 (v0.5 §24 migration priority 에 따른다).

pub mod agent;
pub mod calls;

pub mod doc;
pub mod error;
pub mod git;
pub mod index;
pub mod lifecycle;
pub mod operation;
pub mod storage;
pub mod sync;

pub use agent::{build_handoff, detect_agents, launch_spec, write_handoff, AgentKind, AgentProcess, AgentStatus};
pub use error::{CoreError, Result};
pub use git::{GitRepo, SafetyPolicy, UnsafeOperation};
pub use index::{IndexEngine, IndexEntry, IndexMeta};
pub use operation::{OpKind, Operation, OperationEngine, Outcome, Verdict, OPERATION_VERSION};
pub use storage::{EntityType, Workspace};
pub use sync::{
    Conflict, DeviceIdentity, OperationResult, Platform, SyncCursor, SyncEngine, SyncPullRequest, SyncPullResponse,
    SyncPushRequest, SyncPushResponse,
};

/// ISO-8601-ish 시각 (경합 파일명·last_updated 용).
pub fn now_iso() -> String {
    // std-only: UTC epoch 를 견적. 정확한 캘린더 ISO 는 chrono 추가 시 대체.
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    format!("{}", secs)
}

/* 기록 시각 각인 (새, 2026-11-19)
 * 변경 전 정책: xita-ws 의 write_entity 는 revision·ws_rev 만 각인했다. xita 데스크탑이 만들거나 고친 기록에는
 *   updated_at 이 아예 없거나(새로 만든 것) 옛 값 그대로(고친 것) 남아, 화면이 최근 수정일시를 보여 줄 수 없었다.
 * 변경 후 정책: write_entity 가 xita-domain upsert 와 같은 규칙으로 updated_at 을 매번 각인하고 created_at 은 지킨다.
 *   시각 형식은 domain 과 같은 `2026-11-19T05:43:22.613Z` (now_iso8601). epoch 초를 쓰는 now_iso() 는 그대로 둔다.
 * 변경 이유: 할일·보고함·작업보드·기획·메모함·문서에 최근 수정일시 표시 (사용자 처리메모 2, 2026-11-19).
 * 영향 범위: xita-ws 를 거친 모든 쓰기(데스크탑 op·본문 저장). now_iso() 를 쓰는 last_updated·파일명·shipped_at 은 무변경. */
/// `2026-11-19T05:43:22.613Z` — xita-domain `store::now_iso` 와 같은 모양 (std-only, 의존성 없음)
pub fn now_iso8601() -> String {
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    iso_from_millis(ms)
}

/// 밀리초 epoch → ISO-8601 UTC (civil-from-days, xita-domain 과 같은 알고리즘)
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

/* 겹치지 않는 접미사 (새, 2026-11-18)
 * 변경 전 정책: op_id 와 임시 파일 이름을 `now_iso()`(epoch 초)로 만들었다. 같은 프로세스가 같은 초에 두 번
 *   부르면 op_id 가 같아져 두 번째 요청이 DEDUPED 로 조용히 버려졌고(응답은 ok:true), 임시 파일 이름도 겹쳤다.
 * 변경 후 정책: 밀리초 + pid + 프로세스 내 증가수로 만든다. 같은 초·같은 밀리초에도 겹치지 않는다.
 * 변경 이유: sync-docs 사본 시험에서 본문 8개 중 7개가 유실됐다 (소유자 2026-11-06, workspace-1).
 * 영향 범위: op_id·임시 파일 이름만. `now_iso()` 의 뜻(초)과 저장 파일의 시각 필드 형식은 그대로 둔다. */
/// 같은 프로세스·같은 밀리초에서도 겹치지 않는 접미사 (op_id·임시 파일명용)
pub fn uniq_suffix() -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis();
    format!("{}-{}-{}", ms, std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

/// v0.5 §7 권장 API 형태의 coarse-grained 저장 접근 예시.
/// (여기서는 Storage first 이므로 entity CRUD 수준 제공)
pub mod api {
    use crate::doc::FmValue;
    use crate::storage::{EntityType, Workspace};
    use crate::Result;

    pub fn get_products(ws: &Workspace) -> Result<Vec<String>> {
        ws.list_ids(EntityType::Product)
    }

    /// product projection: name/version/revision(Storage-first 수준).
    pub fn get_product_projection(ws: &Workspace, id: &str) -> Result<std::collections::BTreeMap<String, String>> {
        let doc = ws.read_entity(EntityType::Product, id)?;
        let name = field(&doc, "name").unwrap_or_else(|| id.to_string());
        let version = field(&doc, "version").unwrap_or_else(|| "-".into());
        let revision = field(&doc, "revision").unwrap_or_else(|| "-".into());
        let mut m = std::collections::BTreeMap::new();
        m.insert("id".into(), id.to_string());
        m.insert("name".into(), name);
        m.insert("version".into(), version);
        m.insert("revision".into(), revision);
        Ok(m)
    }

    fn field(doc: &crate::doc::Doc, key: &str) -> Option<String> {
        doc.fields.iter().find(|(k, _)| k == key).map(|(_, v)| match v {
            FmValue::Scalar(s) => s.clone(),
            FmValue::Integer(n) => n.to_string(),
            other => format!("{:?}", other),
        })
    }

    /// v0.5 §12: UI/Sync 는 canonical Markdown 을 직접 수정하지 않고 이 함수로
    /// operation 을 보낸다. 결과는 typed outcome 으로 받는다.
    pub fn apply_operation(ws: &Workspace, op: crate::operation::Operation) -> Result<crate::Outcome> {
        let engine = crate::OperationEngine::new(ws.clone());
        engine.apply(&op)
    }
}

/// 테스트 임시 폴더 이름용 — 시각만 쓰면 병렬 테스트가 같은 값을 받아 workspace 를 같이 쓴다
#[cfg(test)]
pub(crate) fn test_unique() -> String {
    uniq_suffix()
}

#[cfg(test)]
mod smoke {
    use super::*;
    use crate::doc::{Doc, FmValue};
    use std::fs;

    fn unique() -> String {
        crate::test_unique()
    }

    #[test]
    fn open_missing_workspace_errors() {
        let ws = Workspace::open("/no/such/dir/xita-nowhere");
        assert_eq!(ws.unwrap_err(), CoreError::WorkspaceNotFound);
    }

    #[test]
    fn create_product_via_api() {
        let dir = std::env::temp_dir().join(format!("xita-api-{}", unique()));
        fs::create_dir_all(&dir).unwrap();
        let ws = Workspace::open(&dir).expect("open");
        let doc = Doc {
            fields: vec![
                ("name".into(), FmValue::Scalar("CarBook".into())),
                ("version".into(), FmValue::Scalar("v2.3.1".into())),
            ],
            body: "# CarBook".into(),
        };
        ws.write_entity(EntityType::Product, "carbook", &doc, None).unwrap();
        let list = api::get_products(&ws).unwrap();
        assert_eq!(list, vec!["carbook".to_string()]);
        let proj = api::get_product_projection(&ws, "carbook").unwrap();
        assert_eq!(proj.get("name").map(|s| s.as_str()), Some("CarBook"));
        assert_eq!(proj.get("version").map(|s| s.as_str()), Some("v2.3.1"));
    }
}
