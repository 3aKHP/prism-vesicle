//! Final OpenAI Responses response parser matching `src/providers/openai-responses/response.ts`.

use std::collections::HashSet;

use serde_json::{Map, Value};
use vesicle_agent_loop::provider::{ToolCall, VesicleResponse};

use crate::{
    error::{ProviderError, ProviderErrorKind},
    openai_responses::{
        items::validate_responses_output_items, owner::OPEN_AI_RESPONSES_PROTOCOL,
        usage::usage_from_responses,
    },
    state::build_provider_state_envelope,
    thinking::thinking_blocks_from_reasoning_content,
    types::{ResponsesProfile, WebSearchCallRecord, WebSearchCitation, WebSearchReport},
};

#[derive(Clone, Debug)]
pub struct ResponseContext<'a> {
    pub request_id: &'a str,
    pub provider_id: &'a str,
    pub model: &'a str,
    pub endpoint_fingerprint: &'a str,
    /// WebSocket `generate: false` prewarm is successful with an empty `output` array.
    pub allow_empty_output: bool,
    pub profile: ResponsesProfile,
}

pub fn response_from_responses_body(
    body: Option<&Value>,
    context: &ResponseContext<'_>,
) -> Result<VesicleResponse, ProviderError> {
    let Some(obj) = body.and_then(Value::as_object) else {
        return Err(malformed(
            "Provider response did not include ordered output Items.",
            context.provider_id,
        ));
    };
    let Some(output) = obj.get("output").and_then(Value::as_array) else {
        return Err(malformed(
            "Provider response did not include ordered output Items.",
            context.provider_id,
        ));
    };

    let status = obj.get("status").and_then(Value::as_str);
    if status != Some("completed") {
        let detail = obj
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .or_else(|| {
                obj.get("incomplete_details")
                    .and_then(|d| d.get("reason"))
                    .and_then(Value::as_str)
            })
            .or(status)
            .unwrap_or("unknown");
        let kind = if status == Some("failed") {
            ProviderErrorKind::HttpError
        } else {
            ProviderErrorKind::MalformedResponse
        };
        return Err(ProviderError::new(
            kind,
            format!("Provider response did not complete: {detail}."),
        )
        .with_provider(context.provider_id));
    }

    validate_responses_output_items(output, context.provider_id, context.profile)?;

    let content = message_text(output);
    let reasoning = reasoning_text(output, context.profile);
    let mut call_ids = HashSet::new();
    let mut tool_calls = Vec::new();
    for item in output {
        let Some(item_obj) = item.as_object() else {
            continue;
        };
        if item_obj.get("type").and_then(Value::as_str) != Some("function_call") {
            continue;
        }
        let call_id = item_obj
            .get("call_id")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        let name = item_obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        let arguments = item_obj.get("arguments").and_then(Value::as_str);
        let (Some(call_id), Some(name), Some(arguments)) = (call_id, name, arguments) else {
            return Err(malformed(
                "Provider response included a malformed function_call Item.",
                context.provider_id,
            ));
        };
        if !call_ids.insert(call_id) {
            return Err(malformed(
                format!("Provider response repeated function call_id {call_id}."),
                context.provider_id,
            ));
        }
        tool_calls.push(ToolCall {
            id: call_id.to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
        });
    }

    if !context.allow_empty_output && content.is_empty() && tool_calls.is_empty() {
        return Err(malformed(
            "Provider response did not include assistant content or function calls.",
            context.provider_id,
        ));
    }

    let response_id = obj.get("id").and_then(Value::as_str);
    let mut payload = Map::new();
    payload.insert("version".into(), Value::from(1));
    payload.insert("profile".into(), Value::from(context.profile.as_str()));
    if let Some(id) = response_id {
        payload.insert("responseId".into(), Value::from(id));
    }
    payload.insert("outputItems".into(), Value::Array(output.clone()));

    let provider_state = build_provider_state_envelope(
        OPEN_AI_RESPONSES_PROTOCOL,
        context.provider_id,
        context.model,
        context.endpoint_fingerprint,
        Value::Object(payload),
    )?;

    let web_search = web_search_report(output, context.provider_id)
        .and_then(|report| serde_json::to_value(report).ok());

    let reasoning_content = (!reasoning.is_empty()).then_some(reasoning);
    let thinking_blocks = thinking_blocks_from_reasoning_content(reasoning_content.as_deref());

    Ok(VesicleResponse {
        id: response_id.unwrap_or(context.request_id).to_owned(),
        content,
        reasoning_content,
        thinking_blocks,
        tool_calls,
        finish_reason: status.map(str::to_owned),
        provider_state: Some(provider_state),
        web_search,
        usage: usage_from_responses(obj.get("usage")),
    })
}

