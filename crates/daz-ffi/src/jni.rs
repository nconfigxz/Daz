//! Thin JNI surface. Every exported symbol is `Java_dev_daz_app_CoreNative_*`.
//!
//! Design rules:
//! - JSON-string boundary: all payloads are UTF-8 strings, so the bridge
//!   never mirrors complex structures in Java.
//! - The JVM callback object is held as a `GlobalRef`; worker threads attach
//!   on demand; a dropped callback or JNI hiccup never panics across the
//!   boundary (failures degrade to tracing warnings).
//! - The Rust `Runtime` lives in a `Box<Arc<Runtime>>` addressed by the
//!   `handle: jlong` the shell passes back on every call.

use std::sync::Arc;

use jni::objects::{GlobalRef, JClass, JMethodID, JObject, JString, JValue};
use jni::{JNIEnv, JavaVM};

use daz_core::accounting::ModelInfo;
use daz_core::config::ProviderConfig;
use daz_core::error::{CoreError, CoreResult};
use daz_core::events::EventKind;
use daz_core::ids::SessionId;

use crate::runtime::Runtime;

/// The callback interface the Android shell implements
/// (`dev.daz.app.native.CoreBridge`):
/// - `void onEvent(String json)`
/// - `void onResult(String reqId, boolean ok, String json)`
pub struct JniBridge {
    pub jvm: JavaVM,
    pub callback: GlobalRef,
    pub on_event: JMethodID,
    pub on_result: JMethodID,
    pub on_device_tool: JMethodID,
}

impl JniBridge {
    fn call(&self, f: impl FnOnce(&mut JNIEnv) -> jni::errors::Result<()>) {
        match self.jvm.attach_current_thread() {
            Ok(mut guard) => {
                let env: &mut JNIEnv = &mut guard;
                if let Err(e) = f(env) {
                    tracing::warn!("JNI callback failed: {e}");
                }
            }
            Err(e) => tracing::warn!("JNI attach failed: {e}"),
        }
    }

    pub fn emit_event(&self, kind: &EventKind) {
        let json = match serde_json::to_string(kind) {
            Ok(j) => j,
            Err(_) => return,
        };
        self.call(|env| {
            let s = env.new_string(&json)?;
            unsafe {
                env.call_method_unchecked(
                    self.callback.as_obj(),
                    self.on_event,
                    jni::signature::ReturnType::Primitive(jni::signature::Primitive::Void),
                    &[JValue::Object(&s).as_jni()],
                )?;
            }
            Ok(())
        });
    }

    pub fn emit_result(&self, req_id: &str, ok: bool, json: &str) {
        self.call(|env| {
            let jid = env.new_string(req_id)?;
            let jjson = env.new_string(json)?;
            unsafe {
                env.call_method_unchecked(
                    self.callback.as_obj(),
                    self.on_result,
                    jni::signature::ReturnType::Primitive(jni::signature::Primitive::Void),
                    &[
                        JValue::Object(&jid).as_jni(),
                        JValue::Bool(ok as u8).as_jni(),
                        JValue::Object(&jjson).as_jni(),
                    ],
                )?;
            }
            Ok(())
        });
    }

    /// Hand a device tool call to the shell; the answer comes back through
    /// `nativeDeviceToolResult(callId, ok, output)`.
    pub fn emit_device_tool(&self, call_id: &str, name: &str, args_json: &str) {
        self.call(|env| {
            let jid = env.new_string(call_id)?;
            let jname = env.new_string(name)?;
            let jargs = env.new_string(args_json)?;
            unsafe {
                env.call_method_unchecked(
                    self.callback.as_obj(),
                    self.on_device_tool,
                    jni::signature::ReturnType::Primitive(jni::signature::Primitive::Void),
                    &[
                        JValue::Object(&jid).as_jni(),
                        JValue::Object(&jname).as_jni(),
                        JValue::Object(&jargs).as_jni(),
                    ],
                )?;
            }
            Ok(())
        });
    }
}

/// EventSink adapter: forwards loop events to the JVM callback.
pub struct EventForwarder {
    pub bridge: Arc<JniBridge>,
}

