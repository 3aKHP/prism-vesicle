mod events;
mod rewrite;

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::fields::{array, array_of, in_set, integer, kind, pick, put, upsert};

use self::events::{event, resolution, warning};
pub(super) use self::rewrite::pending_rewrite;
use self::rewrite::{candidate, rewrite};

pub(crate) fn project(records: &[Value]) -> Map<String, Value> {
    let mut state = Map::new();
    state.insert("qualityEvents".into(), Value::Array(events(records)));
    state.insert("qualityWarnings".into(), Value::Array(warnings(records)));
    put(
        &mut state,
        "pendingQualityRewrite",
        pending_rewrite(records),
    );
    put(
        &mut state,
        "pendingQualityDecision",
        pending_decision(records),
    );
    state
}

pub(crate) fn events(records: &[Value]) -> Vec<Value> {
    records
        .iter()
        .filter(|record| kind(record) == "quality-event")
        .filter_map(|record| event(&record["metadata"]["qualityEvent"]))
        .collect()
}

pub(crate) fn pending_decision(records: &[Value]) -> Option<Value> {
    let mut points = Vec::new();
    let mut cleared = HashSet::new();
    let mut resolutions = Vec::new();
    for record in records {
        let metadata = &record["metadata"];
        match kind(record) {
            "quality-warning" => {
                if let Some(point) = decision(&metadata["qualityDecision"]) {
                    let id = point["request"]["id"].clone();
                    upsert(&mut points, point, |point| point["request"]["id"] == id);
                }
            }
            "quality-check-cleared" => {
                if let Some(id) = metadata["warningId"].as_str() {
                    cleared.insert(id);
                }
            }
            "quality-resolution" => resolutions.extend(resolution(&metadata["qualityResolution"])),
            _ => {}
        }
    }
    points.into_iter().rev().find(|point| {
        let warning = &point["warning"];
        if warning["id"]
            .as_str()
            .is_some_and(|id| cleared.contains(id))
        {
            return false;
        }
        let mut clean = HashSet::new();
        for result in resolutions
            .iter()
            .filter(|result| result["warningId"] == warning["id"])
        {
            if result["resolution"] != "revised-clean" {
                return false;
            }
            clean.extend(array(&result["targetIds"]).iter().filter_map(Value::as_str));
        }
        array(&warning["targets"])
            .iter()
            .any(|target| target["id"].as_str().is_some_and(|id| !clean.contains(id)))
    })
}

fn decision(value: &Value) -> Option<Value> {
    let warning = warning(&value["warning"])?;
    let request = &value["request"];
    if request["id"] != warning["id"]
        || request["producer"] != warning["producer"]
        || !in_set(&request["reason"], &["exhausted", "interrupted"])
        || !integer(&request["findingCount"], f64::NEG_INFINITY)
        || !request["canRetry"].is_boolean()
        || !in_set(&value["phase"], &["before-mutations", "after-mutations"])
        || !value["candidateRecorded"].is_boolean()
    {
        return None;
    }
    let targets = request["targets"]
        .as_array()?
        .iter()
        .filter_map(|target| {
            target["id"].as_str()?;
            if !array_of(&target["findingIds"], Value::is_string) {
                return None;
            }
            let mut selected = pick(target, &["id", "findingIds"]);
            put(
                &mut selected,
                "path",
                target["path"].as_str().map(Value::from),
            );
            Some(Value::Object(selected))
        })
        .collect();
    let mut output = pick(
        request,
        &["id", "reason", "producer", "findingCount", "canRetry"],
    );
    put(
        &mut output,
        "blockedReason",
        request["blockedReason"].as_str().map(Value::from),
    );
    output.insert("targets".into(), Value::Array(targets));
    Some(json!({
        "request": output, "warning": warning, "candidate": candidate(&value["candidate"])?,
        "qualityState": rewrite(&value["qualityState"], 0.0, &[])?,
        "phase": value["phase"], "candidateRecorded": value["candidateRecorded"]
    }))
}

fn warnings(records: &[Value]) -> Vec<Value> {
    let mut warnings = Vec::new();
    let mut latest = HashMap::new();
    for record in records {
        let metadata = &record["metadata"];
        if kind(record) == "quality-warning" {
            if let Some(warning) = warning(&metadata["qualityWarning"]) {
                let id = warning["id"].clone();
                for target in array(&warning["targets"]) {
                    if let Some(target_id) = target["id"].as_str() {
                        latest.insert(target_id.to_owned(), id.clone());
                    }
                }
                upsert(&mut warnings, warning, |warning| warning["id"] == id);
            }
        } else if kind(record) == "quality-resolution"
            && let Some(result) = resolution(&metadata["qualityResolution"])
            && let Some(warning) = warnings
                .iter_mut()
                .find(|warning| warning["id"] == result["warningId"])
            && let Some(targets) = warning["targets"].as_array_mut()
        {
            let ids = array(&result["targetIds"]);
            if result["resolution"] == "revised-clean" {
                targets.retain(|target| !ids.contains(&target["id"]));
            } else {
                for target in targets
                    .iter_mut()
                    .filter(|target| ids.contains(&target["id"]))
                {
                    target["resolution"] = result["resolution"].clone();
                }
            }
        }
    }
    warnings.retain_mut(|warning| {
        let id = warning["id"].clone();
        let targets = warning["targets"].as_array_mut().expect("parsed targets");
        targets.retain(|target| target["id"].as_str().and_then(|key| latest.get(key)) == Some(&id));
        !targets.is_empty()
    });
    warnings
}
