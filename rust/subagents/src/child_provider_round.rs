use vesicle_agent_loop::provider::{
    ProviderAdapter, ProviderAttemptCommitBarrier, ProviderStreamEvent, VesicleRequest,
    VesicleResponse,
};

use crate::types::AgentCancellation;

/// Run one provider round for a child SubAgent, using `ProviderAttemptCommitBarrier`
/// for streamed responses, checking `cancellation` before starting and on every
/// stream event, and surfacing progress updates.
pub fn run_child_provider_round(
    provider: &mut dyn ProviderAdapter,
    request: &VesicleRequest<'_>,
    cancellation: &AgentCancellation,
    on_progress: &dyn Fn(&str),
) -> Result<VesicleResponse, String> {
    if cancellation.is_cancelled() {
        return Err("SubAgent was cancelled.".into());
    }
    let mut barrier = ProviderAttemptCommitBarrier::default();
    if let Some(stream) = provider.stream(request) {
        for event in stream {
            if cancellation.is_cancelled() {
                return Err("SubAgent was cancelled.".into());
            }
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
                    if cancellation.is_cancelled() {
                        return Err("SubAgent was cancelled.".into());
                    }
                    return barrier.commit(*response, attempt);
                }
            }
        }
        return Err("SubAgent provider stream ended without a final response.".into());
    }
    let response = provider.complete(request)?;
    if cancellation.is_cancelled() {
        return Err("SubAgent was cancelled.".into());
    }
    barrier.commit(response, None)
}
