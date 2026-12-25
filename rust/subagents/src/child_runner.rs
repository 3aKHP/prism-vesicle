use vesicle_agent_loop::provider::VesicleRequest;
use vesicle_harness::AssetStack;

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
/// rounds, relaying tool permissions through the parent broker and draining
/// parent messages at turn boundaries.
pub async fn run_child_agent(context: AgentRunContext) -> Result<AgentRunOutput, String> {
    let invocation = context
        .invocation
        .as_ref()
        .ok_or_else(|| "SubAgent invocation context is missing.".to_owned())?;

    let mut runtime = bootstrap_child_agent(
        &context.run_id,
        &context.handle,
        &context.spec,
        invocation,
        &|child_session_id| context.register_child_session(child_session_id),
    )?;
    let mut state = ChildRunState::new(runtime.messages, runtime.checkpoint_message_id);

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
        let request = VesicleRequest {
            id: runtime.session.session_id(),
            model: &invocation.model,
            system: &runtime.system_prompts,
            messages: &provider_messages,
            tools: &runtime.tools,
            generation: invocation.generation,
        };

        let response = run_child_provider_round(runtime.provider.as_mut(), &request, &|text| {
            context.on_progress(text);
        })?;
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

        let assets = AssetStack::new(
            &runtime.selection,
            &invocation.root_dir,
            &invocation.user_config_dir,
            &invocation.bundle_dir,
        );
        for call in &calls {
            if context.cancellation.is_cancelled() {
                return Err("SubAgent was cancelled.".into());
            }
            context.on_progress(agent_tool_progress(call));
            let execution = execute_child_tool(ChildToolContext {
                call,
                run_id: &context.run_id,
                handle: &context.handle,
                spec: &context.spec,
                cancellation: &context.cancellation,
                invocation,
                assets: &assets,
                session: &runtime.session,
                checkpoint_message_id: &state.checkpoint_message_id,
                claim_mutation: context.claim_mutation_hook(),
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
