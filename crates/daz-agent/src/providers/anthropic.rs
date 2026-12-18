//! Anthropic-style provider: /v1/messages streaming with tool_use blocks,
//! extended-thinking support and /v1/models for the model fetcher.

use futures::{Stream, StreamExt};
use serde_json::{json, Value};

use super::{http_client, truncate_body, ChatRequest, ChunkStream, ProviderError, StreamChunk};
use crate::sse::SseParser;
use daz_core::accounting::{ModelInfo, Usage};
use daz_core::config::ProviderConfig;
use daz_core::context::Msg;

#[derive(Debug, Clone)]
pub struct AnthropicProvider {
    pub http: reqwest::Client,
    pub base: String,
    pub key: String,
    pub extra_headers: Vec<(String, String)>,
}

fn endpoint(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{base}/{path}")
    } else {
        format!("{base}/v1/{path}")
    }
}

impl AnthropicProvider {
    pub fn new(cfg: &ProviderConfig, key: &str) -> Self {
        AnthropicProvider {
            http: http_client(cfg),
            base: cfg.base_url.trim_end_matches('/').to_string(),
            key: key.to_string(),
            extra_headers: cfg.custom_headers.clone(),
        }
    }

    fn auth(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let rb = rb
            .header("x-api-key", &self.key)
            .header("anthropic-version", "2023-06-01");
        let mut rb = rb;
        for (k, v) in &self.extra_headers {
            rb = rb.header(k, v);
        }
        rb
    }

    /// Neutral messages -> (system prompt, merged messages array).
    /// Consecutive same-role messages are merged; tool results become
    /// tool_result blocks inside user messages, as Anthropic requires.
    pub(crate) fn to_wire(messages: &[Msg]) -> (String, Vec<Value>) {
        let mut system = String::new();
        let mut out: Vec<Value> = Vec::new();
        for m in messages {
            match m {
                Msg::System { text } => {
                    if !system.is_empty() {
                        system.push_str("\n\n");
                    }
                    system.push_str(text);
                }
                Msg::User { text, images } => {
                    let mut blocks = vec![json!({"type": "text", "text": text})];
                    for img in images {
                        let (media, data) = split_data_uri(img);
                        if let Some(media) = media {
                            blocks.push(json!({
                                "type": "image",
                                "source": {"type": "base64", "media_type": media, "data": data},
                            }));
                        }
                    }
                    push_merged(&mut out, json!({"role": "user", "content": blocks}));
                }
                Msg::ToolResult {
                    call_id,
                    content,
                    ok,
                } => {
                    let mut block = json!({
                        "type": "tool_result",
                        "tool_use_id": call_id,
                        "content": content,
                    });
                    if !ok {
                        block["is_error"] = json!(true);
                    }
                    push_merged(&mut out, json!({"role": "user", "content": [block]}));
                }
                Msg::Assistant {
                    text, tool_calls, ..
                } => {
                    let mut blocks = Vec::new();
                    if !text.is_empty() {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                    for c in tool_calls {
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": c.id,
                            "name": c.name,
                            "input": c.args,
                        }));
                    }
                    if blocks.is_empty() {
                        blocks.push(json!({"type": "text", "text": "(no content)"}));
                    }
                    push_merged(&mut out, json!({"role": "assistant", "content": blocks}));
                }
            }
        }
        (system, out)
    }

    fn thinking_budget(effort: &str) -> u32 {
        match effort {
            "low" => 2_048,
            "high" => 16_384,
            _ => 8_192,
        }
    }

    pub(crate) fn build_body(req: &ChatRequest) -> Value {
        let (system, messages) = Self::to_wire(&req.messages);
        let mut max_tokens = req.max_tokens.unwrap_or(8_192).max(1_024);
        let mut body = json!({
            "model": req.model,
            "max_tokens": max_tokens,
            "messages": messages,
            "stream": true,
        });
        if !system.is_empty() {
            body["system"] = json!(system);
        }
        if !req.tools.is_empty() {
            body["tools"] = Value::Array(
                req.tools
                    .iter()
                    .map(|t| {
                        json!({
                            "name": t.name,
                            "description": t.description,
                            "input_schema": t.parameters,
                        })
                    })
                    .collect(),
            );
        }
        if req.reasoning {
            if let Some(effort) = &req.effort {
                let budget = Self::thinking_budget(effort);
                body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
                // Anthropic requires max_tokens > budget_tokens.
                max_tokens = max_tokens.max(budget.saturating_add(1_024));
                body["max_tokens"] = json!(max_tokens);
            }
        }
        body
    }

    pub async fn stream(&self, req: &ChatRequest) -> Result<ChunkStream, ProviderError> {
        let body = Self::build_body(req);
        let url = endpoint(&self.base, "messages");
        let res = self
            .auth(self.http.post(&url).json(&body))
            .send()
            .await
            .map_err(|e| ProviderError::Network(e.to_string()))?;
        let status = res.status().as_u16();
        if !(200..300).contains(&status) {
            let text = res.text().await.unwrap_or_default();
            return Err(ProviderError::Http {
                status,
                body: truncate_body(&text),
            });
        }
        Ok(Box::pin(anthropic_sse_to_chunks(res.bytes_stream())))
    }

    pub async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let url = endpoint(&self.base, "models");
        let res = self
            .auth(self.http.get(&url))
            .send()
            .await
            .map_err(|e| ProviderError::Network(e.to_string()))?;
        let status = res.status().as_u16();
        if !(200..300).contains(&status) {
            let text = res.text().await.unwrap_or_default();
            return Err(ProviderError::Http {
                status,
                body: truncate_body(&text),
            });
        }
        let v: Value = res
            .json()
            .await
            .map_err(|e| ProviderError::Parse(e.to_string()))?;
        let mut models = Vec::new();
        if let Some(data) = v.get("data").and_then(|d| d.as_array()) {
            for m in data {
                let id = match m.get("id").and_then(|i| i.as_str()) {
                    Some(i) => i.to_string(),
                    None => continue,
                };
                let mut info = ModelInfo::with_defaults(&id);
                info.context_window = 200_000;
                info.supports_tools = true;
                info.supports_vision = true;
                info.supports_reasoning = true;
                if let Some(name) = m.get("display_name").and_then(|n| n.as_str()) {
                    info.name = name.to_string();
                }
                models.push(info);
            }
        }
        Ok(models)
    }
}

