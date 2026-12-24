//! xita-domain — XITA workspace(Markdown + YAML frontmatter)를 읽고 쓴다.
//!
//! 지금 쓰고 있는 TS 서버(`apps/server/app/v4`)와 **같은 형식**으로 쓴다. 전환기 동안 xita 웹·xita 모바일앱이
//! 같은 파일을 그대로 읽는다.
//! - 문서: `<root>/<dir>/<id>.md`, `---\n<yaml>\n---\n\n<body>\n`
//! - 쓰기마다 문서 `revision` +1, 워크스페이스 리비전(`.xita/workspace.json`)을 올려 `ws_rev` 로 각인,
//!   `updated_at` 갱신, `created_at` 유지 (xita 모바일앱 증분 동기화 커서)
//! - 원자적 쓰기 (같은 폴더 임시 파일 → rename)
//! - 사건 기록: `.xita/events.jsonl` (`eventType`, `product`, `change`, `title`, `summary`, `ts`)
//!
//! 에이전트가 한 쓰기는 [`journal`] 에 이전 내용과 함께 남겨 되돌릴 수 있다.

pub mod adids;
pub mod approvals;
pub mod desk;
pub mod doc;
pub mod journal;
pub mod listing;
pub mod marketing;
pub mod records;
pub mod store;
pub mod work;

pub use doc::Doc;
pub use store::{DomainError, Workspace};
