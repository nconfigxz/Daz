//! The agent run loop: robustness-first. Stop button, mid-run steering,
//! truncated-output continuation, stuck detection, rate-limit retry with
//! backoff + jitter, per-call token accounting, prompt-cache-friendly
//! ordering, and ring-threshold auto-compaction. Every observable step is
//! appended to the event log and forwarded to the UI sink in real order.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use daz_core::accounting::{ring_percent, UsageTracker};
use daz_core::config::AppSettings;
use daz_core::context::build_context;
use daz_core::db::Db;
use daz_core::error::CoreResult;
use daz_core::events::EventKind;
use daz_core::ids::SessionId;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use crate::compaction;
use crate::providers::{AnyProvider, ChatRequest, ChunkStream, ProviderError, StreamChunk};
use crate::repair::repair_tool_args;
use crate::tools::ToolRegistry;

/// UI listener. Storage is handled inside the loop (single source of truth);
/// the sink exists so the Android shell can render events live.
pub trait EventSink: Send + Sync {
    fn emit(&self, kind: EventKind);
}

/// Device tool dispatch: the FFI layer routes these to the Android shell
/// (screenshot, play-the-game, ask-user, orientation, ...) and awaits the
/// result asynchronously.
pub type DeviceFn = Arc<
    dyn Fn(String, serde_json::Value) -> tokio::sync::oneshot::Receiver<Result<String, String>>
        + Send
        + Sync,
>;

pub struct RunConfig {
    pub db: Arc<Db>,
    pub session: SessionId,
    pub provider: AnyProvider,
    pub model: daz_core::accounting::ModelInfo,
    pub registry: Arc<ToolRegistry>,
    pub sink: Arc<dyn EventSink>,
    pub settings: AppSettings,
    pub system_prompt: String,
    /// Project map + memory notes + AGENTS.md, ordered for cache hits.
    pub extra_context: String,
    /// Where oversized tool outputs get spilled (session project `.daz/outputs`).
    pub outputs_dir: Option<PathBuf>,
    pub device: Option<DeviceFn>,
    pub cancel: CancellationToken,
}

#[derive(Clone)]
struct TaskCfg {
    registry: Arc<ToolRegistry>,
    device: Option<DeviceFn>,
    outputs_dir: Option<PathBuf>,
}

pub struct RunOutcome {
    pub stop_reason: String,
    pub usage: UsageTracker,
}

const MAX_TURNS: usize = 200;
const MAX_CONTINUATIONS: usize = 3;
const MAX_RETRIES: usize = 5;
const HOST_TOOL_TIMEOUT: Duration = Duration::from_secs(60);
const DEVICE_TOOL_TIMEOUT: Duration = Duration::from_secs(120);
const SPILL_LIMIT: usize = 20_000;
const STUCK_WINDOW: usize = 3;
/// Minimum events before compaction may trigger (avoid compacting away the
/// first turns of a fresh session).
const MIN_EVENTS_BEFORE_COMPACTION: usize = 4;