fn push_merged(out: &mut Vec<Value>, msg: Value) {
    if let Some(last) = out.last_mut() {
        if last["role"] == msg["role"] {
            let mut blocks = last["content"].as_array().cloned().unwrap_or_default();
            if let Some(add) = msg["content"].as_array() {
                blocks.extend(add.iter().cloned());
            }
            last["content"] = Value::Array(blocks);
            return;
        }
    }
    out.push(msg);
}

fn split_data_uri(uri: &str) -> (Option<String>, String) {
    if let Some(rest) = uri.strip_prefix("data:") {
        if let Some((meta, data)) = rest.split_once(',') {
            let media = meta
                .strip_suffix(";base64")
                .map(|m| m.to_string())
                .or_else(|| {
                    if meta.starts_with("image/") {
                        Some(meta.to_string())
                    } else {
                        None
                    }
                });
            if media.is_some() {
                return (media, data.to_string());
            }
        }
    }
    (None, String::new())
}

struct AnthState<B> {
    /// index -> (id, name, args_so_far)
    acc: std::collections::HashMap<usize, (String, String, String)>,
    stop_reason: Option<String>,
    pending: std::collections::VecDeque<Result<StreamChunk, ProviderError>>,
    done: bool,
    bytes: B,
    parser: SseParser,
}

