//! OpenAI Responses API adapter (`openai-responses`) supporting all profile
//! tiers (`openai-public`, `codex-http-relay`, `codex-beta-2026-02-06`,
//! `mimo-subset-2026-07-30`, `deepseek-subset-2026-07-31`,
//! `deepseek-subset-2026-08-19`), HTTP JSON/SSE, and session-scoped WebSocket
//! with prewarm, sticky continuation, and permanent HTTP downgrade.

pub mod compact;
pub mod items;
pub mod owner;
pub mod request;
pub mod response;
pub mod stream;
pub mod usage;
pub mod websocket;

use std::time::Duration;

use reqwest::{Client, Method, Response, header::HeaderMap};
use serde_json::Value;
use vesicle_agent_loop::provider::{ProviderStreamEvent, ResponseUsage, VesicleResponse};
use vesicle_compact::VesicleMessage;

use crate::{
    attachments::prepare_provider_messages,
    error::{ProviderError, ProviderErrorKind, redact_secrets},
    headers::{default_user_agent, insert_sensitive, open_ai_responses_headers},
    openai_responses::{
        owner::{responses_endpoint_fingerprint, responses_owner_key},
        request::{
            RequestContext, ResponsesContinuation, find_responses_continuation,
            portable_checkpoint_messages, to_responses_body, to_responses_websocket_message,
            uses_responses_native_checkpoint,
        },
        response::{
            ResponseContext, extract_responses_error_message, response_from_responses_body,
        },
        stream::{StreamContext, read_responses_event_payloads, read_responses_http_stream},
        usage::add_response_usage,
        websocket::{
            DEFAULT_WS_ROTATE_AFTER, SessionSocketOptions,
            invalidate_responses_websocket_continuation, responses_websocket_session,
            responses_websocket_url,
        },
    },
    proxy::proxy_route_fingerprint,
    transport::{
        TransportOptions, build_http_client_for_route, cancellable_sleep, read_bytes_cancellable,
        send_with_retry,
    },
    types::{
        AuthMethod, CancelToken, ProviderAdapterConfig, ProviderRequest, ProviderRetryInfo,
        ResponsesProfile, ResponsesTransport, RetryPolicy,
    },
};

const MAX_RESPONSES_STREAM_RETRIES: u32 = 5;
const DEFAULT_STREAM_RETRY_BASE_MS: u64 = 250;
const DEFAULT_STREAM_RETRY_MAX_MS: u64 = 4_000;

#[derive(Clone)]
pub struct OpenAiResponsesAdapter {
    config: ProviderAdapterConfig,
    client: Client,
    proxy_active: bool,
    stream_retry_base_ms: u64,
    stream_retry_max_ms: u64,
    compact_max_retries: u32,
    ws_rotate_after: Duration,
}

impl OpenAiResponsesAdapter {
    pub fn new(config: ProviderAdapterConfig) -> Result<Self, ProviderError> {
        let route = config.effective_proxy_route(&config.base_url)?;
        let proxy_active = route.is_proxy();
        let client = build_http_client_for_route(
            config.connect_timeout,
            config.request_timeout,
            &route,
            &config.tls_ca_pems,
        )?;
        Ok(Self {
            config,
            client,
            proxy_active,
            stream_retry_base_ms: DEFAULT_STREAM_RETRY_BASE_MS,
            stream_retry_max_ms: DEFAULT_STREAM_RETRY_MAX_MS,
            compact_max_retries: MAX_RESPONSES_STREAM_RETRIES,
            ws_rotate_after: DEFAULT_WS_ROTATE_AFTER,
        })
    }

    /// Override retry backoff bounds (primarily for fast deterministic tests).
    pub fn with_stream_retry_backoff(mut self, base_ms: u64, max_ms: u64) -> Self {
        self.stream_retry_base_ms = base_ms;
        self.stream_retry_max_ms = max_ms;
        self
    }

    /// Override remote compaction retry count (defaults to 5 matching TS `adapter.ts`).
    pub fn with_compact_max_retries(mut self, max_retries: u32) -> Self {
        self.compact_max_retries = max_retries;
        self
    }

