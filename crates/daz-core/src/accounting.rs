use serde::{Deserialize, Serialize};

/// Everything the app needs to know about a model. Populated automatically by
/// the provider model fetcher, manually overridable for anything missing.
/// Drives the context ring, effort selector, vision vs text-only mode and
/// output token limits.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub context_window: u64,
    pub max_output: u64,
    pub supports_tools: bool,
    pub supports_vision: bool,
    pub supports_reasoning: bool,
    pub effort_levels: Vec<String>,
    pub input_price_per_mtok: Option<f64>,
    pub output_price_per_mtok: Option<f64>,
}

impl ModelInfo {
    pub fn with_defaults(id: &str) -> Self {
        ModelInfo {
            id: id.to_string(),
            name: id.to_string(),
            context_window: 128_000,
            max_output: 8_192,
            supports_tools: true,
            supports_vision: false,
            supports_reasoning: false,
            effort_levels: vec!["low".into(), "balanced".into(), "high".into()],
            input_price_per_mtok: None,
            output_price_per_mtok: None,
        }
    }
}

/// Token usage of a single provider call.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
}

/// Cumulative usage + cost accounting per session (and globally).
#[derive(Debug, Default)]
pub struct UsageTracker {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub calls: u64,
    pub cost_usd: f64,
}

impl UsageTracker {
    /// Record one call's usage. Cached input is billed by many providers at a
    /// discount; we conservatively count it as free (documented limitation).
    pub fn record(&mut self, usage: Usage, model: &ModelInfo) {
        self.input_tokens += usage.input_tokens;
        self.output_tokens += usage.output_tokens;
        self.cached_tokens += usage.cached_tokens;
        self.calls += 1;
        let in_price = model.input_price_per_mtok.unwrap_or(0.0);
        let out_price = model.output_price_per_mtok.unwrap_or(0.0);
        self.cost_usd += (usage.input_tokens as f64 / 1_000_000.0) * in_price
            + (usage.output_tokens as f64 / 1_000_000.0) * out_price;
    }

    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }
}

/// Fraction (0.0–1.0) of the selected model's real context window in use.
/// The context ring in the composer renders exactly this; auto-compaction
/// triggers only when it crosses the configured threshold.
pub fn ring_percent(used_tokens: u64, context_window: u64) -> f32 {
    if context_window == 0 {
        return 0.0;
    }
    ((used_tokens as f64 / context_window as f64) * 100.0).clamp(0.0, 100.0) as f32 / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> ModelInfo {
        ModelInfo {
            id: "test".into(),
            name: "Test".into(),
            context_window: 200_000,
            max_output: 8_192,
            supports_tools: true,
            supports_vision: true,
            supports_reasoning: true,
            effort_levels: vec!["low".into(), "high".into()],
            input_price_per_mtok: Some(3.0),
            output_price_per_mtok: Some(15.0),
        }
    }

    #[test]
    fn cost_math() {
        let mut t = UsageTracker::default();
        t.record(
            Usage {
                input_tokens: 1_000_000,
                output_tokens: 100_000,
                cached_tokens: 0,
            },
            &model(),
        );
        assert!((t.cost_usd - (3.0 + 1.5)).abs() < 1e-9);
        assert_eq!(t.total_tokens(), 1_100_000);
        assert_eq!(t.calls, 1);
    }

    #[test]
    fn ring_scaling() {
        assert_eq!(ring_percent(100_000, 200_000), 0.5);
        assert_eq!(ring_percent(100_000, 400_000), 0.25);
        assert_eq!(ring_percent(50_000, 1_000_000), 0.05);
        assert_eq!(ring_percent(999_999, 0), 0.0);
        assert_eq!(ring_percent(300_000, 200_000), 1.0);
    }
}
