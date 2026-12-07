use std::collections::HashSet;

use serde_json::{Map, Value, json};

use crate::{
    fields::{
        ENGINES, array, integer, kind, nonempty, pick, put, string_fields, trim, truthy, upsert,
    },
    interaction_payloads::{delegation_decision, permission},
};

pub(crate) fn recover(records: &[Value]) -> Map<String, Value> {
    let answered: HashSet<_> = records
        .iter()
        .filter(|record| record["role"] == "tool")
        .filter_map(|record| record["metadata"]["toolCallId"].as_str())
        .collect();
    let mut state = pending_calls(records, &answered);
    put(&mut state, "pendingPermission", pending_permission(records));
    put(
        &mut state,
        "pendingDelegationRetry",
        pending_retry(records, &answered),
    );
    put(
        &mut state,
        "pendingDelegationDecisionRecovery",
        pending_decision(records),
    );
    state
}

fn pending_calls(records: &[Value], answered: &HashSet<&str>) -> Map<String, Value> {
    let mut state = Map::new();
    let Some(record) = records.iter().rfind(|entry| entry["role"] == "assistant") else {
        return state;
    };
    let metadata = &record["metadata"];
    let calls = array(&metadata["toolCalls"]);
    for (name, outer, inner) in [
        ("request_confirmation", "pendingGate", "gate"),
        ("request_engine_switch", "pendingEngineSwitch", "request"),
        ("ask_user_question", "pendingUserQuestion", "question"),
    ] {
        let Some(call) = calls.iter().find(|call| {
            call["name"] == name && call["id"].as_str().is_some_and(|id| !answered.contains(id))
        }) else {
            continue;
        };
        let args = call["arguments"]
            .as_str()
            .and_then(|args| crate::json::parse(args, 0).ok())
            .unwrap_or(Value::Null);
        let decision = (outer == "pendingUserQuestion"
            && kind(record) == "delegation-decision-point")
            .then(|| delegation_decision(&metadata["decision"]))
            .flatten();
        if outer == "pendingUserQuestion"
            && kind(record) == "delegation-decision-point"
            && decision.is_none()
        {
            continue;
        }
        let request = match outer {
            "pendingGate" => gate(&args),
            "pendingEngineSwitch" => engine_switch(&args),
            _ => decision
                .as_ref()
                .map(|decision| decision["question"].clone())
                .or_else(|| question(&args)),
        };
        if let Some(request) = request {
            let mut pending =
                json!({"toolCallId": call["id"], "assistantContent": record["content"]});
            pending[inner] = request;
            if let Some(decision) = decision {
                pending["delegationDecision"] = decision;
            }
            state.insert(outer.into(), pending);
        }
    }
    state
}

fn gate(args: &Value) -> Option<Value> {
    let mut request =
        json!({"gate": nonblank(&args["gate"])?, "summary": nonblank(&args["summary"])?});
    if let Some(options) = args["options"].as_array() {
        request["options"] = Value::Array(
            options
                .iter()
                .map(|option| {
                    option["label"].as_str()?;
                    let decision = match option["decision"].as_str()? {
                        "confirm" => "confirm",
                        "reject" | "revise" | "chat" => "reject",
                        _ => return None,
                    };
                    let mut option = option.clone();
                    option["decision"] = json!(decision);
                    Some(option)
                })
                .collect::<Option<Vec<_>>>()?,
        );
    }
    Some(request)
}

fn engine_switch(args: &Value) -> Option<Value> {
    let engine = args["targetEngine"].as_str()?;
    if engine == "stage"
        || !ENGINES.contains(&engine)
        || args
            .get("recommendedNextAction")
            .is_some_and(|v| !v.is_string())
    {
        return None;
    }
    let mut request = json!({"targetEngine": engine, "reason": nonblank(&args["reason"])?, "handoffSummary": nonblank(&args["handoffSummary"])?});
    if let Some(action) = nonempty(&args["recommendedNextAction"]) {
        request["recommendedNextAction"] = json!(action);
    }
    Some(request)
}

