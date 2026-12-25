//! Anthropic Messages wire request serialization.

use serde_json::{Map, Value, json};
use vesicle_compact::{MessageRole, ToolDefinition, VesicleMessage};

use crate::{
    attachments::{MaterializedImagePart, extract_materialized_images, image_label},
    error::{ProviderError, ProviderErrorKind},
    types::{PROVIDER_NATIVE_CHECKPOINT_KIND, ProviderRequest, ReasoningTier},
};

const DEFAULT_MAX_TOKENS: f64 = 4096.0;

pub fn to_anthropic_messages_body(
    request: &ProviderRequest<'_>,
    messages: &[VesicleMessage],
    stream: bool,
    provider_id: &str,
) -> Result<Value, ProviderError> {
    let max_tokens = request
        .generation
        .and_then(|g| g.max_tokens)
        .filter(|n| n.is_finite())
        .unwrap_or(DEFAULT_MAX_TOKENS);

    let mut body = Map::new();
    body.insert("model".into(), json!(request.model.model));
    body.insert("system".into(), json!(request.system.join("\n\n")));
    body.insert(
        "messages".into(),
        Value::Array(to_anthropic_messages(messages, provider_id)?),
    );
    body.insert("max_tokens".into(), token_number(max_tokens));

    if let Some(temp) = request
        .generation
        .and_then(|g| g.temperature)
        .filter(|n| n.is_finite())
    {
        body.insert("temperature".into(), json!(temp));
    }

    if let Some(thinking) =
        anthropic_thinking_control(request.reasoning_tier, max_tokens, provider_id)?
    {
        body.insert("thinking".into(), thinking);
    }

    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                let ToolDefinition::Function { function } = tool;
                json!({
                    "name": function.name,
                    "description": function.description,
                    "input_schema": function.parameters,
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
        body.insert("tool_choice".into(), json!({ "type": "auto" }));
    }

    if stream {
        body.insert("stream".into(), json!(true));
    }

    Ok(Value::Object(body))
}

fn to_anthropic_messages(
    messages: &[VesicleMessage],
    provider_id: &str,
) -> Result<Vec<Value>, ProviderError> {
    let mut serialized: Vec<Value> = Vec::new();
    let mut pending_tool_results: Vec<Value> = Vec::new();

    let flush_tool_results = |out: &mut Vec<Value>, pending: &mut Vec<Value>| -> bool {
        if pending.is_empty() {
            return false;
        }
        let blocks = std::mem::take(pending);
        out.push(json!({
            "role": "user",
            "content": blocks,
        }));
        true
    };

    for message in messages {
        if message.kind.as_deref() == Some(PROVIDER_NATIVE_CHECKPOINT_KIND) {
            continue;
        }
        if matches!(message.role, MessageRole::System) {
            continue;
        }
        if matches!(message.role, MessageRole::Tool) {
            let mut block = Map::new();
            block.insert("type".into(), json!("tool_result"));
            block.insert(
                "tool_use_id".into(),
                json!(message.tool_call_id.as_deref().unwrap_or("")),
            );
            if message.tool_ok == Some(false) {
                block.insert("is_error".into(), json!(true));
            }
            if message.images.as_ref().is_some_and(|list| !list.is_empty()) {
                let images = extract_materialized_images(message.images.as_deref(), provider_id)?;
                block.insert(
                    "content".into(),
                    Value::Array(anthropic_user_blocks(&message.content, &images)),
                );
            } else {
                block.insert("content".into(), json!(message.content));
            }
            pending_tool_results.push(Value::Object(block));
            continue;
        }

        let flushed_tool_results = flush_tool_results(&mut serialized, &mut pending_tool_results);

        if matches!(message.role, MessageRole::Assistant) {
            serialized.push(anthropic_assistant_message(message));
            continue;
        }

        // User message immediately after tool results appends to that user turn.
        if flushed_tool_results
            && let Some(last) = serialized.last_mut()
            && let Some(content_array) = last.get_mut("content").and_then(Value::as_array_mut)
        {
            if message.images.as_ref().is_some_and(|list| !list.is_empty()) {
                let images = extract_materialized_images(message.images.as_deref(), provider_id)?;
                content_array.extend(anthropic_user_blocks(&message.content, &images));
            } else if !message.content.is_empty() {
                content_array.push(json!({ "type": "text", "text": message.content }));
            }
            continue;
        }

        if message.images.as_ref().is_some_and(|list| !list.is_empty()) {
            let images = extract_materialized_images(message.images.as_deref(), provider_id)?;
            serialized.push(json!({
                "role": "user",
                "content": anthropic_user_blocks(&message.content, &images),
            }));
        } else {
            serialized.push(json!({
                "role": "user",
                "content": message.content,
            }));
        }
    }

    flush_tool_results(&mut serialized, &mut pending_tool_results);
    Ok(serialized)
}

fn anthropic_assistant_message(message: &VesicleMessage) -> Value {
    let mut content = anthropic_thinking_blocks(message.thinking_blocks.as_deref());
    if !message.content.is_empty() {
        content.push(json!({ "type": "text", "text": message.content }));
    }
    for call in &message.tool_calls {
        content.push(json!({
            "type": "tool_use",
            "id": call.id,
            "name": call.name,
            "input": parse_tool_arguments(&call.arguments),
        }));
    }
    if content.is_empty() {
        content.push(json!({ "type": "text", "text": "" }));
    }
    json!({
        "role": "assistant",
        "content": content,
    })
}

fn anthropic_thinking_blocks(blocks: Option<&[Value]>) -> Vec<Value> {
    let mut result = Vec::new();
    for block in blocks.unwrap_or_default() {
        let Some(object) = block.as_object() else {
            continue;
        };
        match object.get("type").and_then(Value::as_str) {
            Some("thinking") => {
                if let Some(thinking) = object.get("thinking").and_then(Value::as_str) {
                    let mut entry = Map::new();
                    entry.insert("type".into(), json!("thinking"));
                    entry.insert("thinking".into(), json!(thinking));
                    if let Some(signature) = object.get("signature").and_then(Value::as_str) {
                        entry.insert("signature".into(), json!(signature));
                    }
                    result.push(Value::Object(entry));
                }
            }
            Some("redacted_thinking") => {
                if let Some(data) = object.get("data").and_then(Value::as_str) {
                    result.push(json!({
                        "type": "redacted_thinking",
                        "data": data,
                    }));
                }
            }
            _ => {}
        }
    }
    result
}

fn anthropic_user_blocks(text: &str, images: &[MaterializedImagePart]) -> Vec<Value> {
    let mut blocks = Vec::new();
    if !text.is_empty() {
        blocks.push(json!({ "type": "text", "text": text }));
    }
    for (index, image) in images.iter().enumerate() {
        blocks.push(json!({ "type": "text", "text": image_label(image, index) }));
        blocks.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": image.media_type,
                "data": image.data,
            }
        }));
    }
    blocks
}