fn anthropic_sse_to_chunks<B>(
    bytes: B,
) -> impl Stream<Item = Result<StreamChunk, ProviderError>> + Send
where
    B: Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + Unpin + 'static,
{
    futures::stream::unfold(
        AnthState {
            bytes,
            parser: SseParser::new(),
            acc: std::collections::HashMap::new(),
            stop_reason: None,
            pending: std::collections::VecDeque::new(),
            done: false,
        },
        move |mut st: AnthState<B>| async move {
            loop {
                if let Some(item) = st.pending.pop_front() {
                    return Some((item, st));
                }
                if st.done {
                    return None;
                }
                match st.bytes.next().await {
                    Some(Ok(b)) => {
                        let chunk = String::from_utf8_lossy(&b).to_string();
                        for ev in st.parser.feed(&chunk) {
                            match parse_stream_event(&ev.data, &mut st) {
                                Ok(chunks) => st.pending.extend(chunks.into_iter().map(Ok)),
                                Err(e) => st.pending.push_back(Err(e)),
                            }
                        }
                    }
                    Some(Err(e)) => {
                        st.pending
                            .push_back(Err(ProviderError::Network(e.to_string())));
                    }
                    None => {
                        for ev in st.parser.finish() {
                            match parse_stream_event(&ev.data, &mut st) {
                                Ok(chunks) => st.pending.extend(chunks.into_iter().map(Ok)),
                                Err(e) => st.pending.push_back(Err(e)),
                            }
                        }
                        st.done = true;
                    }
                }
            }
        },
    )
}

