//! Anthropic Messages adapter (`/v1/messages`). z.ai, DeepSeek, Alibaba(`/apps/anthropic`), LiteLLM, ollama 도
//! 이 형식을 받는다. `base_url` 에는 `/v1` 을 넣지 않는다.
//!
//! - cache breakpoint: 마지막 도구, system, 마지막 메시지의 마지막 블록 (최대 4개 중 3개 사용)
//! - 추론: thinking 블록과 서명을 [`Reasoning::opaque`] 로 받아 같은 출처로만 돌려준다
//! - `input_tokens` 는 캐시 읽기·쓰기분을 더한 전체 입력으로 맞춘다
//! - thinking 표현은 두 가지: [`ThinkingStyle::Budget`] (호환 서버, 구형 Claude) /
//!   [`ThinkingStyle::Adaptive`] (Claude 4.6+: `thinking.type=adaptive` + `output_config.effort`,
//!   `budget_tokens` 는 400 이라 보내지 않는다)
//! - `stop_reason: refusal` 은 내용이 없으면 [`FailureCode::Refusal`] 로 끝낸다

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::http::{classify_error_value, stream_json, with_timeout};
use crate::{
    BoxFuture, Completion, Effort, Endpoint, FailureCode, LlmFailure, Message, Provider, Reasoning, Request, Role,
    StreamEvent, StreamSink, ToolCall, Usage, own_reasoning,
};

