//! Deterministic OpenAI Responses HTTP, WebSocket, and Compaction request
//! serialization matching `src/providers/openai-responses/request.ts`.

use std::collections::HashSet;

use serde_json::{Map, Value, json};
use vesicle_compact::{MessageRole, ToolDefinition, VesicleMessage};

use crate::{
    attachments::extract_materialized_images,
    error::{ProviderError, ProviderErrorKind},
    openai_responses::{
        items::{validate_responses_compact_items, validate_responses_output_items},
        owner::OPEN_AI_RESPONSES_PROTOCOL,
    },
    state::parse_provider_state_envelope,
    types::{
        PROVIDER_NATIVE_CHECKPOINT_KIND, ProviderRequest, ReasoningTier, ResponsesProfile,
        WebSearchReport,
    },
};

#[derive(Clone, Debug)]
pub struct RequestContext<'a> {
    pub provider_id: &'a str,
    pub endpoint_fingerprint: &'a str,
    pub profile: ResponsesProfile,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResponsesContinuation {
    pub response_id: String,
    pub after_message_index: usize,
    pub pending_call_ids: Vec<String>,
}

/// Build a deterministic HTTP `/responses` request body with profile-exact
/// field admission and key ordering.
pub fn to_responses_body(
    request: &ProviderRequest<'_>,
    messages: &[VesicleMessage],
    context: &RequestContext<'_>,
    stream: bool,
) -> Result<Value, ProviderError> {
    let profile = context.profile;
    let tools = build_tools(request.tools, request.web_search, profile);
    let instructions = join_instructions(request.system);
    let input = serialize_responses_input(
        messages,
        &request.model.model,
        context,
        &[],
        request.web_search,
    )?;

    let mut body = Map::new();
    body.insert("model".into(), json!(request.model.model));
    if let Some(inst) = instructions {
        body.insert("instructions".into(), json!(inst));
    }
    body.insert("input".into(), Value::Array(input));
    if let Some(tool_list) = tools {
        body.insert("tools".into(), Value::Array(tool_list));
        body.insert("tool_choice".into(), json!("auto"));
    }

    if profile.is_stateless_http_subset() {
        if let Some(reasoning) = reasoning_control(request.reasoning_tier, false, profile) {
            body.insert("reasoning".into(), reasoning);
        }
        body.insert("stream".into(), json!(stream));
        if let Some(max_tokens) = request
            .generation
            .and_then(|g| g.max_tokens)
            .filter(|v| v.is_finite())
        {
            body.insert("max_output_tokens".into(), token_number(max_tokens));
        }
        if let Some(temp) = request
            .generation
            .and_then(|g| g.temperature)
            .filter(|v| v.is_finite())
        {
            body.insert("temperature".into(), json!(temp));
        }
        body.insert("text".into(), json!({ "verbosity": "medium" }));
        return Ok(Value::Object(body));
    }

    body.insert("parallel_tool_calls".into(), json!(true));
    if let Some(reasoning) = reasoning_control(request.reasoning_tier, true, profile) {
        body.insert("reasoning".into(), reasoning);
    }
    body.insert("store".into(), json!(false));
    body.insert("stream".into(), json!(stream));
    if stream {
        body.insert(
            "stream_options".into(),
            json!({ "include_obfuscation": false }),
        );
    }
    body.insert("include".into(), json!(["reasoning.encrypted_content"]));
    if profile != ResponsesProfile::CodexHttpRelay {
        body.insert("service_tier".into(), json!("auto"));
    }
    body.insert("prompt_cache_key".into(), json!(request.id));
    if let Some(temp) = request
        .generation
        .and_then(|g| g.temperature)
        .filter(|v| v.is_finite())
    {
        body.insert("temperature".into(), json!(temp));
    }
    body.insert("text".into(), json!({ "verbosity": "medium" }));
    if let Some(max_tokens) = request
        .generation
        .and_then(|g| g.max_tokens)
        .filter(|v| v.is_finite())
    {
        body.insert("max_output_tokens".into(), token_number(max_tokens));
    }

    Ok(Value::Object(body))
}

