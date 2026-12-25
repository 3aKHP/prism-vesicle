//! OpenAI Chat Completions usage normalization.

use serde::Deserialize;
use serde_json::{Map, Value};
use vesicle_agent_loop::provider::ResponseUsage;

use crate::usage::normalize_response_usage;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct OpenAiUsage {
    pub prompt_tokens: Option<f64>,
    pub completion_tokens: Option<f64>,
    pub total_tokens: Option<f64>,
    pub prompt_tokens_details: Option<Value>,
    pub completion_tokens_details: Option<Value>,
}

pub fn usage_from_chat_completion(usage: Option<&OpenAiUsage>) -> Option<ResponseUsage> {
    let usage = usage?;
    let cached_tokens = usage
        .prompt_tokens_details
        .as_ref()
        .and_then(|v| v.get("cached_tokens"))
        .and_then(Value::as_f64);
    let reasoning_tokens = usage
        .completion_tokens_details
        .as_ref()
        .and_then(|v| v.get("reasoning_tokens"))
        .and_then(Value::as_f64);

    let mut provider_details = Map::new();
    if let Some(details) = &usage.prompt_tokens_details {
        provider_details.insert("promptTokensDetails".into(), details.clone());
    }
    if let Some(details) = &usage.completion_tokens_details {
        provider_details.insert("completionTokensDetails".into(), details.clone());
    }

    normalize_response_usage(Some(ResponseUsage {
        context_input_tokens: usage.prompt_tokens,
        input_tokens: usage.prompt_tokens,
        output_tokens: usage.completion_tokens,
        total_tokens: usage.total_tokens,
        cache_read_input_tokens: cached_tokens,
        cache_write_input_tokens: None,
        cache_hit_input_tokens: cached_tokens,
        cache_miss_input_tokens: None,
        reasoning_tokens,
        effective_tokens: None,
        provider_details: (!provider_details.is_empty()).then_some(provider_details),
    }))
}
