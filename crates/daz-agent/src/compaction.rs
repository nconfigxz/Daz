//! Compaction: ring-triggered, main-model, high-fidelity, minimal tokens.
//!
//! Fires only when the context ring crosses the user-configured threshold of
//! the selected model's real window. The summary is structured JSON so the
//! loop can validate that critical facts survived; recent turns ride along
//! verbatim. The full event log is never touched — compaction only changes
//! what goes back into the model.

use daz_core::accounting::ModelInfo;
use daz_core::context::{approx_tokens, Msg};
use daz_core::error::{CoreError, CoreResult};
use daz_core::events::{Event, EventKind};

use crate::providers::{AnyProvider, ChatRequest};

pub struct CompactionOutcome {
    pub summary: String,
    pub tokens_before: u64,
    pub tokens_after: u64,
}

const RECENT_EVENT_WINDOW: usize = 24;

/// Render the transcript + instructions for the summarizer call.
pub fn compaction_prompt(events: &[Event]) -> String {
    let mut transcript = String::new();
    let recent = events.len().saturating_sub(RECENT_EVENT_WINDOW);
    for ev in &events[recent..] {
        match &ev.kind {
            EventKind::UserMessage { text, .. } => {
                transcript.push_str(&format!("\n[USER] {text}\n"));
            }
            EventKind::AssistantMessage { text } if !text.trim().is_empty() => {
                transcript.push_str(&format!("\n[ASSISTANT] {text}\n"));
            }
            EventKind::ToolCallStarted {
                name, args, title, ..
            } => {
                transcript.push_str(&format!(
                    "[TOOL {name}] {title} args={}\n",
                    serde_json::to_string(args).unwrap_or_default()
                ));
            }
            EventKind::ToolCallFinished { ok, output, .. } => {
                let out: String = output.chars().take(400).collect();
                transcript.push_str(&format!("  -> ok={ok} {}\n", out.replace('\n', " | ")));
            }
            EventKind::Compaction { summary, .. } => {
                transcript.push_str(&format!("\n[EARLIER SUMMARY]\n{summary}\n"));
            }
            EventKind::Error { message } => {
                transcript.push_str(&format!("[ERROR] {message}\n"));
            }
            _ => {}
        }
    }

    format!(
        "Summarize this game-building session so the work can continue seamlessly after compaction.\n\
         Output ONLY a JSON object with exactly these keys:\n\
         {{\n\
           \"goal\": \"what the user asked for, in one sentence\",\n\
           \"decisions\": [\"key technical/design decisions\"],\n\
           \"files\": [{{\"path\": \"...\", \"state\": \"what exists in it now\"}}],\n\
           \"open_tasks\": [\"what remains to be done\"],\n\
           \"errors_and_fixes\": [\"errors hit and how they were fixed\"],\n\
           \"preferences\": [\"user preferences observed\"],\n\
           \"snippets\": [\"critical code fragments or API signatures worth keeping\"]\n\
         }}\n\
         Rules: keep file paths exact; keep every fact needed to avoid redoing work; omit empty arrays; be terse.\n\n\
         TRANSCRIPT (recent turns verbatim, older context elided):\n{transcript}"
    )
}

/// Validate that a summary is a JSON object carrying the critical keys.
pub fn validate_summary(raw: &str) -> Option<serde_json::Value> {
    let v: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
    let obj = v.as_object()?;
    if !obj.contains_key("goal") || !obj.contains_key("files") {
        return None;
    }
    if obj.get("files").map(|f| f.is_array()) != Some(true) {
        return None;
    }
    Some(v)
}

