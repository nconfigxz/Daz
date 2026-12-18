//! OpenAI-style provider: /chat/completions with SSE streaming and /models
//! for the model fetcher. Works with OpenAI itself and the huge ecosystem of
//! OpenAI-compatible gateways (OpenRouter, DeepSeek, local servers, ...).

use std::collections::{HashMap, VecDeque};

use futures::{Stream, StreamExt};
use serde_json::{json, Value};

use super::{http_client, truncate_body, ChatRequest, ChunkStream, ProviderError, StreamChunk};
use crate::sse::SseParser;
use daz_core::accounting::{ModelInfo, Usage};
use daz_core::config::ProviderConfig;
use daz_core::context::Msg;

#[derive(Debug, Clone)]
pub struct OpenAiProvider {
    pub http: reqwest::Client,
    pub base: String,
    pub key: String,
    pub extra_headers: Vec<(String, String)>,
}

impl OpenAiProvider {
    pub fn new(cfg: &ProviderConfig, key: &str) -> Self {
        OpenAiProvider {
            http: http_client(cfg),
            base: cfg.base_url.trim_end_matches('/').to_string(),
            key: key.to_string(),
            extra_headers: cfg.custom_headers.clone(),
        }
    }

    /// Convert neutral messages to the chat/completions wire format.
    pub(crate) fn to_wire(messages: &[Msg]) -> Vec<Value> {
        let mut out = Vec::with_capacity(messages.len());
        for m in messages {
            match m {
                Msg::System { text } => out.push(json!({"role": "system", "content": text})),
                Msg::User { text, images } => {
                    let mut content = vec![json!({"type": "text", "text": text})];
                    for img in images {
                        content.push(json!({"type": "image_url", "image_url": {"url": img}}));
                    }
                    out.push(json!({"role": "user", "content": content}));
                }
                Msg::Assistant {
                    text, tool_calls, ..
                } => {
                    let mut obj = json!({"role": "assistant"});
                    obj["content"] = if text.is_empty() {
                        Value::Null
                    } else {
                        Value::String(text.clone())
                    };
                    if !tool_calls.is_empty() {
                        obj["tool_calls"] = Value::Array(
                            tool_calls
                                .iter()
                                .map(|c| {
                                    json!({
                                        "id": c.id,
                                        "type": "function",
                                        "function": {"name": c.name, "arguments": c.args.to_string()},
                                    })
                                })
                                .collect(),
                        );
                    }
                    out.push(obj);
                }
                Msg::ToolResult {
                    call_id,
                    content,
                    ok,
                } => {
                    let content = if *ok {
                        content.clone()
                    } else {
                        format!("ERROR: {content}")
                    };
                    out.push(json!({"role": "tool", "tool_call_id": call_id, "content": content}));
                }
            }
        }
        out
    }

    pub(crate) fn build_body(req: &ChatRequest, reasoning_capable: bool) -> Value {
        let mut body = json!({
            "model": req.model,
            "messages": Self::to_wire(&req.messages),
            "stream": true,
            "stream_options": {"include_usage": true},
        });
        if !req.tools.is_empty() {
            body["tools"] = Value::Array(
                req.tools
                    .iter()
                    .map(|t| {
                        json!({
                            "type": "function",
                            "function": {"name": t.name, "description": t.description, "parameters": t.parameters},
                        })
                    })
                    .collect(),
            );
        }
        if let Some(mt) = req.max_tokens {
            body["max_tokens"] = json!(mt);
        }
        if reasoning_capable {
            if let Some(effort) = &req.effort {
                let level = match effort.as_str() {
                    "low" => "low",
                    "high" => "high",
                    _ => "medium",
                };
                body["reasoning_effort"] = json!(level);
            }
        }
        body
    }

    pub async fn stream(&self, req: &ChatRequest) -> Result<ChunkStream, ProviderError> {
        let body = Self::build_body(req, true);
        let url = format!("{}/chat/completions", self.base);
        let mut rb = self.http.post(&url).bearer_auth(&self.key).json(&body);
        for (k, v) in &self.extra_headers {
            rb = rb.header(k, v);
        }
        let res = rb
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
        Ok(Box::pin(sse_to_chunks(res.bytes_stream())))
    }

