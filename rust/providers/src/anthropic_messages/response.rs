//! Anthropic Messages unary response decoding.

use serde::Deserialize;
use serde_json::{Map, Value, json};
use vesicle_agent_loop::provider::{ToolCall, VesicleResponse};

use crate::{
    anthropic_messages::usage::{AnthropicUsage, usage_from_anthropic},
    error::{ProviderError, ProviderErrorKind},
    thinking::display_text_from_thinking_blocks,
};

#[derive(Clone, Debug, Deserialize)]
pub struct AnthropicResponse {
    pub id: Option<String>,
    pub content: Option<Vec<Value>>,
    pub stop_reason: Option<String>,
    pub usage: Option<AnthropicUsage>,
    pub error: Option<AnthropicErrorBody>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AnthropicErrorBody {
    pub message: Option<String>,
}

pub fn response_from_anthropic_body(
    body: Option<AnthropicResponse>,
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

    let mut text_parts = Vec::new();
    let mut thinking_blocks = Vec::new();
    let mut tool_calls = Vec::new();

    for block in body.content.as_deref().unwrap_or_default() {
        let Some(object) = block.as_object() else {
            continue;
        };
        match object.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = object.get("text").and_then(Value::as_str) {
                    text_parts.push(text);
                }
            }
            Some("thinking") => {
                if let Some(thinking) = object.get("thinking").and_then(Value::as_str) {
                    let mut entry = Map::new();
                    entry.insert("type".into(), json!("thinking"));
                    entry.insert("thinking".into(), json!(thinking));
                    if let Some(signature) = object.get("signature").and_then(Value::as_str) {
                        entry.insert("signature".into(), json!(signature));
                    }
                    thinking_blocks.push(Value::Object(entry));
                }
            }
            Some("redacted_thinking") => {
                if let Some(data) = object.get("data").and_then(Value::as_str) {
                    thinking_blocks.push(json!({
                        "type": "redacted_thinking",
                        "data": data,
                    }));
                }
            }
            Some("tool_use") => {
                let id = object
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty());
                let name = object
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty());
                let (Some(id), Some(name)) = (id, name) else {
                    return Err(ProviderError::new(
                        ProviderErrorKind::MalformedResponse,
                        "Provider response included a tool_use block without id or name.",
                    )
                    .with_provider(provider_id));
                };
                let arguments = object
                    .get("input")
                    .and_then(|input| serde_json::to_string(input).ok())
                    .unwrap_or_else(|| "{}".to_owned());
                tool_calls.push(ToolCall {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    arguments,
                });
            }
            _ => {}
        }
    }

    let content = text_parts.join("");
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
        id: body.id.unwrap_or_else(|| fallback_id.to_owned()),
        content,
        reasoning_content,
        thinking_blocks: (!thinking_blocks.is_empty()).then_some(thinking_blocks),
        tool_calls,
        finish_reason: body.stop_reason,
        provider_state: None,
        web_search: None,
        usage: usage_from_anthropic(body.usage.as_ref()),
    })
}

pub fn extract_error_message(bytes: &[u8], status_text: &str) -> String {
    serde_json::from_slice::<AnthropicResponse>(bytes)
        .ok()
        .and_then(|body| body.error)
        .and_then(|err| err.message)
        .filter(|msg| !msg.trim().is_empty())
        .unwrap_or_else(|| status_text.to_owned())
}
