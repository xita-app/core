//! xita-tools — 도구 trait 과 등록부.
//!
//! 도구가 무엇을 하는지는 하네스가 정한다. 커널은 이름·스키마·동시성 분류·실행만 안다.
//!
//! ## Model Experience
//! - What the model sees: 등록된 도구의 [`ToolSpec`] (이름순 정렬).
//! - Token effect: 도구 하나당 스키마 크기만큼. 도구는 적을수록 좋다.
//! - KV Cache effect: 등록 순서와 무관하게 이름순이라 같은 도구 집합은 같은 헤더를 만든다.

use std::collections::BTreeMap;
use std::sync::Arc;

use xita_llm::{BoxFuture, ToolSpec};

/// 병렬 실행 분류. 판단이 안 서면 Exclusive (fail closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Concurrency {
    /// 다른 Safe 호출과 동시에 실행해도 된다 (읽기 전용 등)
    Safe,
    /// 혼자 실행한다. 앞뒤 호출의 순서 barrier.
    Exclusive,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self { content: content.into(), is_error: false }
    }
    pub fn error(content: impl Into<String>) -> Self {
        Self { content: content.into(), is_error: true }
    }
}

pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    /// 호출 하나만 보고 판단한다 (unary). 기본은 Exclusive.
    fn concurrency(&self, _args: &serde_json::Value) -> Concurrency {
        Concurrency::Exclusive
    }
    fn execute<'a>(&'a self, args: serde_json::Value) -> BoxFuture<'a, ToolOutput>;
}

#[derive(Default, Clone)]
pub struct Registry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl Registry {
    /// 같은 이름이 이미 있으면 거부한다 (조용히 덮어쓰지 않는다).
    pub fn register(&mut self, tool: Arc<dyn Tool>) -> Result<(), String> {
        let name = tool.spec().name;
        if self.tools.contains_key(&name) {
            return Err(format!("duplicate tool: {name}"));
        }
        self.tools.insert(name, tool);
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> bool {
        self.tools.remove(name).is_some()
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|t| t.spec()).collect()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}
