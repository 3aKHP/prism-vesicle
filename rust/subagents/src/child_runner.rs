use std::collections::HashSet;

use vesicle_agent_loop::provider::{ToolDefinition, VesicleRequest};

use crate::{
    child_bootstrap::{bootstrap_child_agent, prepare_provider_messages},
    child_provider_round::run_child_provider_round,
    child_run_durability::{
        ChildRunState, append_child_parent_messages, complete_child_run, record_child_response,
        record_child_tool_result,
    },
    child_tool_executor::{ChildToolContext, agent_tool_progress, execute_child_tool},
    types::{AgentRunContext, AgentRunOutput},
};

/// Execute a bootstrapped child SubAgent for up to `profile.max_turns` provider
/// rounds, offloading blocking bootstrap/provider/tool I/O off Tokio async
/// workers, enforcing `runtime.tools` on every call, relaying tool permissions
/// through the parent broker, and draining parent messages at turn boundaries.
pub async fn run_child_agent(context: AgentRunContext) -> Result<AgentRunOutput, String> {
    let invocation = context
        .invocation
        .clone()
        .ok_or_else(|| "SubAgent invocation context is missing.".to_owned())?;

    let runtime = {
        let run_id = context.run_id.clone();
        let handle = context.handle.clone();
        let spec = context.spec.clone();
        let inv = invocation.clone();
        let register = context.register_child_session_arc();
        tokio::task::spawn_blocking(move || {
            bootstrap_child_agent(&run_id, &handle, &spec, &inv, &|id| register(id))
        })
        .await
        .map_err(|error| format!("SubAgent bootstrap task failed: {error}"))??
    };

    let allowed_tools: HashSet<String> = runtime
        .tools
        .iter()
        .map(|tool: &ToolDefinition| tool.name().to_owned())
        .collect();
    let mut state = ChildRunState::new(runtime.messages, runtime.checkpoint_message_id);
    let mut provider = Some(runtime.provider);

    for iteration in 0..runtime.profile.max_turns {
        if context.cancellation.is_cancelled() {
            return Err("SubAgent was cancelled.".into());
        }
        let pending = context.take_messages();
        append_child_parent_messages(
            &mut state,
            &pending,
            &runtime.session,
            &context.run_id,
            &context.handle,
        )?;
        context.on_progress(format!("request {}", iteration + 1));

        let provider_messages = prepare_provider_messages(
            &invocation.root_dir,
            &state.messages,
            invocation.vision_enabled,
        )?;

        let mut active_provider = provider
            .take()
            .ok_or_else(|| "SubAgent provider handle was lost.".to_owned())?;
        let session_id = runtime.session.session_id().to_owned();
        let model = invocation.model.clone();
        let system_prompts = runtime.system_prompts.clone();
        let tools = runtime.tools.clone();
        let generation = invocation.generation;
        let cancellation = context.cancellation.clone();
        let on_progress = context.on_progress_sink();

        let (returned_provider, round_result) = tokio::task::spawn_blocking(move || {
            let request = VesicleRequest {
                id: &session_id,
                model: &model,
                system: &system_prompts,
                messages: &provider_messages,
                tools: &tools,
                generation,
            };
            let result = run_child_provider_round(
                active_provider.as_mut(),
                &request,
                &cancellation,
                &|text| {
                    on_progress(text.to_owned());
                },
            );
            (active_provider, result)
        })
        .await
        .map_err(|error| format!("SubAgent provider round task failed: {error}"))?;
        provider = Some(returned_provider);

        let response = round_result?;
        if context.cancellation.is_cancelled() {
            return Err("SubAgent was cancelled.".into());
        }

        let calls = record_child_response(
            &mut state,
            &response,
            &runtime.session,
            &context.run_id,
            &context.handle,
        )?;
        if calls.is_empty() {
            let late_messages = context.take_messages();
            if append_child_parent_messages(
                &mut state,
                &late_messages,
                &runtime.session,
                &context.run_id,
                &context.handle,
            )? > 0
            {
                continue;
            }
            return Ok(complete_child_run(&state, &response, &runtime.session));
        }

        for call in &calls {
            if context.cancellation.is_cancelled() {
                return Err("SubAgent was cancelled.".into());
            }
            context.on_progress(agent_tool_progress(call));
            let execution = execute_child_tool(ChildToolContext {
                call,
                allowed_tools: &allowed_tools,
                run_id: &context.run_id,
                handle: &context.handle,
                spec: &context.spec,
                cancellation: &context.cancellation,
                invocation: &invocation,
                selection: &runtime.selection,
                session: &runtime.session,
                checkpoint_message_id: &state.checkpoint_message_id,
                claim_mutation: context.claim_mutation_arc(),
            })
            .await?;
            record_child_tool_result(
                &mut state,
                call,
                &execution.result,
                &runtime.session,
                &context.run_id,
                &context.handle,
                execution.permission_mode,
                execution.decision_source,
            )?;
        }
    }

    Err(format!(
        "SubAgent \"{}\" reached its maxTurns limit ({}).",
        runtime.profile.id, runtime.profile.max_turns
    ))
}
