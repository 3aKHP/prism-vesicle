//! Normalized response usage accounting matching `src/providers/shared/usage.ts`.

use vesicle_agent_loop::provider::ResponseUsage;

pub fn normalize_response_usage(input: Option<ResponseUsage>) -> Option<ResponseUsage> {
    let input = input?;
    let input_tokens = finite(input.input_tokens);
    let output_tokens = finite(input.output_tokens);
    let cache_read = finite(input.cache_read_input_tokens);
    let cache_write = finite(input.cache_write_input_tokens);
    let cache_hit = finite(input.cache_hit_input_tokens).or(cache_read);
    let cache_miss = finite(input.cache_miss_input_tokens);
    let reasoning_tokens = finite(input.reasoning_tokens);

    let normalized = ResponseUsage {
        context_input_tokens: finite(input.context_input_tokens).or(input_tokens),
        input_tokens,
        output_tokens,
        total_tokens: finite(input.total_tokens)
            .or_else(|| sum_if_known(input_tokens, output_tokens)),
        cache_read_input_tokens: cache_read,
        cache_write_input_tokens: cache_write,
        cache_hit_input_tokens: cache_hit,
        cache_miss_input_tokens: cache_miss,
        reasoning_tokens,
        effective_tokens: finite(input.effective_tokens).or_else(|| {
            effective_tokens(
                input_tokens,
                output_tokens,
                cache_hit,
                cache_read,
                cache_miss,
                cache_write,
            )
        }),
        provider_details: input.provider_details.filter(|map| !map.is_empty()),
    };

    if normalized.context_input_tokens.is_some()
        || normalized.input_tokens.is_some()
        || normalized.output_tokens.is_some()
        || normalized.total_tokens.is_some()
        || normalized.cache_read_input_tokens.is_some()
        || normalized.cache_write_input_tokens.is_some()
        || normalized.cache_hit_input_tokens.is_some()
        || normalized.cache_miss_input_tokens.is_some()
        || normalized.reasoning_tokens.is_some()
        || normalized.effective_tokens.is_some()
        || normalized.provider_details.is_some()
    {
        Some(normalized)
    } else {
        None
    }
}

fn effective_tokens(
    input_tokens: Option<f64>,
    output_tokens: Option<f64>,
    cache_hit: Option<f64>,
    cache_read: Option<f64>,
    cache_miss: Option<f64>,
    cache_write: Option<f64>,
) -> Option<f64> {
    let output = output_tokens.unwrap_or(0.0);
    let cached_input = cache_hit.unwrap_or(0.0).max(cache_read.unwrap_or(0.0));
    if let Some(input) = input_tokens {
        return Some((input - cached_input).max(0.0) + output);
    }
    let input = cache_miss.unwrap_or(0.0) + cache_write.unwrap_or(0.0);
    if input > 0.0 || output_tokens.is_some() {
        return Some(input + output);
    }
    None
}

fn finite(value: Option<f64>) -> Option<f64> {
    value.filter(|n| n.is_finite())
}

fn sum_if_known(left: Option<f64>, right: Option<f64>) -> Option<f64> {
    match (left, right) {
        (Some(l), Some(r)) => Some(l + r),
        _ => None,
    }
}
