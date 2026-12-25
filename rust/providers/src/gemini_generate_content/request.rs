//! Gemini `generateContent` wire request serialization.

use serde_json::{Map, Value, json};
use vesicle_compact::{MessageRole, ToolDefinition, VesicleMessage};

use crate::{
    attachments::{extract_materialized_images, image_label},
    error::ProviderError,
    gemini_generate_content::types::is_dataless_gemini_part,
    types::{PROVIDER_NATIVE_CHECKPOINT_KIND, ProviderRequest, ReasoningTier},
};

const DEFAULT_MAX_OUTPUT_TOKENS: f64 = 4096.0;

const GEMINI_ALLOWED_SCHEMA_KEYS: &[&str] = &[
    "type",
    "format",
    "title",
    "description",
    "nullable",
    "enum",
    "default",
    "items",
    "properties",
    "required",
    "minItems",
    "maxItems",
    "minLength",
    "maxLength",
    "minProperties",
    "maxProperties",
    "pattern",
    "example",
    "anyOf",
    "propertyOrdering",
    "minimum",
    "maximum",
];

pub fn to_gemini_generate_content_body(
    request: &ProviderRequest<'_>,
    messages: &[VesicleMessage],
    provider_id: &str,
) -> Result<Value, ProviderError> {
    let mut body = Map::new();

    let system_parts: Vec<Value> = request
        .system
        .iter()
        .filter(|text| !text.is_empty())
        .map(|text| json!({ "text": text }))
        .collect();
    if !system_parts.is_empty() {
        body.insert("systemInstruction".into(), json!({ "parts": system_parts }));
    }

    body.insert(
        "contents".into(),
        Value::Array(to_gemini_contents(messages, provider_id)?),
    );

    let mut generation_config = Map::new();
    if let Some(temp) = request
        .generation
        .and_then(|g| g.temperature)
        .filter(|n| n.is_finite())
    {
        generation_config.insert("temperature".into(), json!(temp));
    }
    let max_output_tokens = request
        .generation
        .and_then(|g| g.max_tokens)
        .filter(|n| n.is_finite())
        .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
    generation_config.insert("maxOutputTokens".into(), token_number(max_output_tokens));

    if let Some(thinking_config) =
        gemini_thinking_control(request.reasoning_tier, &request.model.model)
    {
        generation_config.insert("thinkingConfig".into(), thinking_config);
    }
    body.insert("generationConfig".into(), Value::Object(generation_config));

    let mut tools = Vec::new();
    if !request.tools.is_empty() {
        let declarations: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                let ToolDefinition::Function { function } = tool;
                json!({
                    "name": function.name,
                    "description": function.description,
                    "parameters": sanitize_gemini_schema(&function.parameters),
                })
            })
            .collect();
        tools.push(json!({ "functionDeclarations": declarations }));
    }
    if request.web_search {
        tools.push(json!({ "googleSearch": {} }));
    }
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
    }

    Ok(Value::Object(body))
}

fn to_gemini_contents(
    messages: &[VesicleMessage],
    provider_id: &str,
) -> Result<Vec<Value>, ProviderError> {
    let mut serialized: Vec<Value> = Vec::new();
    let mut pending_function_responses: Vec<Value> = Vec::new();
    let mut pending_tool_images: Vec<Vec<Value>> = Vec::new();

    // Gemini requires:
    // 1. Consecutive functionResponses from one model turn share ONE `user` Content.
    // 2. A `user` Content must NEVER mix `functionResponse` parts with ordinary text/inlineData parts.
    // 3. Tool-result images follow as separate ordinary `user` Contents (one per tool result with images).
    let flush_tool_results =
        |out: &mut Vec<Value>, responses: &mut Vec<Value>, images: &mut Vec<Vec<Value>>| {
            if !responses.is_empty() {
                out.push(json!({
                    "role": "user",
                    "parts": std::mem::take(responses),
                }));
            }
            for image_parts in std::mem::take(images) {
                if !image_parts.is_empty() {
                    out.push(json!({
                        "role": "user",
                        "parts": image_parts,
                    }));
                }
            }
        };

    for message in messages {
        if message.kind.as_deref() == Some(PROVIDER_NATIVE_CHECKPOINT_KIND) {
            continue;
        }
        if matches!(message.role, MessageRole::System) {
            continue;
        }
        if matches!(message.role, MessageRole::Tool) {
            let mut fn_response = Map::new();
            if let Some(call_id) = message
                .tool_call_id
                .as_deref()
                .filter(|value| !value.is_empty())
            {
                fn_response.insert("id".into(), json!(call_id));
            }
            let name = tool_name_from_call_id(&serialized, message.tool_call_id.as_deref());
            fn_response.insert("name".into(), json!(name));
            fn_response.insert("response".into(), json!({ "content": message.content }));
            pending_function_responses
                .push(json!({ "functionResponse": Value::Object(fn_response) }));
            pending_tool_images.push(gemini_image_parts(message.images.as_deref(), provider_id)?);
            continue;
        }

        flush_tool_results(
            &mut serialized,
            &mut pending_function_responses,
            &mut pending_tool_images,
        );

        if matches!(message.role, MessageRole::Assistant) {
            let replay_parts = gemini_replay_parts(message.thinking_blocks.as_deref());
            let parts = if !replay_parts.is_empty() {
                replay_parts
            } else {
                let mut parts = Vec::new();
                if !message.content.is_empty() {
                    parts.push(json!({ "text": message.content }));
                }
                for call in &message.tool_calls {
                    parts.push(json!({
                        "functionCall": {
                            "id": call.id,
                            "name": call.name,
                            "args": parse_tool_arguments(&call.arguments),
                        }
                    }));
                }
                parts
            };
            if !parts.is_empty() {
                serialized.push(json!({
                    "role": "model",
                    "parts": parts,
                }));
            }
            continue;
        }

        // Ordinary user message is never merged into a functionResponse Content.
        let mut parts = Vec::new();
        if !message.content.is_empty() {
            parts.push(json!({ "text": message.content }));
        }
        parts.extend(gemini_image_parts(message.images.as_deref(), provider_id)?);
        if !parts.is_empty() {
            serialized.push(json!({
                "role": "user",
                "parts": parts,
            }));
        }
    }

    flush_tool_results(
        &mut serialized,
        &mut pending_function_responses,
        &mut pending_tool_images,
    );
    Ok(serialized)
}