    /// Model fetcher: auto-populate as many fields as the endpoint exposes;
    /// anything missing keeps safe defaults and stays manually overridable.
    pub async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let url = format!("{}/models", self.base);
        let mut rb = self.http.get(&url).bearer_auth(&self.key);
        for (k, v) in &self.extra_headers {
            rb = rb.header(k, v);
        }
        let res = rb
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
                if let Some(w) = m.get("context_window").and_then(|x| x.as_u64()) {
                    info.context_window = w;
                } else if let Some(w) = m.get("context_length").and_then(|x| x.as_u64()) {
                    info.context_window = w;
                }
                if let Some(mo) = m.get("max_output_tokens").and_then(|x| x.as_u64()) {
                    info.max_output = mo;
                }
                if let Some(arch) = m.get("architecture") {
                    let modalities = arch
                        .get("input_modalities")
                        .and_then(|x| x.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| x.as_str())
                                .any(|s| s.eq_ignore_ascii_case("image"))
                        })
                        .unwrap_or(false);
                    info.supports_vision = modalities;
                }
                if let Some(price_in) = m
                    .get("pricing")
                    .and_then(|p| p.get("prompt"))
                    .and_then(|p| p.as_str())
                {
                    if let Ok(p) = price_in.parse::<f64>() {
                        info.input_price_per_mtok = Some(p * 1_000_000.0);
                    }
                }
                if let Some(price_out) = m
                    .get("pricing")
                    .and_then(|p| p.get("completion"))
                    .and_then(|p| p.as_str())
                {
                    if let Ok(p) = price_out.parse::<f64>() {
                        info.output_price_per_mtok = Some(p * 1_000_000.0);
                    }
                }
                models.push(info);
            }
        }
        Ok(models)
    }
}