fn question(args: &Value) -> Option<Value> {
    let header = nonblank(&args["header"])?;
    let question = nonblank(&args["question"])?;
    let options = args["options"].as_array()?;
    if !(2..=4).contains(&options.len()) {
        return None;
    }
    let mut options = options.iter().map(|option| Some(json!({
        "label": nonblank(&option["label"])?, "description": nonblank(&option["description"])?, "kind": "model"
    }))).collect::<Option<Vec<_>>>()?;
    options.extend([
        json!({"label": "Skip", "description": "Let the model continue with its best judgment.", "kind": "skip"}),
        json!({"label": "Answer freely", "description": "Type an open-ended answer instead of choosing a preset option.", "kind": "freeform"}),
    ]);
    Some(json!({"header": header, "question": question, "options": options}))
}

fn nonblank(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| !trim(value).is_empty())
}

fn pending_permission(records: &[Value]) -> Option<Value> {
    let resolved: HashSet<_> = records
        .iter()
        .filter(|entry| kind(entry) == "permission-resolution")
        .filter_map(|entry| entry["metadata"]["requestId"].as_str())
        .collect();
    records
        .iter()
        .rev()
        .filter(|entry| kind(entry) == "permission-request")
        .filter_map(|entry| permission(&entry["metadata"]["request"]))
        .find(|request| {
            request["id"]
                .as_str()
                .is_some_and(|id| !resolved.contains(id))
        })
}

fn pending_retry(records: &[Value], answered: &HashSet<&str>) -> Option<Value> {
    let mut intents = Vec::new();
    let mut authorized = HashSet::new();
    for record in records {
        let metadata = &record["metadata"];
        if kind(record) == "delegation-retry-intent" {
            let intent = &metadata["retryIntent"];
            let fields = [
                "interactionId",
                "failedRunId",
                "delegationId",
                "retryCallId",
            ];
            if string_fields(intent, &fields)
                && intent["id"].is_string()
                && integer(&intent["attempt"], 1.0)
            {
                let mut parsed = Value::Object(pick(intent, &fields));
                parsed["intentId"] = intent["id"].clone();
                parsed["attempt"] = intent["attempt"].clone();
                upsert(&mut intents, parsed, |item| {
                    item["intentId"] == intent["id"]
                });
            }
        }
        if kind(record) == "delegation-decision-resolution"
            && metadata["optionId"] == "retry"
            && let Some(id) = metadata["retryIntentId"].as_str()
        {
            authorized.insert(id);
        }
    }
    intents.into_iter().rev().find(|intent| {
        intent["intentId"]
            .as_str()
            .is_some_and(|id| authorized.contains(id))
            && intent["retryCallId"]
                .as_str()
                .is_some_and(|id| !answered.contains(id))
    })
}

fn pending_decision(records: &[Value]) -> Option<Value> {
    let mut persisted = Vec::new();
    let mut restored = HashSet::new();
    for record in records {
        let metadata = &record["metadata"];
        if record["role"] == "tool"
            && truthy(&metadata["delegationDecision"])
            && let Some(decision) = delegation_decision(&metadata["delegationDecision"])
        {
            let id = decision["failed"]["runId"].clone();
            upsert(&mut persisted, decision, |item| {
                item["failed"]["runId"] == id
            });
        }
        if record["role"] == "assistant"
            && kind(record) == "delegation-decision-point"
            && delegation_decision(&metadata["decision"]).is_some()
            && let Some(id) = metadata["decision"]["failed"]["runId"].as_str()
        {
            restored.insert(id);
        }
    }
    persisted.into_iter().rev().find(|decision| {
        decision["failed"]["runId"]
            .as_str()
            .is_some_and(|id| !restored.contains(id))
    })
}
