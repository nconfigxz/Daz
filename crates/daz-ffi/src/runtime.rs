//! The Runtime: sessions, agent runs, per-session game servers, model
//! fetching. Public API is async-native; the JNI layer blocks or spawns on
//! the embedded tokio runtime as appropriate.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use daz_agent::loop_runner::{run, DeviceFn, EventSink, RunConfig};
use daz_agent::providers::{self, AnyProvider, ChatRequest, MockProvider};
use daz_agent::tools::ToolRegistry;
use daz_core::accounting::ModelInfo;
use daz_core::config::{load_settings, save_settings, AppSettings, ProviderConfig};
use daz_core::db::Db;
use daz_core::error::{CoreError, CoreResult};
use daz_core::events::EventKind;
use daz_core::ids::SessionId;
use daz_core::shell;
use daz_server::{serve, ServerHandle};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::device_tools::register_device_tools;

/// Sink that appends to the db (single source of truth) and forwards to a
/// user-provided listener (the Android UI bridge).
pub struct RuntimeSink {
    inner: Mutex<Option<Box<dyn EventSink + Send>>>,
}

impl RuntimeSink {
    pub fn new() -> Self {
        RuntimeSink {
            inner: Mutex::new(None),
        }
    }

    pub fn set_listener(&self, listener: Box<dyn EventSink + Send>) {
        *self.inner.lock().unwrap() = Some(listener);
    }

    fn forward(&self, kind: &EventKind) {
        if let Some(l) = self.inner.lock().unwrap().as_ref() {
            l.emit(kind.clone());
        }
    }
}

impl Default for RuntimeSink {
    fn default() -> Self {
        Self::new()
    }
}

impl EventSink for RuntimeSink {
    fn emit(&self, kind: EventKind) {
        self.forward(&kind);
    }
}

#[derive(Clone, serde::Serialize)]
pub struct RuntimeSnapshot {
    pub id: String,
    pub title: String,
    pub updated_ms: i64,
    pub pinned: bool,
    pub archived: bool,
    pub size_bytes: i64,
}

pub struct Runtime {
    pub tokio: tokio::runtime::Runtime,
    pub db: Arc<Db>,
    data_dir: PathBuf,
    servers: Mutex<HashMap<String, ServerHandle>>,
    runs: Mutex<HashMap<String, Arc<CancellationToken>>>,
    pub sink: Arc<RuntimeSink>,
    /// Device-tool dispatch override, set by tests (and unused on Android).
    pub device: Mutex<Option<DeviceFn>>,
    /// JVM bridge once the shell registers it.
    pub jni_bridge: Mutex<Option<Arc<crate::jni::JniBridge>>>,
}

type PendingToolMap = HashMap<String, oneshot::Sender<Result<String, String>>>;

/// Pending device tool calls awaiting the shell's answer, process-global
/// (there is exactly one Runtime per process).
static PENDING_DEVICE_TOOLS: Mutex<Option<PendingToolMap>> = Mutex::new(None);

/// Resolve a pending device tool call (called from the JNI layer).
pub fn resolve_device_tool(call_id: &str, ok: bool, output: String) {
    let mut pending = PENDING_DEVICE_TOOLS.lock().unwrap();
    if let Some(map) = pending.as_mut() {
        if let Some(tx) = map.remove(call_id) {
            let _ = tx.send(if ok { Ok(output) } else { Err(output) });
        }
    }
}

impl Runtime {
    pub fn init(data_dir: &Path) -> CoreResult<Arc<Runtime>> {
        std::fs::create_dir_all(data_dir)?;
        let db = Db::open(&data_dir.join("db").join("daz.db"))?;
        let tokio_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| CoreError::Other(format!("tokio: {e}")))?;
        Ok(Arc::new(Runtime {
            tokio: tokio_rt,
            db: Arc::new(db),
            data_dir: data_dir.to_path_buf(),
            servers: Mutex::new(HashMap::new()),
            runs: Mutex::new(HashMap::new()),
            sink: Arc::new(RuntimeSink::new()),
            device: Mutex::new(None),
            jni_bridge: Mutex::new(None),
        }))
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn sessions_root(&self) -> PathBuf {
        self.data_dir.join("sessions")
    }

