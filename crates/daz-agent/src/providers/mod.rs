//! Provider abstraction: one enum, three wire styles, zero trait objects.
//! Every provider streams the same neutral [`StreamChunk`] vocabulary so the
//! loop never cares which BYOK endpoint it is talking to.

pub mod anthropic;
pub mod mock;
pub mod openai;

pub use anthropic::AnthropicProvider;
pub use mock::{MockProvider, MockTurn};
pub use openai::OpenAiProvider;

use futures::{Stream, StreamExt};
use std::pin::Pin;

use daz_core::accounting::{ModelInfo, Usage};
use daz_core::config::ProviderConfig;
use daz_core::context::Msg;

#[derive(Debug, Clone)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Msg>,
    pub tools: Vec<ToolDef>,
    pub max_tokens: Option<u32>,
    pub effort: Option<String>,
    /// Whether the model supports extended thinking (from the model fetcher).
    pub reasoning: bool,
}

/// One streamed item from a provider.
#[derive(Debug, Clone)]
pub enum StreamChunk {
    Reasoning(String),
    Text(String),
    ToolCallStart {
        index: usize,
        id: String,
        name: String,
    },
    ToolCallArgsDelta {
        index: usize,
        delta: String,
    },
    ToolCallEnd {
        index: usize,
    },
    Usage(Usage),
    Done {
        finish_reason: Option<String>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("http {status}: {body}")]
    Http { status: u16, body: String },
    #[error("network: {0}")]
    Network(String),
    #[error("response parse: {0}")]
    Parse(String),
}

impl ProviderError {
    /// Retryable with backoff: rate limits, transient 5xx, network drops.
    pub fn is_retryable(&self) -> bool {
        match self {
            ProviderError::Http { status, .. } => *status == 429 || *status >= 500,
            ProviderError::Network(_) => true,
            ProviderError::Parse(_) => false,
        }
    }

    /// Message shown to the user with actionable next steps.
    pub fn actionable(&self) -> String {
        match self {
            ProviderError::Http { status: 401 | 403, .. } => {
                "The provider rejected the API key (401/403). Check the key in Settings > Provider, then test the connection.".to_string()
            }
            ProviderError::Http { status: 404, .. } => {
                "Endpoint or model not found (404). Check the base URL (e.g. https://api.openai.com/v1) and the model ID.".to_string()
            }
            ProviderError::Http { status: 429, .. } => {
                "Rate limited (429). The agent will retry with backoff; if it keeps failing, switch model or reduce effort.".to_string()
            }
            ProviderError::Http { status, body } => {
                format!("Provider returned HTTP {status}. Body: {}", truncate_body(body))
            }
            ProviderError::Network(e) => {
                format!("Network error: {e}. Check connectivity, the base URL, and any proxy in Settings.")
            }
            ProviderError::Parse(e) => format!("Could not parse the provider response: {e}"),
        }
    }
}

fn truncate_body(body: &str) -> String {
    let t: String = body.chars().take(400).collect();
    t.replace('\n', " ")
}

pub type ChunkStream = Pin<Box<dyn Stream<Item = Result<StreamChunk, ProviderError>> + Send>>;

pub enum AnyProvider {
    OpenAi(OpenAiProvider),
    Anthropic(AnthropicProvider),
    Mock(MockProvider),
}

impl AnyProvider {
    pub async fn stream(&self, req: &ChatRequest) -> Result<ChunkStream, ProviderError> {
        match self {
            AnyProvider::OpenAi(p) => p.stream(req).await,
            AnyProvider::Anthropic(p) => p.stream(req).await,
            AnyProvider::Mock(p) => Ok(p.stream(req)),
        }
    }

    /// Non-streaming convenience (compaction, model probing). For real
    /// providers this aggregates the stream; the mock routes through its
    /// separate scripted completions so tests stay deterministic.
    pub async fn complete(&self, req: &ChatRequest) -> Result<String, ProviderError> {
        if let AnyProvider::Mock(p) = self {
            return Ok(p.complete(req));
        }
        let mut s = self.stream(req).await?;
        let mut out = String::new();
        while let Some(item) = s.next().await {
            match item? {
                StreamChunk::Text(t) => out.push_str(&t),
                StreamChunk::Done { .. } => break,
                _ => {}
            }
        }
        Ok(out)
    }

    pub async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        match self {
            AnyProvider::OpenAi(p) => p.list_models().await,
            AnyProvider::Anthropic(p) => p.list_models().await,
            AnyProvider::Mock(p) => Ok(p.list_models()),
        }
    }
}

/// Build the concrete provider for a config; `key` is passed transiently and
/// never stored by the Rust core.
pub fn from_config(cfg: &ProviderConfig, key: &str) -> AnyProvider {
    match cfg.style {
        daz_core::config::ApiStyle::OpenAi => AnyProvider::OpenAi(OpenAiProvider::new(cfg, key)),
        daz_core::config::ApiStyle::Anthropic => {
            AnyProvider::Anthropic(AnthropicProvider::new(cfg, key))
        }
    }
}

pub(crate) fn http_client(cfg: &ProviderConfig) -> reqwest::Client {
    let mut b = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(cfg.timeout_ms.max(5_000)))
        .user_agent(concat!("daz/", env!("CARGO_PKG_VERSION")));
    if let Some(proxy) = &cfg.proxy {
        if let Ok(p) = reqwest::Proxy::all(proxy) {
            b = b.proxy(p);
        }
    }
    b.build().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryability_matrix() {
        let h = |s: u16| ProviderError::Http {
            status: s,
            body: String::new(),
        };
        assert!(h(429).is_retryable());
        assert!(h(500).is_retryable());
        assert!(h(503).is_retryable());
        assert!(!h(400).is_retryable());
        assert!(!h(401).is_retryable());
        assert!(ProviderError::Network("timeout".into()).is_retryable());
        assert!(!ProviderError::Parse("bad".into()).is_retryable());
    }

    #[test]
    fn actionable_messages_are_useful() {
        let m = ProviderError::Http {
            status: 401,
            body: "".into(),
        }
        .actionable();
        assert!(m.contains("API key"));
        let m = ProviderError::Http {
            status: 404,
            body: "".into(),
        }
        .actionable();
        assert!(m.contains("base URL"));
    }
}
