use std::collections::HashMap;

use serde_json::{Value, json};

use crate::{
    fields::{
        ENGINES, array, array_of, in_set, integer, kind, nonempty, pick, put, string_fields, trim,
        truthy,
    },
    identity, message_fields, provider_state,
};

use super::events::{self, OPERATIONS, candidate_type, judge_profile};

pub(super) fn rewrite(value: &Value, minimum: f64, fallback_parts: &[Value]) -> Option<Value> {
    if !in_set(&value["producer"], ENGINES)
        || !string_fields(value, &["packId", "packVersion", "ruleVersion"])
        || !identity::hash(&value["manifestSha256"])
        || !identity::hash(&value["ruleSourceHash"])
        || !integer(&value["attempts"], minimum)
        || !array_of(&value["rejectedHashes"], identity::hash)
    {
        return None;
    }
    let mut state = pick(
        value,
        &[
            "producer",
            "packId",
            "packVersion",
            "manifestSha256",
            "ruleVersion",
            "ruleSourceHash",
            "attempts",
            "rejectedHashes",
        ],
    );
    put(
        &mut state,
        "warningId",
        nonempty(&value["warningId"]).map(Value::from),
    );
    if array_of(&value["warningTargetIds"], Value::is_string) {
        state.insert("warningTargetIds".into(), value["warningTargetIds"].clone());
    }
    put(&mut state, "candidate", candidate(&value["candidate"]));
    put(
        &mut state,
        "experimentalJudge",
        judge_profile(&value["experimentalJudge"]),
    );
    let parts = &value["candidateParts"];
    state.insert(
        "candidateParts".into(),
        if array_of(parts, Value::is_string) {
            parts.clone()
        } else {
            json!(fallback_parts)
        },
    );
    state.insert(
        "targets".into(),
        Value::Array(
            array(&value["targets"])
                .iter()
                .filter_map(persisted_target)
                .collect(),
        ),
    );
    Some(Value::Object(state))
}

fn persisted_target(value: &Value) -> Option<Value> {
    let path = nonempty(&value["path"])?;
    if value["id"] != format!("artifact:{path}")
        || value["kind"] != "artifact-post-image"
        || !candidate_type(&value["candidateType"])
        || !in_set(&value["operation"], OPERATIONS)
        || !array_of(&value["mutationCallIds"], |id| nonempty(id).is_some())
        || array(&value["mutationCallIds"]).is_empty()
        || !identity::hash(&value["postImageHash"])
        || value["bytes"].as_f64()? < 0.0
        || !array_of(&value["rejectedHashes"], identity::hash)
    {
        return None;
    }
    Some(Value::Object(pick(
        value,
        &[
            "id",
            "kind",
            "candidateType",
            "path",
            "operation",
            "mutationCallIds",
            "postImageHash",
            "bytes",
            "rejectedHashes",
        ],
    )))
}

pub(super) fn candidate(value: &Value) -> Option<Value> {
    if !string_fields(value, &["responseId", "content"]) {
        return None;
    }
    let calls = value["toolCalls"]
        .as_array()?
        .iter()
        .map(|call| message_fields::tool_call(call, false))
        .collect::<Option<Vec<_>>>()?;
    let mut result = pick(value, &["responseId", "content"]);
    result.insert("toolCalls".into(), Value::Array(calls));
    for key in ["reasoningContent", "finishReason"] {
        put(&mut result, key, value[key].as_str().map(Value::from));
    }
    put(
        &mut result,
        "thinkingBlocks",
        message_fields::thinking(&value["thinkingBlocks"]),
    );
    put(&mut result, "usage", message_fields::usage(&value["usage"]));
    if let Some(web) = value.get("webSearch") {
        result.insert("webSearch".into(), message_fields::web_search(web)?);
    }
    if let Some(state) = value.get("providerState") {
        provider_state::validate(state).ok()?;
        result.insert("providerState".into(), state.clone());
    }
    Some(Value::Object(result))
}

#[derive(Default)]
struct Parts<'a> {
    prose: Vec<Value>,
    mutations: Vec<Value>,
    calls: HashMap<&'a str, Value>,
}

impl<'a> Parts<'a> {
    fn observe_assistant(&mut self, record: &'a Value) {
        let calls = array(&record["metadata"]["toolCalls"]);
        if calls.is_empty()
            && record["content"]
                .as_str()
                .is_some_and(|text| !trim(text).is_empty())
        {
            self.prose.push(record["content"].clone());
        }
        for call in calls {
            if let Some(content) = mutation_content(call) {
                if let Some(id) = call["id"].as_str() {
                    self.calls.insert(id, content.clone());
                }
                self.mutations.push(content);
            }
        }
    }

    fn delivery(&self) -> &[Value] {
        if self.mutations.is_empty() {
            &self.prose
        } else {
            &self.mutations
        }
    }