    /// Override WebSocket rotation interval (primarily for deterministic rotation tests).
    pub fn with_ws_rotate_after(mut self, rotate_after: Duration) -> Self {
        self.ws_rotate_after = rotate_after;
        self
    }

    pub fn config(&self) -> &ProviderAdapterConfig {
        &self.config
    }

    pub fn endpoint_fingerprint(&self) -> Result<String, ProviderError> {
        responses_endpoint_fingerprint(&self.config.base_url)
            .map_err(|err| err.with_provider(&self.config.provider_id))
    }

    pub fn owner_key(&self, model: &str) -> Result<String, ProviderError> {
        let profile = self.require_profile()?;
        let fingerprint = self.endpoint_fingerprint()?;
        Ok(responses_owner_key(
            &self.config.provider_id,
            model,
            &fingerprint,
            profile.as_str(),
        ))
    }

    /// Seam for Slice 3 remote compaction: clear the session-local WebSocket
    /// continuation only after the host durably commits a compaction checkpoint.
    pub fn commit_compact(&self) {
        if let Some(session_id) = self.config.session_id.as_deref() {
            invalidate_responses_websocket_continuation(session_id);
        }
    }

    pub async fn complete_async(
        &self,
        request: &ProviderRequest<'_>,
    ) -> Result<VesicleResponse, ProviderError> {
        self.require_api_key()?;
        let profile = self.require_profile()?;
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
        let cancel = request.cancel.or(Some(&self.config.cancel));
        match self.complete_once(request, &messages, &req_ctx).await {
            Ok(resp) => Ok(resp),
            Err(err) => {
                if cancel.is_some_and(CancelToken::is_cancelled)
                    || err.kind == ProviderErrorKind::Cancelled
                    || is_proxy_auth_error(&err)
                    || !uses_responses_native_checkpoint(&messages, &request.model.model, &req_ctx)
                    || is_retryable_responses_failure(&err)
                {
                    return Err(err);
                }
                let portable = portable_checkpoint_messages(&messages);
                self.complete_once(request, &portable, &req_ctx).await
            }
        }
    }

