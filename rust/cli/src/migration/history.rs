use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use sha2::{Digest, Sha256};
use vesicle_config::{ProviderConfig, ProviderModel};

const CHECKPOINT: &str = "provider-native-checkpoint";

pub(super) fn violations(
    provider: &ProviderConfig<'_>,
    messages: &[Value],
) -> (&'static str, Vec<String>) {
    let protocol = provider.profile.protocol.as_str();
    if protocol == "openai-responses" {
        let failures = responses(provider, messages)
            .err()
            .map(|error| {
                format!("The projected history fails {protocol} request serialization: {error}")
            })
            .into_iter()
            .collect();
        ("serializer", failures)
    } else {
        ("invariant", invariants(protocol, messages))
    }
}

fn invariants(protocol: &str, messages: &[Value]) -> Vec<String> {
    let chat = protocol == "openai-chat-compatible";
    let gemini = protocol == "gemini-generate-content";
    let mut violations = Vec::new();
    let mut remaining = BTreeMap::new();
    let mut carrier = None;
    let mut interrupted = false;
    let visible = messages.iter().enumerate().filter(|(_, message)| {
        message["kind"] != CHECKPOINT && (chat || message["role"] != "system")
    });
    if protocol == "anthropic-messages"
        && let Some((index, first)) = visible.clone().next()
        && first["role"] != "user"
    {
        violations.push(format!(
            "Message {index} must open the Anthropic history with role user."
        ));
    }

    for (index, message) in visible {
        if message["role"] == "tool" {
            let id = message["toolCallId"].as_str().unwrap_or_default();
            match remaining.get_mut(id).filter(|_| !id.is_empty()) {
                Some(count) if *count > 0 => *count -= 1,
                _ => violations.push(format!("Tool result at message {index} has no unanswered call with id {id:?} in the preceding assistant batch.")),
            }
            continue;
        }
        if !interrupted {
            incomplete(
                &mut violations,
                &remaining,
                carrier,
                &format!("message {index}"),
            );
        }
        if gemini {
            interrupted = true;
        } else {
            remaining.clear();
        }
        let calls = array(&message["toolCalls"]);
        if message["role"] == "assistant" && !calls.is_empty() {
            remaining.clear();
            carrier = Some(index);
            interrupted = false;
            for (position, call) in calls.iter().enumerate() {
                match nonempty(&call["id"]) {
                    Some(id) => *remaining.entry(id).or_default() += 1,
                    None => violations.push(format!("Assistant message {index} declares an empty tool call id at position {position}.")),
                }
            }
        }
    }

    if !interrupted {
        incomplete(&mut violations, &remaining, carrier, "the end of history");
    }
    violations
}

fn incomplete(
    violations: &mut Vec<String>,
    remaining: &BTreeMap<&str, usize>,
    carrier: Option<usize>,
    boundary: &str,
) {
    if let Some(index) = carrier {
        for (id, count) in remaining {
            if *count > 0 {
                violations.push(format!("Tool call {id:?} at assistant message {index} lacks {count} result(s) before {boundary}."));
            }
        }
    }
}

fn responses(provider: &ProviderConfig<'_>, messages: &[Value]) -> Result<(), String> {
    let profile = provider
        .profile
        .responses_profile
        .as_deref()
        .unwrap_or("openai-public");
    let endpoint = url::Url::parse(provider.base_url).map_err(|_| "Invalid Responses endpoint.")?;
    let digest = Sha256::digest(
        endpoint
            .as_str()
            .strip_suffix('/')
            .unwrap_or(endpoint.as_str()),
    );
    let owner = format!("sha256:{}", crate::prompt::hex_sha256(digest));
    let mut declared = BTreeSet::new();
    let mut answered = BTreeSet::new();

    for (index, message) in messages.iter().enumerate() {
        let state = &message["providerState"];
        let payload = &state["payload"];
        let owned = state["protocol"] == "openai-responses"
            && state["providerId"] == provider.profile.id
            && state["model"] == provider.model.id
            && state["endpointFingerprint"] == owner
            && payload["version"] == 1
            && payload["profile"] == profile;
        if message["kind"] == CHECKPOINT {
            let compacted = array(&payload["compactedInput"]);
            if owned && compacted_input(compacted) {
                declared = ids(compacted, "function_call").collect();
                answered = ids(compacted, "function_call_output").collect();
            }
            continue;
        }
        if message["role"] == "tool" {
            let id = nonempty(&message["toolCallId"])
                .filter(|id| declared.contains(id))
                .ok_or_else(|| {
                    format!("Responses tool result at message {index} has no preceding call_id.")
                })?;
            if !answered.insert(id) {
                return Err(format!(
                    "Responses call_id {id:?} was answered more than once."
                ));
            }
        }
        if message["role"] == "assistant" {
            let native = payload["outputItems"]
                .as_array()
                .filter(|items| owned && replayable_output(items, profile));
            if let Some(items) = native {
                for id in ids(items, "function_call") {
                    declare(&mut declared, Some(id), index)?;
                }
            } else {
                for call in array(&message["toolCalls"]) {
                    declare(&mut declared, nonempty(&call["id"]), index)?;
                }
            }
        }
    }
    if let Some(id) = declared.difference(&answered).next() {
        return Err(format!("Responses call_id {id:?} has no result."));
    }
    Ok(())
}

