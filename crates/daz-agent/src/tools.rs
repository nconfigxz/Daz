//! Tool registry: plugin-style, so tools are added without touching the
//! loop. Groups load on demand through the `tool_search`/`tool_enable`
//! meta-tools to keep token cost low; device tools dispatch to the Android
//! shell (screenshot, play-the-game, ask-user, orientation, ...).
//!
//! Interior mutability everywhere: a registry is shared as `Arc` and tools
//! (including the meta-tools) can be registered after wrapping.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use serde_json::Value;

/// A synchronous host-side tool implementation (file ops, search, ...).
pub type HostFn = Arc<dyn Fn(&Value) -> Result<String, String> + Send + Sync>;

/// Title generator producing a short human/model-readable action label per
/// call ("Writing index.html"), shown in the chat as the tool card header.
pub type TitleFn = Arc<dyn Fn(&Value) -> String + Send + Sync>;

#[derive(Clone)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub group: &'static str,
    pub device: bool,
    pub title: TitleFn,
}

pub struct ToolRegistry {
    tools: RwLock<HashMap<String, ToolDef>>,
    host: RwLock<HashMap<String, HostFn>>,
    enabled_groups: RwLock<HashSet<String>>,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        ToolRegistry {
            tools: RwLock::new(HashMap::new()),
            host: RwLock::new(HashMap::new()),
            enabled_groups: RwLock::new(HashSet::from(["files".to_string(), "meta".to_string()])),
        }
    }

    /// Register the on-demand tool-group meta-tools. Call on an `Arc` after
    /// wrapping; the agent starts with only `files` + `meta` enabled so each
    /// turn's schema block stays small, and the model loads more as needed.
    pub fn register_meta_tools(self: &Arc<Self>) {
        let search_reg = Arc::clone(self);
        self.register_host(
            ToolDef {
                name: "tool_search".into(),
                description: "Find tools by keyword. Call before assuming a tool is missing."
                    .into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {"query": {"type": "string", "description": "keyword"}},
                    "required": ["query"]
                }),
                group: "meta",
                device: false,
                title: Arc::new(|args| {
                    format!(
                        "Searching tools: {}",
                        args.get("query").and_then(|v| v.as_str()).unwrap_or("")
                    )
                }),
            },
            Arc::new(move |args| {
                let q = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
                Ok(search_reg.search(q))
            }),
        );
        let enable_reg = Arc::clone(self);
        self.register_host(
            ToolDef {
                name: "tool_enable".into(),
                description: "Enable a tool group discovered by tool_search (e.g. game, browser, linux, mcp).".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {"group": {"type": "string"}},
                    "required": ["group"]
                }),
                group: "meta",
                device: false,
                title: Arc::new(|args| {
                    format!(
                        "Enabling tools: {}",
                        args.get("group").and_then(|v| v.as_str()).unwrap_or("")
                    )
                }),
            },
            Arc::new(move |args| {
                let g = args.get("group").and_then(|v| v.as_str()).unwrap_or("");
                if g.is_empty() {
                    return Err("group required".into());
                }
                enable_reg.enable_group(g);
                Ok(format!("enabled group {g}"))
            }),
        );
    }

    pub fn register_host(&self, def: ToolDef, f: HostFn) {
        self.host.write().unwrap().insert(def.name.clone(), f);
        self.tools.write().unwrap().insert(def.name.clone(), def);
    }

    pub fn register_device(&self, def: ToolDef) {
        self.tools.write().unwrap().insert(def.name.clone(), def);
    }

    /// Meta-tool: substring search over name + description of ALL tools.
    pub fn search(&self, query: &str) -> String {
        let q = query.to_lowercase();
        let enabled = self.enabled_groups.read().unwrap();
        let mut lines = Vec::new();
        for t in self.tools.read().unwrap().values() {
            let on = enabled.contains(t.group);
            if q.is_empty()
                || t.name.to_lowercase().contains(&q)
                || t.description.to_lowercase().contains(&q)
            {
                lines.push(format!(
                    "- {} (group: {}, {}): {}",
                    t.name,
                    t.group,
                    if on { "enabled" } else { "disabled" },
                    t.description
                ));
            }
        }
        lines.sort();
        let mut out = lines.join("\n");
        out.push_str(
            "\nEnable a group with tool_enable(group). Disabled tools return an error if called.",
        );
        out
    }

    pub fn enable_group(&self, group: &str) {
        self.enabled_groups
            .write()
            .unwrap()
            .insert(group.to_string());
    }

    pub fn disable_group(&self, group: &str) {
        self.enabled_groups.write().unwrap().remove(group);
    }

    pub fn is_enabled(&self, name: &str) -> bool {
        self.tools
            .read()
            .unwrap()
            .get(name)
            .map(|t| self.enabled_groups.read().unwrap().contains(t.group))
            .unwrap_or(false)
    }

    pub fn is_device(&self, name: &str) -> bool {
        self.tools
            .read()
            .unwrap()
            .get(name)
            .map(|t| t.device)
            .unwrap_or(false)
    }

    pub fn known(&self, name: &str) -> bool {
        self.tools.read().unwrap().contains_key(name)
    }

    pub fn title_for(&self, name: &str, args: &Value) -> String {
        self.tools
            .read()
            .unwrap()
            .get(name)
            .map(|t| (t.title)(args))
            .unwrap_or_else(|| name.to_string())
    }

    /// Wire schemas for every enabled tool, sorted by name for prompt-cache
    /// stability (stable prefix first).
    pub fn schemas(&self) -> Vec<crate::providers::ToolDef> {
        let enabled = self.enabled_groups.read().unwrap().clone();
        let mut defs: Vec<ToolDef> = self
            .tools
            .read()
            .unwrap()
            .values()
            .filter(|t| enabled.contains(t.group))
            .cloned()
            .collect();
        defs.sort_by(|a, b| a.name.cmp(&b.name));
        defs.iter()
            .map(|t| crate::providers::ToolDef {
                name: t.name.clone(),
                description: t.description.clone(),
                parameters: t.parameters.clone(),
            })
            .collect()
    }

    /// Execute a host tool. Returns Err for device tools and unknown tools
    /// with an actionable message for the model.
    pub fn call_host(&self, name: &str, args: &Value) -> Result<String, String> {
        let def = {
            let tools = self.tools.read().unwrap();
            tools.get(name).cloned().ok_or_else(|| {
                format!("Unknown tool '{name}'. Use tool_search to discover tools.")
            })?
        };
        if def.device {
            return Err(format!(
                "'{name}' runs on the device and is dispatched by the app; it is not callable here."
            ));
        }
        if !self.enabled_groups.read().unwrap().contains(def.group) {
            return Err(format!(
                "'{name}' belongs to the disabled group '{}'. Enable it with tool_enable.",
                def.group
            ));
        }
        let f = self
            .host
            .read()
            .unwrap()
            .get(name)
            .cloned()
            .ok_or_else(|| format!("Tool '{name}' has no host implementation registered."))?;
        f(args)
    }

    pub fn groups(&self) -> Vec<String> {
        let mut g: Vec<String> = self
            .tools
            .read()
            .unwrap()
            .values()
            .map(|t| t.group.to_string())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        g.sort();
        g
    }

    /// All registered tool groups with their enabled state.
    pub fn group_states(&self) -> Vec<(String, bool)> {
        let enabled = self.enabled_groups.read().unwrap();
        self.tools
            .read()
            .unwrap()
            .values()
            .map(|t| t.group.to_string())
            .collect::<HashSet<_>>()
            .into_iter()
            .map(|g| {
                let on = enabled.contains(&g);
                (g, on)
            })
            .collect()
    }
}

