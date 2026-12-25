//! Synchronous `vesicle_agent_loop::provider::ProviderAdapter` bridge for async core adapters.

use std::sync::{OnceLock, mpsc};

use vesicle_agent_loop::provider::{
    ProviderAdapter, ProviderStream, ProviderStreamEvent, VesicleRequest, VesicleResponse,
};
use vesicle_compact::{GenerationDefaults, ModelRef, ToolDefinition, VesicleMessage};

use crate::{
    CoreProviderAdapter,
    types::{CancelToken, ProviderRequest, merge_generation},
};

struct OwnedRequest {
    id: String,
    model: ModelRef,
    system: Vec<String>,
    messages: Vec<VesicleMessage>,
    tools: Vec<ToolDefinition>,
    generation: Option<GenerationDefaults>,
}

impl OwnedRequest {
    fn from_vesicle(request: &VesicleRequest<'_>) -> Self {
        Self {
            id: request.id.to_owned(),
            model: request.model.clone(),
            system: request.system.to_vec(),
            messages: request.messages.to_vec(),
            tools: request.tools.to_vec(),
            generation: request.generation,
        }
    }
}

struct ChannelProviderStream {
    rx: mpsc::Receiver<Result<ProviderStreamEvent, String>>,
    cancel: CancelToken,
}

impl Iterator for ChannelProviderStream {
    type Item = Result<ProviderStreamEvent, String>;

    fn next(&mut self) -> Option<Self::Item> {
        self.rx.recv().ok()
    }
}

impl Drop for ChannelProviderStream {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Process-wide shared Tokio runtime so synchronous `ProviderAdapter` calls share
/// one stable I/O reactor across `AgentLoop` rounds (enabling persistent WebSocket reuse
/// and idle keepalive/close watchers between turns).
pub(crate) fn shared_runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    static RUNTIME: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .map_err(|err| format!("Failed to start provider runtime: {err}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

impl ProviderAdapter for CoreProviderAdapter {
    fn complete(&mut self, request: &VesicleRequest<'_>) -> Result<VesicleResponse, String> {
        let adapter = self.clone();
        let owned = OwnedRequest::from_vesicle(request);
        let runtime = shared_runtime()?;
        let (tx, rx) = mpsc::channel();
        runtime.spawn(async move {
            let defaults = adapter.config();
            let req = build_provider_request(&owned, defaults, None);
            let outcome = adapter
                .complete_async(&req)
                .await
                .map_err(|err| err.to_string());
            let _ = tx.send(outcome);
        });
        rx.recv()
            .map_err(|_| "Provider runtime task terminated before returning a result.".to_owned())?
    }

    fn stream<'a>(&'a mut self, request: &'a VesicleRequest<'_>) -> Option<ProviderStream<'a>> {
        if !self.config().streaming {
            return None;
        }
        let adapter = self.clone();
        let owned = OwnedRequest::from_vesicle(request);
        let stream_cancel = CancelToken::new();
        let parent_cancel = self.config().cancel.clone();
        if parent_cancel.is_cancelled() {
            stream_cancel.cancel();
        }
        let worker_cancel = stream_cancel.clone();
        let (tx, rx) = mpsc::channel::<Result<ProviderStreamEvent, String>>();

        let runtime = match shared_runtime() {
            Ok(rt) => rt,
            Err(err) => {
                let _ = tx.send(Err(err));
                return Some(Box::new(ChannelProviderStream {
                    rx,
                    cancel: stream_cancel,
                }));
            }
        };

        runtime.spawn(async move {
            let forward_cancel = worker_cancel.clone();
            let forwarder = tokio::spawn(async move {
                parent_cancel.cancelled().await;
                forward_cancel.cancel();
            });

            let defaults = adapter.config();
            let req = build_provider_request(&owned, defaults, Some(&worker_cancel));
            let emit_tx = tx.clone();
            let emit_cancel = worker_cancel.clone();
            let result = adapter
                .stream_async(&req, move |event| {
                    if emit_tx.send(Ok(event)).is_err() {
                        emit_cancel.cancel();
                    }
                })
                .await;
            forwarder.abort();

            if let Err(err) = result {
                let _ = tx.send(Err(err.to_string()));
            }
        });

        Some(Box::new(ChannelProviderStream {
            rx,
            cancel: stream_cancel,
        }))
    }
}

fn build_provider_request<'a>(
    owned: &'a OwnedRequest,
    defaults: &'a crate::types::ProviderAdapterConfig,
    cancel_override: Option<&'a CancelToken>,
) -> ProviderRequest<'a> {
    let generation = merge_generation(defaults.default_generation, owned.generation);
    ProviderRequest {
        id: &owned.id,
        model: &owned.model,
        system: &owned.system,
        messages: &owned.messages,
        tools: &owned.tools,
        generation,
        reasoning_tier: defaults.default_reasoning_tier,
        web_search: defaults.default_web_search,
        project_root: defaults.project_root.as_deref(),
        cancel: cancel_override.or(Some(&defaults.cancel)),
        on_retry: defaults.on_retry.as_ref(),
    }
}
