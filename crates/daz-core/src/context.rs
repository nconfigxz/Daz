//! Provider-neutral context building with micro-compaction.
//!
//! The agent loop calls [`build_context`] with the session's event log and
//! gets back a clean message list for the provider call. Shaping rules, in
//! order of importance:
//!
//! 1. Compaction events restart the context: everything before the newest
//!    compaction is replaced by its structured summary.
//! 2. Old tool results are collapsed to one-line stubs ("N chars elided —
//!    re-run the tool or read the pointer file").
//! 3. Base64/binary blobs in tool results are stripped with an explicit
//!    marker; screenshots are device-side and never duplicated into text.
//! 4. Identical repeated reads collapse to "unchanged since turn X".
//!
//! Full fidelity is preserved on disk: the event log is never mutated.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::events::EventKind;

/// How many most-recent tool results stay fully in context.
const KEEP_RECENT_TOOL_RESULTS: usize = 12;
/// Results longer than this many chars are shaped even when recent.
const RESULT_SHAPE_LIMIT: usize = 8_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallOut {
    pub id: String,
    pub name: String,
    pub args: serde_json::Value,
}

/// Provider-neutral message. Each provider converts this to its wire format.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Msg {
    System {
        text: String,
    },
    User {
        text: String,
        images: Vec<String>,
    },
    Assistant {
        text: String,
        reasoning: String,
        tool_calls: Vec<ToolCallOut>,
    },
    ToolResult {
        call_id: String,
        content: String,
        ok: bool,
    },
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ContextStats {
    pub messages: usize,
    pub elided_tool_results: usize,
    pub stripped_base64: usize,
    pub deduped_reads: usize,
    pub approx_tokens: u64,
}

/// Rough token estimate (~4 chars/token). Used for the context ring and
/// compaction heuristics; real usage numbers from the provider override it
/// whenever available.
pub fn approx_tokens(s: &str) -> u64 {
    (s.len() as u64).div_ceil(4)
}

