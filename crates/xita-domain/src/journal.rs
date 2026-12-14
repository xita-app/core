//! 에이전트 쓰기 기록과 되돌리기. `.xita/agent-ops.jsonl` 에 이전 내용을 남긴다.
//!
//! 되돌리기는 이전 내용을 **새 리비전으로** 다시 쓴다 (xita 모바일앱 증분 동기화가 놓치지 않게).
//! 새로 만든 문서를 되돌리면 지운다.

use std::fs;
use std::io::Write;

use serde::{Deserialize, Serialize};

use crate::doc;
use crate::store::{DomainError, Result, Workspace, now_iso, uniq_suffix};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Op {
    pub op_id: String,
    pub ts: String,
    /// 사람이 읽는 한 줄 ("할 일 추가: 다크모드")
    pub summary: String,
    pub kind: String,
    pub id: String,
    /// 쓰기 전 파일 원문 (없었으면 None)
    pub before: Option<String>,
    #[serde(default)]
    pub undone: bool,
}

impl Workspace {
    fn journal_path(&self) -> std::path::PathBuf {
        self.meta_dir().join("agent-ops.jsonl")
    }

    /// 쓰기 직전에 부른다. 돌려준 op_id 를 사용자에게 알려 되돌릴 수 있게 한다.
    pub fn journal(&self, kind: &str, id: &str, summary: &str) -> Result<Op> {
        let op = Op {
            op_id: format!("op-{}", uniq_suffix()),
            ts: now_iso(),
            summary: summary.into(),
            kind: kind.into(),
            id: id.into(),
            before: self.raw(kind, id)?,
            undone: false,
        };
        self.append_op(&op)?;
        Ok(op)
    }

    fn append_op(&self, op: &Op) -> Result<()> {
        let file = self.journal_path();
        fs::create_dir_all(self.meta_dir())
            .map_err(|source| DomainError::Io { path: self.meta_dir().display().to_string(), source })?;
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&file)
            .map_err(|source| DomainError::Io { path: file.display().to_string(), source })?;
        writeln!(f, "{}", serde_json::to_string(op).expect("op json"))
            .map_err(|source| DomainError::Io { path: file.display().to_string(), source })
    }

    /// 최근 것부터. 되돌린 기록은 `undone` 으로 표시된 마지막 상태를 따른다.
    pub fn ops(&self) -> Vec<Op> {
        let text = fs::read_to_string(self.journal_path()).unwrap_or_default();
        let mut by_id: Vec<Op> = Vec::new();
        for line in text.lines() {
            let Ok(op) = serde_json::from_str::<Op>(line) else { continue };
            match by_id.iter_mut().find(|o| o.op_id == op.op_id) {
                Some(slot) => slot.undone |= op.undone,
                None => by_id.push(op),
            }
        }
        by_id.reverse();
        by_id
    }

    /// `op_id` 가 없으면 아직 안 되돌린 가장 최근 것.
    pub fn undo(&self, op_id: Option<&str>) -> Result<Op> {
        let ops = self.ops();
        let op = match op_id {
            Some(id) => ops.into_iter().find(|o| o.op_id == id),
            None => ops.into_iter().find(|o| !o.undone),
        }
        .ok_or_else(|| DomainError::NotFound("operation", op_id.unwrap_or("(latest)").into()))?;
        if op.undone {
            return Err(DomainError::Invalid(format!("{} is already undone", op.op_id)));
        }
        match &op.before {
            Some(raw) => {
                let before = doc::parse(raw);
                self.upsert(&op.kind, &op.id, before)?;
            }
            None => {
                self.remove(&op.kind, &op.id)?;
            }
        }
        self.record_event("AGENT_UNDO", None, None, &format!("되돌림: {}", op.summary), Some(&op.op_id))?;
        let mut done = op.clone();
        done.undone = true;
        self.append_op(&done)?;
        Ok(done)
    }
}
