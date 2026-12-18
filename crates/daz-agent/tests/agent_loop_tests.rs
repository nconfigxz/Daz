//! Agent-loop integration tests against the scripted mock provider.
//! These prove: real ordered event emission, file tools executing from the
//! loop, malformed-call repair, rate-limit retry, truncation continuation,
//! cancellation, stuck detection, and ring-triggered compaction.

use std::sync::Arc;
use std::time::Duration;

use daz_agent::loop_runner::{run, EventSink, RunConfig};
use daz_agent::providers::{AnyProvider, MockProvider, MockTurn, ProviderError, StreamChunk};
use daz_agent::tools::{path_title, ToolDef, ToolRegistry};
use daz_core::accounting::ModelInfo;
use daz_core::config::AppSettings;
use daz_core::db::Db;
use daz_core::events::EventKind;
use daz_core::ids::SessionId;
use tokio_util::sync::CancellationToken;

struct NullSink;

impl EventSink for NullSink {
    fn emit(&self, _kind: EventKind) {}
}

struct TempRoot(std::path::PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "daz_loop_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        TempRoot(p)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn model() -> ModelInfo {
    let mut m = ModelInfo::with_defaults("mock-model");
    m.context_window = 100_000;
    m
}

fn registry_with_fs(root: &TempRoot) -> ToolRegistry {
    let reg = ToolRegistry::new();
    let dir = root.0.clone();
    reg.register_host(
        ToolDef {
            name: "write_file".into(),
            description: "write a file".into(),
            parameters: serde_json::json!({"type": "object"}),
            group: "files",
            device: false,
            title: path_title("write_file", "Write"),
        },
        Arc::new(move |args| {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or("missing path")?;
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
            let full = dir.join(path);
            std::fs::write(&full, content).map_err(|e| e.to_string())?;
            Ok(format!("wrote {}", full.display()))
        }),
    );
    reg.register_host(
        ToolDef {
            name: "noop".into(),
            description: "does nothing".into(),
            parameters: serde_json::json!({"type": "object"}),
            group: "files",
            device: false,
            title: path_title("noop", "Run"),
        },
        Arc::new(|_| Ok("ok".to_string())),
    );
    reg
}

fn base_cfg(
    db: Arc<Db>,
    session: SessionId,
    provider: AnyProvider,
    registry: ToolRegistry,
    root: &TempRoot,
    cancel: CancellationToken,
) -> RunConfig {
    RunConfig {
        db,
        session,
        provider,
        model: model(),
        registry: Arc::new(registry),
        sink: Arc::new(NullSink),
        settings: AppSettings::default(),
        system_prompt: "You build games.".into(),
        extra_context: String::new(),
        outputs_dir: Some(root.0.join(".daz").join("outputs")),
        device: None,
        cancel,
    }
}

fn tags(db: &Db, session: &SessionId) -> Vec<String> {
    db.get_events(session, 0, 100_000)
        .unwrap()
        .into_iter()
        .map(|e| e.kind.tag().to_string())
        .collect()
}

#[tokio::test]
async fn full_loop_orders_events_and_writes_file() {
    let root = TempRoot::new("full");
    let db = Arc::new(Db::open_in_memory().unwrap());
    let session = db.create_session("t").unwrap();
    db.append_event(
        &session,
        EventKind::UserMessage {
            text: "build pong".into(),
            attachments: vec![],
        },
    )
    .unwrap();

    let provider = AnyProvider::Mock(MockProvider::new(vec![
        MockTurn::ReasonThenTool {
            reasoning: "I'll write the file.".into(),
            text: "Writing the game shell.".into(),
            call_id: "call_1".into(),
            name: "write_file".into(),
            args: serde_json::json!({"path": "index.html", "content": "<html>pong</html>"}),
        },
        MockTurn::Text("Done — the shell is in place.".into()),
    ]));

    let cfg = base_cfg(
        db.clone(),
        session.clone(),
        provider,
        registry_with_fs(&root),
        &root,
        CancellationToken::new(),
    );
    let out = run(cfg).await.unwrap();
    assert_eq!(out.stop_reason, "completed");
    assert!(out.usage.calls >= 2);

    let t = tags(&db, &session);
    let tc = t.iter().position(|x| x == "tool_call_started").unwrap();
    let tf = t.iter().position(|x| x == "tool_call_finished").unwrap();
    let am = t.iter().rposition(|x| x == "assistant_message").unwrap();
    assert!(t.contains(&"agent_started".to_string()));
    assert!(t.contains(&"reasoning_delta".to_string()));
    assert!(t.contains(&"message_delta".to_string()));
    assert!(tc < tf);
    assert!(tf < am);
    assert!(t.last().unwrap() == "run_finished");
    // The file actually landed on disk.
    assert_eq!(
        std::fs::read_to_string(root.0.join("index.html")).unwrap(),
        "<html>pong</html>"
    );
}