/// Build a deterministic WebSocket `response.create` message for `openai-public`
/// or `codex-beta-2026-02-06`.
pub fn to_responses_websocket_message(
    request: &ProviderRequest<'_>,
    messages: &[VesicleMessage],
    context: &RequestContext<'_>,
    continuation: Option<&ResponsesContinuation>,
    generate: bool,
) -> Result<Value, ProviderError> {
    let profile = context.profile;
    if !profile.supports_websocket() {
        return Err(ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            format!("Responses profile {profile} does not support WebSocket."),
        )
        .with_provider(context.provider_id));
    }

    let tools = build_tools(request.tools, request.web_search, profile);
    let instructions = join_instructions(request.system);
    let input = match continuation {
        Some(cont) => {
            let slice = messages.get(cont.after_message_index..).unwrap_or(&[]);
            serialize_responses_input(
                slice,
                &request.model.model,
                context,
                &cont.pending_call_ids,
                request.web_search,
            )?
        }
        None => serialize_responses_input(
            messages,
            &request.model.model,
            context,
            &[],
            request.web_search,
        )?,
    };

    let mut body = Map::new();
    body.insert("type".into(), json!("response.create"));
    body.insert("model".into(), json!(request.model.model));
    if let Some(inst) = instructions {
        body.insert("instructions".into(), json!(inst));
    }
    if let Some(cont) = continuation {
        body.insert("previous_response_id".into(), json!(cont.response_id));
    }
    body.insert("input".into(), Value::Array(input));
    if let Some(tool_list) = tools {
        body.insert("tools".into(), Value::Array(tool_list));
        body.insert("tool_choice".into(), json!("auto"));
    }
    body.insert("parallel_tool_calls".into(), json!(true));
    if let Some(reasoning) = reasoning_control(request.reasoning_tier, true, profile) {
        body.insert("reasoning".into(), reasoning);
    }
    body.insert("store".into(), json!(false));
    if profile == ResponsesProfile::CodexBeta20260206 {
        body.insert("stream".into(), json!(true));
        body.insert(
            "stream_options".into(),
            json!({ "include_obfuscation": false }),
        );
    }
    body.insert("include".into(), json!(["reasoning.encrypted_content"]));
    body.insert("service_tier".into(), json!("auto"));
    body.insert("prompt_cache_key".into(), json!(request.id));
    if let Some(temp) = request
        .generation
        .and_then(|g| g.temperature)
        .filter(|v| v.is_finite())
    {
        body.insert("temperature".into(), json!(temp));
    }
    body.insert("text".into(), json!({ "verbosity": "medium" }));
    if let Some(max_tokens) = request
        .generation
        .and_then(|g| g.max_tokens)
        .filter(|v| v.is_finite())
    {
        body.insert("max_output_tokens".into(), token_number(max_tokens));
    }
    if !generate {
        body.insert("generate".into(), json!(false));
    }
    Ok(Value::Object(body))
}

/// Standalone `/responses/compact` request builder (seam for Slice 3 remote compaction).
pub fn to_responses_compact_body(
    model: &str,
    messages: &[VesicleMessage],
    context: &RequestContext<'_>,
) -> Result<Value, ProviderError> {
    let input = serialize_responses_input(messages, model, context, &[], true)?;
    let mut body = Map::new();
    body.insert("model".into(), json!(model));
    body.insert("input".into(), Value::Array(input));
    Ok(Value::Object(body))
}

