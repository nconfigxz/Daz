use serde::{Deserialize, Serialize};

/// Wall-clock milliseconds since the UNIX epoch.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Every observable thing that happens in a session, in order.
///
/// The chat UI renders *only* from these events: reasoning text, tool calls
/// with dynamic titles, results and messages appear exactly as they really
/// happened, never synthesized or reordered. Compaction, checkpoints,
/// orientation changes and run completion are events too, so crash restore,
/// replay, rewind and export all work off the same log.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EventKind {
    SessionStarted {
        title: String,
    },
    UserMessage {
        text: String,
        attachments: Vec<String>,
    },
    AgentStarted {
        model: String,
    },
    ReasoningDelta {
        text: String,
    },
    MessageDelta {
        text: String,
    },
    AssistantMessage {
        text: String,
    },
    ToolCallStarted {
        call_id: String,
        name: String,
        title: String,
        args: serde_json::Value,
    },
    ToolCallFinished {
        call_id: String,
        ok: bool,
        output: String,
        truncated: bool,
        duration_ms: u64,
    },
    Compaction {
        summary: String,
        tokens_before: u64,
        tokens_after: u64,
    },
    Checkpoint {
        snapshot_id: String,
        label: String,
    },
    Orientation {
        landscape: bool,
    },
    Error {
        message: String,
    },
    ModelsFetched {
        request_id: String,
        ok: bool,
        result: serde_json::Value,
    },
    ConsoleLog {
        level: String,
        text: String,
    },
    RunFinished {
        stop_reason: String,
    },
}

impl EventKind {
    pub fn tag(&self) -> &'static str {
        match self {
            EventKind::SessionStarted { .. } => "session_started",
            EventKind::UserMessage { .. } => "user_message",
            EventKind::AgentStarted { .. } => "agent_started",
            EventKind::ReasoningDelta { .. } => "reasoning_delta",
            EventKind::MessageDelta { .. } => "message_delta",
            EventKind::AssistantMessage { .. } => "assistant_message",
            EventKind::ToolCallStarted { .. } => "tool_call_started",
            EventKind::ToolCallFinished { .. } => "tool_call_finished",
            EventKind::Compaction { .. } => "compaction",
            EventKind::Checkpoint { .. } => "checkpoint",
            EventKind::Orientation { .. } => "orientation",
            EventKind::Error { .. } => "error",
            EventKind::ModelsFetched { .. } => "models_fetched",
            EventKind::ConsoleLog { .. } => "console_log",
            EventKind::RunFinished { .. } => "run_finished",
        }
    }
}

/// One entry of the append-only session log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub ts_ms: i64,
    pub kind: EventKind,
}

impl Event {
    pub fn new(seq: u64, kind: EventKind) -> Self {
        Event {
            seq,
            ts_ms: now_ms(),
            kind,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_through_json() {
        let k = EventKind::ToolCallStarted {
            call_id: "c1".into(),
            name: "write_file".into(),
            title: "Writing index.html".into(),
            args: serde_json::json!({"path": "index.html"}),
        };
        let json = serde_json::to_string(&k).unwrap();
        let back: EventKind = serde_json::from_str(&json).unwrap();
        assert_eq!(k, back);
        assert_eq!(k.tag(), "tool_call_started");
    }

    #[test]
    fn every_variant_has_unique_tag() {
        let kinds = vec![
            EventKind::SessionStarted { title: "".into() },
            EventKind::UserMessage {
                text: "".into(),
                attachments: vec![],
            },
            EventKind::AgentStarted { model: "".into() },
            EventKind::ReasoningDelta { text: "".into() },
            EventKind::MessageDelta { text: "".into() },
            EventKind::AssistantMessage { text: "".into() },
            EventKind::ToolCallStarted {
                call_id: "".into(),
                name: "".into(),
                title: "".into(),
                args: serde_json::json!({}),
            },
            EventKind::ToolCallFinished {
                call_id: "".into(),
                ok: true,
                output: "".into(),
                truncated: false,
                duration_ms: 0,
            },
            EventKind::Compaction {
                summary: "".into(),
                tokens_before: 0,
                tokens_after: 0,
            },
            EventKind::Checkpoint {
                snapshot_id: "".into(),
                label: "".into(),
            },
            EventKind::Orientation { landscape: true },
            EventKind::Error { message: "".into() },
            EventKind::ModelsFetched {
                request_id: "".into(),
                ok: true,
                result: serde_json::json!({}),
            },
            EventKind::ConsoleLog {
                level: "".into(),
                text: "".into(),
            },
            EventKind::RunFinished {
                stop_reason: "".into(),
            },
        ];
        let mut tags: Vec<&str> = kinds.iter().map(|k| k.tag()).collect();
        let n = tags.len();
        tags.sort();
        tags.dedup();
        assert_eq!(tags.len(), n);
    }
}