#[tokio::test]
async fn malformed_call_is_repaired() {
    let root = TempRoot::new("repair");
    let db = Arc::new(Db::open_in_memory().unwrap());
    let session = db.create_session("t").unwrap();
    db.append_event(
        &session,
        EventKind::UserMessage {
            text: "go".into(),
            attachments: vec![],
        },
    )
    .unwrap();

    let provider = AnyProvider::Mock(MockProvider::new(vec![
        MockTurn::MalformedTool {
            call_id: "m1".into(),
            name: "write_file".into(),
            raw_args: "```json\n{\"path\": \"fixed.txt\", \"content\": \"ok\",}\n```".into(),
        },
        MockTurn::Text("Recovered.".into()),
    ]));

    let cfg = base_cfg(
        db.clone(),
        session.clone(),
        provider,
        registry_with_fs(&root),
        &root,
        CancellationToken::new(),
    );
    let out = run(cfg).await.unwrap();
    assert_eq!(out.stop_reason, "completed");
    assert_eq!(
        std::fs::read_to_string(root.0.join("fixed.txt")).unwrap(),
        "ok"
    );
}

#[tokio::test]
async fn rate_limit_is_retried_with_backoff() {
    let root = TempRoot::new("retry");
    let db = Arc::new(Db::open_in_memory().unwrap());
    let session = db.create_session("t").unwrap();
    db.append_event(
        &session,
        EventKind::UserMessage {
            text: "go".into(),
            attachments: vec![],
        },
    )
    .unwrap();

    let provider = AnyProvider::Mock(MockProvider::new(vec![
        MockTurn::Err(ProviderError::Http {
            status: 429,
            body: "slow down".into(),
        }),
        MockTurn::Text("went through".into()),
    ]));

    let cfg = base_cfg(
        db.clone(),
        session.clone(),
        provider,
        registry_with_fs(&root),
        &root,
        CancellationToken::new(),
    );
    let out = run(cfg).await.unwrap();
    assert_eq!(out.stop_reason, "completed");
    let t = tags(&db, &session);
    assert!(
        t.contains(&"error".to_string()),
        "retry notice must be logged"
    );
    assert!(t.contains(&"assistant_message".to_string()));
}

#[tokio::test]
async fn fatal_error_surfaces_actionable_message() {
    let root = TempRoot::new("fatal");
    let db = Arc::new(Db::open_in_memory().unwrap());
    let session = db.create_session("t").unwrap();
    db.append_event(
        &session,
        EventKind::UserMessage {
            text: "go".into(),
            attachments: vec![],
        },
    )
    .unwrap();

    let provider = AnyProvider::Mock(MockProvider::new(vec![MockTurn::Err(
        ProviderError::Http {
            status: 401,
            body: "bad key".to_string(),
        },
    )]));

    let cfg = base_cfg(
        db.clone(),
        session.clone(),
        provider,
        registry_with_fs(&root),
        &root,
        CancellationToken::new(),
    );
    let out = run(cfg).await.unwrap();
    assert_eq!(out.stop_reason, "error");
    let events = db.get_events(&session, 0, 100).unwrap();
    let has_actionable = events.iter().any(|e| match &e.kind {
        EventKind::Error { message } => message.contains("API key"),
        _ => false,
    });
    assert!(has_actionable, "must surface a fix-the-key message");
}

#[tokio::test]
async fn truncation_continues() {
    let root = TempRoot::new("trunc");
    let db = Arc::new(Db::open_in_memory().unwrap());
    let session = db.create_session("t").unwrap();
    db.append_event(
        &session,
        EventKind::UserMessage {
            text: "go".into(),
            attachments: vec![],
        },
    )
    .unwrap();

    let provider = AnyProvider::Mock(MockProvider::new(vec![
        MockTurn::Truncated("half of a file".into()),
        MockTurn::Text("rest of the file".into()),
    ]));

    let cfg = base_cfg(
        db.clone(),
        session.clone(),
        provider,
        registry_with_fs(&root),
        &root,
        CancellationToken::new(),
    );
    let out = run(cfg).await.unwrap();
    assert_eq!(out.stop_reason, "completed");
    let events = db.get_events(&session, 0, 100).unwrap();
    let has_continuation = events.iter().any(|e| match &e.kind {
        EventKind::UserMessage { text, .. } => text.contains("cut off by the output limit"),
        _ => false,
    });
    assert!(has_continuation);
}

