//! Core provider adapters (`OpenAI Chat`, `OpenAI Responses`, `Anthropic Messages`, `Gemini`)
//! and shared transport, SSE decoding, usage normalization, attachment materialization,
//! owner-qualified durable state, and model discovery.

pub mod anthropic_messages;
pub mod attachments;
pub mod discovery;
pub mod error;
pub mod gemini_generate_content;
pub mod headers;
pub mod openai_chat;
pub mod openai_responses;
pub mod sse;
pub mod state;
mod sync_bridge;
pub mod thinking;
pub mod transport;
pub mod types;
pub mod usage;

use vesicle_agent_loop::provider::{ProviderStreamEvent, VesicleResponse};

pub use anthropic_messages::AnthropicMessagesAdapter;
pub use attachments::{NON_VISION_MODEL_ERROR, prepare_provider_messages};
pub use discovery::{DiscoveredModel, DiscoveryRequest, DiscoveryResult, discover_models};
pub use error::{
    ProviderError, ProviderErrorKind, ProviderFailureCategory, ProviderFailureSummary,
    clean_provider_message, redact_secrets,
};
pub use gemini_generate_content::GeminiGenerateContentAdapter;
pub use openai_chat::OpenAiChatAdapter;
pub use openai_responses::{
    OpenAiResponsesAdapter,
    websocket::{
        close_all_responses_websocket_sessions as close_all_provider_sessions,
        close_responses_websocket_session as close_provider_session,
    },
};
pub use state::{
    MAX_PROVIDER_STATE_ENVELOPE_BYTES, PROVIDER_STATE_ENVELOPE_VERSION, ProviderStateEnvelope,
    build_provider_state_envelope, parse_provider_state_envelope,
};
pub use types::{
    AuthMethod, CancelToken, PROVIDER_NATIVE_CHECKPOINT_KIND, ProviderAdapterConfig,
    ProviderProtocol, ProviderRequest, ProviderRetryInfo, ReasoningTier, ResponsesProfile,
    ResponsesTransport, RetryObserver, RetryPolicy, WebSearchCallRecord, WebSearchCitation,
    WebSearchReport, merge_generation, protocol_admits_builtin_web_search,
};

/// Unified core provider adapter returned by `create_core_provider_adapter`.
/// Implements both async completion/streaming and `vesicle_agent_loop::provider::ProviderAdapter`.
#[derive(Clone)]
pub enum CoreProviderAdapter {
    OpenAiChat(OpenAiChatAdapter),
    OpenAiResponses(OpenAiResponsesAdapter),
    AnthropicMessages(AnthropicMessagesAdapter),
    GeminiGenerateContent(GeminiGenerateContentAdapter),
}

impl CoreProviderAdapter {
    pub fn protocol(&self) -> ProviderProtocol {
        match self {
            Self::OpenAiChat(_) => ProviderProtocol::OpenAiChatCompatible,
            Self::OpenAiResponses(_) => ProviderProtocol::OpenAiResponses,
            Self::AnthropicMessages(_) => ProviderProtocol::AnthropicMessages,
            Self::GeminiGenerateContent(_) => ProviderProtocol::GeminiGenerateContent,
        }
    }

    pub fn config(&self) -> &ProviderAdapterConfig {
        match self {
            Self::OpenAiChat(adapter) => adapter.config(),
            Self::OpenAiResponses(adapter) => adapter.config(),
            Self::AnthropicMessages(adapter) => adapter.config(),
            Self::GeminiGenerateContent(adapter) => adapter.config(),
        }
    }

    pub async fn complete_async(
        &self,
        request: &ProviderRequest<'_>,
    ) -> Result<VesicleResponse, ProviderError> {
        match self {
            Self::OpenAiChat(adapter) => adapter.complete_async(request).await,
            Self::OpenAiResponses(adapter) => adapter.complete_async(request).await,
            Self::AnthropicMessages(adapter) => adapter.complete_async(request).await,
            Self::GeminiGenerateContent(adapter) => adapter.complete_async(request).await,
        }
    }

    pub async fn stream_async(
        &self,
        request: &ProviderRequest<'_>,
        emit: impl FnMut(ProviderStreamEvent),
    ) -> Result<VesicleResponse, ProviderError> {
        match self {
            Self::OpenAiChat(adapter) => adapter.stream_async(request, emit).await,
            Self::OpenAiResponses(adapter) => adapter.stream_async(request, emit).await,
            Self::AnthropicMessages(adapter) => adapter.stream_async(request, emit).await,
            Self::GeminiGenerateContent(adapter) => adapter.stream_async(request, emit).await,
        }
    }
}

/// Construct a core provider adapter dispatched by `config.protocol`.
pub fn create_core_provider_adapter(
    config: ProviderAdapterConfig,
) -> Result<CoreProviderAdapter, ProviderError> {
    match config.protocol {
        ProviderProtocol::OpenAiChatCompatible => Ok(CoreProviderAdapter::OpenAiChat(
            OpenAiChatAdapter::new(config)?,
        )),
        ProviderProtocol::OpenAiResponses => Ok(CoreProviderAdapter::OpenAiResponses(
            OpenAiResponsesAdapter::new(config)?,
        )),
        ProviderProtocol::AnthropicMessages => Ok(CoreProviderAdapter::AnthropicMessages(
            AnthropicMessagesAdapter::new(config)?,
        )),
        ProviderProtocol::GeminiGenerateContent => Ok(CoreProviderAdapter::GeminiGenerateContent(
            GeminiGenerateContentAdapter::new(config)?,
        )),
    }
}
