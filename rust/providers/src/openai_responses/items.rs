//! Profile-gated validation of OpenAI Responses output and compaction Items
//! matching `src/providers/openai-responses/items.ts`.

use std::collections::HashSet;

use serde_json::Value;

use crate::{
    error::{ProviderError, ProviderErrorKind},
    types::ResponsesProfile,
};

pub fn validate_responses_output_items(
    items: &[Value],
    provider_id: &str,
    profile: ResponsesProfile,
) -> Result<(), ProviderError> {
    let mut call_ids = HashSet::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(malformed(
                "Provider response included a malformed output Item.",
                provider_id,
            ));
        };
        let item_type = obj.get("type").and_then(Value::as_str);
        match item_type {
            Some("message") => {
                let role_ok = obj.get("role").and_then(Value::as_str) == Some("assistant");
                let Some(parts) = obj.get("content").and_then(Value::as_array) else {
                    return Err(malformed(
                        "Provider response included a malformed message Item.",
                        provider_id,
                    ));
                };
                if !role_ok {
                    return Err(malformed(
                        "Provider response included a malformed message Item.",
                        provider_id,
                    ));
                }
                for part in parts {
                    let Some(part_obj) = part.as_object() else {
                        return Err(malformed(
                            "Provider response included unsupported message content unknown.",
                            provider_id,
                        ));
                    };
                    let part_type = part_obj.get("type").and_then(Value::as_str);
                    let valid = (part_type == Some("output_text")
                        && part_obj.get("text").and_then(Value::as_str).is_some())
                        || (part_type == Some("refusal")
                            && part_obj.get("refusal").and_then(Value::as_str).is_some());
                    if !valid {
                        return Err(malformed(
                            format!(
                                "Provider response included unsupported message content {}.",
                                part_type.unwrap_or("unknown")
                            ),
                            provider_id,
                        ));
                    }
                }
            }
            Some("reasoning") => {
                if profile.is_reasoning_text_profile() {
                    let encrypted_ok = if profile.admits_encrypted_reasoning_token() {
                        obj.get("encrypted_content").is_none_or(Value::is_string)
                    } else {
                        !obj.contains_key("encrypted_content")
                    };
                    let summary_ok = match obj.get("summary") {
                        None => true,
                        Some(Value::Array(arr)) => arr.is_empty(),
                        Some(_) => false,
                    };
                    let content_ok =
                        obj.get("content")
                            .and_then(Value::as_array)
                            .is_some_and(|parts| {
                                parts.iter().all(|part| {
                                    part.as_object().is_some_and(|p| {
                                        p.get("type").and_then(Value::as_str)
                                            == Some("reasoning_text")
                                            && p.get("text").and_then(Value::as_str).is_some()
                                    })
                                })
                            });
                    if !encrypted_ok || !summary_ok || !content_ok {
                        let msg = if profile == ResponsesProfile::MimoSubset20260730 {
                            "Provider response included unsupported MiMo reasoning content."
                        } else {
                            "Provider response included unsupported DeepSeek reasoning content."
                        };
                        return Err(malformed(msg, provider_id));
                    }
                } else {
                    if let Some(summary) = obj.get("summary") {
                        let ok = summary.as_array().is_some_and(|parts| {
                            parts.iter().all(|part| {
                                part.as_object().is_some_and(|p| {
                                    p.get("type").and_then(Value::as_str) == Some("summary_text")
                                        && p.get("text").and_then(Value::as_str).is_some()
                                })
                            })
                        });
                        if !ok {
                            return Err(malformed(
                                "Provider response included malformed reasoning summary content.",
                                provider_id,
                            ));
                        }
                    }
                    if let Some(encrypted) = obj.get("encrypted_content")
                        && !encrypted.is_string()
                    {
                        return Err(malformed(
                            "Provider response included malformed encrypted reasoning content.",
                            provider_id,
                        ));
                    }
                    if let Some(content) = obj.get("content")
                        && !content.as_array().is_some_and(Vec::is_empty)
                    {
                        return Err(malformed(
                            "Provider response included unsupported reasoning content.",
                            provider_id,
                        ));
                    }
                }
            }
            Some("function_call") => {
                let call_id = obj
                    .get("call_id")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty());
                let name = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty());
                let arguments = obj.get("arguments").and_then(Value::as_str);
                let (Some(call_id), Some(_), Some(_)) = (call_id, name, arguments) else {
                    return Err(malformed(
                        "Provider response included a malformed function_call Item.",
                        provider_id,
                    ));
                };
                if !call_ids.insert(call_id) {
                    return Err(malformed(
                        format!("Provider response repeated function call_id {call_id}."),
                        provider_id,
                    ));
                }
            }
            Some("web_search_call") => {
                let id_ok = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.is_empty());
                let status_ok = obj
                    .get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.is_empty());
                let action_ok = obj.get("action").is_some_and(Value::is_object);
                if !profile.supports_web_search() || !id_ok || !status_ok || !action_ok {
                    return Err(malformed(
                        "Provider response included a malformed web_search_call Item.",
                        provider_id,
                    ));
                }
            }
            other => {
                return Err(malformed(
                    format!(
                        "Provider response included unsupported semantic Item {}.",
                        other.unwrap_or("unknown")
                    ),
                    provider_id,
                ));
            }
        }
    }
    Ok(())
}

/// Validate the canonical input window returned by `/responses/compact` or inline compact v2.
pub fn validate_responses_compact_items(
    items: &[Value],
    provider_id: &str,
) -> Result<(), ProviderError> {
    let mut compaction_items = 0usize;
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(malformed(
                "Provider compaction included a malformed Item.",
                provider_id,
            ));
        };
        let Some(item_type) = obj
            .get("type")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        else {
            return Err(malformed(
                "Provider compaction included a malformed Item.",
                provider_id,
            ));
        };
        if item_type == "compaction" {
            let ok = obj
                .get("encrypted_content")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty());
            if !ok {
                return Err(malformed(
                    "Provider compaction included a malformed compaction Item.",
                    provider_id,
                ));
            }
            compaction_items += 1;
        }
    }
    if compaction_items != 1 {
        return Err(malformed(
            "Provider compaction did not return exactly one encrypted compaction Item.",
            provider_id,
        ));
    }
    Ok(())
}

fn malformed(message: impl Into<String>, provider_id: &str) -> ProviderError {
    ProviderError::new(ProviderErrorKind::MalformedResponse, message).with_provider(provider_id)
}