fn strip_base64(content: &str) -> (String, usize) {
    let mut out = String::with_capacity(content.len());
    let mut stripped = 0usize;
    let mut rest = content;
    while let Some(pos) = rest.find("base64,") {
        let head = &rest[..pos + "base64,".len()];
        out.push_str(head);
        rest = &rest[pos + "base64,".len()..];
        let end = rest
            .find(|c: char| {
                !(c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=' || c == '_')
            })
            .unwrap_or(rest.len());
        if end > 256 {
            out.push_str(&format!("[base64 blob stripped: {end} chars]"));
            stripped += 1;
        } else {
            out.push_str(&rest[..end]);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    (out, stripped)
}

fn elide(content: &str) -> String {
    format!(
        "[tool result elided: {} chars kept on disk. Re-run the tool, or read the pointer file if it had one.]",
        content.len()
    )
}

/// Build provider messages + shaping stats from the ordered event log.
pub fn build_context(
    events: &[crate::events::Event],
    system: &str,
    extra: &str,
) -> (Vec<Msg>, ContextStats) {
    let mut msgs: Vec<Msg> = vec![Msg::System {
        text: if extra.is_empty() {
            system.to_string()
        } else {
            format!("{system}\n\n{extra}")
        },
    }];
    let mut stats = ContextStats::default();
    let mut pending_text = String::new();
    let mut seen_contents: HashMap<u64, usize> = HashMap::new();
    let mut hasher_idx: usize = 0;

    for ev in events {
        match &ev.kind {
            EventKind::UserMessage { text, .. } => {
                flush_assistant(&mut msgs, &mut pending_text);
                msgs.push(Msg::User {
                    text: text.clone(),
                    images: vec![],
                });
            }
            EventKind::AssistantMessage { text } => {
                pending_text.push_str(text);
                flush_assistant(&mut msgs, &mut pending_text);
            }
            EventKind::ToolCallStarted {
                call_id,
                name,
                args,
                ..
            } => {
                flush_assistant(&mut msgs, &mut pending_text);
                msgs.push(Msg::Assistant {
                    text: String::new(),
                    reasoning: String::new(),
                    tool_calls: vec![ToolCallOut {
                        id: call_id.clone(),
                        name: name.clone(),
                        args: args.clone(),
                    }],
                });
            }
            EventKind::ToolCallFinished {
                call_id,
                ok,
                output,
                ..
            } => {
                let mut content = output.clone();
                let (stripped, n) = strip_base64(&content);
                if n > 0 {
                    stats.stripped_base64 += n;
                    content = stripped;
                }
                // Dedupe identical substantive reads.
                if content.len() > 200 {
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    use std::hash::Hash;
                    content.hash(&mut h);
                    let hash = std::hash::Hasher::finish(&h);
                    if let Some(_first) = seen_contents.get(&hash) {
                        stats.deduped_reads += 1;
                        content = "[identical content to an earlier read; unchanged.]".to_string();
                    } else {
                        seen_contents.insert(hash, hasher_idx);
                        hasher_idx += 1;
                    }
                }
                msgs.push(Msg::ToolResult {
                    call_id: call_id.clone(),
                    content,
                    ok: *ok,
                });
            }
            EventKind::Compaction { summary, .. } => {
                // Everything before this point is replaced by the summary.
                msgs = vec![
                    Msg::System { text: system.to_string() },
                    Msg::System { text: format!("Session summary from the last compaction (full log is still on disk):\n\n{summary}") },
                ];
                if !extra.is_empty() {
                    msgs.push(Msg::System {
                        text: extra.to_string(),
                    });
                }
                seen_contents.clear();
                pending_text.clear();
            }
            _ => {}
        }
    }
    flush_assistant(&mut msgs, &mut pending_text);

    // Elide old tool results, keep the most recent ones fully.
    let result_indices: Vec<usize> = msgs
        .iter()
        .enumerate()
        .filter(|(_, m)| matches!(m, Msg::ToolResult { .. }))
        .map(|(i, _)| i)
        .collect();
    let keep_from = result_indices
        .len()
        .saturating_sub(KEEP_RECENT_TOOL_RESULTS);
    for (i, &idx) in result_indices.iter().enumerate() {
        if let Msg::ToolResult { content, .. } = &mut msgs[idx] {
            let over_limit = content.len() > RESULT_SHAPE_LIMIT;
            if i < keep_from || over_limit {
                if i < keep_from {
                    *content = elide(&std::mem::take(content));
                    stats.elided_tool_results += 1;
                } else if over_limit {
                    let mut cut = content
                        .char_indices()
                        .nth(RESULT_SHAPE_LIMIT)
                        .map(|(b, _)| b)
                        .unwrap_or(content.len());
                    while !content.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    let taken = std::mem::take(content);
                    *content = format!("{}\n[truncated: {} more chars; re-run the tool with a narrower query if you need the rest]", &taken[..cut], taken.len() - cut);
                }
            }
        }
    }

    stats.messages = msgs.len();
    stats.approx_tokens = msgs
        .iter()
        .map(|m| {
            approx_tokens(match m {
                Msg::System { text } | Msg::User { text, .. } | Msg::Assistant { text, .. } => text,
                Msg::ToolResult { content, .. } => content,
            })
        })
        .sum();
    (msgs, stats)
}

fn flush_assistant(msgs: &mut Vec<Msg>, pending_text: &mut String) {
    if !pending_text.is_empty() {
        msgs.push(Msg::Assistant {
            text: std::mem::take(pending_text),
            reasoning: String::new(),
            tool_calls: vec![],
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Event;

    fn ev(seq: u64, kind: EventKind) -> Event {
        Event::new(seq, kind)
    }

    #[test]
    fn builds_ordered_conversation() {
        let events = vec![
            ev(0, EventKind::SessionStarted { title: "t".into() }),
            ev(
                1,
                EventKind::UserMessage {
                    text: "make pong".into(),
                    attachments: vec![],
                },
            ),
            ev(
                2,
                EventKind::AssistantMessage {
                    text: "On it.".into(),
                },
            ),
            ev(
                3,
                EventKind::ToolCallStarted {
                    call_id: "c1".into(),
                    name: "write_file".into(),
                    title: "w".into(),
                    args: serde_json::json!({"path":"index.html"}),
                },
            ),
            ev(
                4,
                EventKind::ToolCallFinished {
                    call_id: "c1".into(),
                    ok: true,
                    output: "wrote 512 bytes".into(),
                    truncated: false,
                    duration_ms: 5,
                },
            ),
            ev(
                5,
                EventKind::AssistantMessage {
                    text: "Done.".into(),
                },
            ),
        ];
        let (msgs, stats) = build_context(&events, "SYS", "");
        assert_eq!(stats.messages, 6);
        assert!(matches!(&msgs[0], Msg::System { .. }));
        assert!(matches!(&msgs[1], Msg::User { text, .. } if text == "make pong"));
        assert!(matches!(&msgs[2], Msg::Assistant { text, .. } if text == "On it."));
        assert!(
            matches!(&msgs[3], Msg::Assistant { tool_calls, .. } if tool_calls[0].name == "write_file")
        );
        assert!(matches!(&msgs[4], Msg::ToolResult { call_id, ok, .. } if call_id == "c1" && *ok));
        assert!(matches!(&msgs[5], Msg::Assistant { text, .. } if text == "Done."));
        assert!(stats.approx_tokens > 0);
    }

    #[test]
    fn strips_base64_from_results() {
        let blob = "A".repeat(2000);
        let content = format!("data:image/png;base64,{blob} tail");
        let events = vec![
            ev(
                0,
                EventKind::ToolCallStarted {
                    call_id: "s".into(),
                    name: "screenshot".into(),
                    title: "s".into(),
                    args: serde_json::json!({}),
                },
            ),
            ev(
                1,
                EventKind::ToolCallFinished {
                    call_id: "s".into(),
                    ok: true,
                    output: content,
                    truncated: false,
                    duration_ms: 1,
                },
            ),
        ];
        let (msgs, stats) = build_context(&events, "S", "");
        if let Msg::ToolResult { content, .. } = &msgs[2] {
            assert!(content.contains("base64 blob stripped"));
            assert!(content.contains("tail"));
            assert!(!content.contains("AAAA"));
        } else {
            panic!("expected tool result");
        }
        assert_eq!(stats.stripped_base64, 1);
    }

    #[test]
    fn elides_old_results_keeps_recent() {
        let mut events = vec![ev(
            0,
            EventKind::UserMessage {
                text: "go".into(),
                attachments: vec![],
            },
        )];
        for i in 0..20u64 {
            events.push(ev(
                i * 2 + 1,
                EventKind::ToolCallStarted {
                    call_id: format!("c{i}"),
                    name: "grep".into(),
                    title: "g".into(),
                    args: serde_json::json!({}),
                },
            ));
            events.push(ev(
                i * 2 + 2,
                EventKind::ToolCallFinished {
                    call_id: format!("c{i}"),
                    ok: true,
                    output: format!("result {i}: {}", "x".repeat(50)),
                    truncated: false,
                    duration_ms: 1,
                },
            ));
        }
        let (msgs, stats) = build_context(&events, "S", "");
        let results: Vec<&Msg> = msgs
            .iter()
            .filter(|m| matches!(m, Msg::ToolResult { .. }))
            .collect();
        assert_eq!(results.len(), 20);
        assert_eq!(stats.elided_tool_results, 8);
        let first = match results[0] {
            Msg::ToolResult { content, .. } => content.clone(),
            _ => unreachable!(),
        };
        assert!(first.contains("elided"));
        let last = match results[19] {
            Msg::ToolResult { content, .. } => content.clone(),
            _ => unreachable!(),
        };
        assert!(last.contains("result 19"));
    }

    #[test]
    fn truncates_oversized_recent_result() {
        let big = "y".repeat(RESULT_SHAPE_LIMIT + 1000);
        let events = vec![
            ev(
                0,
                EventKind::ToolCallStarted {
                    call_id: "b".into(),
                    name: "read_file".into(),
                    title: "r".into(),
                    args: serde_json::json!({}),
                },
            ),
            ev(
                1,
                EventKind::ToolCallFinished {
                    call_id: "b".into(),
                    ok: true,
                    output: big,
                    truncated: false,
                    duration_ms: 1,
                },
            ),
        ];
        let (msgs, _) = build_context(&events, "S", "");
        if let Msg::ToolResult { content, .. } = &msgs[2] {
            assert!(content.contains("more chars"));
            assert!(content.len() < RESULT_SHAPE_LIMIT + 200);
        } else {
            panic!();
        }
    }

    #[test]
    fn dedupes_identical_reads() {
        let content = "same file body ".repeat(30);
        let mk = |seq: u64, id: &str| {
            vec![
                ev(
                    seq,
                    EventKind::ToolCallStarted {
                        call_id: id.into(),
                        name: "read_file".into(),
                        title: "r".into(),
                        args: serde_json::json!({}),
                    },
                ),
                ev(
                    seq + 1,
                    EventKind::ToolCallFinished {
                        call_id: id.into(),
                        ok: true,
                        output: content.clone(),
                        truncated: false,
                        duration_ms: 1,
                    },
                ),
            ]
        };
        let mut events = mk(0, "a");
        events.extend(mk(2, "b"));
        let (msgs, stats) = build_context(&events, "S", "");
        let results: Vec<&Msg> = msgs
            .iter()
            .filter(|m| matches!(m, Msg::ToolResult { .. }))
            .collect();
        assert_eq!(results.len(), 2);
        let second = match results[1] {
            Msg::ToolResult { content, .. } => content.clone(),
            _ => unreachable!(),
        };
        assert!(second.contains("identical content"));
        assert_eq!(stats.deduped_reads, 1);
    }

    #[test]
    fn compaction_restarts_context() {
        let events = vec![
            ev(
                0,
                EventKind::UserMessage {
                    text: "before".into(),
                    attachments: vec![],
                },
            ),
            ev(
                1,
                EventKind::AssistantMessage {
                    text: "old answer".into(),
                },
            ),
            ev(
                2,
                EventKind::Compaction {
                    summary: "GOAL: pong. FILES: index.html done.".into(),
                    tokens_before: 90_000,
                    tokens_after: 4_000,
                },
            ),
            ev(
                3,
                EventKind::UserMessage {
                    text: "after".into(),
                    attachments: vec![],
                },
            ),
        ];
        let (msgs, _) = build_context(&events, "SYS", "PROJECT MAP");
        assert!(matches!(&msgs[0], Msg::System { text } if text == "SYS"));
        assert!(matches!(&msgs[1], Msg::System { text } if text.contains("GOAL: pong")));
        assert!(matches!(&msgs[2], Msg::System { text } if text == "PROJECT MAP"));
        assert!(matches!(&msgs[3], Msg::User { text, .. } if text == "after"));
        // Nothing from before the compaction survives.
        assert!(msgs
            .iter()
            .all(|m| !matches!(m, Msg::User { text, .. } if text == "before")));
    }
}