#[derive(Debug, Clone)]
pub struct AnthropicCompat {
    /// 요청에 max_tokens 가 없을 때 (이 형식은 필수)
    pub default_max_tokens: u32,
    pub cache_breakpoints: bool,
    pub version: String,
    pub thinking_style: ThinkingStyle,
    /// 도구 입력을 생성되는 대로 스트리밍 (`eager_input_streaming`). 프록시는 거부할 수 있어 기본 꺼짐.
    pub eager_tool_streaming: bool,
    pub auth: AuthStyle,
    /// 캐시 수명 `1h` 면 모든 cache_control 에 `ttl: "1h"` (쓰기 비용 2배, 기본 5분은 1.25배. 읽기는 같다)
    pub cache_ttl_1h: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingStyle {
    /// `thinking: {type: enabled, budget_tokens}` — 호환 서버·구형 모델
    Budget,
    /// `thinking: {type: adaptive, display: summarized}` + `output_config.effort` — Claude 4.6+
    Adaptive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthStyle {
    /// `x-api-key` (Anthropic API)
    ApiKey,
    /// `x-api-key` + `Authorization: Bearer` (LiteLLM·호환 서버)
    Both,
}

impl Default for AnthropicCompat {
    fn default() -> Self {
        Self {
            default_max_tokens: 8_192,
            cache_breakpoints: true,
            version: "2023-06-01".into(),
            thinking_style: ThinkingStyle::Budget,
            eager_tool_streaming: false,
            auth: AuthStyle::Both,
            cache_ttl_1h: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Anthropic {
    pub ep: Endpoint,
    pub compat: AnthropicCompat,
}

impl Anthropic {
    pub const API: &'static str = "anthropic-messages";

    pub fn new(ep: Endpoint) -> Self {
        Self { ep, compat: AnthropicCompat::default() }
    }

    pub fn with_compat(mut self, compat: AnthropicCompat) -> Self {
        self.compat = compat;
        self
    }

    /*
     * 변경 전 정책: system 은 블록 하나에 cache_control(5분) 을 달았다.
     * 변경 후 정책: system 에 `ENV_HEADING` 이 있으면 그 앞(persona·하네스, 세션끼리 같음)과 뒤(작업 폴더 등)를
     *   두 블록으로 나누고 앞 블록에 cache_control 을 단다. `cache_ttl_1h` 면 모든 cache_control 에 `ttl: "1h"`.
     * 변경 이유: 새 세션도 앞부분 캐시를 읽게 하고, 5분 넘게 쉬는 작업에서 캐시가 식지 않게 고를 수 있게.
     * 영향 범위: anthropic-messages 요청의 system·cache_control 모양. breakpoint 수는 그대로 3개.
     */
    pub fn body(&self, req: &Request) -> Value {
        let source = self.source();
        let cache = if self.compat.cache_ttl_1h {
            json!({"type": "ephemeral", "ttl": "1h"})
        } else {
            json!({"type": "ephemeral"})
        };
        let system: Vec<&str> =
            req.messages.iter().filter(|m| m.role == Role::System).map(|m| m.content.as_str()).collect();
        let mut messages = convert(req.messages.iter().filter(|m| m.role != Role::System), &source);
        if self.compat.cache_breakpoints
            && let Some(block) = messages
                .last_mut()
                .and_then(|m| m["content"].as_array_mut())
                .and_then(|blocks| blocks.iter_mut().rev().find(|b| b["type"] != "thinking"))
        {
            block["cache_control"] = cache.clone();
        }

        let adaptive = self.compat.thinking_style == ThinkingStyle::Adaptive;
        let budget = if adaptive { None } else { req.effort.and_then(Effort::budget_tokens) };
        let mut max_tokens = req.max_tokens.unwrap_or(self.compat.default_max_tokens);
        if let Some(b) = budget {
            max_tokens = max_tokens.max(b + 4_096);
        }

        let mut body = Map::new();
        body.insert("model".into(), json!(req.model));
        body.insert("max_tokens".into(), json!(max_tokens));
        if !system.is_empty() {
            let text = system.join("\n\n");
            // 모든 세션이 같은 앞부분(persona·하네스)과 세션마다 다른 실행 환경을 나눠, 앞부분 캐시를 세션끼리 공유한다
            let (shared, own) = match text.find(crate::ENV_HEADING) {
                Some(i) if i > 0 => (text[..i].trim_end(), Some(&text[i..])),
                _ => (text.as_str(), None),
            };
            let mut blocks = vec![json!({"type": "text", "text": shared})];
            if self.compat.cache_breakpoints {
                blocks[0]["cache_control"] = cache.clone();
            }
            if let Some(own) = own {
                blocks.push(json!({"type": "text", "text": own}));
            }
            body.insert("system".into(), Value::Array(blocks));
        }
        body.insert("messages".into(), Value::Array(messages));
        if !req.tools.is_empty() {
            let mut tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    let mut tool = json!({"name": t.name, "description": t.description, "input_schema": t.parameters});
                    if self.compat.eager_tool_streaming {
                        tool["eager_input_streaming"] = json!(true);
                    }
                    tool
                })
                .collect();
            if self.compat.cache_breakpoints
                && let Some(last) = tools.last_mut()
            {
                last["cache_control"] = cache;
            }
            body.insert("tools".into(), Value::Array(tools));
        }
        body.insert("stream".into(), json!(true));
        match (req.effort, budget) {
            // 끌 수 없는 모델이면 provider 가 거부하고, 하네스가 effort 를 생략해 다시 보낸다
            (Some(Effort::Off), _) => {
                body.insert("thinking".into(), json!({"type": "disabled"}));
            }
            (effort, _) if adaptive => {
                // 요약을 받아야 추론이 화면에 보이고, 서명과 함께 그대로 돌려줄 수 있다
                body.insert("thinking".into(), json!({"type": "adaptive", "display": "summarized"}));
                if let Some(e) = effort {
                    body.insert("output_config".into(), json!({"effort": e.as_str()}));
                }
            }
            (_, Some(b)) => {
                body.insert("thinking".into(), json!({"type": "enabled", "budget_tokens": b}));
            }
            _ => {}
        }
        // thinking 을 켜면(또는 최신 모델이면) 기본값이 아닌 sampling 은 거부된다
        if let (Some(t), None, false) = (req.temperature, budget, adaptive) {
            body.insert("temperature".into(), json!(t));
        }
        self.ep.merge_extra(&mut body, req);
        Value::Object(body)
    }

    async fn run(&self, req: &Request, sink: StreamSink<'_>) -> Result<Completion, LlmFailure> {
        let url = format!("{}/v1/messages", self.ep.base_url);
        let mut http =
            self.ep.client.post(&url).header("anthropic-version", &self.compat.version).json(&self.body(req));
        if let Some(key) = &self.ep.api_key {
            http = http.header("x-api-key", key);
            if self.compat.auth == AuthStyle::Both {
                http = http.bearer_auth(key);
            }
        }
        if !req.betas.is_empty() {
            http = http.header("anthropic-beta", req.betas.join(","));
        }
        let mut acc = Accumulator::default();
        let limits = stream_json(http, self.ep.timeout, |v| acc.apply(v, sink)).await?;
        let mut c = acc.finish(self.source())?;
        c.rate_limits = limits;
        Ok(c)
    }
}

/// 연속된 같은 역할은 한 메시지로 합친다. 도구 결과는 user 역할의 tool_result 블록이 된다.
fn convert<'a>(msgs: impl Iterator<Item = &'a Message>, source: &str) -> Vec<Value> {
    let mut out: Vec<(String, Vec<Value>)> = Vec::new();
    for m in msgs {
        let (role, blocks) = match m.role {
            // 그림을 글 앞에 둔다 (Anthropic 권장 순서)
            Role::User => (
                "user",
                m.images
                    .iter()
                    .map(|i| json!({"type": "image", "source": {"type": "base64", "media_type": i.media_type, "data": i.data}}))
                    .chain(text_block(&m.content))
                    .collect::<Vec<_>>(),
            ),
            Role::Tool => (
                "user",
                vec![
                    json!({"type": "tool_result", "tool_use_id": m.tool_call_id.clone().unwrap_or_default(), "content": m.content}),
                ],
            ),
            Role::Assistant => {
                let mut b = Vec::new();
                if let Some(r) = own_reasoning(m, source)
                    && let Some(sig) = r.opaque.as_ref().and_then(|o| o.get("signature")).and_then(Value::as_str)
                {
                    b.push(json!({"type": "thinking", "thinking": r.text, "signature": sig}));
                }
                b.extend(text_block(&m.content));
                for c in &m.tool_calls {
                    let input: Value = serde_json::from_str(&c.arguments).unwrap_or_else(|_| json!({}));
                    b.push(json!({"type": "tool_use", "id": c.id, "name": c.name, "input": input}));
                }
                ("assistant", b)
            }
            Role::System => continue,
        };
        if blocks.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some((r, b)) if r == role => b.extend(blocks),
            _ => out.push((role.to_string(), blocks)),
        }
    }
    out.into_iter().map(|(role, content)| json!({"role": role, "content": content})).collect()
}

fn text_block(s: &str) -> Option<Value> {
    (!s.is_empty()).then(|| json!({"type": "text", "text": s}))
}

impl Provider for Anthropic {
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
struct Block {
    kind: String,
    id: String,
    name: String,
    buf: String,
    signature: String,
}

#[derive(Default)]
pub(crate) struct Accumulator {
    blocks: BTreeMap<u64, Block>,
    usage: Usage,
    finish_reason: Option<String>,
}

impl Accumulator {
    pub(crate) fn text(&self) -> String {
        self.blocks.values().filter(|b| b.kind == "text").map(|b| b.buf.as_str()).collect()
    }

