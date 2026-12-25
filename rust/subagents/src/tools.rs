use std::sync::Arc;

use serde_json::{Map, Value, json};
use vesicle_agent_loop::provider::{FunctionDefinition, ToolCall, ToolDefinition};
use vesicle_harness::{AssetStack, load_selection};

use crate::{
    driver::{
        HarnessAdapterError, HarnessAdapterErrorCategory, HarnessDelegationFailedRun,
        bind_harness_delegation, harness_delegation_failure_decision,
        harness_delegation_failure_interaction, is_bundled_host_agent_id,
        normalize_harness_adapter_error,
    },
    manager::AgentManager,
    profile::{list_agent_profiles, load_agent_profile},
    store::AgentStore,
    types::{
        AgentDelegationMetadata, AgentExecutionMode, AgentInvocationContext, AgentSpec,
        AgentTerminalResult, AgentTerminalStatus, AgentToolResult,
    },
};

pub const AGENT_TOOL_NAMES: [&str; 5] = [
    "spawn_agent",
    "list_agents",
    "send_message",
    "interrupt_agent",
    "wait_agent",
];

pub fn is_agent_tool(name: &str) -> bool {
    AGENT_TOOL_NAMES.contains(&name)
}

/// Exact model-visible SubAgent control tool definitions matching `src/core/agents/tools.ts`.
pub fn agent_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition::Function {
            function: FunctionDefinition {
                name: "spawn_agent".into(),
                description: "Start a specialized SubAgent. Foreground waits for its result while the TUI remains responsive; background returns immediately and delivers completion later. Multiple spawn_agent calls in one response run in parallel.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "profile": {
                            "type": "string",
                            "description": "Installed Agent Profile id. Call list_agents to discover profiles."
                        },
                        "description": {
                            "type": "string",
                            "description": "Short user-visible task label."
                        },
                        "prompt": {
                            "type": "string",
                            "description": "Self-contained delegated task and required deliverable."
                        },
                        "mode": {
                            "type": "string",
                            "enum": ["foreground", "background"],
                            "description": "Optional execution override; defaults to the profile."
                        }
                    },
                    "required": ["profile", "description", "prompt"],
                    "additionalProperties": false
                }),
            },
        },
        ToolDefinition::Function {
            function: FunctionDefinition {
                name: "list_agents".into(),
                description: "List installed Agent Profiles and current-session SubAgents with their short handles and lifecycle state.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
        },
        ToolDefinition::Function {
            function: FunctionDefinition {
                name: "send_message".into(),
                description: "Queue additional instructions for a running SubAgent by short handle. The child receives them at its next provider-request boundary.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "agent_id": {
                            "type": "string",
                            "description": "Short handle returned by spawn_agent or list_agents, for example explore-1. Legacy full ids remain accepted."
                        },
                        "message": { "type": "string" }
                    },
                    "required": ["agent_id", "message"],
                    "additionalProperties": false
                }),
            },
        },
        ToolDefinition::Function {
            function: FunctionDefinition {
                name: "interrupt_agent".into(),
                description: "Cancel a running or queued SubAgent by short handle.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "agent_id": {
                            "type": "string",
                            "description": "Short SubAgent handle, for example explore-1."
                        }
                    },
                    "required": ["agent_id"],
                    "additionalProperties": false
                }),
            },
        },
        ToolDefinition::Function {
            function: FunctionDefinition {
                name: "wait_agent".into(),
                description: "Explicitly wait for one SubAgent by short handle and return its terminal result. Background completion notifications normally make polling unnecessary.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "agent_id": {
                            "type": "string",
                            "description": "Short SubAgent handle, for example explore-1."
                        }
                    },
                    "required": ["agent_id"],
                    "additionalProperties": false
                }),
            },
        },
    ]
}

enum ToolError {
    Adapter(HarnessAdapterError),
    Message(String),
}

impl From<HarnessAdapterError> for ToolError {
    fn from(error: HarnessAdapterError) -> Self {
        Self::Adapter(error)
    }
}

impl From<String> for ToolError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