pub async fn run(cfg: RunConfig) -> CoreResult<RunOutcome> {
    record(
        &cfg,
        EventKind::AgentStarted {
            model: cfg.model.name.clone(),
        },
    );

    let mut tracker = UsageTracker::default();
    let mut continuations = 0usize;
    let mut recent_calls: VecDeque<String> = VecDeque::new();
    let task_cfg = TaskCfg {
        registry: cfg.registry.clone(),
        device: cfg.device.clone(),
        outputs_dir: cfg.outputs_dir.clone(),
    };

    let outcome = loop {
        if cfg.cancel.is_cancelled() {
            break "cancelled".to_string();
        }
        if tracker.calls as usize >= MAX_TURNS {
            break "max_turns".to_string();
        }

        // --- build context from the authoritative log ---
        let events = cfg.db.get_events(&cfg.session, 0, 100_000)?;
        let (msgs, stats) = build_context(&events, &cfg.system_prompt, &cfg.extra_context);

        // --- ring-threshold auto-compaction (the ONLY compaction trigger) ---
        // Guard: at least MIN_EVENTS must exist SINCE the last compaction,
        // otherwise a tiny window model would compact in a tight loop.
        let ring = ring_percent(stats.approx_tokens, cfg.model.context_window);
        let events_since_compaction = events
            .iter()
            .rev()
            .take_while(|e| e.kind.tag() != "compaction")
            .count();
        if ring >= cfg.settings.compaction_threshold
            && events_since_compaction >= MIN_EVENTS_BEFORE_COMPACTION
        {
            let out = compaction::compact(&cfg.provider, &cfg.model, &events).await?;
            record(
                &cfg,
                EventKind::Compaction {
                    summary: out.summary.clone(),
                    tokens_before: out.tokens_before,
                    tokens_after: out.tokens_after,
                },
            );
            continue; // rebuild context with the compaction event in place
        }

        // --- provider call with retry/backoff ---
        let req = ChatRequest {
            model: cfg.model.id.clone(),
            messages: msgs,
            tools: cfg.registry.schemas(),
            max_tokens: Some(compute_max_tokens(&cfg)),
            effort: if cfg.model.supports_reasoning && cfg.settings.effort != "off" {
                Some(cfg.settings.effort.clone())
            } else {
                None
            },
            reasoning: cfg.model.supports_reasoning,
        };

        // --- consume the stream, retrying mid-stream transient failures ---
        // Rate limits and 5xx can hit mid-SSE on real providers; re-request
        // with backoff instead of losing the turn. Deltas already streamed
        // stay in the log (interrupted streams are visible, honest events);
        // the final AssistantMessage is only recorded from the completed turn.
        let mut text = String::new();
        // index -> (call_id, tool_name, args_accumulated)
        let mut args_buffers: std::collections::HashMap<usize, (String, String, String)> =
            std::collections::HashMap::new();
        let mut completed_calls: Vec<(String, String, String)> = Vec::new();
        let mut finish_reason: Option<String> = None;

        let mut attempt = 0usize;
        let consume_result = loop {
            let mut stream = match request_with_retry(&cfg, &req).await {
                Ok(s) => s,
                Err(actionable) => {
                    if cfg.cancel.is_cancelled() {
                        break Err("cancelled".to_string());
                    }
                    break Err(actionable);
                }
            };
            text.clear();
            args_buffers.clear();
            completed_calls.clear();
            finish_reason = None;
            let mut stream_failed: Option<ProviderError> = None;

            while let Some(item) = stream.next().await {
                if cfg.cancel.is_cancelled() {
                    break;
                }
                match item {
                    Ok(StreamChunk::Reasoning(t)) => {
                        record(&cfg, EventKind::ReasoningDelta { text: t })
                    }
                    Ok(StreamChunk::Text(t)) => {
                        record(&cfg, EventKind::MessageDelta { text: t.clone() });
                        text.push_str(&t);
                    }
                    Ok(StreamChunk::ToolCallStart { index, id, name }) => {
                        args_buffers.insert(index, (id, name, String::new()));
                    }
                    Ok(StreamChunk::ToolCallArgsDelta { index, delta }) => {
                        if let Some(entry) = args_buffers.get_mut(&index) {
                            entry.2.push_str(&delta);
                        }
                    }
                    Ok(StreamChunk::ToolCallEnd { index }) => {
                        // Move completed calls out so later indices cannot collide.
                        if let Some(entry) = args_buffers.remove(&index) {
                            completed_calls.push(entry);
                        }
                    }
                    Ok(StreamChunk::Usage(u)) => tracker.record(u, &cfg.model),
                    Ok(StreamChunk::Done { finish_reason: fr }) => finish_reason = fr,
                    Err(e) => {
                        stream_failed = Some(e);
                        break;
                    }
                }
            }

            if cfg.cancel.is_cancelled() {
                break Err("cancelled".to_string());
            }

            match stream_failed {
                None => break Ok(()),
                Some(e) if e.is_retryable() && attempt < MAX_RETRIES => {
                    attempt += 1;
                    let delay = backoff_delay(attempt);
                    record(
                        &cfg,
                        EventKind::Error {
                            message: format!(
                                "Stream interrupted mid-turn ({}). Re-requesting in {:.1}s (attempt {attempt}/{}).",
                                e.actionable(),
                                delay.as_secs_f32(),
                                MAX_RETRIES
                            ),
                        },
                    );
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = cfg.cancel.cancelled() => break Err("cancelled".to_string()),
                    }
                }
                Some(e) => break Err(e.actionable()),
            }
        };

        match consume_result {
            Ok(()) => {}
            Err(msg) => {
                if msg == "cancelled" && cfg.cancel.is_cancelled() {
                    break "cancelled".to_string();
                }
                record(&cfg, EventKind::Error { message: msg });
                break "error".to_string();
            }
        }

        if !text.is_empty() {
            record(&cfg, EventKind::AssistantMessage { text: text.clone() });
        }

        // Truncated output: force a continuation instead of losing the tail.
        if finish_reason.as_deref() == Some("length") && continuations < MAX_CONTINUATIONS {
            continuations += 1;
            record(
                &cfg,
                EventKind::UserMessage {
                    text: "[system] Your previous message was cut off by the output limit. Continue exactly where you stopped, without repeating text.".into(),
                    attachments: vec![],
                },
            );
            continue;
        }

        let mut pending_calls = completed_calls;
        pending_calls.sort_by(|a, b| a.0.cmp(&b.0));

        // No tool calls this turn: the task's current arc is complete.
        if pending_calls.is_empty() {
            if text.trim().is_empty() {
                record(&cfg, EventKind::Error {
                    message: "Model returned an empty turn (no text, no tool calls). Ending the run; send another message to continue.".into(),
                });
            }
            break "completed".to_string();
        }

        // --- execute tool calls (parallel, per-tool timeouts) ---
        let mut join = tokio::task::JoinSet::new();
        for (call_id, name, raw_args) in pending_calls {
            match repair_tool_args(&raw_args) {
                Ok(args) => {
                    record(
                        &cfg,
                        EventKind::ToolCallStarted {
                            call_id: call_id.clone(),
                            name: name.clone(),
                            title: cfg.registry.title_for(&name, &args),
                            args: args.clone(),
                        },
                    );
                    stuck_check(&cfg, &mut recent_calls, &name, &args);
                    let tc = task_cfg.clone();
                    let cid = call_id.clone();
                    let nm = name.clone();
                    join.spawn(async move { execute_tool(tc, cid, nm, args).await });
                }
                Err(msg) => {
                    // Repair is impossible: tell the model exactly how to fix it.
                    record(
                        &cfg,
                        EventKind::ToolCallStarted {
                            call_id: call_id.clone(),
                            name: name.clone(),
                            title: format!("Malformed arguments for {name}"),
                            args: serde_json::json!({"_raw": raw_args}),
                        },
                    );
                    record(
                        &cfg,
                        EventKind::ToolCallFinished {
                            call_id: call_id.clone(),
                            ok: false,
                            output: msg,
                            truncated: false,
                            duration_ms: 0,
                        },
                    );
                }
            }
        }

        while let Some(res) = join.join_next().await {
            match res {
                Ok(kind_event) => record(&cfg, kind_event),
                Err(e) => record(
                    &cfg,
                    EventKind::ToolCallFinished {
                        call_id: String::new(),
                        ok: false,
                        output: format!("tool task panicked: {e}"),
                        truncated: false,
                        duration_ms: 0,
                    },
                ),
            }
        }
    };

    record(
        &cfg,
        EventKind::RunFinished {
            stop_reason: outcome.clone(),
        },
    );
    Ok(RunOutcome {
        stop_reason: outcome,
        usage: tracker,
    })
}