fn parse_stream_event<B>(
    data: &str,
    st: &mut AnthState<B>,
) -> Result<Vec<StreamChunk>, ProviderError> {
    if data.trim().is_empty() {
        return Ok(vec![]);
    }
    let v: Value = serde_json::from_str(data).map_err(|e| ProviderError::Parse(e.to_string()))?;
    let mut out = Vec::new();
    match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
        "message_start" => {
            if let Some(u) = v.pointer("/message/usage") {
                let cached = u
                    .get("cache_read_input_tokens")
                    .and_then(|c| c.as_u64())
                    .unwrap_or(0);
                out.push(StreamChunk::Usage(Usage {
                    input_tokens: u.get("input_tokens").and_then(|t| t.as_u64()).unwrap_or(0),
                    output_tokens: 0,
                    cached_tokens: cached,
                }));
            }
        }
        "content_block_start" => {
            let index = v.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
            if let Some(block) = v.get("content_block") {
                if block.get("type").and_then(|t| t.as_str()) == Some("tool_use") {
                    let id = block
                        .get("id")
                        .and_then(|i| i.as_str())
                        .unwrap_or("")
                        .to_string();
                    let name = block
                        .get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or("")
                        .to_string();
                    st.acc
                        .insert(index, (id.clone(), name.clone(), String::new()));
                    out.push(StreamChunk::ToolCallStart { index, id, name });
                }
            }
        }
        "content_block_delta" => {
            let index = v.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
            if let Some(delta) = v.get("delta") {
                match delta.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                    "text_delta" => {
                        if let Some(t) = delta.get("text").and_then(|t| t.as_str()) {
                            if !t.is_empty() {
                                out.push(StreamChunk::Text(t.to_string()));
                            }
                        }
                    }
                    "thinking_delta" => {
                        if let Some(t) = delta.get("thinking").and_then(|t| t.as_str()) {
                            if !t.is_empty() {
                                out.push(StreamChunk::Reasoning(t.to_string()));
                            }
                        }
                    }
                    "input_json_delta" => {
                        if let Some(d) = delta.get("partial_json").and_then(|t| t.as_str()) {
                            if !d.is_empty() {
                                if let Some(entry) = st.acc.get_mut(&index) {
                                    entry.2.push_str(d);
                                }
                                out.push(StreamChunk::ToolCallArgsDelta {
                                    index,
                                    delta: d.to_string(),
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        "content_block_stop" => {
            let index = v.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
            if st.acc.contains_key(&index) {
                st.acc.remove(&index);
                out.push(StreamChunk::ToolCallEnd { index });
            }
        }
        "message_delta" => {
            if let Some(u) = v.get("usage") {
                out.push(StreamChunk::Usage(Usage {
                    input_tokens: 0,
                    output_tokens: u.get("output_tokens").and_then(|t| t.as_u64()).unwrap_or(0),
                    cached_tokens: 0,
                }));
            }
            if let Some(s) = v.pointer("/delta/stop_reason").and_then(|s| s.as_str()) {
                st.stop_reason = Some(s.to_string());
            }
        }
        "message_stop" => {
            out.push(StreamChunk::Done {
                finish_reason: st.stop_reason.clone(),
            });
            st.done = true;
        }
        "error" => {
            let kind = v
                .pointer("/error/type")
                .and_then(|t| t.as_str())
                .unwrap_or("");
            let msg = v
                .pointer("/error/message")
                .and_then(|t| t.as_str())
                .unwrap_or("unknown");
            if kind == "overloaded_error" {
                return Err(ProviderError::Network(format!("overloaded: {msg}")));
            }
        }
        _ => {}
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_normalizes_v1() {
        assert_eq!(
            endpoint("https://api.anthropic.com", "messages"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            endpoint("https://api.anthropic.com/v1", "messages"),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn to_wire_merges_and_places_tool_results() {
        let msgs = vec![
            Msg::System { text: "sys".into() },
            Msg::User {
                text: "go".into(),
                images: vec![],
            },
            Msg::Assistant {
                text: "writing".into(),
                reasoning: String::new(),
                tool_calls: vec![daz_core::context::ToolCallOut {
                    id: "t1".into(),
                    name: "write_file".into(),
                    args: json!({"path": "a"}),
                }],
            },
            Msg::ToolResult {
                call_id: "t1".into(),
                content: "ok".into(),
                ok: false,
            },
        ];
        let (system, wire) = AnthropicProvider::to_wire(&msgs);
        assert_eq!(system, "sys");
        assert_eq!(wire.len(), 3);
        assert_eq!(wire[1]["content"][0]["type"], "text");
        assert_eq!(wire[1]["content"][1]["type"], "tool_use");
        assert_eq!(wire[2]["role"], "user");
        assert_eq!(wire[2]["content"][0]["type"], "tool_result");
        assert_eq!(wire[2]["content"][0]["is_error"], true);
    }

    #[test]
    fn build_body_enforces_max_tokens_over_budget() {
        let req = ChatRequest {
            model: "claude".into(),
            messages: vec![Msg::User {
                text: "hi".into(),
                images: vec![],
            }],
            tools: vec![],
            max_tokens: Some(1_024),
            effort: Some("high".into()),
            reasoning: true,
        };
        let body = AnthropicProvider::build_body(&req);
        assert_eq!(body["thinking"]["budget_tokens"], 16_384);
        assert!(body["max_tokens"].as_u64().unwrap() > 16_384);
        assert_eq!(body["stream"], true);
    }

    #[test]
    fn parse_stream_event_full_lifecycle() {
        let mut st = AnthState::<()> {
            acc: std::collections::HashMap::new(),
            stop_reason: None,
            pending: std::collections::VecDeque::new(),
            done: false,
            bytes: (),
            parser: SseParser::new(),
        };
        let e = |s: &str| serde_json::json!({"type": s}).to_string();

        let _ = parse_stream_event(&e("message_start").replace("{\"type\":\"message_start\"}", r#"{"type":"message_start","message":{"usage":{"input_tokens":120,"cache_read_input_tokens":50}}}"#), &mut st).unwrap();
        let _ = parse_stream_event(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tu1","name":"read_file"}}"#,
            &mut st,
        )
        .unwrap();
        let chunks = parse_stream_event(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"x\"}"}}"#,
            &mut st,
        )
        .unwrap();
        assert!(
            matches!(&chunks[0], StreamChunk::ToolCallArgsDelta { delta, .. } if delta == "{\"path\":\"x\"}")
        );
        let chunks =
            parse_stream_event(r#"{"type":"content_block_stop","index":0}"#, &mut st).unwrap();
        assert!(matches!(&chunks[0], StreamChunk::ToolCallEnd { index: 0 }));
        let _ = parse_stream_event(
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":42}}"#,
            &mut st,
        )
        .unwrap();
        let chunks = parse_stream_event(r#"{"type":"message_stop"}"#, &mut st).unwrap();
        assert!(
            matches!(&chunks[0], StreamChunk::Done { finish_reason: Some(f) } if f == "end_turn")
        );
        assert!(st.done);
    }

    #[test]
    fn data_uri_split() {
        assert_eq!(
            split_data_uri("data:image/png;base64,AAAA"),
            (Some("image/png".into()), "AAAA".into())
        );
        assert_eq!(split_data_uri("https://x/y.png"), (None, String::new()));
    }
}
