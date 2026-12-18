//! Scripted mock provider: the backbone of agent-loop integration tests.
//! Reproduces the failure modes real providers exhibit — malformed tool
//! calls, truncation, rate limits — deterministically, offline.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use futures::StreamExt;

use super::{ChatRequest, ProviderError, StreamChunk};
use daz_core::accounting::ModelInfo;

pub enum MockTurn {
    Text(String),
    ReasonThenTool {
        reasoning: String,
        text: String,
        call_id: String,
        name: String,
        args: serde_json::Value,
    },
    /// Full control over the emitted chunks (for custom scenarios).
    Raw(Vec<Result<StreamChunk, ProviderError>>),
    /// Error the stream yields immediately.
    Err(ProviderError),
    /// Tool call with invalid JSON arguments (repair must kick in).
    MalformedTool {
        call_id: String,
        name: String,
        raw_args: String,
    },
    /// Text cut off by the output limit.
    Truncated(String),
}

#[derive(Default)]
pub struct MockProvider {
    turns: Mutex<VecDeque<MockTurn>>,
    completions: Mutex<VecDeque<String>>,
    delay: Mutex<Option<Duration>>,
}

impl MockProvider {
    pub fn new(turns: Vec<MockTurn>) -> Self {
        MockProvider {
            turns: Mutex::new(turns.into()),
            completions: Mutex::new(VecDeque::new()),
            delay: Mutex::new(None),
        }
    }

    /// Pace every streamed chunk (used to test cancellation mid-stream).
    pub fn with_delay(self, delay: Duration) -> Self {
        *self.delay.lock().unwrap() = Some(delay);
        self
    }

    pub fn with_completions(turns: Vec<MockTurn>, completions: Vec<String>) -> Self {
        MockProvider {
            turns: Mutex::new(turns.into()),
            completions: Mutex::new(completions.into()),
            delay: Mutex::new(None),
        }
    }

    pub fn stream(
        &self,
        _req: &ChatRequest,
    ) -> std::pin::Pin<
        Box<dyn futures::Stream<Item = Result<StreamChunk, ProviderError>> + Send>,
    > {
        let turn = self.turns.lock().unwrap().pop_front();
        let usage = || {
            Ok(StreamChunk::Usage(daz_core::accounting::Usage {
                input_tokens: 150,
                output_tokens: 30,
                cached_tokens: 0,
            }))
        };
        let chunks: Vec<Result<StreamChunk, ProviderError>> = match turn {
            Some(MockTurn::Text(t)) => vec![
                Ok(StreamChunk::Text(t)),
                Ok(StreamChunk::Usage(daz_core::accounting::Usage {
                    input_tokens: 100,
                    output_tokens: 20,
                    cached_tokens: 0,
                })),
                Ok(StreamChunk::Done {
                    finish_reason: Some("end_turn".into()),
                }),
            ],
            Some(MockTurn::ReasonThenTool {
                reasoning,
                text,
                call_id,
                name,
                args,
            }) => vec![
                Ok(StreamChunk::Reasoning(reasoning)),
                Ok(StreamChunk::Text(text)),
                Ok(StreamChunk::ToolCallStart {
                    index: 0,
                    id: call_id,
                    name,
                }),
                Ok(StreamChunk::ToolCallArgsDelta {
                    index: 0,
                    delta: args.to_string(),
                }),
                Ok(StreamChunk::ToolCallEnd { index: 0 }),
                usage(),
                Ok(StreamChunk::Done {
                    finish_reason: Some("tool_calls".into()),
                }),
            ],
            Some(MockTurn::Raw(chunks)) => chunks,
            Some(MockTurn::Err(e)) => vec![Err(e)],
            Some(MockTurn::MalformedTool {
                call_id,
                name,
                raw_args,
            }) => vec![
                Ok(StreamChunk::ToolCallStart {
                    index: 0,
                    id: call_id,
                    name,
                }),
                Ok(StreamChunk::ToolCallArgsDelta {
                    index: 0,
                    delta: raw_args,
                }),
                Ok(StreamChunk::ToolCallEnd { index: 0 }),
                usage(),
                Ok(StreamChunk::Done {
                    finish_reason: Some("tool_calls".into()),
                }),
            ],
            Some(MockTurn::Truncated(t)) => vec![
                Ok(StreamChunk::Text(t)),
                usage(),
                Ok(StreamChunk::Done {
                    finish_reason: Some("length".into()),
                }),
            ],
            None => vec![Ok(StreamChunk::Done {
                finish_reason: Some("end_turn".into()),
            })],
        };
        let base = futures::stream::iter(chunks);
        if let Some(d) = *self.delay.lock().unwrap() {
            Box::pin(base.then(move |item| async move {
                tokio::time::sleep(d).await;
                item
            }))
        } else {
            Box::pin(base)
        }
    }

    /// Consumed by compaction calls in order.
    pub fn complete(&self, _req: &ChatRequest) -> String {
        self.completions
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "{\"goal\":\"none\"}".to_string())
    }

    pub fn list_models(&self) -> Vec<ModelInfo> {
        vec![ModelInfo::with_defaults("mock-model")]
    }
}

/// Convenience: a ReasonThenTool turn with a single string arg.
pub fn tool_turn(call_id: &str, name: &str, args: serde_json::Value) -> MockTurn {
    MockTurn::ReasonThenTool {
        reasoning: "Plan: do the step.".into(),
        text: String::new(),
        call_id: call_id.to_string(),
        name: name.to_string(),
        args,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn scripted_turns_yield_in_order() {
        let p = MockProvider::new(vec![
            MockTurn::Text("a".into()),
            tool_turn("c1", "noop", json!({"x": 1})),
            MockTurn::Text("b".into()),
        ]);
        let req = ChatRequest {
            model: "m".into(),
            messages: vec![],
            tools: vec![],
            max_tokens: None,
            effort: None,
            reasoning: false,
        };
        let gather = |p: &MockProvider, req: &ChatRequest| {
            let mut s = p.stream(req);
            async move {
                let mut text = String::new();
                while let Some(item) = futures::StreamExt::next(&mut s).await {
                    if let Ok(StreamChunk::Text(t)) = item {
                        text.push_str(&t);
                    }
                }
                text
            }
        };
        assert_eq!(gather(&p, &req).await, "a");
        assert_eq!(gather(&p, &req).await, "");
        assert_eq!(gather(&p, &req).await, "b");
    }
}