    pub fn project_dir(&self, session: &SessionId) -> PathBuf {
        self.sessions_root().join(&session.0).join("project")
    }

    // ---- sessions ----

    pub fn create_session(&self, title: &str) -> CoreResult<SessionId> {
        let id = self.db.create_session(title)?;
        // The game shell makes the preview a real page from second zero.
        shell::init_project(&self.project_dir(&id))?;
        Ok(id)
    }

    pub fn list_sessions(&self, include_archived: bool) -> CoreResult<Vec<RuntimeSnapshot>> {
        Ok(self
            .db
            .list_sessions(include_archived)?
            .into_iter()
            .map(|s| RuntimeSnapshot {
                id: s.id,
                title: s.title,
                updated_ms: s.updated_ms,
                pinned: s.pinned,
                archived: s.archived,
                size_bytes: s.size_bytes,
            })
            .collect())
    }

    pub fn rename_session(&self, session: &SessionId, title: &str) -> CoreResult<()> {
        self.db.set_session_title(session, title)
    }

    pub fn set_session_flags(
        &self,
        session: &SessionId,
        pinned: bool,
        archived: bool,
    ) -> CoreResult<()> {
        self.db.set_session_flags(session, pinned, archived)
    }

    pub fn delete_session(&self, session: &SessionId) -> CoreResult<()> {
        self.stop_run(session)?;
        if let Some(handle) = self.servers.lock().unwrap().remove(&session.0) {
            handle.shutdown();
        }
        let dir = self.sessions_root().join(&session.0);
        if dir.exists() {
            std::fs::remove_dir_all(dir)?;
        }
        self.db.delete_session(session)
    }

    pub fn append_user_message(&self, session: &SessionId, text: &str) -> CoreResult<()> {
        self.db.append_event(
            session,
            EventKind::UserMessage {
                text: text.to_string(),
                attachments: vec![],
            },
        )?;
        Ok(())
    }

    pub fn get_events_json(
        &self,
        session: &SessionId,
        from_seq: u64,
        limit: u32,
    ) -> CoreResult<String> {
        let events = self.db.get_events(session, from_seq, limit)?;
        Ok(serde_json::to_string(&events)?)
    }

    // ---- settings (no keys ever stored here) ----

    pub fn settings(&self) -> CoreResult<AppSettings> {
        load_settings(&self.db)
    }

    pub fn save_settings(&self, settings: &AppSettings) -> CoreResult<()> {
        save_settings(&self.db, settings)
    }

    // ---- agent ----

    fn build_registry(&self, session: &SessionId) -> Arc<ToolRegistry> {
        let root = self.project_dir(session);
        let reg = ToolRegistry::new();
        let _fs_root = daz_tools::SessionRoot::new(&root).expect("project dir");
        // Every daz-tools operation, exposed with a minimal schema.
        for (name, desc, schema, verb) in FILE_TOOLS {
            let fs_root = daz_tools::SessionRoot::new(&root).expect("project dir");
            reg.register_host(
                daz_agent::tools::ToolDef {
                    name: name.to_string(),
                    description: desc.to_string(),
                    parameters: serde_json::from_str(schema).expect("valid schema"),
                    group: "files",
                    device: false,
                    title: daz_agent::tools::path_title(name, verb),
                },
                Arc::new(move |args| fs_root.dispatch(name, args).map_err(|e| e.to_string())),
            );
        }
        let reg = Arc::new(reg);
        reg.register_meta_tools();
        register_device_tools(&reg);
        reg
    }

