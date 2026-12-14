//! OpenAI Responses adapter (`/responses`).
//!
//! 서버 쪽 상태는 쓰지 않는다 (`store: false`). 로그가 유일한 진실이므로 매 요청에 전체 입력을 보낸다.
//! 추론은 reasoning item 원본(암호문 포함)을 [`Reasoning::opaque`] 로 받아 같은 출처로만 돌려준다.

use serde_json::{Map, Value, json};

use crate::http::{classify_error_value, stream_json, with_timeout};
use crate::{
    BoxFuture, Completion, Effort, Endpoint, FailureCode, LlmFailure, Message, Provider, Reasoning, Request, Role,
    StreamEvent, StreamSink, ToolCall, Usage, own_reasoning,
};

#[derive(Debug, Clone)]
pub struct ResponsesCompat {
    /// `include: ["reasoning.encrypted_content"]` 를 보낼지
    pub encrypted_reasoning: bool,
    /// `prompt_cache_key`: 같은 앞부분(system·도구)을 쓰는 요청을 같은 캐시로 보낸다. Responses 는 OpenAI 형식이라
    /// 기본으로 보낸다 (provider 설정 `prompt_cache_key = ""` 로 끈다).
    pub prompt_cache_key: Option<String>,
}

/// 모든 세션이 같은 앞부분을 쓰므로 키 하나로 묶는다
pub const DEFAULT_CACHE_KEY: &str = "xita";

impl Default for ResponsesCompat {
    fn default() -> Self {
        Self { encrypted_reasoning: true, prompt_cache_key: Some(DEFAULT_CACHE_KEY.into()) }
    }
}

#[derive(Debug, Clone)]
pub struct OpenAiResponses {
    pub ep: Endpoint,
    pub compat: ResponsesCompat,
}

impl OpenAiResponses {
    pub const API: &'static str = "openai-responses";

    pub fn new(ep: Endpoint) -> Self {
        Self { ep, compat: ResponsesCompat::default() }
    }

    pub fn with_compat(mut self, compat: ResponsesCompat) -> Self {
        self.compat = compat;
        self
    }

    /*
     * 변경 전 정책: prompt_cache_key 를 보내지 않았다 (자동 앞부분 캐시만, 서버 배정은 운에 맡김).
     * 변경 후 정책: 기본 `prompt_cache_key = "xita"` 를 보낸다. openai-chat 은 provider 설정에서 켤 때만 보낸다.
     * 변경 이유: 세션끼리 같은 앞부분(system·도구)을 같은 캐시 서버로 보내 적중률을 올린다.
     * 영향 범위: openai-responses 요청 body. 설정 `prompt_cache_key = ""` 로 끈다.
     */
    pub fn body(&self, req: &Request) -> Value {
        let source = self.source();
        let instructions: Vec<&str> =
            req.messages.iter().filter(|m| m.role == Role::System).map(|m| m.content.as_str()).collect();
        let mut input = Vec::new();
        for m in req.messages.iter().filter(|m| m.role != Role::System) {
            push_items(&mut input, m, &source);
        }
        let mut body = Map::new();
        body.insert("model".into(), json!(req.model));
        if !instructions.is_empty() {
            body.insert("instructions".into(), json!(instructions.join("\n\n")));
        }
        body.insert("input".into(), Value::Array(input));
        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| json!({"type": "function", "name": t.name, "description": t.description, "parameters": t.parameters}))
                .collect();
            body.insert("tools".into(), Value::Array(tools));
        }
        body.insert("stream".into(), json!(true));
        body.insert("store".into(), json!(false));
        if let Some(k) = &self.compat.prompt_cache_key {
            body.insert("prompt_cache_key".into(), json!(k));
        }
        if let Some(n) = req.max_tokens {
            body.insert("max_output_tokens".into(), json!(n));
        }
        if let Some(t) = req.temperature {
            body.insert("temperature".into(), json!(t));
        }
        if let Some(e) = req.effort {
            body.insert("reasoning".into(), json!({"effort": e.as_str()}));
        }
        if self.compat.encrypted_reasoning && req.effort != Some(Effort::Off) {
            body.insert("include".into(), json!(["reasoning.encrypted_content"]));
        }
        self.ep.merge_extra(&mut body, req);
        Value::Object(body)
    }

    async fn run(&self, req: &Request, sink: StreamSink<'_>) -> Result<Completion, LlmFailure> {
        let url = format!("{}/responses", self.ep.base_url);
        let mut http = self.ep.client.post(&url).json(&self.body(req));
        if let Some(key) = &self.ep.api_key {
            http = http.bearer_auth(key);
        }
        let mut acc = Accumulator::default();
        let limits = stream_json(http, self.ep.timeout, |v| acc.apply(v, sink)).await?;
        let mut c = acc.finish(self.source())?;
        c.rate_limits = limits;
        Ok(c)
    }
}

