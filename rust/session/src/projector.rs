use serde_json::{Map, Value, json};

use crate::{
    SessionError,
    compact_checkpoint::{self, COMPACT_CHECKPOINT_KIND, NATIVE_KIND},
    fields::{ENGINES, array, in_set, kind, nonempty, pick, put, string_fields, truthy},
    identity, message_fields, provider_state,
};

pub(crate) struct History {
    pub messages: Vec<Value>,
    pub assets: Option<Value>,
    pub harness: Option<Value>,
}

pub(crate) fn project(records: &[Value]) -> Result<History, SessionError> {
    let mut history = History {
        messages: Vec::new(),
        assets: None,
        harness: None,
    };
    if let Some(header) = records.iter().find(|record| record["role"] == "system") {
        history.assets = asset_fingerprint(&header["metadata"]["assets"]);
        if let Some(harness) = header["metadata"].get("harness") {
            identity::validate(harness).map_err(|error| {
                SessionError::new(error.code, "Session Harness identity is invalid.")
            })?;
            history.harness = Some(harness.clone());
        }
    }
    for record in records {
        if record["role"] == "system" {
            project_system(record, &mut history.messages)?;
        } else {
            history.messages.push(project_message(record)?);
        }
    }
    Ok(history)
}

fn project_system(record: &Value, messages: &mut Vec<Value>) -> Result<(), SessionError> {
    match kind(record) {
        "failed-turn" => {
            while messages.last().is_some_and(|message| {
                message["role"] == "user"
                    && !in_set(&message["kind"], &["compact-summary", NATIVE_KIND])
            }) {
                messages.pop();
            }
        }
        COMPACT_CHECKPOINT_KIND => {
            let mut checkpoint =
                compact_checkpoint::parse_compact_checkpoint(&record["metadata"]["checkpoint"])?;
            if let Value::Array(replacement) = checkpoint["replacementMessages"].take() {
                *messages = replacement;
            }
            if let Some(native) = checkpoint.get("nativeProjection") {
                messages.push(json!({"role": "user", "content": "", "kind": NATIVE_KIND, "providerState": native["state"]}));
            }
        }
        "background-process-results" => {
            messages.push(json!({"recordUuid": record["uuid"], "role": "user", "content": record["content"], "kind": kind(record)}));
        }
        _ => {}
    }
    Ok(())
}

fn project_message(record: &Value) -> Result<Value, SessionError> {
    let metadata = &record["metadata"];
    let mut message = pick(record, &["role", "content"]);
    message.insert("recordUuid".into(), record["uuid"].clone());
    put(
        &mut message,
        "kind",
        nonempty(&metadata["kind"]).map(Value::from),
    );
    put(
        &mut message,
        "usage",
        message_fields::usage(&metadata["usage"]),
    );
    match record["role"].as_str() {
        Some("assistant") => project_assistant(record, &mut message)?,
        Some("tool") => project_tool(metadata, &mut message),
        _ => {}
    }
    if record["role"] != "assistant" {
        put(
            &mut message,
            "images",
            message_fields::images(&metadata["images"]),
        );
    }
    Ok(Value::Object(message))
}

fn project_assistant(record: &Value, message: &mut Map<String, Value>) -> Result<(), SessionError> {
    let metadata = &record["metadata"];
    if in_set(&metadata["engine"], ENGINES) {
        message.insert("engine".into(), metadata["engine"].clone());
    }
    put(
        message,
        "model",
        nonempty(&metadata["model"]).map(Value::from),
    );
    if truthy(&metadata["reasoningContent"]) {
        message.insert(
            "reasoningContent".into(),
            metadata["reasoningContent"].clone(),
        );
    }
    let calls: Vec<_> = array(&metadata["toolCalls"])
        .iter()
        .filter_map(|call| message_fields::tool_call(call, true))
        .collect();
    put(
        message,
        "toolCalls",
        (!calls.is_empty()).then_some(Value::Array(calls)),
    );
    put(
        message,
        "thinkingBlocks",
        message_fields::thinking(&metadata["thinkingBlocks"]),
    );
    put(
        message,
        "webSearch",
        message_fields::web_search(&metadata["webSearch"]),
    );
    if let Some(state) = metadata.get("providerState") {
        provider_state::validate_for_projection(
            state,
            &format!(
                "Session assistant record {} provider state",
                record["uuid"].as_str().unwrap_or_default()
            ),
        )?;
        message.insert("providerState".into(), state.clone());
    }
    Ok(())
}

fn project_tool(metadata: &Value, message: &mut Map<String, Value>) {
    if metadata["ok"].is_boolean() {
        message.insert("toolOk".into(), metadata["ok"].clone());
    }
    for (key, target) in [
        ("toolCallId", "toolCallId"),
        ("fileEvent", "toolFileEvent"),
        ("webEvent", "toolWebEvent"),
        ("mcpEvent", "toolMcpEvent"),
        ("processEvent", "toolProcessEvent"),
        ("skillEvent", "toolSkillEvent"),
    ] {
        if truthy(&metadata[key]) {
            message.insert(target.into(), metadata[key].clone());
        }
    }
}

fn asset_fingerprint(value: &Value) -> Option<Value> {
    let hash = value["sha256"].as_str()?;
    let files = value["files"]
        .as_array()?
        .iter()
        .map(|entry| {
            (string_fields(entry, &["path", "sha256"])
                && in_set(
                    &entry["source"],
                    &["project", "user", "managed", "bundled", "host"],
                ))
            .then(|| pick(entry, &["path", "sha256", "source"]))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(json!({"sha256": hash, "files": files}))
}
