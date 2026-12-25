//! OpenAI Chat Completions wire request serialization.

use serde_json::{Map, Value, json};
use vesicle_compact::{MessageRole, VesicleMessage};

use crate::{
    attachments::{MaterializedImagePart, extract_materialized_images, image_label},
    error::ProviderError,
    thinking::reasoning_content_from_thinking_blocks,
    types::{PROVIDER_NATIVE_CHECKPOINT_KIND, ProviderRequest, ReasoningTier},
};

pub fn to_chat_completion_body(
    request: &ProviderRequest<'_>,
    messages: &[VesicleMessage],
    stream: bool,
    include_usage: bool,
    provider_id: &str,
) -> Result<Value, ProviderError> {
    let mut wire_messages = Vec::with_capacity(request.system.len() + messages.len());
    for system in request.system {
        wire_messages.push(json!({
            "role": "system",
            "content": system,
        }));
    }
    wire_messages.extend(serialize_openai_messages(messages, provider_id)?);

    let mut body = Map::new();
    body.insert("model".into(), json!(request.model.model));
    body.insert("messages".into(), Value::Array(wire_messages));

    if !request.tools.is_empty() {
        body.insert(
            "tools".into(),
            serde_json::to_value(request.tools).unwrap_or(Value::Array(Vec::new())),
        );
        body.insert("tool_choice".into(), json!("auto"));
    }

    if let Some(gen_cfg) = request.generation {
        if let Some(temp) = gen_cfg.temperature.filter(|value| value.is_finite()) {
            body.insert("temperature".into(), json!(temp));
        }
        if let Some(max_tokens) = gen_cfg.max_tokens.filter(|value| value.is_finite()) {
            body.insert("max_tokens".into(), token_number(max_tokens));
        }
    }

    if let Some(tier) = request.reasoning_tier {
        match tier {
            ReasoningTier::Off => {
                body.insert("thinking".into(), json!({ "type": "disabled" }));
            }
            ReasoningTier::Low
            | ReasoningTier::Medium
            | ReasoningTier::High
            | ReasoningTier::Xhigh
            | ReasoningTier::Max => {
                let effort = if matches!(tier, ReasoningTier::Xhigh | ReasoningTier::Max) {
                    "max"
                } else {
                    "high"
                };
                body.insert("thinking".into(), json!({ "type": "enabled" }));
                body.insert("reasoning_effort".into(), json!(effort));
            }
        }
    }

    body.insert("stream".into(), json!(stream));
    if stream && include_usage {
        body.insert("stream_options".into(), json!({ "include_usage": true }));
    }

    Ok(Value::Object(body))
}

fn serialize_openai_messages(
    messages: &[VesicleMessage],
    provider_id: &str,
) -> Result<Vec<Value>, ProviderError> {
    let mut serialized = Vec::new();
    let mut pending_tool_images: Vec<MaterializedImagePart> = Vec::new();

    let flush_tool_images = |out: &mut Vec<Value>, pending: &mut Vec<MaterializedImagePart>| {
        if pending.is_empty() {
            return;
        }
        out.push(json!({
            "role": "user",
            "content": openai_user_content("", pending),
        }));
        pending.clear();
    };

    for message in messages {
        if message.kind.as_deref() == Some(PROVIDER_NATIVE_CHECKPOINT_KIND) {
            continue;
        }
        if matches!(message.role, MessageRole::Tool) {
            let mut tool_msg = Map::new();
            tool_msg.insert("role".into(), json!("tool"));
            if let Some(call_id) = &message.tool_call_id {
                tool_msg.insert("tool_call_id".into(), json!(call_id));
            }
            tool_msg.insert("content".into(), json!(message.content));
            serialized.push(Value::Object(tool_msg));
            pending_tool_images.extend(extract_materialized_images(
                message.images.as_deref(),
                provider_id,
            )?);
            continue;
        }

        flush_tool_images(&mut serialized, &mut pending_tool_images);

        if matches!(message.role, MessageRole::Assistant) && !message.tool_calls.is_empty() {
            let mut entry = Map::new();
            entry.insert("role".into(), json!("assistant"));
            entry.insert(
                "content".into(),
                if message.content.is_empty() {
                    Value::Null
                } else {
                    json!(message.content)
                },
            );
            if let Some(reasoning) = assistant_reasoning_content(message) {
                entry.insert("reasoning_content".into(), json!(reasoning));
            }
            let tool_calls: Vec<Value> = message
                .tool_calls
                .iter()
                .map(|call| {
                    json!({
                        "id": call.id,
                        "type": "function",
                        "function": {
                            "name": call.name,
                            "arguments": call.arguments,
                        }
                    })
                })
                .collect();
            entry.insert("tool_calls".into(), Value::Array(tool_calls));
            serialized.push(Value::Object(entry));
            continue;
        }

        let mut entry = Map::new();
        entry.insert("role".into(), json!(role_name(message.role)));
        if matches!(message.role, MessageRole::User)
            && message.images.as_ref().is_some_and(|list| !list.is_empty())
        {
            let images = extract_materialized_images(message.images.as_deref(), provider_id)?;
            entry.insert(
                "content".into(),
                Value::Array(openai_user_content(&message.content, &images)),
            );
        } else {
            entry.insert("content".into(), json!(message.content));
        }

        if matches!(message.role, MessageRole::Assistant)
            && let Some(reasoning) = assistant_reasoning_content(message)
        {
            entry.insert("reasoning_content".into(), json!(reasoning));
        }
        serialized.push(Value::Object(entry));
    }

    flush_tool_images(&mut serialized, &mut pending_tool_images);
    Ok(serialized)
}

fn openai_user_content(text: &str, images: &[MaterializedImagePart]) -> Vec<Value> {
    let mut parts = Vec::new();
    if !text.is_empty() {
        parts.push(json!({ "type": "text", "text": text }));
    }
    for (index, image) in images.iter().enumerate() {
        parts.push(json!({ "type": "text", "text": image_label(image, index) }));
        let mut image_url = Map::new();
        image_url.insert(
            "url".into(),
            json!(format!("data:{};base64,{}", image.media_type, image.data)),
        );
        if let Some(detail) = &image.detail {
            let wire_detail = if detail == "original" { "high" } else { detail };
            image_url.insert("detail".into(), json!(wire_detail));
        }
        parts.push(json!({
            "type": "image_url",
            "image_url": Value::Object(image_url),
        }));
    }
    parts
}

fn assistant_reasoning_content(message: &VesicleMessage) -> Option<String> {
    reasoning_content_from_thinking_blocks(message.thinking_blocks.as_deref()).or_else(|| {
        message
            .reasoning_content
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

fn role_name(role: MessageRole) -> &'static str {
    match role {
        MessageRole::System => "system",
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::Tool => "tool",
    }
}

fn token_number(value: f64) -> Value {
    if value >= 0.0 && value.fract() == 0.0 && value <= u64::MAX as f64 {
        json!(value as u64)
    } else {
        json!(value)
    }
}