fn push_items(out: &mut Vec<Value>, m: &Message, source: &str) {
    match m.role {
        Role::System => {}
        Role::User if m.images.is_empty() => out.push(json!({"type": "message", "role": "user", "content": m.content})),
        Role::User => {
            let mut parts = vec![json!({"type": "input_text", "text": m.content})];
            parts.extend(m.images.iter().map(|i| json!({"type": "input_image", "image_url": i.data_url()})));
            out.push(json!({"type": "message", "role": "user", "content": parts}));
        }
        Role::Assistant => {
            if let Some(item) = own_reasoning(m, source).and_then(|r| r.opaque.clone()) {
                out.push(item);
            }
            if !m.content.is_empty() {
                out.push(json!({"type": "message", "role": "assistant", "content": m.content}));
            }
            for c in &m.tool_calls {
                out.push(json!({"type": "function_call", "call_id": c.id, "name": c.name, "arguments": c.arguments}));
            }
        }
        Role::Tool => out.push(json!({
            "type": "function_call_output",
            "call_id": m.tool_call_id.clone().unwrap_or_default(),
            "output": m.content,
        })),
    }
}

impl Provider for OpenAiResponses {
    fn id(&self) -> &str {
        &self.ep.id
    }
    fn api(&self) -> &'static str {
        Self::API
    }
    fn complete<'a>(&'a self, req: &'a Request, sink: StreamSink<'a>) -> BoxFuture<'a, Result<Completion, LlmFailure>> {
        with_timeout(&self.ep, self.run(req, sink))
    }
}

#[derive(Default)]
struct Accumulator {
    text: String,
    reasoning_text: String,
    reasoning_item: Option<Value>,
    calls: Vec<ToolCall>,
    usage: Usage,
    finish_reason: Option<String>,
    done: bool,
}

