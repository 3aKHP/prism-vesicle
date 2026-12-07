use std::collections::HashSet;

use serde_json::{Value, json};

use crate::fields::{ENGINES, in_set, integer, nonempty, pick};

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

pub(crate) use vesicle_permissions::normalize_permission_request as permission;
