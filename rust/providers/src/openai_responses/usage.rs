//! Usage normalization matching `src/providers/openai-responses/usage.ts`.

use serde_json::{Map, Value};
use vesicle_agent_loop::provider::ResponseUsage;

use crate::usage::normalize_response_usage;

pub fn usage_from_responses(usage: Option<&Value>) -> Option<ResponseUsage> {
    let obj = usage?.as_object()?;
    let input_tokens = obj.get("input_tokens").and_then(Value::as_f64);
    let output_tokens = obj.get("output_tokens").and_then(Value::as_f64);
    let total_tokens = obj.get("total_tokens").and_then(Value::as_f64);
    let input_details = obj.get("input_tokens_details");
    let output_details = obj.get("output_tokens_details");
    let cached = input_details
        .and_then(|v| v.get("cached_tokens"))
        .and_then(Value::as_f64);
    let reasoning = output_details
        .and_then(|v| v.get("reasoning_tokens"))
        .and_then(Value::as_f64);

    let mut provider_details = Map::new();
    if let Some(details) = input_details
        && details.is_object()
    {
        provider_details.insert("inputTokensDetails".into(), details.clone());
    }
    if let Some(details) = output_details
        && details.is_object()
    {
        provider_details.insert("outputTokensDetails".into(), details.clone());
    }

    normalize_response_usage(Some(ResponseUsage {
        context_input_tokens: input_tokens,
        input_tokens,
        output_tokens,
        total_tokens,
        cache_read_input_tokens: cached,
        cache_write_input_tokens: None,
        cache_hit_input_tokens: cached,
        cache_miss_input_tokens: None,
        reasoning_tokens: reasoning,
        effective_tokens: None,
        provider_details: (!provider_details.is_empty()).then_some(provider_details),
    }))
}

/// Accumulate billed prewarm usage into the final generation usage while keeping
/// the final generation as the authority for `context_input_tokens` and `provider_details`.
pub fn add_response_usage(
    total: Option<ResponseUsage>,
    next: Option<ResponseUsage>,
) -> Option<ResponseUsage> {
    let Some(next) = next else {
        return total;
    };
    let mut result = total.unwrap_or_default();
    add_opt(&mut result.input_tokens, next.input_tokens);
    add_opt(&mut result.output_tokens, next.output_tokens);
    add_opt(&mut result.total_tokens, next.total_tokens);
    add_opt(
        &mut result.cache_read_input_tokens,
        next.cache_read_input_tokens,
    );
    add_opt(
        &mut result.cache_write_input_tokens,
        next.cache_write_input_tokens,
    );
    add_opt(
        &mut result.cache_hit_input_tokens,
        next.cache_hit_input_tokens,
    );
    add_opt(
        &mut result.cache_miss_input_tokens,
        next.cache_miss_input_tokens,
    );
    add_opt(&mut result.reasoning_tokens, next.reasoning_tokens);
    add_opt(&mut result.effective_tokens, next.effective_tokens);
    if next.context_input_tokens.is_some() {
        result.context_input_tokens = next.context_input_tokens;
    }
    if next.provider_details.is_some() {
        result.provider_details = next.provider_details;
    }
    Some(result)
}

fn add_opt(target: &mut Option<f64>, delta: Option<f64>) {
    if let Some(d) = delta {
        *target = Some(target.unwrap_or(0.0) + d);
    }
}