fn declare<'a>(
    declared: &mut BTreeSet<&'a str>,
    id: Option<&'a str>,
    index: usize,
) -> Result<(), String> {
    let id = id.ok_or_else(|| {
        format!("Responses function call at message {index} is missing its call_id.")
    })?;
    if !declared.insert(id) {
        return Err(format!(
            "Responses call_id {id:?} was declared more than once."
        ));
    }
    Ok(())
}

fn ids<'a>(items: &'a [Value], kind: &'static str) -> impl Iterator<Item = &'a str> {
    items
        .iter()
        .filter(move |item| item["type"] == kind)
        .filter_map(|item| item["call_id"].as_str())
}

fn compacted_input(items: &[Value]) -> bool {
    let mut compactions = 0;
    items.iter().all(|item| match nonempty(&item["type"]) {
        Some("compaction") => {
            compactions += 1;
            nonempty(&item["encrypted_content"]).is_some()
        }
        Some(_) => true,
        None => false,
    }) && compactions == 1
}

fn replayable_output(items: &[Value], profile: &str) -> bool {
    let mut calls = BTreeSet::new();
    items.iter().all(|item| match item["type"].as_str() {
        Some("function_call") => {
            nonempty(&item["call_id"]).is_some_and(|id| calls.insert(id))
                && nonempty(&item["name"]).is_some()
                && item["arguments"].is_string()
        }
        Some("message") => {
            item["role"] == "assistant"
                && item["content"].as_array().is_some_and(|parts| {
                    parts.iter().all(|part| match part["type"].as_str() {
                        Some("output_text") => part["text"].is_string(),
                        Some("refusal") => part["refusal"].is_string(),
                        _ => false,
                    })
                })
        }
        Some("reasoning") => replayable_reasoning(item, profile),
        // Offline preflight has no web search declaration and uses the portable projection.
        _ => false,
    })
}

fn replayable_reasoning(item: &Value, profile: &str) -> bool {
    let text_parts = profile.starts_with("deepseek-subset-") || profile == "mimo-subset-2026-07-30";
    let valid_parts = |parts: &[Value], kind| {
        parts
            .iter()
            .all(|part| part["type"] == kind && part["text"].is_string())
    };
    let encrypted = item.get("encrypted_content");
    let summary = item.get("summary");
    let content = item.get("content");
    let empty_array = |value: &Value| value.as_array().is_some_and(Vec::is_empty);
    if text_parts {
        summary.is_none_or(empty_array)
            && encrypted
                .is_none_or(|token| profile == "deepseek-subset-2026-08-19" && token.is_string())
            && content
                .and_then(Value::as_array)
                .is_some_and(|parts| valid_parts(parts, "reasoning_text"))
    } else {
        summary.is_none_or(|value| {
            value
                .as_array()
                .is_some_and(|parts| valid_parts(parts, "summary_text"))
        }) && encrypted.is_none_or(Value::is_string)
            && content.is_none_or(empty_array)
    }
}

pub(super) fn budget_warning(
    model: &ProviderModel,
    messages: &[Value],
    prompt_bytes: usize,
) -> Option<String> {
    let limits = model.limits.as_ref()?;
    let compact = limits.auto_compact.as_ref()?;
    let window = limits.context_window?;
    let threshold = compact.threshold?;
    if compact.enabled == Some(false) || threshold <= 0.0 || threshold >= 1.0 {
        return None;
    }
    let reserve = compact
        .reserve_output_tokens
        .or_else(|| model.generation.as_ref()?.max_tokens)
        .or(limits.max_output_tokens)
        .unwrap_or_default();
    let hard = window - reserve;
    if hard <= 0.0 {
        return None;
    }
    let soft = (window * threshold).min(hard).floor();
    let mut bytes = prompt_bytes;
    let mut overhead = messages.len() * 4;
    for message in messages {
        bytes += message["content"].as_str().map_or(0, str::len);
        for call in array(&message["toolCalls"]) {
            bytes += call["arguments"].as_str().map_or(0, str::len);
            overhead += 4;
        }
    }
    let estimated = bytes.div_ceil(2) + overhead;
    let occupancy = estimated as f64;
    if occupancy < soft {
        return None;
    }
    let (limit, tokens) = if occupancy > hard {
        ("hard ceiling", hard)
    } else {
        ("soft trigger", soft)
    };
    Some(format!(
        "Projected context occupancy ~{estimated} tokens reaches the {limit} ({tokens}); the next turn will demand compaction. Heuristic estimate, image cost excluded."
    ))
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|string| !string.is_empty())
}
