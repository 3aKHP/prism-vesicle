use std::path::Path;

use serde_json::{Map, Value, json};
use vesicle_agent_loop::provider::{MessageRole, ProviderAdapter, ToolDefinition, VesicleMessage};
use vesicle_attachments::materialize_message_images;
use vesicle_checkpoints::file_history::FileCheckpointManager;
use vesicle_harness::{AssetStack, Selection, load_selection};
use vesicle_instructions::compose_project_state_block;
use vesicle_permissions::new_uuid;
use vesicle_session::SessionStore;

use crate::{
    profile::{load_agent_profile, load_agent_system_prompt},
    tool_scope::resolve_child_tools,
    types::{AgentContextMode, AgentInvocationContext, AgentProfile, AgentSpec},
};

pub struct ChildAgentBootstrap {
    pub selection: Selection,
    pub provider: Box<dyn ProviderAdapter + Send>,
    pub profile: AgentProfile,
    pub system_prompts: Vec<String>,
    pub tools: Vec<ToolDefinition>,
    pub session: SessionStore,
    pub checkpoint_message_id: String,
    pub messages: Vec<VesicleMessage>,
    pub built_in_search_enabled: bool,
}

pub fn bootstrap_child_agent(
    run_id: &str,
    handle: &str,
    spec: &AgentSpec,
    invocation: &AgentInvocationContext,
    register_child_session: &dyn Fn(String) -> Result<(), String>,
) -> Result<ChildAgentBootstrap, String> {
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

    let profile = load_agent_profile(&spec.profile_id, &assets)?;
    let agent_system_prompt = load_agent_system_prompt(&profile, &assets)?;
    let mut system_prompts = compose_child_system_prompts(
        profile.context_mode,
        &invocation.parent_system_prompt,
        &agent_system_prompt,
    );

    let extra_definitions = invocation
        .extra_tools
        .as_ref()
        .map(|extra| extra.definitions())
        .unwrap_or_default();
    let tools = resolve_child_tools(
        &profile.tools,
        &invocation.parent_tool_definitions,
        &extra_definitions,
        invocation.vision_enabled,
        invocation.built_in_search_enabled,
    )?;

    // Fork children already inherit the parent's frozen turn snapshot as part of
    // its exact system prefix. Fresh/summary children need their own orientation.
    if profile.context_mode != AgentContextMode::Fork
        && tools.iter().any(|tool| tool.name() == "list_directory")
    {
        let block = compose_project_state_block(&invocation.root_dir, &assets);
        if !block.is_empty() {
            system_prompts.push(block);
        }
    }

    let child_session_id = new_uuid().map_err(|error| error.to_string())?;
    let session = SessionStore::create(&invocation.root_dir, &child_session_id)
        .map_err(|error| error.to_string())?;
    register_child_session(child_session_id.clone())?;

    let provider_factory = invocation
        .provider_factory
        .as_ref()
        .ok_or_else(|| "SubAgent provider factory is missing.".to_owned())?;
    let provider = provider_factory(&child_session_id)?;

    let mut session_meta = Map::new();
    session_meta.insert("kind".into(), json!("subagent-session"));
    session_meta.insert("runId".into(), json!(run_id));
    session_meta.insert("handle".into(), json!(handle));
    session_meta.insert("agentProfile".into(), json!(profile.id));
    session_meta.insert("parentSessionId".into(), json!(spec.parent_session_id));
    session_meta.insert("parentToolCallId".into(), json!(spec.parent_tool_call_id));
    session_meta.insert("mode".into(), json!(spec.mode));
    session_meta.insert("provider".into(), json!(invocation.provider_protocol));
    session_meta.insert("providerId".into(), json!(invocation.model.provider));
    session_meta.insert("model".into(), json!(invocation.model.model));
    session_meta.insert(
        "tools".into(),
        json!(tools.iter().map(ToolDefinition::name).collect::<Vec<_>>()),
    );
    if let Some(identity) = invocation
        .harness
        .as_ref()
        .and_then(|harness| harness.identity.as_ref())
    {
        session_meta.insert("harness".into(), identity.session_identity());
    }
    if let Some(ref delegation) = spec.delegation {
        session_meta.insert("delegation".into(), json!(delegation));
    }

    session
        .append(json!({
            "role": "system",
            "content": system_prompts.join("\n\n"),
            "metadata": Value::Object(session_meta),
        }))
        .map_err(|error| error.to_string())?;

    let mut task_meta = Map::new();
    task_meta.insert("kind".into(), json!("subagent-task"));
    task_meta.insert("runId".into(), json!(run_id));
    task_meta.insert("handle".into(), json!(handle));
    task_meta.insert("description".into(), json!(spec.description));
    if let Some(ref delegation) = spec.delegation {
        task_meta.insert("delegation".into(), json!(delegation));
    }
    let task_record = session
        .append(json!({
            "role": "user",
            "content": spec.prompt,
            "metadata": Value::Object(task_meta),
        }))
        .map_err(|error| error.to_string())?;
    let checkpoint_message_id = task_record["uuid"]
        .as_str()
        .ok_or_else(|| "Child task record is missing UUID.".to_owned())?
        .to_owned();

    let checkpoint = FileCheckpointManager::open(
        &invocation.root_dir,
        session.session_id(),
        &checkpoint_message_id,
    )
    .map_err(|error| error.to_string())?;
    checkpoint.initialize().map_err(|error| error.to_string())?;

    let messages = context_messages(
        profile.context_mode,
        &invocation.parent_messages,
        &spec.prompt,
    );

    Ok(ChildAgentBootstrap {
        selection,
        provider,
        profile,
        system_prompts,
        tools,
        session,
        checkpoint_message_id,
        messages,
        built_in_search_enabled: invocation.built_in_search_enabled,
    })
}