pub fn extract_responses_error_message(bytes: &[u8], fallback_status_text: &str) -> String {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(|err| err.get("message"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| fallback_status_text.to_owned())
}

fn message_text(items: &[Value]) -> String {
    let mut out = String::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(parts) = obj.get("content").and_then(Value::as_array) else {
            continue;
        };
        for part in parts {
            let Some(part_obj) = part.as_object() else {
                continue;
            };
            match part_obj.get("type").and_then(Value::as_str) {
                Some("output_text") => {
                    if let Some(text) = part_obj.get("text").and_then(Value::as_str) {
                        out.push_str(text);
                    }
                }
                Some("refusal") => {
                    if let Some(refusal) = part_obj.get("refusal").and_then(Value::as_str) {
                        out.push_str(refusal);
                    }
                }
                _ => {}
            }
        }
    }
    out
}

fn reasoning_text(items: &[Value], profile: ResponsesProfile) -> String {
    let field = if profile.is_reasoning_text_profile() {
        "content"
    } else {
        "summary"
    };
    let mut out = String::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("reasoning") {
            continue;
        }
        let Some(parts) = obj.get(field).and_then(Value::as_array) else {
            continue;
        };
        for part in parts {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                out.push_str(text);
            }
        }
    }
    out
}

/// DeepSeek's search mode embeds its internal call id (`ws_call_id=...`) inside
/// `action.queries`; exclude that transport artifact from audit queries.
fn add_query(queries: &mut Vec<String>, seen: &mut HashSet<String>, query: &str) {
    if !query.is_empty() && !query.starts_with("ws_call_id=") && seen.insert(query.to_owned()) {
        queries.push(query.to_owned());
    }
}

fn web_search_report(items: &[Value], provider_id: &str) -> Option<WebSearchReport> {
    let mut calls = Vec::new();
    let mut queries = Vec::new();
    let mut seen_queries = HashSet::new();

    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("web_search_call") {
            continue;
        }
        let Some(action) = obj.get("action").and_then(Value::as_object) else {
            continue;
        };
        if let Some(query) = action.get("query").and_then(Value::as_str) {
            add_query(&mut queries, &mut seen_queries, query);
        }
        if let Some(list) = action.get("queries").and_then(Value::as_array) {
            for entry in list {
                if let Some(query) = entry.as_str() {
                    add_query(&mut queries, &mut seen_queries, query);
                }
            }
        }
        if let (Some(id), Some(status)) = (
            obj.get("id").and_then(Value::as_str),
            obj.get("status").and_then(Value::as_str),
        ) {
            calls.push(WebSearchCallRecord {
                id: id.to_owned(),
                status: status.to_owned(),
                action: action.clone(),
            });
        }
    }

    if calls.is_empty() || queries.is_empty() {
        return None;
    }

    let mut citations = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(parts) = obj.get("content").and_then(Value::as_array) else {
            continue;
        };
        for part in parts {
            let Some(annotations) = part.get("annotations").and_then(Value::as_array) else {
                continue;
            };
            for annotation in annotations {
                let Some(ann) = annotation.as_object() else {
                    continue;
                };
                if ann.get("type").and_then(Value::as_str) != Some("url_citation") {
                    continue;
                }
                let Some(url) = ann
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                else {
                    continue;
                };
                let Some(title) = ann.get("title").and_then(Value::as_str) else {
                    continue;
                };
                citations.push(WebSearchCitation {
                    url: url.to_owned(),
                    title: title.to_owned(),
                    start_index: ann.get("start_index").and_then(Value::as_u64),
                    end_index: ann.get("end_index").and_then(Value::as_u64),
                });
            }
        }
    }

    Some(WebSearchReport {
        provider: provider_id.to_owned(),
        queries,
        citations,
        calls,
    })
}

fn malformed(message: impl Into<String>, provider_id: &str) -> ProviderError {
    ProviderError::new(ProviderErrorKind::MalformedResponse, message).with_provider(provider_id)
}
