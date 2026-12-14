//! `todo_write`: 긴 작업의 할 일 목록. 모델이 목록 전체를 다시 보내 갱신하고, 화면은 체크리스트로 보여 준다.
//!
//! ## Model Experience
//! - What the model sees: `todo_write` 스키마 (약 150 토큰). 결과는 체크리스트 몇 줄.
//! - Token effect: 목록 길이만큼. 여러 단계 작업에서만 쓰라고 설명에 적는다.
//! - KV Cache effect: 스키마 고정.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use xita_llm::{BoxFuture, ToolSpec};
use xita_tools::{Tool, ToolOutput};

use crate::workbench::Workbench;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Todo {
    pub content: String,
    /// `pending` · `in_progress` · `completed`
    pub status: String,
}

const STATUSES: [&str; 3] = ["pending", "in_progress", "completed"];

/// 체크리스트 글 (도구 결과·화면 공용). `[x]` 끝남, `[>]` 하는 중, `[ ]` 남음.
pub fn render(todos: &[Todo]) -> String {
    let done = todos.iter().filter(|t| t.status == "completed").count();
    let mut out = format!("Todo list ({done}/{} done)", todos.len());
    for t in todos {
        let mark = match t.status.as_str() {
            "completed" => "[x]",
            "in_progress" => "[>]",
            _ => "[ ]",
        };
        out.push_str(&format!("\n{mark} {}", t.content));
    }
    out
}

/*
 * 변경 전 정책: 여러 단계 작업의 진행 상황을 적어 둘 도구가 없어, 긴 작업에서 할 일을 빠뜨리기 쉬웠다.
 * 변경 후 정책: `todo_write` 로 목록 전체를 다시 보내 갱신한다. 세션 동안 들고 있고, 화면은 체크리스트로 그린다.
 * 변경 이유: 단계별 할 일 목록으로 요청을 빠짐없이 끝내게 (하네스 목표 — 추가 요청 없이 끝까지).
 * 영향 범위: 도구 목록(스키마 약 150 토큰). 상태는 세션 메모리에만 있고 도구 결과로 로그에 남는다.
 */
pub struct TodoWrite {
    pub bench: Arc<Workbench>,
}

impl Tool for TodoWrite {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "todo_write".into(),
            description: "Keep a todo list for work with 3 or more steps: send the whole list each time (it replaces the old one). Mark one item in_progress while you work on it and completed as soon as it is done. Skip it for small tasks.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "todos": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": {"type": "string"},
                                "status": {"type": "string", "enum": STATUSES}
                            },
                            "required": ["content", "status"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["todos"],
                "additionalProperties": false
            }),
        }
    }
    fn execute<'a>(&'a self, args: Value) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let todos: Vec<Todo> = match serde_json::from_value(args["todos"].clone()) {
                Ok(t) => t,
                Err(e) => return ToolOutput::error(format!("todos: {e}")),
            };
            if let Some(bad) = todos.iter().find(|t| !STATUSES.contains(&t.status.as_str())) {
                return ToolOutput::error(format!("unknown status {:?} (pending, in_progress, completed)", bad.status));
            }
            let text = render(&todos);
            *self.bench.todos.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = todos;
            ToolOutput::ok(text)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn replaces_list_and_renders_checklist() {
        let bench = Arc::new(Workbench::new(&std::env::temp_dir().join("xita-todo-test")));
        let t = TodoWrite { bench: bench.clone() };
        let out = t
            .execute(json!({"todos": [
                {"content": "read code", "status": "completed"},
                {"content": "fix bug", "status": "in_progress"},
                {"content": "run tests", "status": "pending"}
            ]}))
            .await;
        assert_eq!(out.content, "Todo list (1/3 done)\n[x] read code\n[>] fix bug\n[ ] run tests");
        assert_eq!(bench.todos.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len(), 3);
        assert!(t.execute(json!({"todos": [{"content": "x", "status": "done"}]})).await.is_error);
    }
}
