//! OpenAI Responses remote compaction (`standalone -> 404 -> inline v2`) and
//! `vesicle_compact::NativeCompactionHook` adapter matching
//! `src/providers/openai-responses/adapter.ts` and `src/core/compact/service.ts`.

use std::{
    collections::HashMap,
    path::Path,
    sync::{Mutex as StdMutex, OnceLock, atomic::Ordering, mpsc},
    time::Duration,
};

use reqwest::Method;
use serde_json::{Value, json};
use vesicle_agent_loop::provider::ResponseUsage;
use vesicle_compact::{
    Cancellation, ModelRef, NativeCompactionHook, SummaryError, VesicleMessage, VesicleRequest,
};

use crate::{
    attachments::prepare_provider_messages,
    error::{ProviderError, ProviderErrorKind, redact_secrets},
    openai_responses::{
        OpenAiResponsesAdapter,
        items::validate_responses_compact_items,
        owner::{OPEN_AI_RESPONSES_PROTOCOL, responses_owner_key},
        request::{RequestContext, to_responses_compact_body, to_responses_compact_v2_body},
        response::extract_responses_error_message,
        usage::usage_from_responses,
    },
    state::build_provider_state_envelope,
    sync_bridge::shared_runtime,
    transport::{TransportOptions, read_bytes_cancellable, send_with_retry},
    types::{CancelToken, RetryObserver, RetryPolicy},
};

const COMPACT_MAX_RETRIES: u32 = 5;

/// Negotiated remote compaction wire variant for a Responses owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResponsesCompactVariant {
    Standalone,
    InlineV2,
}

/// Normalized remote compaction request passed to [`OpenAiResponsesAdapter::compact_remote`].
#[derive(Clone)]
pub struct ProviderCompactRequest<'a> {
    pub id: &'a str,
    pub model: &'a ModelRef,
    pub messages: &'a [VesicleMessage],
    pub project_root: Option<&'a Path>,
    pub cancel: Option<&'a CancelToken>,
    pub on_retry: Option<&'a RetryObserver>,
}

/// Validated remote compaction output ready for `compact-checkpoint-v1` persistence.
#[derive(Clone, Debug)]
pub struct ProviderCompactResult {
    pub provider_state: Value,
    pub usage: Option<ResponseUsage>,
    pub variant: ResponsesCompactVariant,
}

fn compact_variant_cache() -> &'static StdMutex<HashMap<String, ResponsesCompactVariant>> {
    static CACHE: OnceLock<StdMutex<HashMap<String, ResponsesCompactVariant>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// Inspect the cached negotiated compaction variant for an owner key.
pub fn cached_responses_compact_variant(owner_key: &str) -> Option<ResponsesCompactVariant> {
    compact_variant_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(owner_key)
        .copied()
}

