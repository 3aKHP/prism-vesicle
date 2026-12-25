//! Compaction summarizer and Responses native compaction hook integration.

use vesicle_agent_loop::provider::{ProviderAdapter, VesicleRequest};
use vesicle_compact::{Cancellation, CompactionSummarizer, SummaryError};
use vesicle_providers::{CoreProviderAdapter, ResponsesNativeCompactionHook};

/// Live `CompactionSummarizer` backed by `CoreProviderAdapter`.
pub struct ProviderCompactionSummarizer {
    adapter: CoreProviderAdapter,
}

impl ProviderCompactionSummarizer {
    pub fn new(adapter: CoreProviderAdapter) -> Self {
        Self { adapter }
    }
}

impl CompactionSummarizer for ProviderCompactionSummarizer {
    fn summarize(
        &mut self,
        request: &VesicleRequest<'_>,
        cancellation: Cancellation<'_>,
    ) -> Result<String, SummaryError> {
        cancellation.check()?;
        let response = self
            .adapter
            .complete(request)
            .map_err(SummaryError::Failed)?;
        cancellation.check()?;
        Ok(response.content)
    }
}

/// Construct a `ResponsesNativeCompactionHook` when the active provider uses
/// the `openai-responses` protocol.
pub fn responses_native_hook(
    adapter: &CoreProviderAdapter,
) -> Option<ResponsesNativeCompactionHook> {
    match adapter {
        CoreProviderAdapter::OpenAiResponses(responses) => {
            Some(ResponsesNativeCompactionHook::new(responses.clone()))
        }
        _ => None,
    }
}
