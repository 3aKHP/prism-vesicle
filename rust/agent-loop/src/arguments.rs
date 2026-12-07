use serde::Serialize;
use serde_json::Value;
use vesicle_permissions::sha256_hex;

use crate::provider::ToolCall;

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MalformedReason {
    InvalidJson,
    NotObject,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MalformedToolArguments {
    pub tool_call_id: String,
    pub name: String,
    pub reason: MalformedReason,
    pub original_length: usize,
    pub sha256: String,
    pub prefix: String,
}

pub struct ValidatedToolCalls {
    pub replayable: Vec<ToolCall>,
    pub executable: Vec<ToolCall>,
    pub malformed: Vec<MalformedToolArguments>,
}

pub fn validate_tool_call_arguments(calls: &[ToolCall]) -> ValidatedToolCalls {
    let mut result = ValidatedToolCalls {
        replayable: Vec::with_capacity(calls.len()),
        executable: Vec::new(),
        malformed: Vec::new(),
    };
    for call in calls {
        let mut replay = call.clone();
        if let Some(reason) = malformed_reason(&call.arguments) {
            result.malformed.push(MalformedToolArguments {
                tool_call_id: call.id.clone(),
                name: call.name.clone(),
                reason,
                original_length: call.arguments.len(),
                sha256: sha256_hex(&call.arguments),
                // Project lone surrogates the same way the Rust session reader
                // handles a TypeScript diagnostic cut through a surrogate pair.
                prefix: String::from_utf16_lossy(
                    &call.arguments.encode_utf16().take(256).collect::<Vec<_>>(),
                ),
            });
            replay.arguments = "{}".into();
        } else {
            result.executable.push(call.clone());
        }
        result.replayable.push(replay);
    }
    result
}

fn malformed_reason(arguments: &str) -> Option<MalformedReason> {
    match vesicle_session::parse_session_json(arguments) {
        Ok(Value::Object(_)) => None,
        Ok(_) => Some(MalformedReason::NotObject),
        Err(_) => Some(MalformedReason::InvalidJson),
    }
}

pub(crate) fn utf16_prefix(text: &str, limit: usize) -> &str {
    let mut units = 0;
    for (index, ch) in text.char_indices() {
        units += ch.len_utf16();
        if units > limit {
            return &text[..index];
        }
    }
    text
}
