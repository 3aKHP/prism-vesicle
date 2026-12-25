use serde_json::{Map, Value, json};
use vesicle_agent_loop::provider::{
    MessageRole, ResponseUsage, ToolCall, VesicleMessage, VesicleResponse,
};
use vesicle_permissions::{PermissionDecisionSource, PermissionMode};
use vesicle_session::SessionStore;
use vesicle_tools::ToolExecutionResult;

use crate::{child_bootstrap::user_message, types::AgentRunOutput};

pub struct ChildRunState {
    pub messages: Vec<VesicleMessage>,
    pub usage: Option<ResponseUsage>,
    pub tool_uses: u32,
    pub checkpoint_message_id: String,
}

impl ChildRunState {
    pub fn new(messages: Vec<VesicleMessage>, checkpoint_message_id: String) -> Self {
        Self {
            messages,
            usage: None,
            tool_uses: 0,
            checkpoint_message_id,
        }
    }
}

pub fn append_child_parent_messages(
    state: &mut ChildRunState,
    pending: &[String],
    session: &SessionStore,
    run_id: &str,
    handle: &str,
) -> Result<usize, String> {
    for message in pending {
        let content = format!("[message from parent Engine]\n{message}");
        state.messages.push(user_message(content.clone()));
        let record = session
            .append(json!({
                "role": "user",
                "content": content,
                "metadata": {
                    "kind": "subagent-parent-message",
                    "runId": run_id,
                    "handle": handle,
                },
            }))
            .map_err(|error| error.to_string())?;
        if let Some(uuid) = record["uuid"].as_str() {
            state.checkpoint_message_id = uuid.to_owned();
        }
    }
    Ok(pending.len())
}

pub fn record_child_response(
    state: &mut ChildRunState,
    response: &VesicleResponse,
    session: &SessionStore,
    run_id: &str,
    handle: &str,
) -> Result<Vec<ToolCall>, String> {
    state.usage = add_usage(state.usage.as_ref(), response.usage.as_ref());
    let calls = response.tool_calls.clone();
    state.tool_uses = state.tool_uses.saturating_add(calls.len() as u32);
    state.messages.push(VesicleMessage {
        role: MessageRole::Assistant,
        content: response.content.clone(),
        kind: None,
        reasoning_content: response.reasoning_content.clone(),
        thinking_blocks: response.thinking_blocks.clone(),
        tool_call_id: None,
        tool_ok: None,
        tool_calls: calls.clone(),
        provider_state: response.provider_state.clone(),
        web_search: response.web_search.clone(),
        images: None,
    });

    let mut metadata = Map::new();
    metadata.insert("kind".into(), json!("subagent-response"));
    metadata.insert("runId".into(), json!(run_id));
    metadata.insert("handle".into(), json!(handle));
    metadata.insert("providerResponseId".into(), json!(response.id));
    if let Some(ref usage) = response.usage {
        metadata.insert("usage".into(), json!(usage));
    }
    if let Some(ref web_search) = response.web_search {
        metadata.insert("webSearch".into(), web_search.clone());
    }
    if let Some(ref provider_state) = response.provider_state {
        metadata.insert("providerState".into(), provider_state.clone());
    }
    if !calls.is_empty() {
        metadata.insert("toolCalls".into(), json!(calls));
    }

    session
        .append(json!({
            "role": "assistant",
            "content": response.content,
            "metadata": Value::Object(metadata),
        }))
        .map_err(|error| error.to_string())?;

    Ok(calls)
}

#[allow(clippy::too_many_arguments)]
pub fn record_child_tool_result(
    state: &mut ChildRunState,
    call: &ToolCall,
    result: &ToolExecutionResult,
    session: &SessionStore,
    run_id: &str,
    handle: &str,
    permission_mode: PermissionMode,
    decision_source: PermissionDecisionSource,
) -> Result<(), String> {
    let content = serde_json::to_string(&json!({
        "ok": result.ok,
        "result": result.result,
    }))
    .map_err(|error| error.to_string())?;

    let persisted_images = result
        .images
        .as_ref()
        .map(|images| strip_base64_for_persistence(images));

    state.messages.push(VesicleMessage {
        role: MessageRole::Tool,
        content: content.clone(),
        kind: None,
        reasoning_content: None,
        thinking_blocks: None,
        tool_call_id: Some(call.id.clone()),
        tool_ok: Some(result.ok),
        tool_calls: Vec::new(),
        provider_state: None,
        web_search: None,
        images: persisted_images.clone(),
    });

    let mut metadata = Map::new();
    metadata.insert("kind".into(), json!("subagent-tool-result"));
    metadata.insert("runId".into(), json!(run_id));
    metadata.insert("handle".into(), json!(handle));
    metadata.insert("name".into(), json!(call.name));
    metadata.insert("ok".into(), json!(result.ok));
    metadata.insert("toolCallId".into(), json!(call.id));
    metadata.insert("permissionMode".into(), json!(permission_mode));
    metadata.insert("decisionSource".into(), json!(decision_source));
    if let Some(ref file_event) = result.file_event {
        metadata.insert("fileEvent".into(), file_event.clone());
    }
    if let Some(ref web_event) = result.web_event {
        metadata.insert("webEvent".into(), web_event.clone());
    }
    if let Some(ref mcp_event) = result.mcp_event {
        metadata.insert("mcpEvent".into(), mcp_event.clone());
    }
    if let Some(ref images) = persisted_images {
        metadata.insert("images".into(), Value::Array(images.clone()));
    }

    session
        .append(json!({
            "role": "tool",
            "content": content,
            "metadata": Value::Object(metadata),
        }))
        .map_err(|error| error.to_string())?;

    Ok(())
}

pub fn complete_child_run(
    state: &ChildRunState,
    response: &VesicleResponse,
    session: &SessionStore,
) -> AgentRunOutput {
    AgentRunOutput {
        content: response.content.clone(),
        child_session_id: Some(session.session_id().to_owned()),
        usage: state.usage.clone(),
        tool_uses: (state.tool_uses > 0).then_some(state.tool_uses),
    }
}

fn strip_base64_for_persistence(images: &[Value]) -> Vec<Value> {
    images
        .iter()
        .map(|image| {
            let mut copy = image.clone();
            if let Some(obj) = copy.as_object_mut() {
                obj.remove("base64");
            }
            copy
        })
        .collect()
}

fn add_usage(total: Option<&ResponseUsage>, next: Option<&ResponseUsage>) -> Option<ResponseUsage> {
    let Some(next) = next else {
        return total.cloned();
    };
    let mut result = total.cloned().unwrap_or_default();
    let add = |acc: &mut Option<f64>, val: Option<f64>| {
        if let Some(v) = val {
            *acc = Some(acc.unwrap_or(0.0) + v);
        }
    };
    add(&mut result.input_tokens, next.input_tokens);
    add(&mut result.output_tokens, next.output_tokens);
    add(&mut result.total_tokens, next.total_tokens);
    add(
        &mut result.cache_read_input_tokens,
        next.cache_read_input_tokens,
    );
    add(
        &mut result.cache_write_input_tokens,
        next.cache_write_input_tokens,
    );
    add(
        &mut result.cache_hit_input_tokens,
        next.cache_hit_input_tokens,
    );
    add(
        &mut result.cache_miss_input_tokens,
        next.cache_miss_input_tokens,
    );
    add(&mut result.reasoning_tokens, next.reasoning_tokens);
    add(&mut result.effective_tokens, next.effective_tokens);
    if next.context_input_tokens.is_some() {
        result.context_input_tokens = next.context_input_tokens;
    }
    Some(result)
}
