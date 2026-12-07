use serde_json::{Map, Value, json};

use crate::{
    fields::{array, in_set, nonempty, pick, put, string_fields},
    json as durable_json,
};

pub(crate) const USAGE_KEYS: &[&str] = &[
    "contextInputTokens",
    "inputTokens",
    "outputTokens",
    "totalTokens",
    "cacheReadInputTokens",
    "cacheWriteInputTokens",
    "cacheHitInputTokens",
    "cacheMissInputTokens",
    "reasoningTokens",
    "effectiveTokens",
    "providerDetails",
];

pub(crate) fn usage(value: &Value) -> Option<Value> {
    let mut fields = pick(value, USAGE_KEYS);
    fields.retain(|key, value| {
        if key == "providerDetails" {
            value.is_object()
        } else {
            finite(value)
        }
    });
    (!fields.is_empty()).then_some(Value::Object(fields))
}

pub(crate) fn finite(value: &Value) -> bool {
    value.as_f64().is_some_and(f64::is_finite)
}

pub(crate) fn json_safe(value: &Value) -> bool {
    match value {
        Value::Number(_) => finite(value),
        Value::Object(items) => items.values().all(json_safe),
        Value::Array(items) => items.iter().all(json_safe),
        _ => true,
    }
}

pub(crate) fn known_thinking(value: &Value) -> bool {
    match value["type"].as_str() {
        Some("reasoning") => value["reasoningContent"].is_string(),
        Some("thinking") => value["thinking"].is_string(),
        Some("redacted_thinking") => value["data"].is_string(),
        Some("thought_summary") => value["text"].is_string() || value["summary"].is_string(),
        Some("gemini_part") => value["part"].is_object(),
        _ => false,
    }
}

pub(crate) fn thinking(value: &Value) -> Option<Value> {
    let blocks: Vec<_> = array(value)
        .iter()
        .filter(|block| known_thinking(block))
        .cloned()
        .collect();
    (!blocks.is_empty()).then_some(Value::Array(blocks))
}

pub(crate) fn tool_call(value: &Value, sanitize: bool) -> Option<Value> {
    let id = value["id"].as_str()?;
    let name = value["name"].as_str()?;
    let arguments = value["arguments"].as_str()?;
    let arguments = if sanitize && !durable_json::parse(arguments, 0).is_ok_and(|v| v.is_object()) {
        "{}"
    } else {
        arguments
    };
    Some(json!({"id": id, "name": name, "arguments": arguments}))
}

/// Parse durable image metadata, dropping any inline image bytes.
pub fn images(value: &Value) -> Option<Value> {
    let images: Vec<_> = array(value)
        .iter()
        .filter(|entry| valid_image_fields(entry))
        .map(|entry| {
            let mut image = entry.as_object().expect("validated image object").clone();
            image.remove("data");
            Value::Object(image)
        })
        .collect();
    (!images.is_empty()).then_some(Value::Array(images))
}

pub(crate) fn valid_image_fields(entry: &Value) -> bool {
    string_fields(entry, &["id", "path", "sha256"])
        && entry["bytes"].is_number()
        && in_set(&entry["source"], &["clipboard", "project", "mcp"])
        && in_set(
            &entry["mediaType"],
            &["image/png", "image/jpeg", "image/gif", "image/webp"],
        )
}

pub(crate) fn web_search(value: &Value) -> Option<Value> {
    let provider = nonempty(&value["provider"])?;
    let queries: Vec<_> = array(&value["queries"])
        .iter()
        .filter_map(nonempty)
        .collect();
    if queries.is_empty() {
        return None;
    }
    let citations: Vec<_> = array(&value["citations"])
        .iter()
        .filter(|entry| string_fields(entry, &["url", "title"]))
        .map(|entry| {
            let mut citation = pick(
                entry,
                &[
                    "url",
                    "title",
                    "startIndex",
                    "endIndex",
                    "summary",
                    "siteName",
                    "publishTime",
                ],
            );
            citation.retain(|key, value| match key.as_str() {
                "startIndex" | "endIndex" => value.is_number(),
                _ => value.is_string(),
            });
            citation
        })
        .collect();
    let calls: Vec<_> = array(&value["calls"])
        .iter()
        .filter(|entry| string_fields(entry, &["id", "status"]) && entry["action"].is_object())
        .map(|entry| pick(entry, &["id", "status", "action"]))
        .collect();
    let mut report = Map::from_iter([
        ("provider".into(), json!(provider)),
        ("queries".into(), json!(queries)),
    ]);
    put(
        &mut report,
        "citations",
        (!citations.is_empty()).then(|| json!(citations)),
    );
    put(
        &mut report,
        "calls",
        (!calls.is_empty()).then(|| json!(calls)),
    );
    Some(Value::Object(report))
}