/// Preserve the parent's already-rendered prompt as an exact first prefix for
/// `fork` semantics and provider prefix caching, then append the independent
/// Agent Profile prompt. `fresh` and `summary` children use only their own prompt.
pub fn compose_child_system_prompts(
    context_mode: AgentContextMode,
    parent_system_prompt: &str,
    agent_system_prompt: &str,
) -> Vec<String> {
    match context_mode {
        AgentContextMode::Fork => vec![
            parent_system_prompt.to_owned(),
            agent_system_prompt.to_owned(),
        ],
        AgentContextMode::Fresh | AgentContextMode::Summary => {
            vec![agent_system_prompt.to_owned()]
        }
    }
}

/// Build the initial child conversation according to the profile's context mode:
/// - `fresh`: self-contained task prompt only;
/// - `summary`: bounded 12,000-character parent context handoff + delegated task;
/// - `fork`: exact cloned parent conversation prefix + delegated task.
pub fn context_messages(
    mode: AgentContextMode,
    parent: &[VesicleMessage],
    prompt: &str,
) -> Vec<VesicleMessage> {
    match mode {
        AgentContextMode::Fork => {
            let mut out = parent.to_vec();
            out.push(user_message(format!("[delegated task]\n{prompt}")));
            out
        }
        AgentContextMode::Summary => {
            let context = bounded_parent_context(parent, 12_000);
            let content = if context.is_empty() {
                format!("[delegated task]\n{prompt}")
            } else {
                format!("[bounded parent context]\n{context}\n\n[delegated task]\n{prompt}")
            };
            vec![user_message(content)]
        }
        AgentContextMode::Fresh => vec![user_message(prompt.to_owned())],
    }
}

fn bounded_parent_context(messages: &[VesicleMessage], max_chars: usize) -> String {
    let mut selected: Vec<String> = Vec::new();
    let mut remaining = max_chars;
    for message in messages.iter().rev() {
        let content = message.content.trim();
        if content.is_empty() {
            continue;
        }
        let role = match message.role {
            MessageRole::System => "system",
            MessageRole::User => "user",
            MessageRole::Assistant => "assistant",
            MessageRole::Tool => "tool",
        };
        let rendered = format!("{role}: {content}");
        let char_len = rendered.chars().count();
        if char_len > remaining {
            if selected.is_empty() && remaining > 0 {
                let tail: String = rendered
                    .chars()
                    .rev()
                    .take(remaining)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                selected.push(tail);
            }
            break;
        }
        selected.push(rendered);
        if remaining <= char_len + 2 {
            break;
        }
        remaining -= char_len + 2;
    }
    selected.reverse();
    selected.join("\n\n")
}

/// Materialize content-addressed image attachments only into an ephemeral
/// provider request copy when vision is enabled; strip images otherwise.
pub fn prepare_provider_messages(
    root_dir: &Path,
    messages: &[VesicleMessage],
    vision_enabled: bool,
) -> Result<Vec<VesicleMessage>, String> {
    let mut prepared = Vec::with_capacity(messages.len());
    for message in messages {
        let mut copy = message.clone();
        if let Some(ref images) = copy.images {
            if !vision_enabled || images.is_empty() {
                copy.images = None;
            } else {
                let materialized = materialize_message_images(root_dir, images)
                    .map_err(|error| format!("Cannot materialize child image: {}", error.code))?;
                let mut enriched = Vec::with_capacity(images.len());
                for (raw, mat) in images.iter().zip(materialized) {
                    let mut entry = raw.clone();
                    if let Some(obj) = entry.as_object_mut() {
                        obj.insert("base64".into(), json!(mat.base64));
                    }
                    enriched.push(entry);
                }
                copy.images = Some(enriched);
            }
        }
        prepared.push(copy);
    }
    Ok(prepared)
}

pub(crate) fn user_message(content: String) -> VesicleMessage {
    VesicleMessage {
        role: MessageRole::User,
        content,
        kind: None,
        reasoning_content: None,
        thinking_blocks: None,
        tool_call_id: None,
        tool_ok: None,
        tool_calls: Vec::new(),
        provider_state: None,
        web_search: None,
        images: None,
    }
}
