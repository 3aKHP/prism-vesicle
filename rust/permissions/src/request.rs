use std::time::SystemTime;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    PermissionClass, PermissionMode, PermissionRuntimeOptions, ProcessExecutionPlan, ShellCommand,
    ShellPlanResolver, execution_plan_hash, permission_class_for_tool,
};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "decision",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum PermissionResolution {
    AllowOnce {
        resolved_at: String,
    },
    Reject {
        #[serde(skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
        resolved_at: String,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRequest {
    pub id: String,
    pub session_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub arguments: String,
    pub permission_class: PermissionClass,
    pub mode: PermissionMode,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_plan: Option<ProcessExecutionPlan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<PermissionAgent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality_state: Option<Value>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionAgent {
    pub run_id: String,
    pub handle: String,
    pub parent_session_id: String,
}

pub fn create_permission_request(
    session_id: &str,
    tool_call_id: &str,
    tool_name: &str,
    arguments: &str,
    options: &PermissionRuntimeOptions,
    resolver: Option<&dyn ShellPlanResolver>,
) -> Result<PermissionRequest, String> {
    let plan = if tool_name == "shell_exec" {
        Some(
            resolver
                .ok_or("No shell plan resolver is available.")?
                .resolve(ShellCommand::parse(arguments)?, &options.shell_interpreter)?,
        )
    } else {
        None
    };
    request_for_plan(
        session_id,
        tool_call_id,
        tool_name,
        arguments,
        options.mode,
        plan,
    )
}

pub fn request_for_plan(
    session_id: &str,
    tool_call_id: &str,
    tool_name: &str,
    arguments: &str,
    mode: PermissionMode,
    plan: Option<ProcessExecutionPlan>,
) -> Result<PermissionRequest, String> {
    let class = permission_class_for_tool(tool_name);
    if class == PermissionClass::Interaction
        || (class == PermissionClass::ArbitraryExec) != plan.is_some()
    {
        return Err(format!("Invalid permission request plan for {tool_name}."));
    }
    Ok(PermissionRequest {
        id: new_uuid().map_err(|error| error.to_string())?,
        session_id: session_id.into(),
        tool_call_id: tool_call_id.into(),
        tool_name: tool_name.into(),
        arguments: arguments.into(),
        permission_class: class,
        mode,
        created_at: timestamp(),
        plan_hash: plan.as_ref().map(execution_plan_hash),
        execution_plan: plan,
        agent: None,
        quality_state: None,
    })
}

pub fn parse_permission_request(value: &Value) -> Option<PermissionRequest> {
    serde_json::from_value(normalize_permission_request(value)?).ok()
}

pub fn parse_permission_resolution(value: &Value) -> Option<PermissionResolution> {
    serde_json::from_value(value.clone()).ok()
}

/// Project the TS-compatible shape while retaining opaque legacy metadata.
pub fn normalize_permission_request(value: &Value) -> Option<Value> {
    if ![
        "id",
        "sessionId",
        "toolCallId",
        "toolName",
        "arguments",
        "createdAt",
    ]
    .iter()
    .all(|key| value[*key].is_string())
        || !matches!(
            value["mode"].as_str(),
            Some("MANUAL" | "INERTIA" | "MOMENTUM" | "YOLO")
        )
    {
        return None;
    }
    let class = permission_class_for_tool(value["toolName"].as_str()?);
    let expected = json!(class);
    if class == PermissionClass::Interaction
        || (value["permissionClass"] != expected
            && !(class == PermissionClass::SkillExec
                && value["permissionClass"] == "arbitrary_exec"))
    {
        return None;
    }
    let quality = &value["qualityState"];
    if truthy(quality) && !valid_quality_state(quality) {
        return None;
    }
    let mut normalized = value.clone();
    normalized["permissionClass"] = expected;
    Some(normalized)
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        _ => true,
    }
}

fn is_hash(value: &Value) -> bool {
    value.as_str().is_some_and(|hash| {
        hash.len() == 64
            && hash
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn array_of(value: &Value, predicate: impl Fn(&Value) -> bool) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(predicate))
}

fn valid_quality_state(state: &Value) -> bool {
    ["producer", "packId", "packVersion", "ruleVersion"]
        .iter()
        .all(|key| state[*key].is_string())
        && is_hash(&state["manifestSha256"])
        && is_hash(&state["ruleSourceHash"])
        && state["attempts"]
            .as_f64()
            .is_some_and(|n| n >= 0.0 && n.fract() == 0.0)
        && array_of(&state["rejectedHashes"], is_hash)
        && array_of(&state["candidateParts"], Value::is_string)
        && state
            .get("targets")
            .is_none_or(|targets| array_of(targets, valid_target))
}

fn valid_target(target: &Value) -> bool {
    let Some(path) = target["path"].as_str() else {
        return false;
    };
    target["id"] == format!("artifact:{path}")
        && target["kind"] == "artifact-post-image"
        && target["candidateType"].is_string()
        && matches!(
            target["operation"].as_str(),
            Some("create" | "write" | "replace" | "append")
        )
        && target["mutationCallIds"].as_array().is_some_and(|ids| {
            !ids.is_empty()
                && ids
                    .iter()
                    .all(|id| id.as_str().is_some_and(|id| !id.is_empty()))
        })
        && is_hash(&target["postImageHash"])
        && target["bytes"].as_f64().is_some_and(|n| n >= 0.0)
        && array_of(&target["rejectedHashes"], is_hash)
}

pub fn timestamp() -> String {
    DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn new_uuid() -> Result<String, getrandom::Error> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let value = u128::from_be_bytes(bytes);
    Ok(format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        value >> 96,
        (value >> 80) as u16,
        (value >> 64) as u16,
        (value >> 48) as u16,
        value & 0xffff_ffff_ffff
    ))
}
