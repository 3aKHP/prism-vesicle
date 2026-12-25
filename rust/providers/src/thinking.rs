//! Provider-neutral thinking block guards and display-text projection.

use serde_json::{Value, json};

pub fn is_known_thinking_block(value: &Value) -> bool {
    let Some(block) = value.as_object() else {
        return false;
    };
    match block.get("type").and_then(Value::as_str) {
        Some("reasoning") => block
            .get("reasoningContent")
            .and_then(Value::as_str)
            .is_some(),
        Some("thinking") => block.get("thinking").and_then(Value::as_str).is_some(),
        Some("redacted_thinking") => block.get("data").and_then(Value::as_str).is_some(),
        Some("thought_summary") => {
            block.get("text").and_then(Value::as_str).is_some()
                || block.get("summary").and_then(Value::as_str).is_some()
        }
        Some("gemini_part") => block.get("part").is_some_and(Value::is_object),
        _ => false,
    }
}

pub fn thinking_blocks_from_reasoning_content(
    reasoning_content: Option<&str>,
) -> Option<Vec<Value>> {
    let text = reasoning_content.filter(|value| !value.is_empty())?;
    Some(vec![json!({
        "type": "reasoning",
        "reasoningContent": text,
    })])
}

pub fn reasoning_content_from_thinking_blocks(blocks: Option<&[Value]>) -> Option<String> {
    let mut parts = Vec::new();
    for block in blocks.unwrap_or_default() {
        let Some(object) = block.as_object() else {
            continue;
        };
        if object.get("type").and_then(Value::as_str) != Some("reasoning") {
            continue;
        }
        if let Some(text) = object
            .get("reasoningContent")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            parts.push(text);
        }
    }
    let joined = parts.join("\n");
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub fn display_text_from_thinking_blocks(blocks: Option<&[Value]>) -> Option<String> {
    let mut parts = Vec::new();
    for block in blocks.unwrap_or_default() {
        let Some(object) = block.as_object() else {
            continue;
        };
        match object.get("type").and_then(Value::as_str) {
            Some("reasoning") => {
                if let Some(text) = object
                    .get("reasoningContent")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                {
                    parts.push(text);
                }
            }
            Some("thinking") => {
                if let Some(text) = object
                    .get("thinking")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                {
                    parts.push(text);
                }
            }
            Some("redacted_thinking") => {
                parts.push("[redacted thinking]");
            }
            Some("thought_summary") => {
                if let Some(text) = object
                    .get("text")
                    .and_then(Value::as_str)
                    .or_else(|| object.get("summary").and_then(Value::as_str))
                    .filter(|value| !value.is_empty())
                {
                    parts.push(text);
                }
            }
            Some("gemini_part") => {
                if let Some(part) = object.get("part").and_then(Value::as_object)
                    && part.get("thought").and_then(Value::as_bool) == Some(true)
                    && let Some(text) = part
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                {
                    parts.push(text);
                }
            }
            _ => {}
        }
    }
    let joined = parts.join("\n");
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}