    /// Build the provider-neutral extra context: project map + notes +
    /// AGENTS.md, ordered for prompt-cache hits (stable prefix first).
    fn build_extra_context(&self, session: &SessionId) -> String {
        let mut out = String::new();
        if let Ok(root) = daz_tools::SessionRoot::new(&self.project_dir(session)) {
            if let Ok(map) = daz_tools::map::project_map(&root) {
                out.push_str(&map);
            }
        }
        // AGENTS.md from the project (the agent may rewrite it).
        let agents_md = self.project_dir(session).join("AGENTS.md");
        if let Ok(text) = std::fs::read_to_string(&agents_md) {
            out.push_str("\nAGENTS.md (project instructions):\n");
            out.push_str(&text);
            out.push('\n');
        }
        if let Ok(notes) = daz_core::memory::Memory::new(&self.db).render(session) {
            if !notes.is_empty() {
                out.push('\n');
                out.push_str(&notes);
            }
        }
        out
    }

    /// Start an agent run. Returns immediately; events stream through the
    /// sink. The stop button cancels via [`Runtime::stop_run`].
    pub fn start_run(
        self: &Arc<Self>,
        session: &SessionId,
        provider_cfg: &ProviderConfig,
        key: &str,
        model: &ModelInfo,
        mock: Option<MockProvider>,
    ) -> CoreResult<()> {
        if self.runs.lock().unwrap().contains_key(&session.0) {
            return Err(CoreError::InvalidInput(
                "a run is already active in this session".into(),
            ));
        }
        let cancel = Arc::new(CancellationToken::new());
        self.runs
            .lock()
            .unwrap()
            .insert(session.0.clone(), Arc::clone(&cancel));

        let registry = self.build_registry(session);
        let extra = self.build_extra_context(session);
        let settings = self.settings().unwrap_or_default();
        let outputs_dir = self.project_dir(session).join(".daz").join("outputs");

        let provider = match mock {
            Some(m) => AnyProvider::Mock(m),
            None => providers::from_config(provider_cfg, key),
        };

        // Device dispatch: explicit override (tests) wins; otherwise the JVM
        // bridge routes calls to the shell and the answer resolves a oneshot.
        let device: Option<DeviceFn> = match self.device.lock().unwrap().clone() {
            Some(custom) => Some(custom),
            None => {
                let bridge = self.jni_bridge.lock().unwrap().clone();
                bridge.map(|b| -> DeviceFn {
                    Arc::new(move |name, args| {
                        let (tx, rx) = oneshot::channel();
                        let call_id = format!(
                            "dt{}",
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_nanos())
                                .unwrap_or(0)
                        );
                        {
                            let mut pending = PENDING_DEVICE_TOOLS.lock().unwrap();
                            pending
                                .get_or_insert_with(HashMap::new)
                                .insert(call_id.clone(), tx);
                        }
                        let args_json = serde_json::to_string(&args).unwrap_or_default();
                        b.emit_device_tool(&call_id, &name, &args_json);
                        rx
                    })
                })
            }
        };
        let cfg = RunConfig {
            db: Arc::clone(&self.db),
            session: session.clone(),
            provider,
            model: model.clone(),
            registry,
            sink: Arc::clone(&self.sink) as Arc<dyn EventSink>,
            settings,
            system_prompt: daz_agent::prompt::SYSTEM_PROMPT.to_string(),
            extra_context: extra,
            outputs_dir: Some(outputs_dir),
            device,
            cancel: (*cancel).clone(),
        };