fn anthropic_thinking_control(
    tier: Option<ReasoningTier>,
    max_tokens: f64,
    provider_id: &str,
) -> Result<Option<Value>, ProviderError> {
    let Some(tier) = tier else {
        return Ok(None);
    };
    if tier == ReasoningTier::Off {
        return Ok(Some(json!({ "type": "disabled" })));
    }
    if max_tokens <= 1024.0 {
        return Err(ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            "Anthropic thinking requires maxTokens greater than 1024.",
        )
        .with_provider(provider_id));
    }
    let tier_budget: u64 = match tier {
        ReasoningTier::Off => unreachable!(),
        ReasoningTier::Low => 1024,
        ReasoningTier::Medium => 2048,
        ReasoningTier::High => 4096,
        ReasoningTier::Xhigh => 8192,
        ReasoningTier::Max => 16000,
    };
    let budget = tier_budget.min((max_tokens - 1024.0).floor() as u64);
    Ok(Some(json!({
        "type": "enabled",
        "budget_tokens": budget,
    })))
}

fn parse_tool_arguments(raw: &str) -> Value {
    let source = if raw.is_empty() { "{}" } else { raw };
    match serde_json::from_str::<Value>(source) {
        Ok(value) if value.is_object() => value,
        _ => json!({}),
    }
}

fn token_number(value: f64) -> Value {
    if value >= 0.0 && value.fract() == 0.0 && value <= u64::MAX as f64 {
        json!(value as u64)
    } else {
        json!(value)
    }
}