fn compute_max_tokens(cfg: &RunConfig) -> u32 {
    let base = if cfg.model.max_output == 0 {
        4_096
    } else {
        cfg.model.max_output
    };
    let capped = match cfg.settings.max_output_cap {
        Some(cap) => base.min(cap),
        None => base,
    };
    capped.min(u32::MAX as u64) as u32
}

/// Request with retry/backoff+jitter. `Err` carries an actionable message
/// once retries are exhausted.
async fn request_with_retry(cfg: &RunConfig, req: &ChatRequest) -> Result<ChunkStream, String> {
    let mut attempt = 0usize;
    loop {
        if cfg.cancel.is_cancelled() {
            return Err("cancelled".to_string());
        }
        match cfg.provider.stream(req).await {
            Ok(s) => return Ok(s),
            Err(e) if e.is_retryable() && attempt < MAX_RETRIES => {
                attempt += 1;
                let delay = backoff_delay(attempt);
                record(
                    cfg,
                    EventKind::Error {
                        message: format!(
                            "{} Retrying in {:.1}s (attempt {attempt}/{}).",
                            e.actionable(),
                            delay.as_secs_f32(),
                            MAX_RETRIES
                        ),
                    },
                );
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = cfg.cancel.cancelled() => return Err("cancelled".to_string()),
                }
            }
            Err(e) => return Err(e.actionable()),
        }
    }
}

