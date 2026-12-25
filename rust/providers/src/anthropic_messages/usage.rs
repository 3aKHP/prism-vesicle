//! Anthropic Messages usage normalization.

use serde::Deserialize;
use serde_json::{Map, json};
use vesicle_agent_loop::provider::ResponseUsage;

use crate::usage::normalize_response_usage;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct AnthropicUsage {
    pub input_tokens: Option<f64>,
    pub output_tokens: Option<f64>,
    pub cache_creation_input_tokens: Option<f64>,
    pub cache_read_input_tokens: Option<f64>,
}

pub fn usage_from_anthropic(usage: Option<&AnthropicUsage>) -> Option<ResponseUsage> {
    let usage = usage?;
    let context_input = sum_defined(&[
        usage.input_tokens,
        usage.cache_creation_input_tokens,
        usage.cache_read_input_tokens,
    ]);

    let mut provider_details = Map::new();
    if let Some(val) = usage.cache_creation_input_tokens.filter(|n| n.is_finite()) {
        provider_details.insert("cacheCreationInputTokens".into(), json!(val));
    }
    if let Some(val) = usage.cache_read_input_tokens.filter(|n| n.is_finite()) {
        provider_details.insert("cacheReadInputTokens".into(), json!(val));
    }

    normalize_response_usage(Some(ResponseUsage {
        context_input_tokens: context_input,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        total_tokens: None,
        cache_read_input_tokens: usage.cache_read_input_tokens,
        cache_write_input_tokens: usage.cache_creation_input_tokens,
        cache_hit_input_tokens: usage.cache_read_input_tokens,
        cache_miss_input_tokens: usage.cache_creation_input_tokens,
        reasoning_tokens: None,
        effective_tokens: None,
        provider_details: (!provider_details.is_empty()).then_some(provider_details),
    }))
}

fn sum_defined(values: &[Option<f64>]) -> Option<f64> {
    let mut total = 0.0;
    let mut seen = false;
    for value in values.iter().flatten() {
        if value.is_finite() {
            total += *value;
            seen = true;
        }
    }
    seen.then_some(total)
}