/// Clear the process-lifetime remote compaction variant cache (for deterministic tests).
pub fn reset_responses_compact_variant_cache() {
    compact_variant_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

fn set_cached_variant(owner_key: String, variant: ResponsesCompactVariant) {
    compact_variant_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(owner_key, variant);
}

impl OpenAiResponsesAdapter {
    /// Execute remote compaction for the supplied source window:
    /// 1. Probe standalone `POST <base>/responses/compact` unless `InlineV2` is cached for this owner.
    /// 2. Fall back to inline unary `POST <base>/responses` ending with `compaction_trigger` ONLY on HTTP 404.
    /// 3. Cache the negotiated variant per `(provider, model, endpoint, profile)` owner.
    pub async fn compact_remote(
        &self,
        request: &ProviderCompactRequest<'_>,
    ) -> Result<ProviderCompactResult, ProviderError> {
        self.require_api_key()?;
        let profile = self.require_profile()?;
        if profile.is_stateless_http_subset() {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                format!("{profile} does not support remote Responses compaction."),
            )
            .with_provider(&self.config.provider_id));
        }
        if !self.config.remote_compact_capable {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "Remote Responses compaction is not enabled for this model profile.",
            )
            .with_provider(&self.config.provider_id));
        }

        let fingerprint = self.endpoint_fingerprint()?;
        let messages = prepare_provider_messages(
            request.messages,
            self.config.vision_enabled,
            request.project_root.or(self.config.project_root.as_deref()),
            &self.config.provider_id,
        )?;
        let req_ctx = RequestContext {
            provider_id: &self.config.provider_id,
            endpoint_fingerprint: &fingerprint,
            profile,
        };
        let owner = responses_owner_key(
            &self.config.provider_id,
            &request.model.model,
            &fingerprint,
            profile.as_str(),
        );

        if cached_responses_compact_variant(&owner) == Some(ResponsesCompactVariant::InlineV2) {
            return self.compact_v2(request, &messages, &req_ctx).await;
        }

        match self.compact_v1(request, &messages, &req_ctx).await {
            Ok(result) => {
                set_cached_variant(owner, ResponsesCompactVariant::Standalone);
                Ok(result)
            }
            Err(err) => {
                // Only HTTP 404 on the standalone endpoint triggers inline v2 fallback.
                if !is_standalone_compact_not_found(&err) {
                    return Err(err);
                }
                match self.compact_v2(request, &messages, &req_ctx).await {
                    Ok(result) => {
                        set_cached_variant(owner, ResponsesCompactVariant::InlineV2);
                        Ok(result)
                    }
                    Err(fallback_err) => Err(with_standalone_compact_not_found_note(fallback_err)),
                }
            }
        }
    }

    async fn compact_v1(
        &self,
        request: &ProviderCompactRequest<'_>,
        messages: &[VesicleMessage],
        req_ctx: &RequestContext<'_>,
    ) -> Result<ProviderCompactResult, ProviderError> {
        let body = to_responses_compact_body(&request.model.model, messages, req_ctx)?;
        let url = format!("{}/responses/compact", self.config.base_url);
        let parsed = self.send_compact_request(request, &url, &body).await?;
        let object_ok = parsed.get("object").and_then(Value::as_str) == Some("response.compaction");
        let output = parsed.get("output").and_then(Value::as_array);
        let (true, Some(items)) = (object_ok, output) else {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "Provider compaction did not return a canonical output window.",
            )
            .with_provider(&self.config.provider_id));
        };
        self.build_compact_result(
            request,
            req_ctx,
            items,
            parsed.get("usage"),
            ResponsesCompactVariant::Standalone,
        )
    }

    async fn compact_v2(
        &self,
        request: &ProviderCompactRequest<'_>,
        messages: &[VesicleMessage],
        req_ctx: &RequestContext<'_>,
    ) -> Result<ProviderCompactResult, ProviderError> {
        let body = to_responses_compact_v2_body(&request.model.model, messages, req_ctx)?;
        let url = format!("{}/responses", self.config.base_url);
        let parsed = self.send_compact_request(request, &url, &body).await?;
        let object_ok = parsed.get("object").and_then(Value::as_str) == Some("response");
        let output = parsed.get("output").and_then(Value::as_array);
        let (true, Some(items)) = (object_ok, output) else {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "Provider compaction did not return a canonical output window.",
            )
            .with_provider(&self.config.provider_id));
        };
        self.build_compact_result(
            request,
            req_ctx,
            items,
            parsed.get("usage"),
            ResponsesCompactVariant::InlineV2,
        )
    }

    async fn send_compact_request(
        &self,
        request: &ProviderCompactRequest<'_>,
        url: &str,
        body: &Value,
    ) -> Result<Value, ProviderError> {
        let payload = serde_json::to_vec(body).map_err(|err| {
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                format!("Failed to serialize OpenAI Responses compaction request: {err}"),
            )
            .with_provider(&self.config.provider_id)
        })?;
        let headers = self.http_headers(false)?;
        let secrets = [self.config.api_key.as_str()];
        let cancel = request.cancel.or(Some(&self.config.cancel));
        let retry_policy = RetryPolicy {
            max_retries: self
                .config
                .retry_policy
                .max_retries
                .min(COMPACT_MAX_RETRIES),
            base_delay_ms: self.config.retry_policy.base_delay_ms,
            max_delay_ms: self.config.retry_policy.max_delay_ms,
        };
        let options = TransportOptions {
            provider_id: &self.config.provider_id,
            retry_policy,
            cancel,
            on_retry: request.on_retry.or(self.config.on_retry.as_ref()),
            secrets: &secrets,
            proxy_active: self.proxy_active,
            attempt_header: None,
        };
        let response = send_with_retry(
            &self.client,
            Method::POST,
            url,
            &headers,
            Some(&payload),
            &options,
        )
        .await?;
        let status = response.status();
        let status_text = status.canonical_reason().unwrap_or("").to_owned();
        let bytes = read_bytes_cancellable(
            response,
            cancel,
            &self.config.provider_id,
            &secrets,
            self.proxy_active,
        )
        .await?;
        if !status.is_success() {
            let detail = redact_secrets(
                &extract_responses_error_message(&bytes, &status_text),
                &secrets,
            );
            return Err(ProviderError::new(
                ProviderErrorKind::HttpError,
                format!("Provider request failed ({}): {detail}", status.as_u16()),
            )
            .with_provider(&self.config.provider_id)
            .with_status(status.as_u16()));
        }
        serde_json::from_slice::<Value>(&bytes).map_err(|_| {
            ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "Provider compaction did not return a canonical output window.",
            )
            .with_provider(&self.config.provider_id)
        })
    }

    fn build_compact_result(
        &self,
        request: &ProviderCompactRequest<'_>,
        req_ctx: &RequestContext<'_>,
        output: &[Value],
        usage_raw: Option<&Value>,
        variant: ResponsesCompactVariant,
    ) -> Result<ProviderCompactResult, ProviderError> {
        validate_responses_compact_items(output, &self.config.provider_id)?;
        let envelope = build_provider_state_envelope(
            OPEN_AI_RESPONSES_PROTOCOL,
            &self.config.provider_id,
            &request.model.model,
            req_ctx.endpoint_fingerprint,
            json!({
                "version": 1,
                "profile": req_ctx.profile.as_str(),
                "compactedInput": output,
            }),
        )?;
        let provider_state = serde_json::to_value(envelope).map_err(|err| {
            ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                format!("Failed to serialize provider compaction state envelope: {err}"),
            )
            .with_provider(&self.config.provider_id)
        })?;
        Ok(ProviderCompactResult {
            provider_state,
            usage: usage_from_responses(usage_raw),
            variant,
        })
    }
}