    pub(crate) fn thinking(&self) -> String {
        self.blocks.values().filter(|b| b.kind == "thinking").map(|b| b.buf.as_str()).collect()
    }

    pub(crate) fn usage(&self) -> &Usage {
        &self.usage
    }

    pub(crate) fn apply(&mut self, v: &Value, sink: StreamSink<'_>) -> Result<bool, LlmFailure> {
        match v.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => {
                let u = &v["message"]["usage"];
                let read = u["cache_read_input_tokens"].as_u64().unwrap_or(0);
                let write = u["cache_creation_input_tokens"].as_u64().unwrap_or(0);
                self.usage.input_tokens = u["input_tokens"].as_u64().unwrap_or(0) + read + write;
                self.usage.cache_read_tokens = read;
                self.usage.cache_write_tokens = write;
                self.usage.output_tokens = u["output_tokens"].as_u64().unwrap_or(0);
            }
            "content_block_start" => {
                let cb = &v["content_block"];
                let idx = v["index"].as_u64().unwrap_or(0);
                let kind = cb["type"].as_str().unwrap_or("").to_string();
                let mut b = Block {
                    id: cb["id"].as_str().unwrap_or_default().to_string(),
                    name: cb["name"].as_str().unwrap_or_default().to_string(),
                    ..Default::default()
                };
                if let Some(t) = cb.get("text").or_else(|| cb.get("thinking")).and_then(Value::as_str) {
                    b.buf.push_str(t);
                }
                b.kind = kind;
                self.blocks.insert(idx, b);
            }
            "content_block_delta" => {
                let idx = v["index"].as_u64().unwrap_or(0);
                let d = &v["delta"];
                let b = self.blocks.entry(idx).or_default();
                match d["type"].as_str().unwrap_or("") {
                    "text_delta" => {
                        let t = d["text"].as_str().unwrap_or_default();
                        b.buf.push_str(t);
                        if !t.is_empty() {
                            sink(StreamEvent::Text(t.to_string()));
                        }
                    }
                    "thinking_delta" => {
                        let t = d["thinking"].as_str().unwrap_or_default();
                        b.buf.push_str(t);
                        if !t.is_empty() {
                            sink(StreamEvent::Reasoning(t.to_string()));
                        }
                    }
                    "input_json_delta" => b.buf.push_str(d["partial_json"].as_str().unwrap_or_default()),
                    "signature_delta" => b.signature.push_str(d["signature"].as_str().unwrap_or_default()),
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(r) = v.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.finish_reason = Some(r.to_string());
                }
                if let Some(n) = v.pointer("/usage/output_tokens").and_then(Value::as_u64) {
                    self.usage.output_tokens = n;
                }
                // message_delta 의 usage 가 최종값이다 (호환 서버는 message_start 값이 다를 수 있다)
                if let Some(n) = v.pointer("/usage/input_tokens").and_then(Value::as_u64) {
                    let read = v.pointer("/usage/cache_read_input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let write = v.pointer("/usage/cache_creation_input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    self.usage.input_tokens = n + read + write;
                    self.usage.cache_read_tokens = read;
                    self.usage.cache_write_tokens = write;
                }
            }
            "message_stop" => return Ok(true),
            "error" => return Err(classify_error_value(v.get("error").unwrap_or(v))),
            // 호환 서버의 오류 형식: {"code": ..., "message": ...} (type 없음)
            "" if v.get("message").is_some() && v.get("code").is_some() => return Err(classify_error_value(v)),
            _ => {}
        }
        Ok(false)
    }

