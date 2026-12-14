//! OpenAI Chat Completions adapter (`/chat/completions`). LiteLLM, ollama, z.ai, Alibaba, OpenCode Zen 등
//! 가장 넓게 호환된다.
//!
//! provider 마다 다른 점은 [`ChatCompat`] 와 `extra` 로만 흡수한다. adapter 안에 provider 이름 분기를 두지 않는다.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::http::{classify_error_value, stream_json, with_timeout};
use crate::{
    BoxFuture, Completion, Effort, Endpoint, FailureCode, LlmFailure, Message, Provider, Reasoning, Request, Role,
    StreamEvent, StreamSink, ToolCall, Usage, own_reasoning,
};

/// 추론 강도를 보내는 방식
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffortStyle {
    /// `reasoning_effort: none|low|medium|high`
    ReasoningEffort,
    /// `enable_thinking: bool` (+ `thinking_budget`) — Qwen 계열
    EnableThinking,
    /// 보내지 않음
    Ignore,
}

#[derive(Debug, Clone)]
pub struct ChatCompat {
    /// 출력 상한 필드 이름 (`max_tokens` | `max_completion_tokens`)
    pub max_tokens_field: String,
    /// `stream_options.include_usage` 를 보낼지
    pub stream_usage: bool,
    pub effort_style: EffortStyle,
    pub reasoning_passback: ReasoningPassback,
    /// `prompt_cache_key`: 같은 앞부분을 쓰는 요청을 같은 캐시로 보내는 OpenAI 힌트. 호환 서버는 모르는 필드를
    /// 거부할 수 있어 기본은 보내지 않는다 (provider 설정 `prompt_cache_key` 로 켠다).
    pub prompt_cache_key: Option<String>,
}

/// assistant 메시지의 `reasoning_content` 를 어떻게 보낼지
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningPassback {
    /// 보내지 않음
    Off,
    /// 같은 출처의 추론이 있을 때만
    Own,
    /// 모든 assistant 메시지에 (없으면 빈 문자열). DeepSeek·GLM·Alibaba thinking 은 이게 없으면 400
    /// ("reasoning_content in the thinking mode must be passed back")
    Always,
}