pub async fn compact(
    provider: &AnyProvider,
    model: &ModelInfo,
    events: &[Event],
) -> CoreResult<CompactionOutcome> {
    let tokens_before: u64 = events
        .iter()
        .map(|e| approx_tokens(&serde_json::to_string(&e.kind).unwrap_or_default()))
        .sum();

    let req = ChatRequest {
        model: model.id.clone(),
        messages: vec![
            Msg::System {
                text: "You are a precise session-summarizer for an autonomous game-building agent."
                    .into(),
            },
            Msg::User {
                text: compaction_prompt(events),
                images: vec![],
            },
        ],
        tools: vec![],
        max_tokens: Some(2_000),
        effort: Some("low".into()),
        reasoning: false,
    };

    let first = provider
        .complete(&req)
        .await
        .map_err(|e| CoreError::Provider(e.to_string()))?;

    let summary = if let Some(v) = validate_summary(&first) {
        v.to_string()
    } else {
        // One strict retry; fall back to plain prose rather than failing the
        // run — the log on disk is always the ground truth.
        let retry = ChatRequest {
            messages: vec![
                Msg::System { text: "Output ONLY the JSON object with keys goal, decisions, files, open_tasks, errors_and_fixes, preferences, snippets. No prose, no code fences.".into() },
                Msg::User { text: compaction_prompt(events), images: vec![] },
            ],
            ..req
        };
        let second = provider
            .complete(&retry)
            .await
            .map_err(|e| CoreError::Provider(e.to_string()))?;
        validate_summary(&second)
            .map(|v| v.to_string())
            .unwrap_or_else(|| first.trim().to_string())
    };

    let tokens_after = approx_tokens(&summary) + 64; // + overhead of re-seeding context
    Ok(CompactionOutcome {
        summary,
        tokens_before,
        tokens_after,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::MockProvider;
    use daz_core::events::Event;

    fn ev(seq: u64, kind: EventKind) -> Event {
        Event::new(seq, kind)
    }

    fn sample_events() -> Vec<Event> {
        let mut events = vec![
            ev(
                0,
                EventKind::SessionStarted {
                    title: "pong".into(),
                },
            ),
            ev(
                1,
                EventKind::UserMessage {
                    text: "make pong with juice".into(),
                    attachments: vec![],
                },
            ),
            ev(
                2,
                EventKind::AssistantMessage {
                    text: "Building now.".into(),
                },
            ),
        ];
        // Bulk up the log so compaction demonstrably shrinks it.
        let mut seq = 3;
        for i in 0..10u64 {
            events.push(ev(
                seq,
                EventKind::ToolCallStarted {
                    call_id: format!("c{i}"),
                    name: "write_file".into(),
                    title: "Writing index.html".into(),
                    args: serde_json::json!({"path": "index.html", "content": "x".repeat(200)}),
                },
            ));
            seq += 1;
            events.push(ev(
                seq,
                EventKind::ToolCallFinished {
                    call_id: format!("c{i}"),
                    ok: true,
                    output: format!("wrote {} bytes", 200 + i),
                    truncated: false,
                    duration_ms: 4,
                },
            ));
            seq += 1;
        }
        events
    }

    #[tokio::test]
    async fn compact_uses_structured_summary_from_provider() {
        let good = serde_json::json!({
            "goal": "pong with juice",
            "decisions": ["canvas 2d", "60fps loop"],
            "files": [{"path": "index.html", "state": "complete shell + paddle"}],
            "open_tasks": ["ball physics"],
            "errors_and_fixes": [],
            "preferences": ["juicy"],
            "snippets": []
        })
        .to_string();
        let provider = AnyProvider::Mock(MockProvider::with_completions(vec![], vec![good]));
        let model = ModelInfo::with_defaults("mock-model");
        let out = compact(&provider, &model, &sample_events()).await.unwrap();
        assert!(out.summary.contains("pong with juice"));
        assert!(out.summary.contains("open_tasks"));
        assert!(out.tokens_before > 0);
        assert!(out.tokens_after < out.tokens_before);
    }

    #[tokio::test]
    async fn compact_retries_then_falls_back_to_prose() {
        let provider = AnyProvider::Mock(MockProvider::with_completions(
            vec![],
            vec!["not json at all".into(), "also not json".into()],
        ));
        let model = ModelInfo::with_defaults("mock-model");
        let out = compact(&provider, &model, &sample_events()).await.unwrap();
        assert_eq!(out.summary, "not json at all");
    }

    #[test]
    fn prompt_includes_recent_turns_and_schema() {
        let p = compaction_prompt(&sample_events());
        assert!(p.contains("make pong with juice"));
        assert!(p.contains("\"files\""));
        assert!(p.contains("wrote 200 bytes"));
    }

    #[test]
    fn validation_requires_goal_and_files() {
        assert!(validate_summary(r#"{"goal":"x","files":[]}"#).is_some());
        assert!(validate_summary(r#"{"goal":"x"}"#).is_none());
        assert!(validate_summary(r#"{"files":[1]}"#).is_none());
        assert!(validate_summary("garbage").is_none());
    }
}