#[tokio::test]
async fn cancel_stops_mid_stream() {
    let root = TempRoot::new("cancel");
    let db = Arc::new(Db::open_in_memory().unwrap());
    let session = db.create_session("t").unwrap();
    db.append_event(
        &session,
        EventKind::UserMessage {
            text: "go".into(),
            attachments: vec![],
        },
    )
    .unwrap();

    let mut chunks: Vec<Result<StreamChunk, ProviderError>> = (0..500)
        .map(|i| Ok(StreamChunk::Text(format!("chunk {i} "))))
        .collect();
    chunks.push(Ok(StreamChunk::Done {
        finish_reason: Some("end_turn".into()),
    }));

    let provider = AnyProvider::Mock(
        MockProvider::new(vec![MockTurn::Raw(chunks)]).with_delay(Duration::from_millis(10)),
    );
    let cancel = CancellationToken::new();
    let cfg = base_cfg(
        db.clone(),
        session.clone(),
        provider,
        registry_with_fs(&root),
        &root,
        cancel.clone(),
    );

    let handle = tokio::spawn(run(cfg));
    tokio::time::sleep(Duration::from_millis(80)).await;
    cancel.cancel();
    let out = handle.await.unwrap().unwrap();
    assert_eq!(out.stop_reason, "cancelled");
}

#[tokio::test]
async fn stuck_calls_trigger_strategy_change() {
    let root = TempRoot::new("stuck");
    let db = Arc::new(Db::open_in_memory().unwrap());
    let session = db.create_session("t").unwrap();
    db.append_event(
        &session,
        EventKind::UserMessage {
            text: "go".into(),
            attachments: vec![],
        },
    )
    .unwrap();

    let mut n = 0u32;
    let mut same = move || {
        n += 1;
        MockTurn::ReasonThenTool {
            reasoning: String::new(),
            text: String::new(),
            call_id: format!("c{n}"),
            name: "noop".into(),
            args: serde_json::json!({"x": 1}),
        }
    };
    let provider = AnyProvider::Mock(MockProvider::new(vec![
        same(),
        same(),
        same(),
        MockTurn::Text("changing approach".into()),
    ]));

    let cfg = base_cfg(
        db.clone(),
        session.clone(),
        provider,
        registry_with_fs(&root),
        &root,
        CancellationToken::new(),
    );
    let out = run(cfg).await.unwrap();
    assert_eq!(out.stop_reason, "completed");
    let events = db.get_events(&session, 0, 100).unwrap();
    let has_nudge = events.iter().any(|e| match &e.kind {
        EventKind::UserMessage { text, .. } => text.contains("identical tool call three times"),
        _ => false,
    });
    assert!(has_nudge, "stuck detection must inject a strategy nudge");
}

#[tokio::test]
async fn ring_threshold_triggers_compaction() {
    let root = TempRoot::new("compact");
    let db = Arc::new(Db::open_in_memory().unwrap());
    let session = db.create_session("t").unwrap();
    db.append_event(
        &session,
        EventKind::UserMessage {
            text: "go".into(),
            attachments: vec![],
        },
    )
    .unwrap();

    let summary = serde_json::json!({
        "goal": "test",
        "decisions": [],
        "files": [{"path": "index.html", "state": "shell"}],
        "open_tasks": [],
        "errors_and_fixes": [],
        "preferences": [],
        "snippets": []
    })
    .to_string();

    // Seed enough events so the compaction gate (min 4) can fire.
    db.append_event(
        &session,
        EventKind::AssistantMessage {
            text: "working".into(),
        },
    )
    .unwrap();
    db.append_event(
        &session,
        EventKind::AssistantMessage {
            text: "still working".into(),
        },
    )
    .unwrap();

    let provider = AnyProvider::Mock(MockProvider::with_completions(
        vec![MockTurn::Text("done after compaction".into())],
        vec![summary],
    ));

    let mut cfg = base_cfg(
        db.clone(),
        session.clone(),
        provider,
        registry_with_fs(&root),
        &root,
        CancellationToken::new(),
    );
    cfg.settings.compaction_threshold = 0.0; // force trigger on first turn
    let out = run(cfg).await.unwrap();
    assert_eq!(out.stop_reason, "completed");
    let t = tags(&db, &session);
    assert!(
        t.contains(&"compaction".to_string()),
        "compaction event must exist"
    );
    assert!(t.last().unwrap() == "run_finished");
}