fn is_standalone_compact_not_found(err: &ProviderError) -> bool {
    err.kind == ProviderErrorKind::HttpError && err.status == Some(404)
}

fn with_standalone_compact_not_found_note(err: ProviderError) -> ProviderError {
    if err.kind == ProviderErrorKind::Cancelled {
        return err;
    }
    let mut wrapped = ProviderError::new(
        err.kind,
        format!(
            "Inline compaction failed after the standalone /responses/compact endpoint returned 404: {}",
            err.message
        ),
    )
    .with_retryable(err.retryable);
    if let Some(provider_id) = err.provider_id {
        wrapped = wrapped.with_provider(provider_id);
    }
    if let Some(status) = err.status {
        wrapped = wrapped.with_status(status);
    }
    if let Some(attempts) = err.attempts {
        wrapped = wrapped.with_attempts(attempts);
    }
    if let Some(code) = err.code {
        wrapped = wrapped.with_code(code);
    }
    wrapped
}

/// Bridges [`OpenAiResponsesAdapter::compact_remote`] into `vesicle_compact::NativeCompactionHook`
/// so portable compaction installs the optional owner-qualified native checkpoint atomically
/// and clears WebSocket continuation only after durable commit.
pub struct ResponsesNativeCompactionHook {
    adapter: OpenAiResponsesAdapter,
    last_variant: Option<ResponsesCompactVariant>,
    last_usage: Option<ResponseUsage>,
    last_error: Option<ProviderError>,
    commit_called: bool,
}

