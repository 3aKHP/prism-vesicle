//! Synchronous `vesicle_agent_loop::provider::ProviderAdapter` bridge for async core adapters.

use std::sync::mpsc;

use vesicle_agent_loop::provider::{
    ProviderAdapter, ProviderStream, ProviderStreamEvent, VesicleRequest, VesicleResponse,
};
use vesicle_compact::{GenerationDefaults, ModelRef, ToolDefinition, VesicleMessage};

use crate::{
    CoreProviderAdapter,
    types::{CancelToken, ProviderRequest},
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

impl ProviderAdapter for CoreProviderAdapter {
    fn complete(&mut self, request: &VesicleRequest<'_>) -> Result<VesicleResponse, String> {
        let adapter = self.clone();
        let owned = OwnedRequest::from_vesicle(request);
        run_blocking_async(move || async move {
            let defaults = adapter.config();
            let req = build_provider_request(&owned, defaults, None);
            adapter
                .complete_async(&req)
                .await
                .map_err(|err| err.to_string())
        })
    }

    fn stream<'a>(&'a mut self, request: &'a VesicleRequest<'_>) -> Option<ProviderStream<'a>> {
        if !self.config().streaming {
            return None;
        }
        let adapter = self.clone();
        let owned = OwnedRequest::from_vesicle(request);
        let stream_cancel = CancelToken::new();
        let worker_cancel = stream_cancel.clone();
        let parent_cancel = self.config().cancel.clone();
        let (tx, rx) = mpsc::sync_channel::<Result<ProviderStreamEvent, String>>(64);

        std::thread::spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ = tx.send(Err(format!("Failed to start provider runtime: {err}")));
                    return;
                }
            };

            runtime.block_on(async move {
                // Propagate parent cancellation into this stream's token.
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
    let generation = match (defaults.default_generation, owned.generation) {
        (None, None) => None,
        (Some(base), None) => Some(base),
        (None, Some(over)) => Some(over),
        (Some(base), Some(over)) => Some(GenerationDefaults {
            max_tokens: over.max_tokens.or(base.max_tokens),
            temperature: over.temperature.or(base.temperature),
        }),
    };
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

fn run_blocking_async<F, Fut, T>(work: F) -> Result<T, String>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T, String>>,
    T: Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| format!("Failed to start provider runtime: {err}"))?;
            runtime.block_on(work())
        })
        .join()
        .map_err(|_| "Provider runtime worker thread panicked.".to_owned())?
    } else {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| format!("Failed to start provider runtime: {err}"))?;
        runtime.block_on(work())
    }
}