/// Convenience constructor for the common shape: title = "<verb> <path>".
pub fn path_title(_name: &str, verb: &str) -> TitleFn {
    title_str("path", verb)
}

fn title_str(key: &str, fallback: &str) -> TitleFn {
    let key = key.to_string();
    let fallback = fallback.to_string();
    Arc::new(move |args: &Value| {
        args.get(&key)
            .and_then(|v| v.as_str())
            .map(|s| format!("{fallback} {s}"))
            .unwrap_or_else(|| fallback.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn def(name: &str, group: &'static str, device: bool) -> ToolDef {
        ToolDef {
            name: name.to_string(),
            description: format!("{name} tool"),
            parameters: json!({"type": "object"}),
            group,
            device,
            title: path_title(name, "Run"),
        }
    }

    #[test]
    fn host_call_roundtrip_and_errors() {
        let reg = ToolRegistry::new();
        let calls = AtomicUsize::new(0);
        reg.register_host(
            def("write_file", "files", false),
            Arc::new(move |_args| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok("ok".to_string())
            }),
        );
        reg.register_device(def("screenshot", "game", true));

        assert_eq!(reg.call_host("write_file", &json!({})).unwrap(), "ok");
        assert!(reg.call_host("screenshot", &json!({})).is_err());
        assert!(reg.call_host("missing", &json!({})).is_err());

        reg.disable_group("files");
        assert!(reg.call_host("write_file", &json!({})).is_err());
        reg.enable_group("files");
        assert!(reg.call_host("write_file", &json!({})).is_ok());
    }

    #[test]
    fn meta_tools_search_and_enable() {
        let reg = Arc::new(ToolRegistry::new());
        reg.register_device(def("screenshot", "game", true));
        reg.register_meta_tools();
        // game group starts disabled; tool_search sees it anyway.
        let found = reg
            .call_host("tool_search", &json!({"query": "screenshot"}))
            .unwrap();
        assert!(found.contains("screenshot"));
        assert!(found.contains("disabled"));
        reg.call_host("tool_enable", &json!({"group": "game"}))
            .unwrap();
        assert!(reg.is_enabled("screenshot"));
        assert!(reg.schemas().iter().any(|s| s.name == "screenshot"));
    }

    #[test]
    fn search_finds_and_reports_state() {
        let reg = ToolRegistry::new();
        reg.register_host(def("grep", "files", false), Arc::new(|_| Ok(String::new())));
        reg.register_device(def("play_game", "game", true));
        let hits = reg.search("grep");
        assert!(hits.contains("grep tool"));
        assert!(hits.contains("enabled"));
        let game = reg.search("play");
        assert!(game.contains("play_game"));
    }

    #[test]
    fn schemas_sorted_for_cache_stability() {
        let reg = ToolRegistry::new();
        for n in ["zebra", "alpha", "mid"] {
            reg.register_host(def(n, "files", false), Arc::new(|_| Ok(String::new())));
        }
        let schemas = reg.schemas();
        let names: Vec<&str> = schemas.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "mid", "zebra"]);
    }

    #[test]
    fn titles_render_args() {
        let reg = ToolRegistry::new();
        reg.register_host(
            def("write_file", "files", false),
            Arc::new(|_| Ok(String::new())),
        );
        assert_eq!(
            reg.title_for("write_file", &json!({"path": "index.html"})),
            "Run index.html"
        );
        assert_eq!(reg.title_for("missing", &json!({})), "missing");
    }
}