impl Default for ChatCompat {
    fn default() -> Self {
        Self {
            max_tokens_field: "max_tokens".into(),
            stream_usage: true,
            effort_style: EffortStyle::ReasoningEffort,
            reasoning_passback: ReasoningPassback::Always,
            prompt_cache_key: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct OpenAiChat {
    pub ep: Endpoint,
    pub compat: ChatCompat,
}

impl OpenAiChat {
    pub const API: &'static str = "openai-chat";

    pub fn new(ep: Endpoint) -> Self {
        Self { ep, compat: ChatCompat::default() }
    }

    pub fn with_compat(mut self, compat: ChatCompat) -> Self {
        self.compat = compat;
        self
    }

    /// 요청 body. 결정적 직렬화를 위해 순서를 고정한다.
    pub fn body(&self, req: &Request) -> Value {
        let source = self.source();
        let messages: Vec<Value> = req.messages.iter().map(|m| self.message_json(m, &source)).collect();
        let mut body = Map::new();
        body.insert("model".into(), json!(req.model));
        body.insert("messages".into(), Value::Array(messages));
        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": t.parameters}}))
                .collect();
            body.insert("tools".into(), Value::Array(tools));
        }
        body.insert("stream".into(), json!(true));
        if let Some(k) = &self.compat.prompt_cache_key {
            body.insert("prompt_cache_key".into(), json!(k));
        }
        if self.compat.stream_usage {
            body.insert("stream_options".into(), json!({"include_usage": true}));
        }
        if let Some(n) = req.max_tokens {
            body.insert(self.compat.max_tokens_field.clone(), json!(n));
        }
        if let Some(t) = req.temperature {
            body.insert("temperature".into(), json!(t));
        }
        if let Some(e) = req.effort {
            match self.compat.effort_style {
                EffortStyle::ReasoningEffort => {
                    body.insert("reasoning_effort".into(), json!(e.as_str()));
                }
                EffortStyle::EnableThinking => {
                    body.insert("enable_thinking".into(), json!(e != Effort::Off));
                    if let Some(budget) = e.budget_tokens() {
                        body.insert("thinking_budget".into(), json!(budget));
                    }
                }
                EffortStyle::Ignore => {}
            }
        }
        self.ep.merge_extra(&mut body, req);
        Value::Object(body)
    }

    fn message_json(&self, m: &Message, source: &str) -> Value {
        let role = match m.role {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        };
        let mut o = Map::new();
        o.insert("role".into(), json!(role));
        if m.images.is_empty() {
            o.insert("content".into(), json!(m.content));
        } else {
            let mut parts = vec![json!({"type": "text", "text": m.content})];
            parts.extend(m.images.iter().map(|i| json!({"type": "image_url", "image_url": {"url": i.data_url()}})));
            o.insert("content".into(), Value::Array(parts));
        }
        if !m.tool_calls.is_empty() {
            let calls: Vec<Value> = m
                .tool_calls
                .iter()
                .map(
                    |c| json!({"id": c.id, "type": "function", "function": {"name": c.name, "arguments": c.arguments}}),
                )
                .collect();
            o.insert("tool_calls".into(), Value::Array(calls));
        }
        if let Some(id) = &m.tool_call_id {
            o.insert("tool_call_id".into(), json!(id));
        }
        if m.role == Role::Assistant {
            let own = own_reasoning(m, source).map(|r| r.text.as_str()).filter(|t| !t.is_empty());
            match (self.compat.reasoning_passback, own) {
                (ReasoningPassback::Off, _) | (ReasoningPassback::Own, None) => {}
                (_, Some(text)) => {
                    o.insert("reasoning_content".into(), json!(text));
                }
                (ReasoningPassback::Always, None) => {
                    o.insert("reasoning_content".into(), json!(""));
                }
            }
        }
        Value::Object(o)
    }

    async fn run(&self, req: &Request, sink: StreamSink<'_>) -> Result<Completion, LlmFailure> {
        let url = format!("{}/chat/completions", self.ep.base_url);
        let mut http = self.ep.client.post(&url).json(&self.body(req));
        if let Some(key) = &self.ep.api_key {
            http = http.bearer_auth(key);
        }
        let mut acc = Accumulator::default();
        let limits = stream_json(http, self.ep.timeout, |v| {
            if let Some(err) = v.get("error") {
                return Err(classify_error_value(err));
            }
            acc.apply(v, sink);
            Ok(false)
        })
        .await?;
        let mut c = acc.finish(self.source())?;
        c.rate_limits = limits;
        Ok(c)
    }
}

impl Provider for OpenAiChat {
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
    reasoning: String,
    /// index → (id, name, arguments)
    calls: BTreeMap<u64, (String, String, String)>,
    usage: Usage,
    finish_reason: Option<String>,
}

impl Accumulator {
    fn apply(&mut self, v: &Value, sink: StreamSink<'_>) {
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            self.usage.input_tokens = u["prompt_tokens"].as_u64().unwrap_or(0);
            self.usage.output_tokens = u["completion_tokens"].as_u64().unwrap_or(0);
            self.usage.cache_read_tokens =
                u.pointer("/prompt_tokens_details/cached_tokens").and_then(Value::as_u64).unwrap_or(0);
            // OpenRouter·일부 프록시는 요청 비용을 같이 준다
            self.usage.cost_usd = u["cost"].as_f64();
        }
        let Some(choice) = v.get("choices").and_then(|c| c.get(0)) else { return };
        if let Some(r) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(r.to_string());
        }
        let Some(delta) = choice.get("delta") else { return };
        for key in ["reasoning_content", "reasoning"] {
            if let Some(s) = delta.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                self.reasoning.push_str(s);
                sink(StreamEvent::Reasoning(s.to_string()));
            }
        }
        if let Some(s) = delta.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            self.text.push_str(s);
            sink(StreamEvent::Text(s.to_string()));
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (pos, c) in calls.iter().enumerate() {
                let idx = c.get("index").and_then(Value::as_u64).unwrap_or(pos as u64);
                let e = self.calls.entry(idx).or_default();
                if let Some(id) = c.get("id").and_then(Value::as_str) {
                    e.0.push_str(id);
                }
                if let Some(f) = c.get("function") {
                    if let Some(n) = f.get("name").and_then(Value::as_str) {
                        e.1.push_str(n);
                    }
                    if let Some(a) = f.get("arguments").and_then(Value::as_str) {
                        e.2.push_str(a);
                    }
                }
            }
        }
    }

    fn finish(self, source: String) -> Result<Completion, LlmFailure> {
        let tool_calls: Vec<ToolCall> = self
            .calls
            .into_iter()
            .map(|(i, (id, name, arguments))| ToolCall {
                id: if id.is_empty() { format!("call_{i}") } else { id },
                name,
                arguments: if arguments.trim().is_empty() { "{}".into() } else { arguments },
            })
            .collect();
        if self.text.is_empty() && tool_calls.is_empty() {
            return Err(LlmFailure::new(FailureCode::EmptyResponse, "model returned no text and no tool calls"));
        }
        let reasoning =
            (!self.reasoning.is_empty()).then_some(Reasoning { text: self.reasoning, source, opaque: None });
        Ok(Completion {
            text: self.text,
            tool_calls,
            reasoning,
            usage: self.usage,
            finish_reason: self.finish_reason,
            effort_sent: None,
            rate_limits: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::ToolSpec;

    fn chat() -> OpenAiChat {
        OpenAiChat::new(Endpoint::new("lite", "http://x/v1/", None, Duration::from_secs(1)))
    }

    #[test]
    fn accumulates_split_tool_call_reasoning_and_usage() {
        let mut acc = Accumulator::default();
        let sink = |_e: StreamEvent| {};
        for line in [
            r#"{"choices":[{"delta":{"reasoning_content":"think "}}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"more"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"clock","arguments":"{\"tz"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\":\"UTC\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":8}}}"#,
        ] {
            acc.apply(&serde_json::from_str(line).unwrap(), &sink);
        }
        let c = acc.finish("lite/openai-chat".into()).unwrap();
        assert_eq!(
            c.tool_calls,
            vec![ToolCall { id: "c1".into(), name: "clock".into(), arguments: r#"{"tz":"UTC"}"#.into() }]
        );
        assert_eq!(c.reasoning.as_ref().unwrap().text, "think more");
        assert_eq!(c.usage.cache_read_tokens, 8);
        assert_eq!(c.finish_reason.as_deref(), Some("tool_calls"));
    }

    #[test]
    fn empty_completion_is_failure() {
        assert_eq!(Accumulator::default().finish(String::new()).unwrap_err().code, FailureCode::EmptyResponse);
    }

    #[test]
    fn body_is_deterministic_maps_effort_and_merges_extra() {
        let mut extra = Map::new();
        extra.insert("top_k".into(), json!(20));
        let mut p = chat();
        p.ep = p.ep.with_extra(extra);
        let mut req = Request::new("m", vec![Message::system("s"), Message::user("u")]);
        req.tools = vec![ToolSpec { name: "t".into(), description: "d".into(), parameters: json!({"type":"object"}) }];
        req.max_tokens = Some(64);
        req.effort = Some(Effort::Off);
        let a = serde_json::to_string(&p.body(&req)).unwrap();
        assert_eq!(a, serde_json::to_string(&p.body(&req)).unwrap());
        assert!(a.contains(r#""reasoning_effort":"none""#));
        assert!(a.contains(r#""top_k":20"#));
        assert!(a.contains(r#""max_tokens":64"#));
        assert_eq!(p.ep.base_url, "http://x/v1");
        assert!(!a.contains("prompt_cache_key"), "호환 서버 보호: 기본은 캐시 키를 안 보낸다");
        p.compat.prompt_cache_key = Some("xita".into());
        assert_eq!(p.body(&req)["prompt_cache_key"], "xita");

        p.compat.effort_style = EffortStyle::EnableThinking;
        req.effort = Some(Effort::High);
        let b = serde_json::to_string(&p.body(&req)).unwrap();
        assert!(b.contains(r#""enable_thinking":true"#) && b.contains(r#""thinking_budget":16384"#));
    }

    #[test]
    fn reasoning_goes_back_only_to_its_source() {
        let p = chat();
        let mine = Reasoning { text: "r".into(), source: "lite/openai-chat".into(), opaque: None };
        let other = Reasoning { text: "x".into(), source: "zai/anthropic-messages".into(), opaque: None };
        let req = Request::new(
            "m",
            vec![
                Message::assistant("a", vec![]).with_reasoning(Some(mine)),
                Message::assistant("b", vec![]).with_reasoning(Some(other)),
            ],
        );
        let body = p.body(&req);
        assert_eq!(body["messages"][0]["reasoning_content"], "r");
        assert_eq!(body["messages"][1]["reasoning_content"], "", "다른 출처 추론은 빈 값으로 (Always)");
        let mut own = chat();
        own.compat.reasoning_passback = ReasoningPassback::Own;
        assert!(own.body(&req)["messages"][1].get("reasoning_content").is_none());
    }
}
