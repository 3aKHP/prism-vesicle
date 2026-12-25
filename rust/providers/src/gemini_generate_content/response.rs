//! Gemini `generateContent` response decoding, grounding metadata, and usage normalization.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};
use vesicle_agent_loop::provider::{ResponseUsage, ToolCall, VesicleResponse};

use crate::{
    error::{ProviderError, ProviderErrorKind},
    gemini_generate_content::types::{
        GeminiGroundingMetadata, GeminiResponse, GeminiUsageMetadata, is_dataless_gemini_part,
        normalize_gemini_part,
    },
    thinking::display_text_from_thinking_blocks,
    types::{WebSearchCitation, WebSearchReport},
    usage::normalize_response_usage,
};

pub fn response_from_gemini_body(
    body: Option<GeminiResponse>,
    fallback_id: &str,
    provider_id: &str,
) -> Result<VesicleResponse, ProviderError> {
    let body = body.ok_or_else(|| {
        ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            "Provider response did not include assistant content or tool calls.",
        )
        .with_provider(provider_id)
    })?;
    let candidate = body.candidates.as_ref().and_then(|list| list.first());
    let parts = candidate
        .and_then(|c| c.content.as_ref())
        .and_then(|content| content.parts.as_deref())
        .unwrap_or(&[]);

    response_from_gemini_parts(
        parts,
        candidate.and_then(|c| c.finish_reason.clone()),
        body.usage_metadata.as_ref(),
        candidate.and_then(|c| c.grounding_metadata.as_ref()),
        fallback_id,
        provider_id,
    )
}

pub fn response_from_gemini_parts(
    parts: &[Value],
    finish_reason: Option<String>,
    usage: Option<&GeminiUsageMetadata>,
    grounding_metadata: Option<&GeminiGroundingMetadata>,
    fallback_id: &str,
    provider_id: &str,
) -> Result<VesicleResponse, ProviderError> {
    let normalized_parts: Vec<Value> = parts
        .iter()
        .enumerate()
        .map(|(index, part)| normalize_gemini_part(part, index))
        .collect();

    let needs_replay = normalized_parts.iter().any(|part| {
        part.get("thought").and_then(Value::as_bool) == Some(true)
            || part
                .get("thoughtSignature")
                .and_then(Value::as_str)
                .is_some()
    });

    let thinking_blocks: Vec<Value> = if needs_replay {
        normalized_parts
            .iter()
            .filter(|part| !is_dataless_gemini_part(part))
            .map(|part| {
                json!({
                    "type": "gemini_part",
                    "part": part.clone(),
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();

    for (index, part) in normalized_parts.iter().enumerate() {
        let is_thought = part.get("thought").and_then(Value::as_bool) == Some(true);
        if !is_thought
            && let Some(text) = part.get("text").and_then(Value::as_str)
            && !text.is_empty()
        {
            text_parts.push(text);
        }
        if let Some(call) = part.get("functionCall").and_then(Value::as_object) {
            let name = call
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    ProviderError::new(
                        ProviderErrorKind::MalformedResponse,
                        "Provider response included a functionCall without name.",
                    )
                    .with_provider(provider_id)
                })?;
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("gemini_tool_{}", index + 1));
            let arguments = call
                .get("args")
                .and_then(|args| serde_json::to_string(args).ok())
                .unwrap_or_else(|| "{}".to_owned());
            tool_calls.push(ToolCall {
                id,
                name: name.to_owned(),
                arguments,
            });
        }
    }

    let content = text_parts.join("");
    let web_search = web_search_report(grounding_metadata, provider_id)
        .and_then(|report| serde_json::to_value(report).ok());
    let reasoning_content = display_text_from_thinking_blocks(
        (!thinking_blocks.is_empty()).then_some(&thinking_blocks),
    );

    if content.is_empty() && tool_calls.is_empty() {
        return Err(ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            "Provider response did not include assistant content or tool calls.",
        )
        .with_provider(provider_id));
    }

    Ok(VesicleResponse {
        id: fallback_id.to_owned(),
        content,
        reasoning_content,
        thinking_blocks: (!thinking_blocks.is_empty()).then_some(thinking_blocks),
        tool_calls,
        finish_reason,
        provider_state: None,
        web_search,
        usage: usage_from_gemini(usage),
    })
}

fn web_search_report(
    grounding: Option<&GeminiGroundingMetadata>,
    provider_id: &str,
) -> Option<WebSearchReport> {
    let grounding = grounding?;
    if provider_id.is_empty() {
        return None;
    }
    let mut seen = BTreeSet::new();
    let mut queries = Vec::new();
    for list in [
        grounding.web_search_queries.as_deref(),
        grounding.web_support_queries.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        for entry in list {
            if let Some(query) = entry.as_str().filter(|value| !value.is_empty())
                && seen.insert(query.to_owned())
            {
                queries.push(query.to_owned());
            }
        }
    }
    if queries.is_empty() {
        return None;
    }

    let citations: Vec<WebSearchCitation> = grounding
        .grounding_chunks
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter_map(|chunk| {
            let web = chunk.web.as_ref()?;
            let url = web.uri.as_deref().filter(|value| !value.is_empty())?;
            let title = web.title.as_deref().filter(|value| !value.is_empty())?;
            Some(WebSearchCitation {
                url: url.to_owned(),
                title: title.to_owned(),
                start_index: None,
                end_index: None,
            })
        })
        .collect();

    Some(WebSearchReport {
        provider: provider_id.to_owned(),
        queries,
        citations,
        calls: Vec::new(),
    })
}

pub fn usage_from_gemini(usage: Option<&GeminiUsageMetadata>) -> Option<ResponseUsage> {
    let usage = usage?;
    let mut provider_details = Map::new();
    if let Some(v) = &usage.prompt_tokens_details {
        provider_details.insert("promptTokensDetails".into(), v.clone());
    }
    if let Some(v) = &usage.cache_tokens_details {
        provider_details.insert("cacheTokensDetails".into(), v.clone());
    }
    if let Some(v) = &usage.candidates_tokens_details {
        provider_details.insert("candidatesTokensDetails".into(), v.clone());
    }
    if let Some(v) = &usage.tool_use_prompt_tokens_details {
        provider_details.insert("toolUsePromptTokensDetails".into(), v.clone());
    }
    if let Some(v) = usage.tool_use_prompt_token_count.filter(|n| n.is_finite()) {
        provider_details.insert("toolUsePromptTokenCount".into(), json!(v));
    }

    normalize_response_usage(Some(ResponseUsage {
        context_input_tokens: usage.prompt_token_count,
        input_tokens: usage.prompt_token_count,
        output_tokens: usage.candidates_token_count,
        total_tokens: usage.total_token_count,
        cache_read_input_tokens: usage.cached_content_token_count,
        cache_write_input_tokens: None,
        cache_hit_input_tokens: usage.cached_content_token_count,
        cache_miss_input_tokens: None,
        reasoning_tokens: usage.thoughts_token_count,
        effective_tokens: None,
        provider_details: (!provider_details.is_empty()).then_some(provider_details),
    }))
}

pub fn extract_error_message(bytes: &[u8], status_text: &str) -> String {
    serde_json::from_slice::<GeminiResponse>(bytes)
        .ok()
        .and_then(|body| body.error)
        .and_then(|err| err.message)
        .filter(|msg| !msg.trim().is_empty())
        .unwrap_or_else(|| status_text.to_owned())
}