/// Execute one of the 5 model-visible SubAgent control tools.
pub async fn execute_agent_tool(
    call: &ToolCall,
    manager: &Arc<AgentManager>,
    parent_session_id: &str,
    invocation: AgentInvocationContext,
) -> AgentToolResult {
    match execute_agent_tool_inner(call, manager, parent_session_id, &invocation).await {
        Ok(result) => result,
        Err(error) => {
            if let Some(ref harness) = invocation.harness {
                let normalized = match error {
                    ToolError::Adapter(err) => err,
                    ToolError::Message(msg) => normalize_harness_adapter_error(&msg),
                };
                let mut result = fail(
                    call,
                    serde_json::to_string(&json!({
                        "error": {
                            "category": normalized.category,
                            "message": normalized.message,
                        }
                    }))
                    .unwrap_or_else(|_| normalized.message.clone()),
                );
                if call.name == "spawn_agent"
                    && let Ok(agents) =
                        AgentStore::new(&invocation.root_dir).list_by_parent(parent_session_id)
                    && let Some(failed) = agents.into_iter().find(|agent| {
                        agent.spec.parent_tool_call_id == call.id && agent.spec.delegation.is_some()
                    })
                    && let Some(delegation) = failed.spec.delegation
                    && let Ok(decision) = harness_delegation_failure_decision(
                        harness,
                        &invocation.parent_engine,
                        HarnessDelegationFailedRun {
                            run_id: failed.run_id,
                            handle: failed.handle,
                            delegation,
                            error_category: normalized.category,
                        },
                    )
                {
                    result.delegation_decision = Some(decision);
                }
                result
            } else {
                let msg = match error {
                    ToolError::Adapter(err) => err.message,
                    ToolError::Message(msg) => msg,
                };
                fail(call, msg)
            }
        }
    }
}