        let rt = self.clone();
        let sid = session.clone();
        self.tokio.spawn(async move {
            let _ = run(cfg).await;
            rt.runs.lock().unwrap().remove(&sid.0);
        });
        Ok(())
    }

    pub fn stop_run(&self, session: &SessionId) -> CoreResult<()> {
        if let Some(cancel) = self.runs.lock().unwrap().remove(&session.0) {
            cancel.cancel();
        }
        Ok(())
    }

    pub fn is_running(&self, session: &SessionId) -> bool {
        self.runs.lock().unwrap().contains_key(&session.0)
    }

    // ---- game server ----

    /// Serve the session project on loopback; returns the bound port.
    pub fn start_server(&self, session: &SessionId) -> CoreResult<u16> {
        let mut servers = self.servers.lock().unwrap();
        if let Some(existing) = servers.get(&session.0) {
            return Ok(existing.port);
        }
        let dir = self.project_dir(session);
        let handle = self.tokio.block_on(serve(dir))?;
        let port = handle.port;
        servers.insert(session.0.clone(), handle);
        Ok(port)
    }

    pub fn hot_reload(&self, session: &SessionId) -> CoreResult<usize> {
        let servers = self.servers.lock().unwrap();
        let handle = servers
            .get(&session.0)
            .ok_or_else(|| CoreError::NotFound("server for session".into()))?;
        Ok(handle.hot_apply(r#"{"ops":[{"type":"reload"}]}"#))
    }

    pub fn hot_apply(&self, session: &SessionId, ops_json: &str) -> CoreResult<usize> {
        let servers = self.servers.lock().unwrap();
        let handle = servers
            .get(&session.0)
            .ok_or_else(|| CoreError::NotFound("server for session".into()))?;
        Ok(handle.hot_apply(ops_json))
    }

    pub fn server_port(&self, session: &SessionId) -> Option<u16> {
        self.servers.lock().unwrap().get(&session.0).map(|h| h.port)
    }

    // ---- model fetcher / connection test ----

    pub async fn fetch_models(
        &self,
        cfg: &ProviderConfig,
        key: &str,
    ) -> CoreResult<Vec<ModelInfo>> {
        providers::from_config(cfg, key)
            .list_models()
            .await
            .map_err(|e| CoreError::Provider(e.actionable()))
    }

    pub async fn test_connection(&self, cfg: &ProviderConfig, key: &str) -> CoreResult<String> {
        let provider = providers::from_config(cfg, key);
        let req = ChatRequest {
            model: if cfg.model_id.is_empty() {
                "gpt-4o-mini".into()
            } else {
                cfg.model_id.clone()
            },
            messages: vec![daz_core::context::Msg::User {
                text: "ping".into(),
                images: vec![],
            }],
            tools: vec![],
            max_tokens: Some(8),
            effort: None,
            reasoning: false,
        };
        let out = provider
            .complete(&req)
            .await
            .map_err(|e| CoreError::Provider(e.actionable()))?;
        Ok(out)
    }

    // ---- storage accounting ----

    pub fn session_size(&self, session: &SessionId) -> CoreResult<i64> {
        let size = walk_size(&self.sessions_root().join(&session.0));
        self.db.set_session_size(session, size)?;
        Ok(size)
    }
}

fn walk_size(dir: &Path) -> i64 {
    let mut total = 0i64;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.filter_map(|e| e.ok()) {
            let p = e.path();
            if p.is_dir() {
                total += walk_size(&p);
            } else if let Ok(meta) = e.metadata() {
                total += meta.len() as i64;
            }
        }
    }
    total
}