impl ResponsesNativeCompactionHook {
    pub fn new(adapter: OpenAiResponsesAdapter) -> Self {
        Self {
            adapter,
            last_variant: None,
            last_usage: None,
            last_error: None,
            commit_called: false,
        }
    }

    pub fn last_variant(&self) -> Option<ResponsesCompactVariant> {
        self.last_variant
    }

    pub fn last_usage(&self) -> Option<&ResponseUsage> {
        self.last_usage.as_ref()
    }

    pub fn last_error(&self) -> Option<&ProviderError> {
        self.last_error.as_ref()
    }

    pub fn commit_called(&self) -> bool {
        self.commit_called
    }
}

impl NativeCompactionHook for ResponsesNativeCompactionHook {
    fn compact(
        &mut self,
        request: &VesicleRequest<'_>,
        cancellation: Cancellation<'_>,
    ) -> Result<Option<Value>, SummaryError> {
        cancellation.check()?;
        let cfg = self.adapter.config();
        if !cfg.remote_compact_capable
            || cfg
                .responses_profile
                .is_none_or(crate::types::ResponsesProfile::is_stateless_http_subset)
        {
            return Ok(None);
        }

        let runtime = shared_runtime().map_err(SummaryError::Failed)?;
        let adapter = self.adapter.clone();
        let req_id = request.id.to_owned();
        let model = request.model.clone();
        let messages = request.messages.to_vec();
        let parent_cancel = cfg.cancel.clone();
        let local_cancel = CancelToken::new();
        if parent_cancel.is_cancelled() {
            local_cancel.cancel();
        }
        let worker_cancel = local_cancel.clone();

        let (tx, rx) = mpsc::channel();
        runtime.spawn(async move {
            let forward_cancel = worker_cancel.clone();
            let forwarder = tokio::spawn(async move {
                parent_cancel.cancelled().await;
                forward_cancel.cancel();
            });
            let compact_req = ProviderCompactRequest {
                id: &req_id,
                model: &model,
                messages: &messages,
                project_root: adapter.config().project_root.as_deref(),
                cancel: Some(&worker_cancel),
                on_retry: adapter.config().on_retry.as_ref(),
            };
            let result = adapter.compact_remote(&compact_req).await;
            forwarder.abort();
            let _ = tx.send(result);
        });

        let result = loop {
            if let Cancellation::Flag(flag) = cancellation
                && flag.load(Ordering::Acquire)
            {
                local_cancel.cancel();
                return Err(SummaryError::Cancelled("Compaction cancelled.".into()));
            }
            match rx.recv_timeout(Duration::from_millis(10)) {
                Ok(res) => break res,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(SummaryError::Failed(
                        "Remote compaction task terminated before returning a result.".into(),
                    ));
                }
            }
        };

        cancellation.check()?;
        match result {
            Ok(compacted) => {
                self.last_variant = Some(compacted.variant);
                self.last_usage = compacted.usage;
                self.last_error = None;
                Ok(Some(compacted.provider_state))
            }
            Err(err) if err.kind == ProviderErrorKind::Cancelled => {
                self.last_error = Some(err.clone());
                Err(SummaryError::Cancelled(err.message))
            }
            Err(err) => {
                self.last_error = Some(err.clone());
                Err(SummaryError::Failed(err.message))
            }
        }
    }

    fn commit_compact(&mut self) -> Result<(), String> {
        self.adapter.commit_compact();
        self.commit_called = true;
        Ok(())
    }
}