fn gemini_image_parts(
    images: Option<&[Value]>,
    provider_id: &str,
) -> Result<Vec<Value>, ProviderError> {
    let materialized = extract_materialized_images(images, provider_id)?;
    let mut parts = Vec::with_capacity(materialized.len() * 2);
    for (index, image) in materialized.iter().enumerate() {
        parts.push(json!({ "text": image_label(image, index) }));
        parts.push(json!({
            "inlineData": {
                "mimeType": image.media_type,
                "data": image.data,
            }
        }));
    }
    Ok(parts)
}

fn tool_name_from_call_id(contents: &[Value], call_id: Option<&str>) -> String {
    let Some(call_id) = call_id.filter(|value| !value.is_empty()) else {
        return String::new();
    };
    for content in contents.iter().rev() {
        if content.get("role").and_then(Value::as_str) != Some("model") {
            continue;
        }
        let Some(parts) = content.get("parts").and_then(Value::as_array) else {
            continue;
        };
        for part in parts {
            let Some(call) = part.get("functionCall").and_then(Value::as_object) else {
                continue;
            };
            if call.get("id").and_then(Value::as_str) == Some(call_id)
                && let Some(name) = call.get("name").and_then(Value::as_str)
            {
                return name.to_owned();
            }
        }
    }
    String::new()
}

fn gemini_replay_parts(blocks: Option<&[Value]>) -> Vec<Value> {
    let mut parts = Vec::new();
    for block in blocks.unwrap_or_default() {
        let Some(object) = block.as_object() else {
            continue;
        };
        if object.get("type").and_then(Value::as_str) != Some("gemini_part") {
            continue;
        }
        let Some(part) = object.get("part") else {
            continue;
        };
        if !part.is_object() || is_dataless_gemini_part(part) {
            continue;
        }
        parts.push(part.clone());
    }
    parts
}

fn gemini_thinking_control(tier: Option<ReasoningTier>, model: &str) -> Option<Value> {
    let tier = tier?;
    let include_thoughts = tier != ReasoningTier::Off;
    if model.to_ascii_lowercase().starts_with("gemini-3") {
        let level = match tier {
            ReasoningTier::Off => "minimal",
            ReasoningTier::Low => "low",
            ReasoningTier::Medium => "medium",
            ReasoningTier::High | ReasoningTier::Xhigh | ReasoningTier::Max => "high",
        };
        Some(json!({
            "thinkingLevel": level,
            "includeThoughts": include_thoughts,
        }))
    } else {
        let budget: u64 = match tier {
            ReasoningTier::Off => 0,
            ReasoningTier::Low => 1024,
            ReasoningTier::Medium => 2048,
            ReasoningTier::High => 4096,
            ReasoningTier::Xhigh => 8192,
            ReasoningTier::Max => 16000,
        };
        Some(json!({
            "thinkingBudget": budget,
            "includeThoughts": include_thoughts,
        }))
    }
}

fn sanitize_gemini_schema(schema: &Value) -> Value {
    match schema {
        Value::Array(items) => Value::Array(items.iter().map(sanitize_gemini_schema).collect()),
        Value::Object(map) => {
            let mut cleaned = Map::new();
            for (key, value) in map {
                if !GEMINI_ALLOWED_SCHEMA_KEYS.contains(&key.as_str()) {
                    continue;
                }
                match key.as_str() {
                    "properties" => {
                        if let Some(props) = value.as_object() {
                            let mut cleaned_props = Map::new();
                            for (prop_name, child) in props {
                                cleaned_props
                                    .insert(prop_name.clone(), sanitize_gemini_schema(child));
                            }
                            cleaned.insert(key.clone(), Value::Object(cleaned_props));
                        }
                    }
                    "items" => {
                        cleaned.insert(key.clone(), sanitize_gemini_schema(value));
                    }
                    "anyOf" => {
                        if let Some(variants) = value.as_array() {
                            cleaned.insert(
                                key.clone(),
                                Value::Array(variants.iter().map(sanitize_gemini_schema).collect()),
                            );
                        }
                    }
                    _ => {
                        cleaned.insert(key.clone(), value.clone());
                    }
                }
            }
            Value::Object(cleaned)
        }
        other => other.clone(),
    }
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