    fn reject(&mut self, metadata: &Value, pending: &mut Option<Value>) {
        if let Some(part) = nonempty(&metadata["toolCallId"]).and_then(|id| self.calls.get(id)) {
            remove_latest(&mut self.mutations, part);
            if let Some(list) = pending
                .as_mut()
                .and_then(|state| state["candidateParts"].as_array_mut())
            {
                remove_latest(list, part);
            }
        }
        if pending.as_ref().is_some_and(|state| !meaningful(state)) {
            *pending = None;
        }
    }
}

pub(crate) fn pending_rewrite(records: &[Value]) -> Option<Value> {
    let mut pending = None;
    let mut parts = Parts::default();
    for record in records {
        let metadata = &record["metadata"];
        if record["role"] == "assistant" {
            parts.observe_assistant(record);
        }
        if record["role"] == "tool" {
            if metadata["ok"] == true
                && let Some(state) = &mut pending
            {
                update_target(state, metadata);
            }
            if metadata["ok"] == false && kind(record) != "quality-rewrite-feedback" {
                parts.reject(metadata, &mut pending);
                continue;
            }
        }
        let raw = &metadata["qualityRewrite"];
        match kind(record) {
            "quality-event" if clears_on_event(&metadata["qualityEvent"]) => {
                pending = None;
                parts = Parts::default();
            }
            "quality-check-cleared" | "quality-warning" => {
                pending = None;
                parts = Parts::default();
            }
            "quality-check-pending" => {
                if let Some(state) = rewrite(raw, 0.0, parts.delivery()) {
                    pending = Some(state);
                }
            }
            "quality-rewrite-feedback" => {
                parts = Parts::default();
                if let Some(state) = rewrite(raw, 1.0, &[]) {
                    pending = Some(state);
                }
            }
            _ => {}
        }
    }
    pending.filter(meaningful)
}

fn clears_on_event(raw: &Value) -> bool {
    events::event(raw).is_some_and(|event| {
        event["decision"] == "pass"
            || (event["decision"] == "exhausted" && raw.get("outcome").is_none())
    })
}

fn meaningful(value: &Value) -> bool {
    value["attempts"].as_f64().is_some_and(|n| n > 0.0)
        || !array(&value["candidateParts"]).is_empty()
        || !array(&value["targets"]).is_empty()
}

fn remove_latest(values: &mut Vec<Value>, part: &Value) {
    if let Some(index) = values.iter().rposition(|value| value == part) {
        values.remove(index);
    }
}

fn mutation_content(call: &Value) -> Option<Value> {
    if !in_set(
        &call["name"],
        &[
            "write_file",
            "create_file",
            "append_file",
            "replace_in_file",
        ],
    ) {
        return None;
    }
    let args = crate::json::parse(call["arguments"].as_str()?, 0).ok()?;
    ["content", "replacement", "newContent", "newText"]
        .iter()
        .find_map(|key| {
            args[*key]
                .as_str()
                .filter(|value| !trim(value).is_empty())
                .map(Value::from)
        })
}

fn update_target(state: &mut Value, metadata: &Value) {
    let Some(target) = mutation_target(&state["producer"], metadata) else {
        return;
    };
    let Some(targets) = state["targets"].as_array_mut() else {
        return;
    };
    if let Some(previous) = targets
        .iter_mut()
        .find(|entry| entry["path"] == target["path"])
    {
        let mut calls = array(&previous["mutationCallIds"]).to_vec();
        let call = &target["mutationCallIds"][0];
        if !calls.contains(call) {
            calls.push(call.clone());
        }
        let rejected = previous["rejectedHashes"].take();
        *previous = target;
        previous["mutationCallIds"] = Value::Array(calls);
        previous["rejectedHashes"] = rejected;
    } else {
        targets.push(target);
    }
}

fn mutation_target(producer: &Value, metadata: &Value) -> Option<Value> {
    let candidate_type = match producer.as_str()? {
        "runtime" => "runtime.prose",
        "stage" => "stage.prose",
        "dyad" => "dyad.character-response",
        "weaver" => "scene.prose",
        _ => return None,
    };
    let call = nonempty(&metadata["toolCallId"])?;
    let event = &metadata["fileEvent"];
    let path = event["path"].as_str()?;
    let normalized = path.replace('\\', "/");
    if event["kind"] != "file_operation"
        || !truthy(&event["changed"])
        || !in_set(&event["operation"], OPERATIONS)
        || !event["bytes"].is_number()
        || !identity::hash(&event["sha256"])
        || (normalized.split('/').next() == Some("tmp")
            && normalized.split('/').all(|s| !["", ".", ".."].contains(&s)))
        || (producer == "weaver" && !is_scene(path))
    {
        return None;
    }
    Some(json!({
        "id": format!("artifact:{path}"), "kind": "artifact-post-image", "candidateType": candidate_type,
        "path": path, "operation": event["operation"], "mutationCallIds": [call],
        "postImageHash": event["sha256"], "bytes": event["bytes"], "rejectedHashes": []
    }))
}

fn is_scene(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .strip_prefix("scene_")
        .and_then(|name| name.strip_suffix(".md"))
        .is_some_and(|digits| {
            !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
        })
}
