use serde_json::{Value, json};

use crate::{
    fields::{ENGINES, array, array_of, in_set, integer, nonempty, pick, put, string_fields},
    identity,
    message_fields::{self, finite},
};

pub(super) const OPERATIONS: &[&str] = &["create", "write", "replace", "append"];

pub(super) fn candidate_type(value: &Value) -> bool {
    in_set(
        value,
        &[
            "runtime.prose",
            "stage.prose",
            "dyad.character-response",
            "scene.prose",
            "orchestrator-authored-prose",
            "audit.target-prose",
        ],
    )
}

pub(super) fn event(value: &Value) -> Option<Value> {
    let decision = value["decision"].as_str()?;
    if !["pass", "observe", "rewrite", "exhausted"].contains(&decision)
        || value["guard"] != "anti-ai-flavor"
        || !string_fields(
            value,
            &[
                "packId",
                "packVersion",
                "manifestSha256",
                "ruleVersion",
                "ruleSourceHash",
                "producer",
                "mode",
            ],
        )
        || !candidate_type(&value["candidateType"])
        || !identity::hash(&value["candidateHash"])
        || !integer(&value["attempt"], f64::NEG_INFINITY)
        || !array_of(&value["findingIds"], Value::is_string)
        || !value["detectorMs"].is_number()
        || value.get("judgeStatus").is_some_and(|status| {
            !in_set(
                status,
                &["not-run", "valid", "invalid", "timed-out", "unavailable"],
            )
        })
        || value
            .get("judgeMs")
            .is_some_and(|ms| !ms.as_f64().is_some_and(|n| n.is_finite() && n >= 0.0))
        || ["judgeProvider", "judgeModel"]
            .iter()
            .any(|key| value.get(*key).is_some_and(|v| nonempty(v).is_none()))
        || value
            .get("judgeRequestCount")
            .is_some_and(|n| !integer(n, 0.0))
    {
        return None;
    }
    let mut parsed = value.clone();
    for (key, parser) in [
        (
            "judgeUsage",
            message_fields::usage as fn(&Value) -> Option<Value>,
        ),
        ("experimentalJudge", judge_profile),
    ] {
        if let Some(raw) = value.get(key) {
            parsed[key] = parser(raw)?;
        }
    }
    let has_findings = !array(&value["findingIds"]).is_empty();
    let (default_outcome, default_action) = match decision {
        "rewrite" => ("rewrite-required", "rewrite"),
        "exhausted" => ("exhausted", "ask-user"),
        _ => (
            if has_findings { "findings" } else { "clean" },
            if decision == "observe" {
                "observe"
            } else {
                "deliver"
            },
        ),
    };
    if !in_set(
        &value["outcome"],
        &[
            "clean",
            "findings",
            "rewrite-required",
            "exhausted",
            "inconclusive",
        ],
    ) {
        parsed["outcome"] = json!(default_outcome);
    }
    if !in_set(
        &value["action"],
        &["deliver", "observe", "rewrite", "ask-user"],
    ) {
        parsed["action"] = json!(default_action);
    }
    parsed["policyVersion"] = json!("quality-policy/v1");
    let mut targets: Vec<_> = array(&value["targets"])
        .iter()
        .filter_map(event_target)
        .collect();
    if targets.is_empty() {
        let status = match parsed["outcome"].as_str() {
            Some("exhausted") => "warning",
            Some("rewrite-required") => "rewrite-required",
            _ if has_findings => "findings",
            _ => "clean",
        };
        targets.push(json!({
            "id": format!("assistant:{}", value["candidateHash"].as_str()?),
            "kind": "assistant-response", "candidateHash": value["candidateHash"],
            "status": status, "findingIds": value["findingIds"], "findings": []
        }));
    }
    parsed["targets"] = Value::Array(targets);
    Some(parsed)
}