async fn execute_agent_tool_inner(
    call: &ToolCall,
    manager: &Arc<AgentManager>,
    parent_session_id: &str,
    invocation: &AgentInvocationContext,
) -> Result<AgentToolResult, ToolError> {
    let args = parse_args(&call.arguments)?;
    match call.name.as_str() {
        "list_agents" => {
            let selection = load_selection(
                &invocation.root_dir,
                &invocation.user_config_dir,
                &invocation.bundle_dir,
            )
            .map_err(|code| format!("Cannot resolve active Harness selection: {code}"))?;
            let assets = AssetStack::new(
                &selection,
                &invocation.root_dir,
                &invocation.user_config_dir,
                &invocation.bundle_dir,
            );
            let profiles = list_agent_profiles(&assets)?;
            let agents = AgentStore::new(&invocation.root_dir).list_by_parent(parent_session_id)?;
            let payload = json!({
                "profiles": profiles.iter().map(|profile| json!({
                    "id": profile.id,
                    "displayName": profile.display_name,
                    "description": profile.description,
                    "defaultMode": profile.default_mode,
                    "contextMode": profile.context_mode,
                })).collect::<Vec<_>>(),
                "agents": agents.iter().map(|agent| json!({
                    "agent_id": agent.handle,
                    "profile": agent.spec.profile_id,
                    "description": agent.spec.description,
                    "status": agent.status,
                    "mode": agent.spec.mode,
                })).collect::<Vec<_>>(),
            });
            Ok(ok(
                call,
                serde_json::to_string(&payload).map_err(|e| e.to_string())?,
            ))
        }
        "spawn_agent" => {
            let profile_id = required_string(&args, "profile")?;
            let requested_mode = match optional_string(&args, "mode")? {
                None => None,
                Some(value) if value == "foreground" => Some(AgentExecutionMode::Foreground),
                Some(value) if value == "background" => Some(AgentExecutionMode::Background),
                Some(_) => return Err("mode must be foreground or background.".to_owned().into()),
            };

            let (delegation, delegation_failure) = if let Some(ref harness) = invocation.harness
                && !is_bundled_host_agent_id(&profile_id)
            {
                let bound = bind_harness_delegation(
                    harness,
                    &invocation.parent_engine,
                    &profile_id,
                    requested_mode,
                )?;
                let failure =
                    harness_delegation_failure_interaction(harness, &invocation.parent_engine)?;
                (
                    Some(AgentDelegationMetadata { bound, attempt: 1 }),
                    Some(failure),
                )
            } else {
                (None, None)
            };

            let selection = load_selection(
                &invocation.root_dir,
                &invocation.user_config_dir,
                &invocation.bundle_dir,
            )
            .map_err(|code| format!("Cannot resolve active Harness selection: {code}"))?;
            let assets = AssetStack::new(
                &selection,
                &invocation.root_dir,
                &invocation.user_config_dir,
                &invocation.bundle_dir,
            );
            let profile = load_agent_profile(&profile_id, &assets)?;

            let mode = delegation
                .as_ref()
                .map(|d| d.bound.mode)
                .or(requested_mode)
                .unwrap_or(profile.default_mode);
            let spec = AgentSpec {
                profile_id: profile_id.clone(),
                description: sanitize_agent_description(&required_string(&args, "description")?)?,
                prompt: required_string(&args, "prompt")?,
                mode,
                parent_session_id: parent_session_id.to_owned(),
                parent_tool_call_id: call.id.clone(),
                delegation: delegation.clone(),
                delegation_failure,
            };

            let mut child = manager.spawn(spec.clone(), Some(invocation.clone()))?;
            if spec.mode == AgentExecutionMode::Background {
                let mut body = Map::new();
                body.insert("status".into(), json!("accepted"));
                body.insert("agent_id".into(), json!(child.handle));
                body.insert("profile".into(), json!(profile_id));
                body.insert("mode".into(), json!(spec.mode));
                if let Some(ref del) = spec.delegation {
                    body.insert("delegation".into(), public_delegation(del));
                }

                let mut event = Map::new();
                event.insert("kind".into(), json!("subagent"));
                event.insert("handle".into(), json!(child.handle));
                event.insert("profileId".into(), json!(profile_id));
                event.insert("mode".into(), json!(spec.mode));
                event.insert("status".into(), json!("accepted"));
                if let Some(ref del) = spec.delegation {
                    event.insert("delegation".into(), json!(del));
                }

                let mut result = ok(
                    call,
                    serde_json::to_string(&Value::Object(body)).map_err(|e| e.to_string())?,
                );
                result.agent_event = Some(Value::Object(event));
                return Ok(result);
            }

            let terminal = child.wait().await;
            let mut tool_result = agent_terminal_tool_result(call, &terminal)?;
            if terminal.status == AgentTerminalStatus::Failed
                && let Some(ref harness) = invocation.harness
                && let Some(ref del) = terminal.delegation
            {
                let decision = harness_delegation_failure_decision(
                    harness,
                    &invocation.parent_engine,
                    HarnessDelegationFailedRun {
                        run_id: terminal.run_id.clone(),
                        handle: terminal.handle.clone(),
                        delegation: del.clone(),
                        error_category: terminal
                            .error_category
                            .unwrap_or(HarnessAdapterErrorCategory::Failed),
                    },
                )?;
                tool_result.delegation_decision = Some(decision);
            }
            Ok(tool_result)
        }
        "send_message" => {
            let reference = required_string(&args, "agent_id")?;
            let message = required_string(&args, "message")?;
            if manager.send_message(&reference, &message, parent_session_id) {
                Ok(ok(call, format!("Message queued for {reference}.")))
            } else {
                Ok(fail(call, format!("SubAgent is not running: {reference}.")))
            }
        }
        "interrupt_agent" => {
            let reference = required_string(&args, "agent_id")?;
            if manager.interrupt(&reference, parent_session_id) {
                Ok(ok(call, format!("Interrupt requested for {reference}.")))
            } else {
                Ok(fail(call, format!("SubAgent is not running: {reference}.")))
            }
        }
        "wait_agent" => {
            let reference = required_string(&args, "agent_id")?;
            let Some(result) = manager.wait(&reference, parent_session_id).await? else {
                return Ok(fail(call, format!("Unknown SubAgent: {reference}.")));
            };
            // Explicit waiting consumes a background result in-band; acknowledge
            // its durable inbox copy so automatic parent continuation cannot
            // deliver the same result a second time.
            if result.mode == AgentExecutionMode::Background {
                AgentStore::new(&invocation.root_dir)
                    .acknowledge_agent_result(parent_session_id, &result.run_id)?;
                manager.report_integrated(&result);
            }
            Ok(agent_terminal_tool_result(call, &result)?)
        }
        other => Ok(fail(call, format!("Unknown SubAgent tool: {other}."))),
    }
}

