use vesicle_agent_loop::provider::{
    ProviderAdapter, ProviderAttemptCommitBarrier, ProviderStreamEvent, VesicleRequest,
    VesicleResponse,
};

/// Run one provider round for a child SubAgent, using `ProviderAttemptCommitBarrier`
/// for streamed responses and surfacing progress updates.
pub fn run_child_provider_round(
    provider: &mut dyn ProviderAdapter,
    request: &VesicleRequest<'_>,
    on_progress: &dyn Fn(&str),
) -> Result<VesicleResponse, String> {
    let mut barrier = ProviderAttemptCommitBarrier::default();
    if let Some(stream) = provider.stream(request) {
        for event in stream {
            match event? {
                ProviderStreamEvent::ContentDelta { delta } => {
                    if !delta.trim().is_empty() {
                        on_progress("writing response");
                    }
                }
                ProviderStreamEvent::ReasoningDelta { .. } => {}
                ProviderStreamEvent::ToolCallDelta {
                    name: Some(name), ..
                } if !name.is_empty() => {
                    on_progress(&format!("preparing {name}"));
                }
                ProviderStreamEvent::ToolCallDelta { .. } => {}
                ProviderStreamEvent::AttemptStarted { attempt } => {
                    barrier.start(attempt)?;
                }
                ProviderStreamEvent::ToolCallCandidate { attempt, tool_call } => {
                    barrier.add_candidate(attempt, tool_call)?;
                }
                ProviderStreamEvent::AttemptDiscarded { attempt } => {
                    barrier.discard(attempt)?;
                }
                ProviderStreamEvent::Complete { attempt, response } => {
                    return barrier.commit(*response, attempt);
                }
            }
        }
        return Err("SubAgent provider stream ended without a final response.".into());
    }
    let response = provider.complete(request)?;
    barrier.commit(response, None)
}