pub(super) fn judge_profile(value: &Value) -> Option<Value> {
    let timeout = &value["judgeTimeoutMs"];
    if !in_set(&value["mode"], &["observe", "rewrite"])
        || nonempty(&value["providerId"]).is_none()
        || nonempty(&value["modelId"]).is_none()
        || !in_set(
            &value["protocol"],
            &[
                "openai-chat-compatible",
                "anthropic-messages",
                "gemini-generate-content",
            ],
        )
        || !integer(timeout, 1000.0)
        || timeout.as_f64()? > 180_000.0
        || !identity::hash(&value["configIdentity"])
    {
        return None;
    }
    Some(Value::Object(pick(
        value,
        &[
            "mode",
            "providerId",
            "modelId",
            "protocol",
            "judgeTimeoutMs",
            "configIdentity",
        ],
    )))
}

fn event_target(value: &Value) -> Option<Value> {
    if !value["id"].is_string()
        || !in_set(
            &value["kind"],
            &["assistant-response", "artifact-post-image"],
        )
        || !identity::hash(&value["candidateHash"])
        || !in_set(
            &value["status"],
            &["clean", "findings", "rewrite-required", "warning"],
        )
        || !array_of(&value["findingIds"], Value::is_string)
    {
        return None;
    }
    let findings: Vec<_> = value["findings"]
        .as_array()?
        .iter()
        .filter_map(finding)
        .collect();
    let mut output = pick(
        value,
        &["id", "kind", "candidateHash", "status", "findingIds"],
    );
    output.insert("findings".into(), Value::Array(findings));
    put(&mut output, "path", value["path"].as_str().map(Value::from));
    put(
        &mut output,
        "bytes",
        value["bytes"]
            .as_f64()
            .filter(|n| *n >= 0.0)
            .map(|_| value["bytes"].clone()),
    );
    if in_set(
        &value["warningReason"],
        &[
            "target-unreadable",
            "target-oversize",
            "detector-budget-exhausted",
            "judge-invalid",
            "judge-timeout",
            "judge-unavailable",
        ],
    ) {
        output.insert("warningReason".into(), value["warningReason"].clone());
    }
    Some(Value::Object(output))
}

fn finding(value: &Value) -> Option<Value> {
    if !string_fields(value, &["ruleId", "title", "severity", "evidence"])
        || !in_set(&value["maturity"], &["experimental", "stable"])
        || !in_set(&value["source"], &["detector", "judge"])
    {
        return None;
    }
    let mut output = pick(
        value,
        &[
            "ruleId", "title", "severity", "maturity", "evidence", "source",
        ],
    );
    let confidence = &value["confidence"];
    if finite(confidence)
        && confidence
            .as_f64()
            .is_some_and(|n| (0.0..=1.0).contains(&n))
    {
        output.insert("confidence".into(), confidence.clone());
    }
    Some(Value::Object(output))
}

pub(super) fn warning(value: &Value) -> Option<Value> {
    if !value["id"].is_string()
        || value["guard"] != "anti-ai-flavor"
        || !in_set(&value["producer"], ENGINES)
        || !in_set(
            &value["reason"],
            &[
                "exhausted",
                "judge-invalid",
                "judge-timeout",
                "judge-unavailable",
                "detector-budget-exhausted",
                "target-unreadable",
                "target-oversize",
                "user-abandoned",
            ],
        )
        || !integer(&value["attempt"], f64::NEG_INFINITY)
    {
        return None;
    }
    let targets: Vec<_> = value["targets"]
        .as_array()?
        .iter()
        .filter_map(event_target)
        .collect();
    if targets.is_empty() {
        return None;
    }
    let mut output = pick(value, &["id", "guard", "producer", "reason", "attempt"]);
    output.insert("targets".into(), Value::Array(targets));
    Some(Value::Object(output))
}

pub(super) fn resolution(value: &Value) -> Option<&Value> {
    (value["warningId"].is_string()
        && in_set(
            &value["resolution"],
            &["revised-clean", "accepted-by-user", "stopped-by-user"],
        )
        && array_of(&value["targetIds"], Value::is_string))
    .then_some(value)
}