/// Inline `/responses` compaction fallback builder appending literal
/// `{ "type": "compaction_trigger" }` (seam for Slice 3 remote compaction v2).
pub fn to_responses_compact_v2_body(
    model: &str,
    messages: &[VesicleMessage],
    context: &RequestContext<'_>,
) -> Result<Value, ProviderError> {
    let mut input = serialize_responses_input(messages, model, context, &[], false)?;
    input.push(json!({ "type": "compaction_trigger" }));
    let mut body = Map::new();
    body.insert("model".into(), json!(model));
    body.insert("input".into(), Value::Array(input));
    body.insert("store".into(), json!(false));
    body.insert("stream".into(), json!(false));
    body.insert("include".into(), json!(["reasoning.encrypted_content"]));
    Ok(Value::Object(body))
}

pub fn find_responses_continuation(
    messages: &[VesicleMessage],
    model: &str,
    context: &RequestContext<'_>,
    expected_response_id: Option<&str>,
) -> Option<ResponsesContinuation> {
    let expected = expected_response_id?;
    for (index, message) in messages.iter().enumerate().rev() {
        if message.kind.as_deref() == Some(PROVIDER_NATIVE_CHECKPOINT_KIND) {
            return None;
        }
        if !matches!(message.role, MessageRole::Assistant) {
            continue;
        }
        let Some(state) = message.provider_state.as_ref() else {
            continue;
        };
        let (response_id, native_items) = native_output_items(state, model, context)?;
        if response_id.as_deref() != Some(expected) {
            return None;
        }
        let pending_call_ids = native_items
            .iter()
            .filter_map(|item| {
                let obj = item.as_object()?;
                if obj.get("type").and_then(Value::as_str) != Some("function_call") {
                    return None;
                }
                obj.get("call_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        return Some(ResponsesContinuation {
            response_id: expected.to_owned(),
            after_message_index: index + 1,
            pending_call_ids,
        });
    }
    None
}

pub fn uses_responses_native_checkpoint(
    messages: &[VesicleMessage],
    model: &str,
    context: &RequestContext<'_>,
) -> bool {
    messages.iter().any(|message| {
        message.kind.as_deref() == Some(PROVIDER_NATIVE_CHECKPOINT_KIND)
            && native_compact_input(message.provider_state.as_ref(), model, context).is_some()
    })
}

pub fn portable_checkpoint_messages(messages: &[VesicleMessage]) -> Vec<VesicleMessage> {
    messages
        .iter()
        .filter(|message| message.kind.as_deref() != Some(PROVIDER_NATIVE_CHECKPOINT_KIND))
        .cloned()
        .collect()
}

fn serialize_responses_input(
    messages: &[VesicleMessage],
    model: &str,
    context: &RequestContext<'_>,
    initial_call_ids: &[String],
    replay_web_search: bool,
) -> Result<Vec<Value>, ProviderError> {
    let mut input: Vec<Value> = Vec::new();
    let mut declared_call_ids: Vec<String> = initial_call_ids.to_vec();
    let mut declared_set: HashSet<String> = initial_call_ids.iter().cloned().collect();
    let mut answered_set: HashSet<String> = HashSet::new();
    let mut pending_tool_images: Vec<Value> = Vec::new();

    for message in messages {
        if message.kind.as_deref() == Some(PROVIDER_NATIVE_CHECKPOINT_KIND) {
            if let Some(compacted) =
                native_compact_input(message.provider_state.as_ref(), model, context)
            {
                input.clear();
                declared_call_ids.clear();
                declared_set.clear();
                answered_set.clear();
                pending_tool_images.clear();
                for item in &compacted {
                    if let Some(obj) = item.as_object() {
                        match obj.get("type").and_then(Value::as_str) {
                            Some("function_call") => {
                                if let Some(call_id) = obj.get("call_id").and_then(Value::as_str)
                                    && declared_set.insert(call_id.to_owned())
                                {
                                    declared_call_ids.push(call_id.to_owned());
                                }
                            }
                            Some("function_call_output") => {
                                if let Some(call_id) = obj.get("call_id").and_then(Value::as_str) {
                                    answered_set.insert(call_id.to_owned());
                                }
                            }
                            _ => {}
                        }
                    }
                }
                input.extend(compacted);
            }
            continue;
        }

        if !matches!(message.role, MessageRole::Tool) {
            flush_tool_images(&mut pending_tool_images, &mut input, context.provider_id)?;
        }

        if matches!(message.role, MessageRole::Assistant)
            && let Some(state) = message.provider_state.as_ref()
            && let Some((_, native_items)) = native_output_items(state, model, context)
        {
            let native_carries_search = native_items.iter().any(|item| {
                item.as_object()
                    .and_then(|obj| obj.get("type"))
                    .and_then(Value::as_str)
                    == Some("web_search_call")
            });
            if replay_web_search || !native_carries_search {
                for item in &native_items {
                    if let Some(obj) = item.as_object()
                        && obj.get("type").and_then(Value::as_str) == Some("function_call")
                    {
                        let call_id = obj.get("call_id").and_then(Value::as_str);
                        declare_call_id(
                            call_id,
                            &mut declared_call_ids,
                            &mut declared_set,
                            context.provider_id,
                        )?;
                    }
                }
                input.extend(native_items);
                continue;
            }
            // Fall through to portable projection when web search is off on a
            // search-coupled native batch.
        }

        if matches!(message.role, MessageRole::Tool) {
            let Some(call_id) = message
                .tool_call_id
                .as_deref()
                .filter(|value| !value.is_empty())
            else {
                return Err(invalid_request(
                    "OpenAI Responses tool output is missing its call_id.",
                    context.provider_id,
                ));
            };
            if !declared_set.contains(call_id) {
                return Err(invalid_request(
                    format!("OpenAI Responses function output has no preceding call_id {call_id}."),
                    context.provider_id,
                ));
            }
            if !answered_set.insert(call_id.to_owned()) {
                return Err(invalid_request(
                    format!("OpenAI Responses call_id {call_id} was answered more than once."),
                    context.provider_id,
                ));
            }
            let mut item = Map::new();
            item.insert("type".into(), json!("function_call_output"));
            item.insert("call_id".into(), json!(call_id));
            item.insert("output".into(), json!(message.content));
            input.push(Value::Object(item));
            if let Some(images) = &message.images {
                pending_tool_images.extend(images.iter().cloned());
            }
            continue;
        }

        if matches!(message.role, MessageRole::Assistant) && !message.tool_calls.is_empty() {
            push_portable_web_search_calls(message, &mut input, context.profile, replay_web_search);
            if !message.content.is_empty() {
                input.push(role_text_item("assistant", &message.content));
            }
            for call in &message.tool_calls {
                declare_call_id(
                    Some(call.id.as_str()),
                    &mut declared_call_ids,
                    &mut declared_set,
                    context.provider_id,
                )?;
                let mut item = Map::new();
                item.insert("type".into(), json!("function_call"));
                item.insert("call_id".into(), json!(call.id));
                item.insert("name".into(), json!(call.name));
                item.insert("arguments".into(), json!(call.arguments));
                input.push(Value::Object(item));
            }
            continue;
        }

        if matches!(message.role, MessageRole::Assistant) {
            push_portable_web_search_calls(message, &mut input, context.profile, replay_web_search);
        }

        if matches!(message.role, MessageRole::User)
            && message
                .images
                .as_ref()
                .is_some_and(|images| !images.is_empty())
        {
            let content = user_multimodal_content(
                &message.content,
                message.images.as_deref(),
                context.provider_id,
            )?;
            let mut item = Map::new();
            item.insert("role".into(), json!("user"));
            item.insert("content".into(), Value::Array(content));
            input.push(Value::Object(item));
        } else {
            let role = match message.role {
                MessageRole::System => "system",
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
                MessageRole::Tool => "tool",
            };
            input.push(role_text_item(role, &message.content));
        }
    }

    flush_tool_images(&mut pending_tool_images, &mut input, context.provider_id)?;

    if let Some(unanswered) = declared_call_ids
        .iter()
        .find(|call_id| !answered_set.contains(call_id.as_str()))
    {
        return Err(invalid_request(
            format!("OpenAI Responses function call_id {unanswered} has no result."),
            context.provider_id,
        ));
    }

    Ok(input)
}

fn flush_tool_images(
    pending: &mut Vec<Value>,
    input: &mut Vec<Value>,
    provider_id: &str,
) -> Result<(), ProviderError> {
    if pending.is_empty() {
        return Ok(());
    }
    let images = std::mem::take(pending);
    let content = user_multimodal_content("", Some(&images), provider_id)?;
    let mut item = Map::new();
    item.insert("role".into(), json!("user"));
    item.insert("content".into(), Value::Array(content));
    input.push(Value::Object(item));
    Ok(())
}

fn user_multimodal_content(
    text: &str,
    images: Option<&[Value]>,
    provider_id: &str,
) -> Result<Vec<Value>, ProviderError> {
    let mut parts = Vec::new();
    if !text.is_empty() {
        let mut text_part = Map::new();
        text_part.insert("type".into(), json!("input_text"));
        text_part.insert("text".into(), json!(text));
        parts.push(Value::Object(text_part));
    }
    for img in extract_materialized_images(images, provider_id)? {
        let mut img_part = Map::new();
        img_part.insert("type".into(), json!("input_image"));
        img_part.insert(
            "image_url".into(),
            json!(format!("data:{};base64,{}", img.media_type, img.data)),
        );
        if let Some(detail) = img.detail {
            let mapped = if detail == "original" {
                "high".to_owned()
            } else {
                detail
            };
            img_part.insert("detail".into(), json!(mapped));
        }
        parts.push(Value::Object(img_part));
    }
    Ok(parts)
}

fn push_portable_web_search_calls(
    message: &VesicleMessage,
    input: &mut Vec<Value>,
    profile: ResponsesProfile,
    replay_web_search: bool,
) {
    if !replay_web_search || !profile.supports_web_search() {
        return;
    }
    let Some(raw) = message.web_search.as_ref() else {
        return;
    };
    let Ok(report) = serde_json::from_value::<WebSearchReport>(raw.clone()) else {
        return;
    };
    for call in report.calls {
        let mut item = Map::new();
        item.insert("type".into(), json!("web_search_call"));
        item.insert("id".into(), json!(call.id));
        item.insert("status".into(), json!(call.status));
        item.insert("action".into(), Value::Object(call.action));
        input.push(Value::Object(item));
    }
}

fn native_compact_input(
    state: Option<&Value>,
    model: &str,
    context: &RequestContext<'_>,
) -> Option<Vec<Value>> {
    let envelope = parse_provider_state_envelope(state?, "Provider state").ok()?;
    if envelope.protocol != OPEN_AI_RESPONSES_PROTOCOL
        || envelope.provider_id != context.provider_id
        || envelope.model != model
        || envelope.endpoint_fingerprint != context.endpoint_fingerprint
    {
        return None;
    }
    let payload = envelope.payload.as_object()?;
    if payload.get("version").and_then(Value::as_u64) != Some(1)
        || payload.get("profile").and_then(Value::as_str) != Some(context.profile.as_str())
    {
        return None;
    }
    let compacted = payload.get("compactedInput").and_then(Value::as_array)?;
    validate_responses_compact_items(compacted, context.provider_id).ok()?;
    Some(compacted.clone())
}

fn native_output_items(
    state: &Value,
    model: &str,
    context: &RequestContext<'_>,
) -> Option<(Option<String>, Vec<Value>)> {
    let envelope = parse_provider_state_envelope(state, "Provider state").ok()?;
    if envelope.protocol != OPEN_AI_RESPONSES_PROTOCOL
        || envelope.provider_id != context.provider_id
        || envelope.model != model
        || envelope.endpoint_fingerprint != context.endpoint_fingerprint
    {
        return None;
    }
    let payload = envelope.payload.as_object()?;
    if payload.get("version").and_then(Value::as_u64) != Some(1)
        || payload.get("profile").and_then(Value::as_str) != Some(context.profile.as_str())
    {
        return None;
    }
    let output_items = payload.get("outputItems").and_then(Value::as_array)?;
    validate_responses_output_items(output_items, context.provider_id, context.profile).ok()?;
    let response_id = payload
        .get("responseId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some((response_id, output_items.clone()))
}

fn declare_call_id(
    value: Option<&str>,
    declared_order: &mut Vec<String>,
    declared_set: &mut HashSet<String>,
    provider_id: &str,
) -> Result<(), ProviderError> {
    let Some(call_id) = value.filter(|v| !v.is_empty()) else {
        return Err(invalid_request(
            "OpenAI Responses function call is missing its call_id.",
            provider_id,
        ));
    };
    if !declared_set.insert(call_id.to_owned()) {
        return Err(invalid_request(
            format!("OpenAI Responses function call_id {call_id} was declared more than once."),
            provider_id,
        ));
    }
    declared_order.push(call_id.to_owned());
    Ok(())
}

fn build_tools(
    tools: &[ToolDefinition],
    web_search: bool,
    profile: ResponsesProfile,
) -> Option<Vec<Value>> {
    let mut entries: Vec<Value> = tools.iter().map(to_responses_tool).collect();
    if web_search && profile.supports_web_search() {
        entries.push(json!({ "type": "web_search" }));
    }
    (!entries.is_empty()).then_some(entries)
}

fn to_responses_tool(tool: &ToolDefinition) -> Value {
    let ToolDefinition::Function { function } = tool;
    let mut map = Map::new();
    map.insert("type".into(), json!("function"));
    map.insert("name".into(), json!(function.name));
    map.insert("description".into(), json!(function.description));
    map.insert("parameters".into(), function.parameters.clone());
    Value::Object(map)
}

fn join_instructions(system: &[String]) -> Option<String> {
    let joined = system.join("\n\n");
    (!joined.is_empty()).then_some(joined)
}

fn reasoning_control(
    tier: Option<ReasoningTier>,
    summary: bool,
    profile: ResponsesProfile,
) -> Option<Value> {
    let tier = tier?;
    if tier == ReasoningTier::Off {
        return Some(json!({ "effort": "none" }));
    }
    if profile.is_deepseek_subset() {
        let effort = match tier {
            ReasoningTier::Low => "low",
            ReasoningTier::Medium | ReasoningTier::High | ReasoningTier::Xhigh => "high",
            ReasoningTier::Max => "max",
            ReasoningTier::Off => unreachable!(),
        };
        return Some(json!({ "effort": effort }));
    }
    let effort = match tier {
        ReasoningTier::Low => "low",
        ReasoningTier::Medium => "medium",
        ReasoningTier::High => "high",
        ReasoningTier::Xhigh | ReasoningTier::Max => {
            if summary {
                "xhigh"
            } else {
                "high"
            }
        }
        ReasoningTier::Off => unreachable!(),
    };
    let mut map = Map::new();
    map.insert("effort".into(), json!(effort));
    if summary {
        map.insert("summary".into(), json!("auto"));
    }
    Some(Value::Object(map))
}

fn role_text_item(role: &str, content: &str) -> Value {
    let mut map = Map::new();
    map.insert("role".into(), json!(role));
    map.insert("content".into(), json!(content));
    Value::Object(map)
}

fn token_number(value: f64) -> Value {
    if value >= 0.0 && value.fract() == 0.0 && value <= u64::MAX as f64 {
        json!(value as u64)
    } else {
        json!(value)
    }
}

fn invalid_request(message: impl Into<String>, provider_id: &str) -> ProviderError {
    ProviderError::new(ProviderErrorKind::InvalidRequest, message).with_provider(provider_id)
}