    pub async fn stream_async(
        &self,
        request: &ProviderRequest<'_>,
        mut emit: impl FnMut(ProviderStreamEvent),
    ) -> Result<VesicleResponse, ProviderError> {
        self.require_api_key()?;
        let profile = self.require_profile()?;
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

        if self.config.responses_transport == Some(ResponsesTransport::WebSocket)
            && let Some(session_id) = self.config.session_id.as_deref()
        {
            self.stream_websocket(request, messages, &req_ctx, session_id, &mut emit)
                .await
        } else {
            self.stream_http(
                request,
                messages,
                &req_ctx,
                0,
                MAX_RESPONSES_STREAM_RETRIES,
                true,
                None,
                &mut emit,
            )
            .await
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_http(
        &self,
        request: &ProviderRequest<'_>,
        mut messages: Vec<VesicleMessage>,
        req_ctx: &RequestContext<'_>,
        mut attempt_offset: u64,
        mut max_retries: u32,
        mut allow_native_fallback: bool,
        prior_usage: Option<ResponseUsage>,
        emit: &mut impl FnMut(ProviderStreamEvent),
    ) -> Result<VesicleResponse, ProviderError> {
        let cancel = request.cancel.or(Some(&self.config.cancel));
        let on_retry = request.on_retry.or(self.config.on_retry.as_ref());
        let secrets = [self.config.api_key.as_str()];
        let proxy_active = self.proxy_active;

        let mut retry: u32 = 0;
        loop {
            let attempt = attempt_offset + u64::from(retry) + 1;
            let result = self
                .stream_http_once(
                    request,
                    &messages,
                    req_ctx,
                    attempt,
                    cancel,
                    &secrets,
                    proxy_active,
                )
                .await;

            match result {
                Ok((mut events, mut completed)) => {
                    if prior_usage.is_some() {
                        completed.usage = add_response_usage(prior_usage, completed.usage);
                        if let Some(ProviderStreamEvent::Complete { response, .. }) =
                            events.last_mut()
                        {
                            response.usage = completed.usage.clone();
                        }
                    }
                    for event in events {
                        emit(event);
                    }
                    return Ok(completed);
                }
                Err(err) => {
                    if cancel.is_some_and(CancelToken::is_cancelled)
                        || err.kind == ProviderErrorKind::Cancelled
                    {
                        return Err(err);
                    }
                    if allow_native_fallback
                        && !is_proxy_auth_error(&err)
                        && uses_responses_native_checkpoint(
                            &messages,
                            &request.model.model,
                            req_ctx,
                        )
                        && !is_retryable_responses_failure(&err)
                    {
                        emit(ProviderStreamEvent::AttemptStarted { attempt });
                        emit(ProviderStreamEvent::AttemptDiscarded { attempt });
                        messages = portable_checkpoint_messages(&messages);
                        attempt_offset = attempt;
                        max_retries = max_retries.saturating_sub(retry);
                        allow_native_fallback = false;
                        retry = 0;
                        continue;
                    }
                    if !is_retryable_responses_failure(&err) || retry >= max_retries {
                        return Err(err);
                    }
                    emit(ProviderStreamEvent::AttemptStarted { attempt });
                    emit(ProviderStreamEvent::AttemptDiscarded { attempt });
                    let delay_ms = self.backoff_delay_ms(retry);
                    if let Some(observer) = on_retry {
                        observer(ProviderRetryInfo {
                            attempt: retry + 1,
                            max_retries,
                            delay_ms,
                            status: err.status,
                        });
                    }
                    cancellable_sleep(delay_ms, cancel, &self.config.provider_id).await?;
                    retry += 1;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_http_once(
        &self,
        request: &ProviderRequest<'_>,
        messages: &[VesicleMessage],
        req_ctx: &RequestContext<'_>,
        attempt: u64,
        cancel: Option<&CancelToken>,
        secrets: &[&str],
        proxy_active: bool,
    ) -> Result<(Vec<ProviderStreamEvent>, VesicleResponse), ProviderError> {
        // Generic transport retries are disabled inside the Responses stream
        // retry loop so attempt counts cannot multiply.
        let response = self
            .fetch_responses(request, messages, req_ctx, true, 0)
            .await?;
        let status = response.status();
        if !status.is_success() {
            let status_text = status.canonical_reason().unwrap_or("").to_owned();
            let bytes = match read_bytes_cancellable(
                response,
                cancel,
                &self.config.provider_id,
                secrets,
                proxy_active,
            )
            .await
            {
                Ok(bytes) => bytes,
                Err(err) if err.kind == ProviderErrorKind::Cancelled => return Err(err),
                Err(_) => Vec::new(),
            };
            let detail = redact_secrets(
                &extract_responses_error_message(&bytes, &status_text),
                secrets,
            );
            return Err(ProviderError::new(
                ProviderErrorKind::HttpError,
                format!("Provider request failed ({}): {detail}", status.as_u16()),
            )
            .with_provider(&self.config.provider_id)
            .with_status(status.as_u16()));
        }

        let is_json = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|ct| ct.contains("application/json"));

        if is_json {
            let bytes = read_bytes_cancellable(
                response,
                cancel,
                &self.config.provider_id,
                secrets,
                proxy_active,
            )
            .await?;
            let parsed: Option<Value> = serde_json::from_slice(&bytes).ok();
            let completed = response_from_responses_body(
                parsed.as_ref(),
                &ResponseContext {
                    request_id: request.id,
                    provider_id: &self.config.provider_id,
                    model: &request.model.model,
                    endpoint_fingerprint: req_ctx.endpoint_fingerprint,
                    allow_empty_output: false,
                    profile: req_ctx.profile,
                },
            )?;
            let events = vec![
                ProviderStreamEvent::AttemptStarted { attempt },
                ProviderStreamEvent::Complete {
                    attempt: Some(attempt),
                    response: Box::new(completed.clone()),
                },
            ];
            return Ok((events, completed));
        }

        let stream_ctx = StreamContext {
            request_id: request.id,
            provider_id: &self.config.provider_id,
            model: &request.model.model,
            endpoint_fingerprint: req_ctx.endpoint_fingerprint,
            attempt,
            profile: req_ctx.profile,
            allow_empty_output: false,
        };
        let attempt_output =
            read_responses_http_stream(response, &stream_ctx, cancel, secrets, proxy_active)
                .await?;
        Ok((attempt_output.events, attempt_output.response))
    }

    async fn stream_websocket(
        &self,
        request: &ProviderRequest<'_>,
        mut messages: Vec<VesicleMessage>,
        req_ctx: &RequestContext<'_>,
        session_id: &str,
        emit: &mut impl FnMut(ProviderStreamEvent),
    ) -> Result<VesicleResponse, ProviderError> {
        let ws_profile = self.require_websocket_profile()?;
        let cancel = request.cancel.or(Some(&self.config.cancel));
        let on_retry = request.on_retry.or(self.config.on_retry.as_ref());
        let secrets = [self.config.api_key.as_str()];

        let owner = responses_owner_key(
            &self.config.provider_id,
            &request.model.model,
            req_ctx.endpoint_fingerprint,
            ws_profile.as_str(),
        );
        let ws_url = responses_websocket_url(&self.config.base_url)?;
        let ws_route = self.config.effective_proxy_route(&ws_url)?;
        let session = responses_websocket_session(SessionSocketOptions {
            session_id: session_id.to_owned(),
            owner,
            base_url: self.config.base_url.clone(),
            provider_id: self.config.provider_id.clone(),
            headers: self.websocket_headers(ws_profile),
            request_timeout: self.config.websocket_request_timeout,
            rotate_after: self.ws_rotate_after,
            proxy_url: ws_route
                .secret_url()
                .map(|secret| secret.as_transport_url().to_owned()),
            proxy_fingerprint: Some(proxy_route_fingerprint(&ws_route)),
            tls_ca_pems: self.config.tls_ca_pems.clone(),
        });

        if session.is_unavailable() {
            return self
                .stream_http(
                    request,
                    messages,
                    req_ctx,
                    0,
                    MAX_RESPONSES_STREAM_RETRIES,
                    true,
                    None,
                    emit,
                )
                .await;
        }

        let max_retries = MAX_RESPONSES_STREAM_RETRIES;
        let mut prewarm_usage: Option<ResponseUsage> = None;
        let mut retry: u32 = 0;

        loop {
            let attempt = u64::from(retry) + 1;
            let outcome: Result<(Vec<ProviderStreamEvent>, VesicleResponse), ProviderError> =
                async {
                    session.prepare_for_request().await;
                    let last_id = session.last_response_id();
                    let mut continuation = find_responses_continuation(
                        &messages,
                        &request.model.model,
                        req_ctx,
                        last_id.as_deref(),
                    );
                    if last_id.is_some() && continuation.is_none() {
                        session.clear_continuation();
                    }

                    if continuation.is_none() && session.needs_prewarm() {
                        let prewarm_msg = to_responses_websocket_message(
                            request, &messages, req_ctx, None, false,
                        )?;
                        let prewarm_frames = session
                            .request(&prewarm_msg, cancel, None, &secrets)
                            .await?;
                        let prewarm_ctx = StreamContext {
                            request_id: request.id,
                            provider_id: &self.config.provider_id,
                            model: &request.model.model,
                            endpoint_fingerprint: req_ctx.endpoint_fingerprint,
                            attempt,
                            profile: ws_profile,
                            allow_empty_output: true,
                        };
                        let prewarm_out =
                            read_responses_event_payloads(&prewarm_frames, &prewarm_ctx, &secrets)?;
                        let prewarm_id = prewarm_out.response.id.as_str();
                        if prewarm_id.is_empty() {
                            return Err(ProviderError::new(
                                ProviderErrorKind::MalformedResponse,
                                "Responses WebSocket prewarm did not return a response ID.",
                            )
                            .with_provider(&self.config.provider_id));
                        }
                        let output_empty = prewarm_out
                            .terminal_raw
                            .get("output")
                            .and_then(Value::as_array)
                            .is_some_and(Vec::is_empty);
                        if !output_empty {
                            return Err(ProviderError::new(
                                ProviderErrorKind::MalformedResponse,
                                "Responses WebSocket prewarm returned unexpected output Items.",
                            )
                            .with_provider(&self.config.provider_id));
                        }
                        prewarm_usage =
                            add_response_usage(prewarm_usage.take(), prewarm_out.response.usage);
                        session.mark_completed(Some(prewarm_id));
                        continuation = Some(ResponsesContinuation {
                            response_id: prewarm_id.to_owned(),
                            after_message_index: messages.len(),
                            pending_call_ids: Vec::new(),
                        });
                    }

                    let gen_msg = to_responses_websocket_message(
                        request,
                        &messages,
                        req_ctx,
                        continuation.as_ref(),
                        true,
                    )?;
                    let frames = session
                        .request(
                            &gen_msg,
                            cancel,
                            continuation.as_ref().map(|c| c.response_id.as_str()),
                            &secrets,
                        )
                        .await?;
                    let gen_ctx = StreamContext {
                        request_id: request.id,
                        provider_id: &self.config.provider_id,
                        model: &request.model.model,
                        endpoint_fingerprint: req_ctx.endpoint_fingerprint,
                        attempt,
                        profile: ws_profile,
                        allow_empty_output: false,
                    };
                    let mut gen_out = read_responses_event_payloads(&frames, &gen_ctx, &secrets)?;
                    session.mark_completed(Some(&gen_out.response.id));
                    if prewarm_usage.is_some() {
                        gen_out.response.usage =
                            add_response_usage(prewarm_usage.take(), gen_out.response.usage);
                        if let Some(ProviderStreamEvent::Complete { response, .. }) =
                            gen_out.events.last_mut()
                        {
                            response.usage = gen_out.response.usage.clone();
                        }
                    }
                    Ok((gen_out.events, gen_out.response))
                }
                .await;

            match outcome {
                Ok((events, completed)) => {
                    for event in events {
                        emit(event);
                    }
                    return Ok(completed);
                }
                Err(err) => {
                    if cancel.is_some_and(CancelToken::is_cancelled)
                        || err.kind == ProviderErrorKind::Cancelled
                    {
                        session.reset_connection("request canceled");
                        return Err(ProviderError::cancelled(Some(&self.config.provider_id)));
                    }

                    let missing_continuation =
                        err.code.as_deref() == Some("previous_response_not_found");
                    session.reset_connection("request recovery");

                    if err.code.as_deref() == Some("proxy_connect_failed") && !err.retryable {
                        // Fail fast on non-retryable WS proxy incompatibilities (e.g. https:// proxy):
                        // disable WS for this session and fall back directly to HTTP without burning retries.
                        emit(ProviderStreamEvent::AttemptStarted { attempt });
                        emit(ProviderStreamEvent::AttemptDiscarded { attempt });
                        session.disable();
                        return self
                            .stream_http(
                                request,
                                messages,
                                req_ctx,
                                attempt,
                                0,
                                true,
                                prewarm_usage,
                                emit,
                            )
                            .await;
                    }

                    if !missing_continuation
                        && !is_proxy_auth_error(&err)
                        && uses_responses_native_checkpoint(
                            &messages,
                            &request.model.model,
                            req_ctx,
                        )
                        && !is_retryable_responses_failure(&err)
                    {
                        emit(ProviderStreamEvent::AttemptStarted { attempt });
                        emit(ProviderStreamEvent::AttemptDiscarded { attempt });
                        messages = portable_checkpoint_messages(&messages);
                        if retry >= max_retries {
                            session.disable();
                            return self
                                .stream_http(
                                    request,
                                    messages,
                                    req_ctx,
                                    u64::from(max_retries) + 1,
                                    0,
                                    false,
                                    prewarm_usage,
                                    emit,
                                )
                                .await;
                        }
                        retry += 1;
                        continue;
                    }

                    if !missing_continuation && !is_retryable_responses_failure(&err) {
                        return Err(err);
                    }

                    emit(ProviderStreamEvent::AttemptStarted { attempt });
                    emit(ProviderStreamEvent::AttemptDiscarded { attempt });

                    if retry >= max_retries {
                        session.disable();
                        // Downgrade is the final attempt in this logical request;
                        // it does not receive a second HTTP retry budget.
                        return self
                            .stream_http(
                                request,
                                messages,
                                req_ctx,
                                u64::from(max_retries) + 1,
                                0,
                                true,
                                prewarm_usage,
                                emit,
                            )
                            .await;
                    }

                    let delay_ms = self.backoff_delay_ms(retry);
                    if let Some(observer) = on_retry {
                        observer(ProviderRetryInfo {
                            attempt: retry + 1,
                            max_retries,
                            delay_ms,
                            status: err.status,
                        });
                    }
                    cancellable_sleep(delay_ms, cancel, &self.config.provider_id).await?;
                    retry += 1;
                }
            }
        }
    }

    async fn complete_once(
        &self,
        request: &ProviderRequest<'_>,
        messages: &[VesicleMessage],
        req_ctx: &RequestContext<'_>,
    ) -> Result<VesicleResponse, ProviderError> {
        let response = self
            .fetch_responses(
                request,
                messages,
                req_ctx,
                false,
                MAX_RESPONSES_STREAM_RETRIES,
            )
            .await?;
        let status = response.status();
        let status_text = status.canonical_reason().unwrap_or("").to_owned();
        let cancel = request.cancel.or(Some(&self.config.cancel));
        let secrets = [self.config.api_key.as_str()];
        let proxy_active = self.proxy_active;
        let bytes = read_bytes_cancellable(
            response,
            cancel,
            &self.config.provider_id,
            &secrets,
            proxy_active,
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

        let parsed: Option<Value> = serde_json::from_slice(&bytes).ok();
        response_from_responses_body(
            parsed.as_ref(),
            &ResponseContext {
                request_id: request.id,
                provider_id: &self.config.provider_id,
                model: &request.model.model,
                endpoint_fingerprint: req_ctx.endpoint_fingerprint,
                allow_empty_output: false,
                profile: req_ctx.profile,
            },
        )
    }

    async fn fetch_responses(
        &self,
        request: &ProviderRequest<'_>,
        messages: &[VesicleMessage],
        req_ctx: &RequestContext<'_>,
        stream: bool,
        max_retries: u32,
    ) -> Result<Response, ProviderError> {
        let body = to_responses_body(request, messages, req_ctx, stream)?;
        let payload = serde_json::to_vec(&body).map_err(|err| {
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                format!("Failed to serialize OpenAI Responses request: {err}"),
            )
            .with_provider(&self.config.provider_id)
        })?;
        let url = format!("{}/responses", self.config.base_url);
        let headers = self.http_headers(stream)?;
        let secrets = [self.config.api_key.as_str()];
        let policy = RetryPolicy {
            max_retries,
            base_delay_ms: self.config.retry_policy.base_delay_ms,
            max_delay_ms: self.config.retry_policy.max_delay_ms,
        };
        let options = TransportOptions {
            provider_id: &self.config.provider_id,
            retry_policy: policy,
            cancel: request.cancel.or(Some(&self.config.cancel)),
            on_retry: request.on_retry.or(self.config.on_retry.as_ref()),
            secrets: &secrets,
            proxy_active: self.proxy_active,
            attempt_header: None,
        };
        send_with_retry(
            &self.client,
            Method::POST,
            &url,
            &headers,
            Some(&payload),
            &options,
        )
        .await
    }

    fn http_headers(&self, stream: bool) -> Result<HeaderMap, ProviderError> {
        let mut headers = open_ai_responses_headers(stream, self.config.user_agent.as_deref())?;
        match self.config.auth_method.unwrap_or(AuthMethod::Bearer) {
            AuthMethod::XApiKey => {
                insert_sensitive(&mut headers, "x-api-key", &self.config.api_key)?;
            }
            _ => {
                insert_sensitive(
                    &mut headers,
                    "authorization",
                    &format!("Bearer {}", self.config.api_key),
                )?;
            }
        }
        Ok(headers)
    }

    fn websocket_headers(&self, profile: ResponsesProfile) -> Vec<(String, String)> {
        let mut headers = Vec::with_capacity(3);
        match self.config.auth_method.unwrap_or(AuthMethod::Bearer) {
            AuthMethod::XApiKey => {
                headers.push(("x-api-key".to_owned(), self.config.api_key.clone()));
            }
            _ => {
                headers.push((
                    "authorization".to_owned(),
                    format!("Bearer {}", self.config.api_key),
                ));
            }
        }
        let ua = self
            .config
            .user_agent
            .clone()
            .unwrap_or_else(default_user_agent);
        headers.push(("user-agent".to_owned(), ua));
        if profile == ResponsesProfile::CodexBeta20260206 {
            headers.push((
                "openai-beta".to_owned(),
                "responses_websockets=2026-02-06".to_owned(),
            ));
        }
        headers
    }

    fn require_api_key(&self) -> Result<(), ProviderError> {
        if self.config.api_key.trim().is_empty() {
            return Err(ProviderError::missing_credentials(
                &self.config.provider_id,
                self.config.api_key_label.as_deref(),
            ));
        }
        Ok(())
    }

    fn require_profile(&self) -> Result<ResponsesProfile, ProviderError> {
        if self.config.auth_method == Some(AuthMethod::XGoogApiKey) {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "OpenAI Responses supports bearer or x-api-key authentication only.",
            )
            .with_provider(&self.config.provider_id));
        }
        if self.config.auth_method == Some(AuthMethod::XApiKey)
            && self.config.responses_profile != Some(ResponsesProfile::MimoSubset20260730)
        {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "OpenAI Responses x-api-key authentication requires mimo-subset-2026-07-30.",
            )
            .with_provider(&self.config.provider_id));
        }
        let Some(profile) = self.config.responses_profile else {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "OpenAI Responses requires an explicit supported responsesProfile.",
            )
            .with_provider(&self.config.provider_id));
        };
        if self.config.responses_transport == Some(ResponsesTransport::WebSocket) {
            match profile {
                ResponsesProfile::CodexHttpRelay => {
                    return Err(ProviderError::new(
                        ProviderErrorKind::MalformedResponse,
                        "codex-http-relay supports HTTP only; select openai-public or codex-beta-2026-02-06 for WebSocket.",
                    )
                    .with_provider(&self.config.provider_id));
                }
                ResponsesProfile::MimoSubset20260730 => {
                    return Err(ProviderError::new(
                        ProviderErrorKind::MalformedResponse,
                        "mimo-subset-2026-07-30 supports HTTP only.",
                    )
                    .with_provider(&self.config.provider_id));
                }
                p if p.is_deepseek_subset() => {
                    return Err(ProviderError::new(
                        ProviderErrorKind::MalformedResponse,
                        format!("{p} supports HTTP only."),
                    )
                    .with_provider(&self.config.provider_id));
                }
                _ => {}
            }
        }
        if profile.is_deepseek_subset()
            && self.config.model != "deepseek-v4-flash"
            && self.config.model != "deepseek-v4-pro"
        {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                format!("{profile} currently supports only deepseek-v4-flash and deepseek-v4-pro."),
            )
            .with_provider(&self.config.provider_id));
        }
        Ok(profile)
    }

    fn require_websocket_profile(&self) -> Result<ResponsesProfile, ProviderError> {
        let profile = self.require_profile()?;
        if profile.supports_websocket() {
            Ok(profile)
        } else {
            Err(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                format!("Responses profile {profile} does not support WebSocket."),
            )
            .with_provider(&self.config.provider_id))
        }
    }

    fn backoff_delay_ms(&self, retry: u32) -> u64 {
        let factor = 1u64 << retry.min(20);
        self.stream_retry_base_ms
            .saturating_mul(factor)
            .min(self.stream_retry_max_ms)
    }
}

fn is_retryable_responses_failure(err: &ProviderError) -> bool {
    err.summarize().retryable
}

fn is_proxy_auth_error(err: &ProviderError) -> bool {
    err.code.as_deref() == Some("proxy_authentication_required")
}
