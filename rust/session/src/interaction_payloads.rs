use std::collections::HashSet;

use serde_json::{Value, json};

use crate::{
    fields::{ENGINES, array_of, in_set, integer, nonempty, pick, string_fields, truthy},
    identity,
};

pub(crate) fn delegation_decision(raw: &Value) -> Option<Value> {
    let question = &raw["question"];
    let failed = &raw["failed"];
    let binding = &failed["delegation"];
    let engine = &binding["parentEngine"];
    let category = &failed["errorCategory"];
    if !in_set(engine, ENGINES)
        || !in_set(
            category,
            &[
                "unsupported",
                "invalid_request",
                "denied",
                "not_found",
                "conflict",
                "transient",
                "failed",
            ],
        )
        || !in_set(&binding["mode"], &["foreground", "background"])
        || !integer(&binding["retryLimit"], 0.0)
        || !integer(&binding["attempt"], 1.0)
    {
        return None;
    }
    let strings = [
        "id",
        "agent",
        "purpose",
        "packId",
        "packVersion",
        "driverId",
        "driverVersion",
    ];
    if !strings.iter().all(|key| nonempty(&binding[*key]).is_some()) {
        return None;
    }
    let options = question["options"].as_array()?;
    if !(2..=4).contains(&options.len()) {
        return None;
    }
    let mut ids = HashSet::new();
    let options = options.iter().map(|item| {
        let id = nonempty(&item["id"])?;
        ids.insert(id).then_some(json!({
            "id": id, "label": nonempty(&item["label"])?, "description": nonempty(&item["description"])?, "kind": "model"
        }))
    }).collect::<Option<Vec<_>>>()?;
    Some(json!({
        "interactionId": nonempty(&raw["interactionId"])?,
        "question": {"header": nonempty(&question["header"])?, "question": nonempty(&question["question"])?, "options": options},
        "failed": {"runId": nonempty(&failed["runId"])?, "handle": nonempty(&failed["handle"])?, "errorCategory": category,
            "delegation": pick(binding, &["id", "agent", "mode", "purpose", "retryLimit", "attempt", "parentEngine", "packId", "packVersion", "driverId", "driverVersion"])}
    }))
}

pub(crate) fn permission(request: &Value) -> Option<Value> {
    if !string_fields(
        request,
        &[
            "id",
            "sessionId",
            "toolCallId",
            "toolName",
            "arguments",
            "createdAt",
        ],
    ) || !in_set(&request["mode"], &["MANUAL", "INERTIA", "MOMENTUM", "YOLO"])
    {
        return None;
    }
    let tool = request["toolName"].as_str()?;
    let class = match tool {
        "request_confirmation" | "request_engine_switch" | "ask_user_question" => return None,
        "run_skill_script" => "skill_exec",
        "shell_exec" => "arbitrary_exec",
        "stat_path"
        | "list_directory"
        | "grep_files"
        | "read_file"
        | "view_image"
        | "web_search"
        | "web_fetch"
        | "web_map"
        | "web_crawl"
        | "web_research"
        | "list_agents"
        | "wait_agent"
        | "shell_output"
        | "read_instructions"
        | "read_skill_resource" => "observe",
        _ => "mutate",
    };
    if !(request["permissionClass"] == class
        || (tool == "run_skill_script" && request["permissionClass"] == "arbitrary_exec"))
    {
        return None;
    }
    let quality = &request["qualityState"];
    if truthy(quality) && !valid_permission_quality(quality) {
        return None;
    }
    let mut parsed = request.clone();
    parsed["permissionClass"] = json!(class);
    Some(parsed)
}

fn valid_permission_quality(state: &Value) -> bool {
    string_fields(state, &["producer", "packId", "packVersion", "ruleVersion"])
        && identity::hash(&state["manifestSha256"])
        && identity::hash(&state["ruleSourceHash"])
        && integer(&state["attempts"], 0.0)
        && array_of(&state["rejectedHashes"], identity::hash)
        && array_of(&state["candidateParts"], Value::is_string)
        && state.get("targets").is_none_or(|targets| {
            array_of(targets, |item| {
                let Some(path) = item["path"].as_str() else {
                    return false;
                };
                item["id"] == format!("artifact:{path}")
                    && item["kind"] == "artifact-post-image"
                    && item["candidateType"].is_string()
                    && in_set(
                        &item["operation"],
                        &["create", "write", "replace", "append"],
                    )
                    && array_of(&item["mutationCallIds"], |id| nonempty(id).is_some())
                    && item["mutationCallIds"]
                        .as_array()
                        .is_some_and(|ids| !ids.is_empty())
                    && identity::hash(&item["postImageHash"])
                    && item["bytes"].as_f64().is_some_and(|bytes| bytes >= 0.0)
                    && array_of(&item["rejectedHashes"], identity::hash)
            })
        })
}