impl daz_agent::loop_runner::EventSink for EventForwarder {
    fn emit(&self, kind: EventKind) {
        self.bridge.emit_event(&kind);
    }
}

fn env_str(env: &mut JNIEnv, s: &JString) -> String {
    env.get_string(s)
        .map(|j| j.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn with_runtime<F, R>(handle: i64, f: F) -> Option<R>
where
    F: FnOnce(&Arc<Runtime>) -> R,
{
    if handle == 0 {
        return None;
    }
    let rt = unsafe { &*(handle as *const Arc<Runtime>) };
    Some(f(rt))
}

fn result_json_owned(res: &CoreResult<String>) -> (bool, String) {
    match res {
        Ok(v) => (true, v.clone()),
        Err(e) => (
            false,
            serde_json::json!({ "error": e.to_string() }).to_string(),
        ),
    }
}

// ---------------------------------------------------------------------------
// Exported functions
// ---------------------------------------------------------------------------

/// long init(String dataDir)
#[no_mangle]
pub extern "system" fn Java_dev_daz_app_CoreNative_nativeInit<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    data_dir: JString<'local>,
) -> i64 {
    let dir = env_str(&mut env, &data_dir);
    match Runtime::init(std::path::Path::new(&dir)) {
        Ok(rt) => {
            // Structured file logging; nothing leaves the device.
            let file_appender = tracing_appender::rolling::daily(&dir, "daz.log");
            tracing_subscriber::fmt()
                .with_writer(file_appender)
                .with_env_filter("info")
                .try_init()
                .ok();
            Box::into_raw(Box::new(rt)) as i64
        }
        Err(_) => 0,
    }
}

/// void setBridge(long handle, CoreBridge callback)
#[no_mangle]
pub extern "system" fn Java_dev_daz_app_CoreNative_nativeSetBridge<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: i64,
    callback: JObject<'local>,
) {
    let built: Option<Arc<JniBridge>> = (|| {
        let jvm = env.get_java_vm().ok()?;
        let global = env.new_global_ref(&callback).ok()?;
        let cls = env.get_object_class(&callback).ok()?;
        let on_event = env
            .get_method_id(&cls, "onEvent", "(Ljava/lang/String;)V")
            .ok()?;
        let on_result = env
            .get_method_id(&cls, "onResult", "(Ljava/lang/String;ZLjava/lang/String;)V")
            .ok()?;
        let on_device_tool = env
            .get_method_id(
                &cls,
                "onDeviceTool",
                "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
            )
            .ok()?;
        Some(Arc::new(JniBridge {
            jvm,
            callback: global,
            on_event,
            on_result,
            on_device_tool,
        }))
    })();
    with_runtime(handle, |rt| {
        *rt.jni_bridge.lock().unwrap() = built;
    });
}

/// String createSession(long handle, String title)
#[no_mangle]
pub extern "system" fn Java_dev_daz_app_CoreNative_nativeCreateSession<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: i64,
    title: JString<'local>,
) -> JString<'local> {
    let title = env_str(&mut env, &title);
    let result = with_runtime(handle, |rt| rt.create_session(&title).map(|s| s.0))
        .unwrap_or_else(|| Err(CoreError::Other("runtime handle is null".into())));
    let json = match result {
        Ok(id) => id,
        Err(e) => format!("error: {e}"),
    };
    env.new_string(&json).unwrap_or_else(|_| JString::default())
}

/// String callSync(long handle, String op, String payload)
///
/// Single synchronized entry point for fast, local UI operations. Network
/// work goes through callAsync with results on the bridge.
#[no_mangle]
pub extern "system" fn Java_dev_daz_app_CoreNative_nativeCallSync<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: i64,
    op: JString<'local>,
    payload: JString<'local>,
) -> JString<'local> {
    let op = env_str(&mut env, &op);
    let payload = env_str(&mut env, &payload);
    let result = with_runtime(handle, |rt| sync_dispatch(rt, &op, &payload))
        .unwrap_or_else(|| Err(CoreError::Other("runtime handle is null".into())));
    let (_, json) = result_json_owned(&result);
    env.new_string(&json).unwrap_or_else(|_| JString::default())
}