/// (name, description, schema, title-verb) for every file tool. Schemas are
/// minimal to keep the token cost low.
pub const FILE_TOOLS: [(&str, &str, &str, &str); 15] = [
    (
        "read_file",
        "Read a project file. Whole file by default; use offset_line/limit_lines for big files, char_offset/char_len for minified single-line files.",
        r#"{"type":"object","properties":{"path":{"type":"string"},"offset_line":{"type":"integer"},"limit_lines":{"type":"integer"},"char_offset":{"type":"integer"},"char_len":{"type":"integer"}},"required":["path"]}"#,
        "Read",
    ),
    (
        "write_file",
        "Create or overwrite a file atomically.",
        r#"{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}"#,
        "Write",
    ),
    (
        "edit_lines",
        "Replace lines [start_line, end_line] (1-based, inclusive) with new_text.",
        r#"{"type":"object","properties":{"path":{"type":"string"},"start_line":{"type":"integer"},"end_line":{"type":"integer"},"new_text":{"type":"string"}},"required":["path","start_line","end_line","new_text"]}"#,
        "Edit",
    ),
    (
        "replace",
        "Search/replace exact text in a file.",
        r#"{"type":"object","properties":{"path":{"type":"string"},"search":{"type":"string"},"replace_with":{"type":"string"},"all":{"type":"boolean"}},"required":["path","search","replace_with"]}"#,
        "Replace in",
    ),
    (
        "create_dir",
        "Create a directory.",
        r#"{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}"#,
        "Mkdir",
    ),
    (
        "delete_path",
        "Delete a file or directory.",
        r#"{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}"#,
        "Delete",
    ),
    (
        "move_path",
        "Move/rename a file or directory.",
        r#"{"type":"object","properties":{"from":{"type":"string"},"to":{"type":"string"}},"required":["from","to"]}"#,
        "Move",
    ),
    (
        "copy_path",
        "Copy a file or directory.",
        r#"{"type":"object","properties":{"from":{"type":"string"},"to":{"type":"string"}},"required":["from","to"]}"#,
        "Copy",
    ),
    (
        "list_tree",
        "Compact project tree.",
        r#"{"type":"object","properties":{"max_depth":{"type":"integer"}}}"#,
        "Tree",
    ),
    (
        "grep",
        "Regex search across project files. Returns path:line: text.",
        r#"{"type":"object","properties":{"pattern":{"type":"string"},"glob":{"type":"string"}},"required":["pattern"]}"#,
        "Grep",
    ),
    (
        "glob",
        "List files matching a glob pattern.",
        r#"{"type":"object","properties":{"pattern":{"type":"string"}},"required":["pattern"]}"#,
        "Glob",
    ),
    (
        "diff",
        "Unified diff between two project files.",
        r#"{"type":"object","properties":{"path_a":{"type":"string"},"path_b":{"type":"string"}},"required":["path_a","path_b"]}"#,
        "Diff",
    ),
    (
        "snapshot",
        "Snapshot the whole project (checkpoint).",
        r#"{"type":"object","properties":{"label":{"type":"string"}}}"#,
        "Checkpoint",
    ),
    (
        "restore",
        "Restore the project from a snapshot id.",
        r#"{"type":"object","properties":{"snapshot_id":{"type":"string"}},"required":["snapshot_id"]}"#,
        "Restore",
    ),
    (
        "project_size",
        "Total project size in bytes.",
        r#"{"type":"object"}"#,
        "Size",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;
    use daz_agent::providers::MockTurn;

    fn temp_runtime(tag: &str) -> (PathBuf, Arc<Runtime>) {
        let dir = std::env::temp_dir().join(format!(
            "daz_rt_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        (dir.clone(), Runtime::init(&dir).unwrap())
    }

    #[test]
    fn session_creation_seeds_game_shell() {
        let (_dir, rt) = temp_runtime("shell");
        let s = rt.create_session("neon snake").unwrap();
        let index = rt.project_dir(&s).join("index.html");
        assert!(index.exists());
        let content = std::fs::read_to_string(index).unwrap();
        assert!(content.contains("daz_shell.js"));
        let sessions = rt.list_sessions(false).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, "neon snake");
    }

    #[test]
    fn full_agent_run_through_runtime_api_writes_files_and_streams() {
        let (_dir, rt) = temp_runtime("run");
        let s = rt.create_session("runner").unwrap();
        rt.append_user_message(&s, "make a tiny game").unwrap();

        let mock = MockProvider::new(vec![
            MockTurn::ReasonThenTool {
                reasoning: "writing shell".into(),
                text: "Writing the game.".into(),
                call_id: "r1".into(),
                name: "write_file".into(),
                args: serde_json::json!({"path": "game.js", "content": "console.log('hi')"}),
            },
            MockTurn::Text("Done. Play it.".into()),
        ]);

        // Collect streamed events through the runtime sink.
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        struct TagCollector(Arc<std::sync::Mutex<Vec<String>>>);
        impl daz_agent::loop_runner::EventSink for TagCollector {
            fn emit(&self, kind: daz_core::events::EventKind) {
                self.0.lock().unwrap().push(kind.tag().to_string());
            }
        }
        rt.sink
            .set_listener(Box::new(TagCollector(Arc::clone(&seen))));

        let cfg = ProviderConfig::default();
        let model = ModelInfo::with_defaults("mock-model");
        rt.start_run(&s, &cfg, "", &model, Some(mock)).unwrap();
        // Wait for the run to finish (max 20s).
        for _ in 0..200 {
            if !rt.is_running(&s) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(!rt.is_running(&s), "run must finish");

        assert!(rt.project_dir(&s).join("game.js").exists());
        let tags = seen.lock().unwrap();
        assert!(tags.contains(&"tool_call_started".to_string()));
        assert!(tags.contains(&"tool_call_finished".to_string()));
        assert!(tags.contains(&"run_finished".to_string()));

        // Events also land in the db (single source of truth).
        let events = rt.db.get_events(&s, 0, 1000).unwrap();
        assert!(events.len() > 5);
        let stop = events
            .iter()
            .rev()
            .find(|e| matches!(e.kind, EventKind::RunFinished { .. }));
        assert!(
            matches!(stop.map(|e| &e.kind), Some(EventKind::RunFinished { stop_reason }) if stop_reason == "completed")
        );
    }

    #[test]
    fn device_tool_routes_through_runtime_device_dispatch() {
        let (_dir, rt) = temp_runtime("device");
        let s = rt.create_session("dev").unwrap();
        rt.append_user_message(&s, "take a screenshot").unwrap();

        *rt.device.lock().unwrap() = Some(Arc::new(|name, _args| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            assert_eq!(name, "screenshot");
            std::thread::spawn(move || {
                let _ = tx.send(Ok("[png data]".into()));
            });
            rx
        }));

        let mock = MockProvider::new(vec![
            MockTurn::ReasonThenTool {
                reasoning: String::new(),
                text: String::new(),
                call_id: "d1".into(),
                name: "screenshot".into(),
                args: serde_json::json!({}),
            },
            MockTurn::Text("Screenshot taken.".into()),
        ]);
        let cfg = ProviderConfig::default();
        let model = ModelInfo::with_defaults("mock-model");
        rt.start_run(&s, &cfg, "", &model, Some(mock)).unwrap();
        for _ in 0..200 {
            if !rt.is_running(&s) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let events = rt.db.get_events(&s, 0, 1000).unwrap();
        let got = events.iter().any(|e| match &e.kind {
            EventKind::ToolCallFinished { ok, output, .. } => *ok && output.contains("png data"),
            _ => false,
        });
        assert!(got, "device tool result must reach the log");
    }

    #[test]
    fn stop_run_is_safe_when_nothing_running() {
        let (_dir, rt) = temp_runtime("stop");
        let s = rt.create_session("st").unwrap();
        rt.append_user_message(&s, "go").unwrap();
        // Not started; stop is a no-op that must not error.
        rt.stop_run(&s).unwrap();
        assert!(!rt.is_running(&s));
    }

    #[test]
    fn server_serves_project_and_hot_reload() {
        let (_dir, rt) = temp_runtime("srv");
        let s = rt.create_session("srv").unwrap();
        let port = rt.start_server(&s).unwrap();
        assert!(port > 0);
        assert_eq!(rt.server_port(&s), Some(port));
        // Second call is idempotent.
        assert_eq!(rt.start_server(&s).unwrap(), port);
        assert_eq!(rt.hot_reload(&s).unwrap(), 0, "no browser connected yet");
        let url = format!("http://127.0.0.1:{port}/index.html");
        let body = reqwest::blocking::get(&url).unwrap().text().unwrap();
        assert!(body.contains("daz_shell.js"));
        rt.delete_session(&s).unwrap();
        assert!(rt.server_port(&s).is_none());
    }

    #[test]
    fn settings_roundtrip_through_runtime() {
        let (_dir, rt) = temp_runtime("settings");
        let mut s = rt.settings().unwrap();
        s.motion_scale = 0.5;
        rt.save_settings(&s).unwrap();
        assert_eq!(rt.settings().unwrap().motion_scale, 0.5);
    }
}