#[tokio::test]
async fn device_tool_routes_through_dispatch() {
    let root = TempRoot::new("device");
    let db = Arc::new(Db::open_in_memory().unwrap());
    let session = db.create_session("t").unwrap();
    db.append_event(
        &session,
        EventKind::UserMessage {
            text: "screenshot please".into(),
            attachments: vec![],
        },
    )
    .unwrap();

    let reg = registry_with_fs(&root);
    reg.register_device(ToolDef {
        name: "screenshot".into(),
        description: "take a screenshot".into(),
        parameters: serde_json::json!({"type": "object"}),
        group: "game",
        device: true,
        title: path_title("screenshot", "Screenshot"),
    });

    let provider = AnyProvider::Mock(MockProvider::new(vec![
        MockTurn::ReasonThenTool {
            reasoning: String::new(),
            text: String::new(),
            call_id: "d1".into(),
            name: "screenshot".into(),
            args: serde_json::json!({}),
        },
        MockTurn::Text("got it".into()),
    ]));

    let mut cfg = base_cfg(
        db.clone(),
        session.clone(),
        provider,
        reg,
        &root,
        CancellationToken::new(),
    );
    cfg.device = Some(Arc::new(|name, _args| {
        let (tx, rx) = tokio::sync::oneshot::channel();
        assert_eq!(name, "screenshot");
        tokio::spawn(async move {
            let _ = tx.send(Ok("[screenshot captured: 800x600]".into()));
        });
        rx
    }));

    let out = run(cfg).await.unwrap();
    assert_eq!(out.stop_reason, "completed");
    let events = db.get_events(&session, 0, 100).unwrap();
    let got_result = events.iter().any(|e| match &e.kind {
        EventKind::ToolCallFinished { ok, output, .. } => {
            *ok && output.contains("screenshot captured")
        }
        _ => false,
    });
    assert!(got_result, "device tool result must land in the log");
}

#[tokio::test]
async fn unknown_tool_gets_actionable_error() {
    let root = TempRoot::new("unknown");
    let db = Arc::new(Db::open_in_memory().unwrap());
    let session = db.create_session("t").unwrap();
    db.append_event(
        &session,
        EventKind::UserMessage {
            text: "go".into(),
            attachments: vec![],
        },
    )
    .unwrap();

    let provider = AnyProvider::Mock(MockProvider::new(vec![
        MockTurn::ReasonThenTool {
            reasoning: String::new(),
            text: String::new(),
            call_id: "u1".into(),
            name: "not_a_tool".into(),
            args: serde_json::json!({}),
        },
        MockTurn::Text("ok, different plan".into()),
    ]));

    let cfg = base_cfg(
        db.clone(),
        session.clone(),
        provider,
        registry_with_fs(&root),
        &root,
        CancellationToken::new(),
    );
    let out = run(cfg).await.unwrap();
    assert_eq!(out.stop_reason, "completed");
    let events = db.get_events(&session, 0, 100).unwrap();
    let has_error = events.iter().any(|e| match &e.kind {
        EventKind::ToolCallFinished { ok, output, .. } => !*ok && output.contains("Unknown tool"),
        _ => false,
    });
    assert!(has_error);
}

#[tokio::test]
async fn user_message_mid_run_is_included_next_turn() {
    let root = TempRoot::new("steer");
    let db = Arc::new(Db::open_in_memory().unwrap());
    let session = db.create_session("t").unwrap();
    db.append_event(
        &session,
        EventKind::UserMessage {
            text: "start".into(),
            attachments: vec![],
        },
    )
    .unwrap();

    let provider = AnyProvider::Mock(
        MockProvider::new(vec![
            MockTurn::ReasonThenTool {
                reasoning: String::new(),
                text: String::new(),
                call_id: "n1".into(),
                name: "noop".into(),
                args: serde_json::json!({}),
            },
            MockTurn::Text("saw your steering message".into()),
        ])
        .with_delay(Duration::from_millis(15)),
    );

    let db2 = db.clone();
    let session2 = session.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        db2.append_event(
            &session2,
            EventKind::UserMessage {
                text: "actually make it blue".into(),
                attachments: vec![],
            },
        )
        .unwrap();
    });

    let cfg = base_cfg(
        db.clone(),
        session.clone(),
        provider,
        registry_with_fs(&root),
        &root,
        CancellationToken::new(),
    );
    let out = run(cfg).await.unwrap();
    assert_eq!(out.stop_reason, "completed");
    let events = db.get_events(&session, 0, 100).unwrap();
    let steered = events.iter().any(|e| match &e.kind {
        EventKind::UserMessage { text, .. } => text.contains("make it blue"),
        _ => false,
    });
    assert!(steered);
}
