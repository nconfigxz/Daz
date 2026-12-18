//! Device tool definitions: everything the model needs that must run on the
//! Android side (screen, touch, sensors, user questions). The Android shell
//! dispatches them through the bridge; results come back via the runtime.
//!
//! The DOM engine lives here conceptually too: `get_dom` asks the WebView
//! for visible text, element positions and interactive elements so
//! non-vision models can still "see" the game.

use std::sync::Arc;

use daz_agent::tools::{path_title, ToolDef, ToolRegistry};

fn def(name: &str, desc: &str, schema: &str, group: &'static str, title_verb: &str) -> ToolDef {
    ToolDef {
        name: name.to_string(),
        description: desc.to_string(),
        parameters: serde_json::from_str(schema).expect("valid schema"),
        group,
        device: true,
        title: path_title(name, title_verb),
    }
}

/// Register every device tool on the shared registry. Schemas stay minimal.
pub fn register_device_tools(reg: &Arc<ToolRegistry>) {
    reg.register_device(def(
        "screenshot",
        "Capture the current game view as an image (vision models see it).",
        r#"{"type":"object","properties":{"scale":{"type":"number","description":"0.1-1.0 downscale for token budget"}}}"#,
        "game",
        "Screenshot",
    ));
    reg.register_device(def(
        "play",
        "Interact with the game: tap, drag, swipe, or press keys. Multitouch supported via sequential actions with small waits.",
        r#"{"type":"object","properties":{"actions":{"type":"array","items":{"type":"object","properties":{"kind":{"type":"string","enum":["tap","drag","swipe","key","wait"]},"x":{"type":"number"},"y":{"type":"number"},"x2":{"type":"number"},"y2":{"type":"number"},"key":{"type":"string"},"ms":{"type":"integer"}},"required":["kind"]}}},"required":["actions"]}"#,
        "game",
        "Play",
    ));
    reg.register_device(def(
        "get_dom",
        "Text snapshot of the game view for non-vision models: visible text, element positions, buttons/inputs/canvas hit regions with stable ids and roles.",
        r#"{"type":"object","properties":{"max_chars":{"type":"integer"}}}"#,
        "game",
        "Read screen",
    ));
    reg.register_device(def(
        "console_logs",
        "Fetch recent WebView console output and JS errors/warnings.",
        r#"{"type":"object","properties":{"limit":{"type":"integer"}}}"#,
        "game",
        "Console",
    ));
    reg.register_device(def(
        "perf_stats",
        "FPS, frame time, memory and WebView GPU stats of the game view.",
        r#"{"type":"object"}"#,
        "game",
        "Perf",
    ));
    reg.register_device(def(
        "set_orientation",
        "Set game orientation (landscape or portrait) with a smooth transition.",
        r#"{"type":"object","properties":{"landscape":{"type":"boolean"}},"required":["landscape"]}"#,
        "game",
        "Rotate to",
    ));
    reg.register_device(def(
        "reload_game",
        "Reload the game view (state-preserving hot-apply is preferred).",
        r#"{"type":"object"}"#,
        "game",
        "Reload game",
    ));
    reg.register_device(def(
        "ask_user",
        "Ask the user a blocking question with options. Use ONLY when truly stuck.",
        r#"{"type":"object","properties":{"question":{"type":"string"},"options":{"type":"array","items":{"type":"string"}}},"required":["question"]}"#,
        "device",
        "Ask",
    ));
    reg.register_device(def(
        "notify",
        "Send a user notification (progress or completion) while running in background.",
        r#"{"type":"object","properties":{"title":{"type":"string"},"text":{"type":"string"}},"required":["title","text"]}"#,
        "device",
        "Notify",
    ));
    reg.register_device(def(
        "linux_exec",
        "Run a command in the session's built-in Linux runtime (start it first with linux_start).",
        r#"{"type":"object","properties":{"cmd":{"type":"string"},"timeout_ms":{"type":"integer"}},"required":["cmd"]}"#,
        "linux",
        "Linux",
    ));
    reg.register_device(def(
        "linux_start",
        "Start the built-in Linux runtime for this session (no download; init is per-session).",
        r#"{"type":"object"}"#,
        "linux",
        "Start Linux",
    ));
    reg.register_device(def(
        "linux_status",
        "Report which Linux mode is active (proot rootfs or embedded Rust-native) and its capabilities.",
        r#"{"type":"object"}"#,
        "linux",
        "Linux status",
    ));
    reg.register_device(def(
        "browser_navigate",
        "Navigate the built-in browser (user-visible only when toggled) and return the DOM-text snapshot.",
        r#"{"type":"object","properties":{"url":{"type":"string"}},"required":["url"]}"#,
        "browser",
        "Browse",
    ));
    reg.register_device(def(
        "browser_act",
        "Act in the built-in browser: click, type, scroll, wait, or extract text.",
        r#"{"type":"object","properties":{"action":{"type":"string","enum":["click","type","scroll","wait","extract","screenshot"]},"selector":{"type":"string"},"text":{"type":"string"},"ms":{"type":"integer"}},"required":["action"]}"#,
        "browser",
        "Browser",
    ));
}