/// Shared: pump a byte stream through the SSE parser into neutral chunks.
pub(crate) fn sse_to_chunks<B>(
    bytes: B,
) -> impl Stream<Item = Result<StreamChunk, ProviderError>> + Send
where
    B: Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + Unpin + 'static,
{
    struct State<B> {
        bytes: B,
        parser: SseParser,
        acc: ToolAcc,
        pending: VecDeque<Result<StreamChunk, ProviderError>>,
        done: bool,
    }
    futures::stream::unfold(
        State {
            bytes,
            parser: SseParser::new(),
            acc: HashMap::new(),
            pending: VecDeque::new(),
            done: false,
        },
        move |mut st: State<B>| async move {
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
                            if ev.data.trim() == "[DONE]" {
                                st.done = true;
                                break;
                            }
                            match parse_stream_event(&ev.data, &mut st.acc) {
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
                            if ev.data.trim() == "[DONE]" {
                                break;
                            }
                            match parse_stream_event(&ev.data, &mut st.acc) {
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

pub(crate) type ToolAcc = HashMap<usize, (String, String, String)>;

/// Parse one SSE data payload into zero or more neutral chunks.
pub(crate) fn parse_stream_event(
    data: &str,
    acc: &mut ToolAcc,
) -> Result<Vec<StreamChunk>, ProviderError> {
    if data.trim().is_empty() {
        return Ok(vec![]);
    }
    let v: Value = serde_json::from_str(data).map_err(|e| ProviderError::Parse(e.to_string()))?;
    let mut out = Vec::new();

    if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
        let cached = u
            .get("prompt_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(|c| c.as_u64())
            .unwrap_or(0);
        out.push(StreamChunk::Usage(Usage {
            input_tokens: u.get("prompt_tokens").and_then(|t| t.as_u64()).unwrap_or(0),
            output_tokens: u
                .get("completion_tokens")
                .and_then(|t| t.as_u64())
                .unwrap_or(0),
            cached_tokens: cached,
        }));
    }

    if let Some(choice) = v
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|c| c.first())
    {
        if let Some(delta) = choice.get("delta") {
            let reasoning = delta
                .get("reasoning_content")
                .or_else(|| delta.get("reasoning"))
                .and_then(|r| r.as_str());
            if let Some(r) = reasoning {
                if !r.is_empty() {
                    out.push(StreamChunk::Reasoning(r.to_string()));
                }
            }
            if let Some(t) = delta.get("content").and_then(|c| c.as_str()) {
                if !t.is_empty() {
                    out.push(StreamChunk::Text(t.to_string()));
                }
            }
            if let Some(calls) = delta.get("tool_calls").and_then(|c| c.as_array()) {
                for call in calls {
                    let idx = call.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                    let id = call.get("id").and_then(|i| i.as_str());
                    let name = call
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(|n| n.as_str());
                    if (id.is_some() || name.is_some()) && !acc.contains_key(&idx) {
                        let id = id.unwrap_or("").to_string();
                        let name = name.unwrap_or("").to_string();
                        acc.insert(idx, (id.clone(), name.clone(), String::new()));
                        out.push(StreamChunk::ToolCallStart {
                            index: idx,
                            id,
                            name,
                        });
                    }
                    if let Some(args) = call
                        .get("function")
                        .and_then(|f| f.get("arguments"))
                        .and_then(|a| a.as_str())
                    {
                        if !args.is_empty() {
                            if let Some(entry) = acc.get_mut(&idx) {
                                entry.2.push_str(args);
                            }
                            out.push(StreamChunk::ToolCallArgsDelta {
                                index: idx,
                                delta: args.to_string(),
                            });
                        }
                    }
                }
            }
        }
        if let Some(fr) = choice.get("finish_reason").and_then(|f| f.as_str()) {
            if !fr.is_empty() {
                for idx in acc.keys().copied().collect::<Vec<_>>() {
                    out.push(StreamChunk::ToolCallEnd { index: idx });
                }
                acc.clear();
                out.push(StreamChunk::Done {
                    finish_reason: Some(fr.to_string()),
                });
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_wire_maps_all_message_kinds() {
        let msgs = vec![
            Msg::System { text: "sys".into() },
            Msg::User {
                text: "hi".into(),
                images: vec!["data:image/png;base64,AAA".into()],
            },
            Msg::Assistant {
                text: "doing it".into(),
                reasoning: String::new(),
                tool_calls: vec![daz_core::context::ToolCallOut {
                    id: "c1".into(),
                    name: "write_file".into(),
                    args: json!({"path": "a"}),
                }],
            },
            Msg::ToolResult {
                call_id: "c1".into(),
                content: "ok".into(),
                ok: true,
            },
            Msg::ToolResult {
                call_id: "c2".into(),
                content: "bad".into(),
                ok: false,
            },
        ];
        let wire = OpenAiProvider::to_wire(&msgs);
        assert_eq!(wire[0]["role"], "system");
        assert_eq!(wire[1]["content"][1]["type"], "image_url");
        assert_eq!(wire[2]["tool_calls"][0]["function"]["name"], "write_file");
        assert_eq!(
            wire[2]["tool_calls"][0]["function"]["arguments"],
            r#"{"path":"a"}"#
        );
        assert_eq!(wire[3]["role"], "tool");
        assert_eq!(wire[4]["content"], "ERROR: bad");
    }

    #[test]
    fn build_body_includes_tools_and_effort() {
        let req = ChatRequest {
            model: "m".into(),
            messages: vec![Msg::User {
                text: "go".into(),
                images: vec![],
            }],
            tools: vec![super::super::ToolDef {
                name: "t".into(),
                description: "d".into(),
                parameters: json!({"type": "object"}),
            }],
            max_tokens: Some(1234),
            effort: Some("high".into()),
            reasoning: true,
        };
        let body = OpenAiProvider::build_body(&req, true);
        assert_eq!(body["tools"][0]["function"]["name"], "t");
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(body["max_tokens"], 1234);
        assert_eq!(body["stream"], true);
    }

    #[test]
    fn parse_accumulates_tool_call_across_deltas() {
        let mut acc = ToolAcc::new();
        let c1 = parse_stream_event(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"write_file"}}]}}]}"#,
            &mut acc,
        )
        .unwrap();
        assert!(matches!(&c1[0], StreamChunk::ToolCallStart { name, .. } if name == "write_file"));
        let c2 = parse_stream_event(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":"}}]}}]}"#,
            &mut acc,
        )
        .unwrap();
        assert!(
            matches!(&c2[0], StreamChunk::ToolCallArgsDelta { delta, .. } if delta == "{\"path\":")
        );
        let c3 = parse_stream_event(
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            &mut acc,
        )
        .unwrap();
        assert!(c3
            .iter()
            .any(|c| matches!(c, StreamChunk::ToolCallEnd { index: 0 })));        assert!(c3.iter().any(
            |c| matches!(c, StreamChunk::Done { finish_reason: Some(f) } if f == "tool_calls")
        ));
        assert!(acc.is_empty());
    }

    #[test]
    fn parse_reasoning_content_and_usage() {
        let mut acc = ToolAcc::new();
        let c = parse_stream_event(
            r#"{"choices":[{"delta":{"reasoning_content":"thinking..."}}]}"#,
            &mut acc,
        )
        .unwrap();
        assert!(matches!(&c[0], StreamChunk::Reasoning(t) if t == "thinking..."));
        let c = parse_stream_event(
            r#"{"usage":{"prompt_tokens":100,"completion_tokens":10,"prompt_tokens_details":{"cached_tokens":40}}}"#,
            &mut acc,
        )
        .unwrap();
        assert!(
            matches!(&c[0], StreamChunk::Usage(u) if u.input_tokens == 100 && u.cached_tokens == 40)
        );
    }

    #[test]
    fn parse_bad_json_is_parse_error() {
        let mut acc = ToolAcc::new();
        assert!(parse_stream_event("not json", &mut acc).is_err());
    }
}
