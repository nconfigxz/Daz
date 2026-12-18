use serde::{Deserialize, Serialize};

use crate::db::Db;
use crate::error::CoreResult;

/// Wire style of a BYOK provider.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApiStyle {
    OpenAi,
    Anthropic,
}

/// A configured provider. The API key is deliberately *not* part of this
/// struct: the Android shell stores it in the system Keystore and passes it
/// transiently per call, so it never touches the database, the event log or
/// any serialized settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub style: ApiStyle,
    pub model_id: String,
    pub model_name: String,
    pub custom_headers: Vec<(String, String)>,
    pub timeout_ms: u64,
    pub proxy: Option<String>,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        ProviderConfig {
            id: crate::ids::SessionId::new().0,
            name: "Provider".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            style: ApiStyle::OpenAi,
            model_id: String::new(),
            model_name: String::new(),
            custom_headers: Vec::new(),
            timeout_ms: 120_000,
            proxy: None,
        }
    }
}

impl ProviderConfig {
    /// URL of the models listing endpoint for this provider style.
    pub fn models_url(&self) -> String {
        match self.style {
            ApiStyle::OpenAi => format!("{}/models", self.base_url.trim_end_matches('/')),
            // Anthropic exposes /v1/models; base_url conventionally already
            // ends with /v1 for OpenAI-style bases, so build carefully.
            ApiStyle::Anthropic => {
                let base = self.base_url.trim_end_matches('/');
                if base.ends_with("/v1") {
                    format!("{base}/models")
                } else {
                    format!("{base}/v1/models")
                }
            }
        }
    }
}

/// How model-initiated tool calls are approved.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolPolicy {
    #[default]
    Auto,
    Ask,
    Deny,
}

/// User-adjustable settings with sensible defaults for everything.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AppSettings {
    pub theme: String,
    pub motion_scale: f32,
    pub haptics: bool,
    /// Auto-compaction fires only when the context ring crosses this fraction
    /// of the model's real window.
    pub compaction_threshold: f32,
    pub max_output_cap: Option<u64>,
    pub effort: String,
    pub language: String,
    pub tool_policy: ToolPolicy,
}

impl Default for AppSettings {
    fn default() -> Self {
        AppSettings {
            theme: "dark".to_string(),
            motion_scale: 1.0,
            haptics: true,
            compaction_threshold: 0.85,
            max_output_cap: None,
            effort: "balanced".to_string(),
            language: "en".to_string(),
            tool_policy: ToolPolicy::Auto,
        }
    }
}

pub const SETTINGS_KEY: &str = "settings";

pub fn load_settings(db: &Db) -> CoreResult<AppSettings> {
    match db.get_kv(SETTINGS_KEY)? {
        Some(raw) => Ok(serde_json::from_str(&raw).unwrap_or_default()),
        None => Ok(AppSettings::default()),
    }
}

pub fn save_settings(db: &Db, settings: &AppSettings) -> CoreResult<()> {
    db.set_kv(SETTINGS_KEY, settings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    #[test]
    fn settings_roundtrip_and_defaults() {
        let db = Db::open_in_memory().unwrap();
        let s = load_settings(&db).unwrap();
        assert_eq!(s, AppSettings::default());
        let mut s2 = s.clone();
        s2.compaction_threshold = 0.7;
        s2.tool_policy = ToolPolicy::Ask;
        save_settings(&db, &s2).unwrap();
        assert_eq!(load_settings(&db).unwrap(), s2);
    }

    #[test]
    fn models_url_handles_both_styles() {
        let p = ProviderConfig {
            style: ApiStyle::OpenAi,
            base_url: "https://api.openai.com/v1".into(),
            ..Default::default()
        };
        assert_eq!(p.models_url(), "https://api.openai.com/v1/models");
        let p = ProviderConfig {
            style: ApiStyle::Anthropic,
            base_url: "https://api.anthropic.com".into(),
            ..Default::default()
        };
        assert_eq!(p.models_url(), "https://api.anthropic.com/v1/models");
        let p = ProviderConfig {
            style: ApiStyle::Anthropic,
            base_url: "https://api.anthropic.com/v1".into(),
            ..Default::default()
        };
        assert_eq!(p.models_url(), "https://api.anthropic.com/v1/models");
    }
}