fn backoff_delay(attempt: usize) -> Duration {
    use rand::Rng;
    let base = 1u64 << attempt.min(5);
    let jitter: u64 = rand::thread_rng().gen_range(0..=500);
    Duration::from_millis(base * 500 + jitter)
}

/// Stuck detection: N identical calls in a row -> forced strategy change.
fn stuck_check(cfg: &RunConfig, ring: &mut VecDeque<String>, name: &str, args: &serde_json::Value) {
    let canonical = format!(
        "{}:{}",
        name,
        serde_json::to_string(args).unwrap_or_default()
    );
    ring.push_back(canonical);
    while ring.len() > STUCK_WINDOW {
        ring.pop_front();
    }
    if ring.len() == STUCK_WINDOW && ring.iter().all(|c| *c == *ring.back().unwrap()) {
        record(
            cfg,
            EventKind::UserMessage {
                text: "[system] You repeated the identical tool call three times. Change your approach: use a different tool, inspect state differently, or ask the user with the question tool.".into(),
                attachments: vec![],
            },
        );
        ring.clear();
    }
}

async fn execute_tool(
    cfg: TaskCfg,
    call_id: String,
    name: String,
    args: serde_json::Value,
) -> EventKind {
    let started = std::time::Instant::now();
    let is_device = cfg.registry.is_device(&name);
    let result: Result<String, String> = if is_device {
        match &cfg.device {
            Some(dispatch) => {
                let rx = dispatch(name.clone(), args.clone());
                match tokio::time::timeout(DEVICE_TOOL_TIMEOUT, rx).await {
                    Ok(Ok(r)) => r,
                    Ok(Err(_)) => Err("device tool channel dropped".into()),
                    Err(_) => Err(format!(
                        "device tool '{name}' timed out after {}s",
                        DEVICE_TOOL_TIMEOUT.as_secs()
                    )),
                }
            }
            None => Err("device tools are unavailable in this environment".into()),
        }
    } else {
        let registry = cfg.registry.clone();
        let name_for_task = name.clone();
        let handle = tokio::task::spawn_blocking(move || registry.call_host(&name_for_task, &args));
        match tokio::time::timeout(HOST_TOOL_TIMEOUT, handle).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => Err(format!("tool worker failed: {e}")),
            Err(_) => Err(format!(
                "tool '{name}' timed out after {}s",
                HOST_TOOL_TIMEOUT.as_secs()
            )),
        }
    };
    let duration_ms = started.elapsed().as_millis() as u64;

    match result {
        Ok(mut output) => {
            let mut truncated = false;
            if output.len() > SPILL_LIMIT {
                if let Some(dir) = &cfg.outputs_dir {
                    let _ = std::fs::create_dir_all(dir);
                    let file = dir.join(format!("{}.txt", sanitize_id(&call_id)));
                    if std::fs::write(&file, &output).is_ok() {
                        let preview: String = output.chars().take(2_000).collect();
                        output = format!(
                            "[output spilled to {} ({} chars). Read it with read_file using path: .daz/outputs/{}]\n\n{}",
                            file.display(),
                            output.len(),
                            file.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default(),
                            preview
                        );
                        truncated = true;
                    }
                }
            }
            EventKind::ToolCallFinished {
                call_id,
                ok: true,
                output,
                truncated,
                duration_ms,
            }
        }
        Err(msg) => EventKind::ToolCallFinished {
            call_id,
            ok: false,
            output: msg,
            truncated: false,
            duration_ms,
        },
    }
}

fn sanitize_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn record(cfg: &RunConfig, kind: EventKind) {
    if let Err(e) = cfg.db.append_event(&cfg.session, kind.clone()) {
        tracing::warn!("failed to append event: {e}");
    }
    cfg.sink.emit(kind);
}