pub fn agent_terminal_tool_result(
    call: &ToolCall,
    result: &AgentTerminalResult,
) -> Result<AgentToolResult, String> {
    let body =
        serde_json::to_string(&public_agent_result(result)).map_err(|error| error.to_string())?;
    let mut tool_result = if result.status == AgentTerminalStatus::Completed {
        ok(call, body)
    } else {
        fail(call, body)
    };
    let mut event = Map::new();
    event.insert("kind".into(), json!("subagent"));
    event.insert("handle".into(), json!(result.handle));
    event.insert("profileId".into(), json!(result.profile_id));
    event.insert("mode".into(), json!(result.mode));
    event.insert("status".into(), json!(result.status));
    if let Some(ref usage) = result.usage {
        event.insert("usage".into(), json!(usage));
    }
    if let Some(ref delegation) = result.delegation {
        event.insert("delegation".into(), json!(delegation));
    }
    if let Some(ref attempts) = result.attempts {
        event.insert("attempts".into(), json!(attempts));
    }
    if let Some(category) = result.error_category {
        event.insert("errorCategory".into(), json!(category));
    }
    tool_result.agent_event = Some(Value::Object(event));
    Ok(tool_result)
}

pub fn public_agent_result(terminal: &AgentTerminalResult) -> Value {
    let mut out = Map::new();
    out.insert("agent_id".into(), json!(terminal.handle));
    out.insert("profileId".into(), json!(terminal.profile_id));
    out.insert("description".into(), json!(terminal.description));
    out.insert("mode".into(), json!(terminal.mode));
    out.insert("status".into(), json!(terminal.status));
    out.insert("content".into(), json!(terminal.content));
    if let Some(ref usage) = terminal.usage {
        out.insert("usage".into(), json!(usage));
    }
    if let Some(tool_uses) = terminal.tool_uses {
        out.insert("toolUses".into(), json!(tool_uses));
    }
    if let Some(ref delegation) = terminal.delegation {
        out.insert("delegation".into(), public_delegation(delegation));
    }
    if let Some(ref attempts) = terminal.attempts {
        out.insert("attempts".into(), json!(attempts));
    }
    if let Some(category) = terminal.error_category {
        out.insert("errorCategory".into(), json!(category));
    }
    Value::Object(out)
}

fn public_delegation(delegation: &AgentDelegationMetadata) -> Value {
    json!({
        "id": delegation.bound.id,
        "agent": delegation.bound.agent,
        "parentEngine": delegation.bound.parent_engine,
        "mode": delegation.bound.mode,
        "purpose": delegation.bound.purpose,
        "retryLimit": delegation.bound.retry_limit,
        "attempt": delegation.attempt,
    })
}

fn parse_args(source: &str) -> Result<Map<String, Value>, String> {
    let raw = if source.is_empty() { "{}" } else { source };
    let value: Value =
        serde_json::from_str(raw).map_err(|_| "Tool arguments must be valid JSON.".to_owned())?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| "Tool arguments must be an object.".to_owned())
}

fn required_string(args: &Map<String, Value>, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("{key} must be a non-empty string."))
}

fn optional_string(args: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(|text| Some(text.to_owned()))
            .ok_or_else(|| format!("{key} must be a non-empty string.")),
    }
}

/// Strip ANSI CSI sequences and ASCII control characters, collapse whitespace,
/// and bound displayable descriptions to 120 characters.
pub fn sanitize_agent_description(value: &str) -> Result<String, String> {
    let stripped = strip_ansi_csi(value);
    let mut cleaned = String::with_capacity(stripped.len());
    for ch in stripped.chars() {
        if (ch as u32) <= 0x1f || ch as u32 == 0x7f {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
    }
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let bounded: String = collapsed.chars().take(120).collect();
    if bounded.is_empty() {
        return Err("description must contain displayable text.".into());
    }
    Ok(bounded)
}

fn strip_ansi_csi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            i += 2;
            while i < bytes.len() && (0x30..=0x3f).contains(&bytes[i]) {
                i += 1;
            }
            while i < bytes.len() && (0x20..=0x2f).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            continue;
        }
        let ch = input[i..].chars().next().expect("valid utf8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn ok(call: &ToolCall, content: String) -> AgentToolResult {
    AgentToolResult {
        call_id: call.id.clone(),
        name: call.name.clone(),
        ok: true,
        content,
        agent_event: None,
        delegation_decision: None,
    }
}

fn fail(call: &ToolCall, content: String) -> AgentToolResult {
    AgentToolResult {
        call_id: call.id.clone(),
        name: call.name.clone(),
        ok: false,
        content,
        agent_event: None,
        delegation_decision: None,
    }
}