/// void callAsync(long handle, String reqId, String op, String payload)
///
/// Runs on the tokio runtime (network ops: fetch models, test connection,
/// run agent). Results arrive on the bridge as `onResult(reqId, ok, json)`.
#[no_mangle]
pub extern "system" fn Java_dev_daz_app_CoreNative_nativeCallAsync<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: i64,
    req_id: JString<'local>,
    op: JString<'local>,
    payload: JString<'local>,
) {
    let req_id = env_str(&mut env, &req_id);
    let op = env_str(&mut env, &op);
    let payload = env_str(&mut env, &payload);
    with_runtime(handle, |rt| {
        let rt = Arc::clone(rt);
        let handle2 = Arc::clone(&rt);
        handle2.tokio.spawn(async move {
            let result = async_dispatch(&rt, &op, &payload).await;
            let (ok, json) = result_json_owned(&result);
            if let Some(bridge) = rt.jni_bridge.lock().unwrap().clone() {
                bridge.emit_result(&req_id, ok, &json);
            }
        });
    });
}

/// void deviceToolResult(String callId, boolean ok, String output)
///
/// The shell answers a device-tool dispatch that the agent loop awaited.
#[no_mangle]
pub extern "system" fn Java_dev_daz_app_CoreNative_nativeDeviceToolResult<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    call_id: JString<'local>,
    ok: u8,
    output: JString<'local>,
) {
    let call_id = env_str(&mut env, &call_id);
    let output = env_str(&mut env, &output);
    crate::runtime::resolve_device_tool(&call_id, ok != 0, output);
}

/// void shutdown(long handle)
///
/// The tokio runtime lives for the whole process on Android; this drops the
/// handle so the Runtime itself can be freed when the JVM side releases it.
#[no_mangle]
pub extern "system" fn Java_dev_daz_app_CoreNative_nativeShutdown<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: i64,
) {
    with_runtime(handle, |rt| {
        let _ = Arc::clone(rt);
    });
}

// ---------------------------------------------------------------------------
// Dispatch tables
// ---------------------------------------------------------------------------

fn sync_dispatch(rt: &Arc<Runtime>, op: &str, payload: &str) -> CoreResult<String> {
    let args: serde_json::Value = serde_json::from_str(payload).unwrap_or(serde_json::json!({}));
    let session = args
        .get("session_id")
        .and_then(|v| v.as_str())
        .map(SessionId::from);
    match op {
        "create_session" => {
            let title = args
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("Untitled");
            rt.create_session(title)
                .and_then(|s| serde_json::to_string(&s.0).map_err(Into::into))
        }
        "list_sessions" => {
            let include_archived = args
                .get("include_archived")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            rt.list_sessions(include_archived)
                .and_then(|v| serde_json::to_string(&v).map_err(Into::into))
        }
        "get_events" => {
            let s = session.ok_or_else(|| CoreError::InvalidInput("session_id required".into()))?;
            let from = args.get("from_seq").and_then(|v| v.as_u64()).unwrap_or(0);
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(2000) as u32;
            rt.get_events_json(&s, from, limit)
        }
        "append_user_message" => {
            let s = session.ok_or_else(|| CoreError::InvalidInput("session_id required".into()))?;
            let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
            rt.append_user_message(&s, text).map(|_| "{}".into())
        }
        "rename_session" => {
            let s = session.ok_or_else(|| CoreError::InvalidInput("session_id required".into()))?;
            let title = args
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("Untitled");
            rt.rename_session(&s, title).map(|_| "{}".into())
        }
        "set_session_flags" => {
            let s = session.ok_or_else(|| CoreError::InvalidInput("session_id required".into()))?;
            rt.set_session_flags(
                &s,
                args.get("pinned")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                args.get("archived")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            )
            .map(|_| "{}".into())
        }
        "delete_session" => {
            let s = session.ok_or_else(|| CoreError::InvalidInput("session_id required".into()))?;
            rt.delete_session(&s).map(|_| "{}".into())
        }
        "session_size" => {
            let s = session.ok_or_else(|| CoreError::InvalidInput("session_id required".into()))?;
            rt.session_size(&s)
                .and_then(|v| serde_json::to_string(&v).map_err(Into::into))
        }
        "get_settings" => rt
            .settings()
            .and_then(|s| serde_json::to_string(&s).map_err(Into::into)),
        "save_settings" => {
            let s: daz_core::config::AppSettings = serde_json::from_value(args)?;
            rt.save_settings(&s).map(|_| "{}".into())
        }
        "start_server" => {
            let s = session.ok_or_else(|| CoreError::InvalidInput("session_id required".into()))?;
            rt.start_server(&s)
                .and_then(|p| serde_json::to_string(&p).map_err(Into::into))
        }
        "hot_reload" => {
            let s = session.ok_or_else(|| CoreError::InvalidInput("session_id required".into()))?;
            rt.hot_reload(&s)
                .and_then(|n| serde_json::to_string(&n).map_err(Into::into))
        }
        "stop_run" => {
            let s = session.ok_or_else(|| CoreError::InvalidInput("session_id required".into()))?;
            rt.stop_run(&s).map(|_| "{}".into())
        }
        "is_running" => {
            let s = session.ok_or_else(|| CoreError::InvalidInput("session_id required".into()))?;
            serde_json::to_string(&rt.is_running(&s)).map_err(Into::into)
        }
        "project_dir" => {
            let s = session.ok_or_else(|| CoreError::InvalidInput("session_id required".into()))?;
            serde_json::to_string(&rt.project_dir(&s)).map_err(Into::into)
        }
        _ => Err(CoreError::InvalidInput(format!("unknown sync op: {op}"))),
    }
}

