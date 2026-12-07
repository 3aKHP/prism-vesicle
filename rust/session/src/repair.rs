use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

use crate::fields::{array, kind, nonempty};

pub(crate) fn repair(messages: &mut Vec<Value>, records: &[Value], preserved: &HashSet<&str>) {
    apply_background_process_completions(messages, records);
    append_indeterminate_process_results(messages, records);
    append_dangling_tool_results(messages, preserved);
}

fn apply_background_process_completions(messages: &mut [Value], records: &[Value]) {
    let completed: HashMap<_, _> = records
        .iter()
        .filter_map(|record| {
            let metadata = &record["metadata"];
            (kind(record) == "background-process-completed"
                && metadata["processEvent"]["kind"] == "process_exec")
                .then(|| {
                    Some((
                        metadata["parentToolCallId"].as_str()?,
                        &metadata["processEvent"],
                    ))
                })
                .flatten()
        })
        .collect();
    for message in messages
        .iter_mut()
        .filter(|message| message["role"] == "tool")
    {
        if let Some(event) = nonempty(&message["toolCallId"]).and_then(|id| completed.get(id)) {
            message["toolProcessEvent"] = (*event).clone();
        }
    }
}

fn append_indeterminate_process_results(messages: &mut Vec<Value>, records: &[Value]) {
    let finished: HashSet<_> = records
        .iter()
        .filter(|record| record["role"] == "tool")
        .filter_map(|record| record["metadata"]["permissionRequestId"].as_str())
        .collect();
    let answered: HashSet<_> = messages
        .iter()
        .filter_map(|message| nonempty(&message["toolCallId"]).map(str::to_owned))
        .collect();
    let unresolved: HashSet<_> = records
        .iter()
        .filter(|record| kind(record) == "process-started")
        .filter_map(|record| {
            let metadata = &record["metadata"];
            let id = metadata["toolCallId"].as_str()?;
            let request = metadata["requestId"].as_str()?;
            (!finished.contains(request) && !answered.contains(id)).then_some(id)
        })
        .collect();
    splice_results(
        messages,
        |id| unresolved.contains(id),
        "process-indeterminate",
        r#"{"ok":false,"result":"The approved host process started before Vesicle stopped, but no completion record exists. Its side effects are indeterminate and the call was not replayed."}"#,
    );
}

fn append_dangling_tool_results(messages: &mut Vec<Value>, preserved: &HashSet<&str>) {
    let answered: HashSet<_> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .filter_map(|message| nonempty(&message["toolCallId"]).map(str::to_owned))
        .collect();
    splice_results(
        messages,
        |id| !answered.contains(id) && !preserved.contains(id),
        "tool-interrupted",
        r#"{"ok":false,"result":"This tool call was not resolved with a durable result before Vesicle stopped. It was not replayed because its side effects may be indeterminate."}"#,
    );
}

fn splice_results(
    messages: &mut Vec<Value>,
    needs_result: impl Fn(&str) -> bool,
    kind: &str,
    content: &str,
) {
    let old = std::mem::take(messages);
    messages.reserve(old.len());
    for message in old {
        let results: Vec<_> = if message["role"] == "assistant" {
            array(&message["toolCalls"]).iter().filter_map(|call| call["id"].as_str()).filter(|id| needs_result(id))
                .map(|id| json!({"role": "tool", "toolCallId": id, "toolOk": false, "kind": kind, "content": content})).collect()
        } else {
            Vec::new()
        };
        messages.push(message);
        messages.extend(results);
    }
}