impl Accumulator {
    fn apply(&mut self, v: &Value, sink: StreamSink<'_>) -> Result<bool, LlmFailure> {
        let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "response.output_text.delta" => {
                if let Some(d) = v.get("delta").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    self.text.push_str(d);
                    sink(StreamEvent::Text(d.to_string()));
                }
            }
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                if let Some(d) = v.get("delta").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    self.reasoning_text.push_str(d);
                    sink(StreamEvent::Reasoning(d.to_string()));
                }
            }
            "response.output_item.done" => {
                let item = &v["item"];
                match item.get("type").and_then(Value::as_str) {
                    Some("function_call") => self.calls.push(ToolCall {
                        id: item["call_id"].as_str().unwrap_or_default().to_string(),
                        name: item["name"].as_str().unwrap_or_default().to_string(),
                        arguments: item["arguments"]
                            .as_str()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or("{}")
                            .to_string(),
                    }),
                    Some("reasoning") => self.reasoning_item = Some(item.clone()),
                    _ => {}
                }
            }
            "response.completed" | "response.incomplete" => {
                let r = &v["response"];
                if let Some(u) = r.get("usage").filter(|u| u.is_object()) {
                    self.usage.input_tokens = u["input_tokens"].as_u64().unwrap_or(0);
                    self.usage.output_tokens = u["output_tokens"].as_u64().unwrap_or(0);
                    self.usage.cache_read_tokens =
                        u.pointer("/input_tokens_details/cached_tokens").and_then(Value::as_u64).unwrap_or(0);
                }
                self.finish_reason = Some(if kind == "response.completed" {
                    "stop".into()
                } else {
                    r.pointer("/incomplete_details/reason").and_then(Value::as_str).unwrap_or("incomplete").into()
                });
                self.done = true;
                return Ok(true);
            }
            "response.failed" => {
                let err = v.pointer("/response/error").cloned().unwrap_or(Value::Null);
                return Err(classify_error_value(&err));
            }
            "error" => return Err(classify_error_value(v.get("error").unwrap_or(v))),
            _ => {}
        }
        Ok(false)
    }

    fn finish(self, source: String) -> Result<Completion, LlmFailure> {
        if self.text.is_empty() && self.calls.is_empty() {
            return Err(LlmFailure::new(FailureCode::EmptyResponse, "model returned no text and no tool calls"));
        }
        let reasoning = (self.reasoning_item.is_some() || !self.reasoning_text.is_empty()).then_some(Reasoning {
            text: self.reasoning_text,
            source,
            opaque: self.reasoning_item,
        });
        let finish_reason =
            if !self.calls.is_empty() && self.done { Some("tool_calls".into()) } else { self.finish_reason };
        Ok(Completion {
            text: self.text,
            tool_calls: self.calls,
            reasoning,
            usage: self.usage,
            finish_reason,
            effort_sent: None,
            rate_limits: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn parses_stream_with_reasoning_item_and_call() {
        let mut acc = Accumulator::default();
        let sink = |_e: StreamEvent| {};
        let lines = [
            r#"{"type":"response.reasoning_summary_text.delta","delta":"plan"}"#,
            r#"{"type":"response.output_item.done","item":{"type":"reasoning","id":"rs_1","encrypted_content":"ENC","summary":[]}}"#,
            r#"{"type":"response.output_text.delta","delta":"hi"}"#,
            r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"call_9","name":"clock","arguments":""}}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":50,"output_tokens":5,"input_tokens_details":{"cached_tokens":40}}}}"#,
        ];
        let mut stopped = false;
        for l in lines {
            stopped = acc.apply(&serde_json::from_str(l).unwrap(), &sink).unwrap();
        }
        assert!(stopped);
        let c = acc.finish("a/openai-responses".into()).unwrap();
        assert_eq!(c.text, "hi");
        assert_eq!(c.tool_calls[0].arguments, "{}");
        assert_eq!(c.usage.cache_read_tokens, 40);
        let r = c.reasoning.unwrap();
        assert_eq!(r.text, "plan");
        assert_eq!(r.opaque.unwrap()["encrypted_content"], "ENC");
    }

    #[test]
    fn body_converts_history_and_returns_own_reasoning_item() {
        let p = OpenAiResponses::new(Endpoint::new("a", "http://x/v1", None, Duration::from_secs(1)));
        let item = json!({"type":"reasoning","id":"rs_1","encrypted_content":"ENC","summary":[]});
        let call = ToolCall { id: "c1".into(), name: "clock".into(), arguments: "{}".into() };
        let mut req = Request::new(
            "m",
            vec![
                Message::system("sys"),
                Message::user("u"),
                Message::assistant("", vec![call]).with_reasoning(Some(Reasoning {
                    text: "t".into(),
                    source: "a/openai-responses".into(),
                    opaque: Some(item.clone()),
                })),
                Message::tool("c1", "12:00"),
            ],
        );
        req.effort = Some(Effort::Low);
        assert_eq!(p.body(&req)["prompt_cache_key"], "xita", "Responses 는 기본으로 캐시 키를 보낸다");
        let b = p.body(&req);
        assert_eq!(b["instructions"], "sys");
        assert_eq!(b["store"], false);
        assert_eq!(b["reasoning"]["effort"], "low");
        let input = b["input"].as_array().unwrap();
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["type"], "message", "엄격한 서버(LiteLLM)는 type 을 요구한다");
        assert_eq!(input[1], item, "같은 출처의 reasoning item 을 그대로 돌려준다");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[3]["type"], "function_call_output");
    }

    #[test]
    fn failed_event_is_classified() {
        let mut acc = Accumulator::default();
        let v = json!({"type":"response.failed","response":{"error":{"code":"rate_limit_exceeded","message":"slow"}}});
        assert_eq!(acc.apply(&v, &|_| {}).unwrap_err().code, FailureCode::RateLimit);
    }
}