async fn async_dispatch(rt: &Arc<Runtime>, op: &str, payload: &str) -> CoreResult<String> {
    let args: serde_json::Value = serde_json::from_str(payload).unwrap_or(serde_json::json!({}));
    match op {
        "configure_provider" => {
            let cfg: ProviderConfig = serde_json::from_value(
                args.get("provider")
                    .cloned()
                    .unwrap_or(serde_json::json!({})),
            )?;
            // Everything except the key is stored; the key lives in the
            // Android Keystore and is passed transiently per call.
            rt.db.set_kv("provider", &cfg)?;
            serde_json::to_string(&cfg).map_err(Into::into)
        }
        "get_provider" => {
            let raw = rt.db.get_kv("provider")?;
            Ok(raw.unwrap_or_else(|| "null".into()))
        }
        "fetch_models" => {
            let cfg: ProviderConfig = serde_json::from_value(
                args.get("provider")
                    .cloned()
                    .unwrap_or(serde_json::json!({})),
            )?;
            let key = args.get("api_key").and_then(|v| v.as_str()).unwrap_or("");
            let models = rt.fetch_models(&cfg, key).await?;
            serde_json::to_string(&models).map_err(Into::into)
        }
        "test_connection" => {
            let cfg: ProviderConfig = serde_json::from_value(
                args.get("provider")
                    .cloned()
                    .unwrap_or(serde_json::json!({})),
            )?;
            let key = args.get("api_key").and_then(|v| v.as_str()).unwrap_or("");
            let out = rt.test_connection(&cfg, key).await?;
            serde_json::to_string(&out).map_err(Into::into)
        }
        "run_agent" => {
            let session = SessionId::from(
                args.get("session_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
            );
            let cfg: ProviderConfig = serde_json::from_value(
                args.get("provider")
                    .cloned()
                    .unwrap_or(serde_json::json!({})),
            )?;
            let key = args
                .get("api_key")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let model: ModelInfo = serde_json::from_value(
                args.get("model").cloned().unwrap_or(serde_json::json!({})),
            )?;
            // Run events stream to the JVM bridge while the run is active.
            if let Some(bridge) = rt.jni_bridge.lock().unwrap().clone() {
                rt.sink.set_listener(Box::new(EventForwarder { bridge }));
            }
            rt.start_run(&session, &cfg, &key, &model, None)?;
            Ok(r#"{"started":true}"#.into())
        }
        _ => Err(CoreError::InvalidInput(format!("unknown async op: {op}"))),
    }
}