    fn finish(self, source: String) -> Result<Completion, LlmFailure> {
        let mut text = String::new();
        let mut thinking = String::new();
        let mut signature = String::new();
        let mut calls = Vec::new();
        for b in self.blocks.into_values() {
            match b.kind.as_str() {
                "text" => text.push_str(&b.buf),
                "thinking" => {
                    thinking.push_str(&b.buf);
                    signature.push_str(&b.signature);
                }
                "tool_use" => calls.push(ToolCall {
                    id: b.id,
                    name: b.name,
                    arguments: if b.buf.trim().is_empty() { "{}".into() } else { b.buf },
                }),
                _ => {}
            }
        }
        if text.is_empty() && calls.is_empty() {
            if self.finish_reason.as_deref() == Some("refusal") {
                return Err(LlmFailure::new(
                    FailureCode::Refusal,
                    "model declined this request (stop_reason: refusal)",
                ));
            }
            return Err(LlmFailure::new(FailureCode::EmptyResponse, "model returned no text and no tool calls"));
        }
        // 표시가 생략돼 내용이 비어도 서명이 있으면 블록을 그대로 돌려줘야 한다
        let reasoning = (!thinking.is_empty() || !signature.is_empty()).then(|| Reasoning {
            text: thinking,
            source,
            opaque: (!signature.is_empty()).then(|| json!({"signature": signature})),
        });
        let finish_reason = self.finish_reason.map(|r| if r == "tool_use" { "tool_calls".into() } else { r });
        Ok(Completion {
            text,
            tool_calls: calls,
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
    use crate::ToolSpec;

    #[test]
    fn parses_thinking_text_and_tool_use() {
        let mut acc = Accumulator::default();
        let sink = |_e: StreamEvent| {};
        let lines = [
            r#"{"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":90,"cache_creation_input_tokens":0,"output_tokens":1}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"SIG"}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tu_1","name":"clock","input":{}}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"tz\":"}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"UTC\"}"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        for l in lines {
            acc.apply(&serde_json::from_str(l).unwrap(), &sink).unwrap();
        }
        let c = acc.finish("z/anthropic-messages".into()).unwrap();
        assert_eq!(c.tool_calls[0].arguments, r#"{"tz":"UTC"}"#);
        assert_eq!(c.usage.input_tokens, 100, "캐시 적중분을 더한 전체 입력");
        assert_eq!(c.usage.cache_read_tokens, 90);
        assert_eq!(c.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(c.reasoning.unwrap().opaque.unwrap()["signature"], "SIG");
    }

    #[test]
    fn body_merges_tool_results_and_places_cache_breakpoints() {
        let p = Anthropic::new(Endpoint::new("z", "http://x/", None, Duration::from_secs(1)));
        let call = ToolCall { id: "tu_1".into(), name: "clock".into(), arguments: "{}".into() };
        let call2 = ToolCall { id: "tu_2".into(), name: "clock".into(), arguments: "{}".into() };
        let mut req = Request::new(
            "m",
            vec![
                Message::system("sys"),
                Message::user("u"),
                Message::assistant("", vec![call, call2]).with_reasoning(Some(Reasoning {
                    text: "t".into(),
                    source: "z/anthropic-messages".into(),
                    opaque: Some(json!({"signature": "SIG"})),
                })),
                Message::tool("tu_1", "a"),
                Message::tool("tu_2", "b"),
            ],
        );
        req.tools = vec![ToolSpec { name: "clock".into(), description: "d".into(), parameters: json!({}) }];
        req.effort = Some(Effort::Medium);
        let b = p.body(&req);
        let msgs = b["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3, "도구 결과 2개는 user 메시지 하나로 합쳐진다");
        assert_eq!(msgs[1]["content"][0]["type"], "thinking");
        assert_eq!(msgs[2]["content"].as_array().unwrap().len(), 2);
        assert!(msgs[2]["content"][1].get("cache_control").is_some());
        assert!(b["system"][0].get("cache_control").is_some());
        assert!(b["tools"][0].get("cache_control").is_some());
        assert_eq!(b["thinking"]["budget_tokens"], 8192);
        assert!(b["max_tokens"].as_u64().unwrap() > 8192);
        assert_eq!(p.ep.base_url, "http://x");
    }

    #[test]
    fn system_splits_shared_part_from_session_environment_and_ttl_applies() {
        let mut p = Anthropic::new(Endpoint::new("z", "http://x/", None, Duration::from_secs(1)));
        let sys = format!("persona\n\nrules\n\n{}\n- Working folder: /tmp", crate::ENV_HEADING);
        let req = Request::new("m", vec![Message::system(sys.as_str()), Message::user("u")]);
        let b = p.body(&req);
        let blocks = b["system"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["text"], "persona\n\nrules", "세션끼리 같은 앞부분");
        assert_eq!(blocks[0]["cache_control"], json!({"type": "ephemeral"}));
        assert!(blocks[1].get("cache_control").is_none() && blocks[1]["text"].as_str().unwrap().contains("/tmp"));

        p.compat.cache_ttl_1h = true;
        let b = p.body(&req);
        assert_eq!(b["system"][0]["cache_control"]["ttl"], "1h");
        assert_eq!(b["messages"][0]["content"][0]["cache_control"]["ttl"], "1h");
    }

    #[test]
    fn delta_usage_wins_and_bare_errors_are_caught() {
        let mut acc = Accumulator::default();
        let sink = |_e: StreamEvent| {};
        acc.apply(&json!({"type":"message_start","message":{"usage":{"input_tokens":379}}}), &sink).unwrap();
        acc.apply(&json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":205,"output_tokens":5,"cache_read_input_tokens":100}}), &sink).unwrap();
        assert_eq!(acc.usage.input_tokens, 305);
        assert_eq!(acc.usage.cache_read_tokens, 100);
        let err = Accumulator::default()
            .apply(&json!({"code":"InvalidParameter","message":"enable_thinking restricted"}), &sink)
            .unwrap_err();
        assert_eq!(err.code, FailureCode::BadRequest);
    }

    #[test]
    fn adaptive_style_uses_output_config_and_never_budget() {
        let mut p = Anthropic::new(Endpoint::new("claude", "https://api.anthropic.com", None, Duration::from_secs(1)));
        p.compat.thinking_style = ThinkingStyle::Adaptive;
        p.compat.eager_tool_streaming = true;
        let mut req = Request::new("claude-opus-5-5", vec![Message::user("u")]);
        req.tools = vec![ToolSpec { name: "t".into(), description: "d".into(), parameters: json!({}) }];
        req.effort = Some(Effort::Max);
        req.temperature = Some(0.2);
        req.extra.insert("fallbacks".into(), json!("default"));
        let b = p.body(&req);
        assert_eq!(b["thinking"], json!({"type": "adaptive", "display": "summarized"}));
        assert_eq!(b["output_config"]["effort"], "max");
        assert!(b.get("temperature").is_none(), "최신 모델은 sampling 값을 거부한다");
        assert_eq!(b["tools"][0]["eager_input_streaming"], true);
        assert_eq!(b["fallbacks"], "default", "모델별 extra 가 합쳐진다");
        assert_eq!(b["max_tokens"], 8192);

        req.effort = None;
        let b = p.body(&req);
        assert!(b.get("output_config").is_none(), "effort 미지정이면 모델 기본값");
    }

    #[test]
    fn refusal_without_content_is_a_failure_and_signature_only_thinking_is_kept() {
        let sink = |_e: StreamEvent| {};
        let mut acc = Accumulator::default();
        acc.apply(&json!({"type":"message_delta","delta":{"stop_reason":"refusal"}}), &sink).unwrap();
        assert_eq!(acc.finish("c/anthropic-messages".into()).unwrap_err().code, FailureCode::Refusal);

        let mut acc = Accumulator::default();
        for l in [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"SIG"}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":"hi"}}"#,
        ] {
            acc.apply(&serde_json::from_str(l).unwrap(), &sink).unwrap();
        }
        let r = acc.finish("c/anthropic-messages".into()).unwrap().reasoning.unwrap();
        assert_eq!(r.text, "");
        assert_eq!(r.opaque.unwrap()["signature"], "SIG");
    }
}
