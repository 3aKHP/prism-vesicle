//! OpenAI-compatible Chat Completions adapter (`openai-chat-compatible`).

pub mod request;
pub mod response;
pub mod stream;
pub mod usage;

use reqwest::{Client, Method, Response, header::HeaderMap};
use vesicle_agent_loop::provider::{ProviderStreamEvent, VesicleResponse};

use crate::{
    attachments::prepare_provider_messages,
    error::{ProviderError, ProviderErrorKind, redact_secrets},
    headers::{insert_sensitive, open_ai_chat_headers},
    openai_chat::{
        request::to_chat_completion_body,
        response::{
            ChatCompletionResponse, extract_error_message, response_from_chat_completion_body,
        },
        stream::{is_retryable_stream_request_failure, read_chat_completion_stream},
    },
    transport::{
        TransportOptions, build_http_client_for_route, read_bytes_cancellable, send_with_retry,
    },
    types::{AuthMethod, ProviderAdapterConfig, ProviderRequest},
};

#[derive(Clone)]
pub struct OpenAiChatAdapter {
    config: ProviderAdapterConfig,
    client: Client,
    proxy_active: bool,
}

impl OpenAiChatAdapter {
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
        })
    }

    pub fn config(&self) -> &ProviderAdapterConfig {
        &self.config
    }

    pub async fn complete_async(
        &self,
        request: &ProviderRequest<'_>,
    ) -> Result<VesicleResponse, ProviderError> {
        self.require_api_key()?;
        let messages = prepare_provider_messages(
            request.messages,
            self.config.vision_enabled,
            request.project_root.or(self.config.project_root.as_deref()),
            &self.config.provider_id,
        )?;
        let response = self
            .fetch_chat_completion(request, &messages, false, false)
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
            let message = redact_secrets(&extract_error_message(&bytes, &status_text), &secrets);
            return Err(ProviderError::new(
                ProviderErrorKind::HttpError,
                format!("Provider request failed ({}): {message}", status.as_u16()),
            )
            .with_provider(&self.config.provider_id)
            .with_status(status.as_u16()));
        }

        let parsed: Option<ChatCompletionResponse> = serde_json::from_slice(&bytes).ok();
        response_from_chat_completion_body(parsed, request.id, &self.config.provider_id)
    }

    pub async fn stream_async(
        &self,
        request: &ProviderRequest<'_>,
        mut emit: impl FnMut(ProviderStreamEvent),
    ) -> Result<VesicleResponse, ProviderError> {
        self.require_api_key()?;
        let messages = prepare_provider_messages(
            request.messages,
            self.config.vision_enabled,
            request.project_root.or(self.config.project_root.as_deref()),
            &self.config.provider_id,
        )?;

        let initial = self
            .fetch_chat_completion(request, &messages, true, true)
            .await?;
        let stream_response = if !initial.status().is_success()
            && is_retryable_stream_request_failure(initial.status().as_u16())
        {
            drop(initial);
            self.fetch_chat_completion(request, &messages, true, false)
                .await?
        } else {
            initial
        };

        if !stream_response.status().is_success()
            && is_retryable_stream_request_failure(stream_response.status().as_u16())
        {
            drop(stream_response);
            let completed = self.complete_async(request).await?;
            emit(ProviderStreamEvent::Complete {
                attempt: None,
                response: Box::new(completed.clone()),
            });
            return Ok(completed);
        }

        let cancel = request.cancel.or(Some(&self.config.cancel));
        let secrets = [self.config.api_key.as_str()];
        let proxy_active = self.proxy_active;

        if !stream_response.status().is_success() {
            let status = stream_response.status();
            let status_text = status.canonical_reason().unwrap_or("").to_owned();
            let bytes = read_bytes_cancellable(
                stream_response,
                cancel,
                &self.config.provider_id,
                &secrets,
                proxy_active,
            )
            .await
            .unwrap_or_default();
            let message = redact_secrets(&extract_error_message(&bytes, &status_text), &secrets);
            return Err(ProviderError::new(
                ProviderErrorKind::HttpError,
                format!("Provider request failed ({}): {message}", status.as_u16()),
            )
            .with_provider(&self.config.provider_id)
            .with_status(status.as_u16()));
        }

        let is_json = stream_response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|ct| ct.contains("application/json"));

        if is_json {
            let bytes = read_bytes_cancellable(
                stream_response,
                cancel,
                &self.config.provider_id,
                &secrets,
                proxy_active,
            )
            .await?;
            let parsed: Option<ChatCompletionResponse> = serde_json::from_slice(&bytes).ok();
            let completed =
                response_from_chat_completion_body(parsed, request.id, &self.config.provider_id)?;
            emit(ProviderStreamEvent::Complete {
                attempt: None,
                response: Box::new(completed.clone()),
            });
            return Ok(completed);
        }

        read_chat_completion_stream(
            stream_response,
            request.id,
            &self.config.provider_id,
            cancel,
            &secrets,
            proxy_active,
            emit,
        )
        .await
    }

    async fn fetch_chat_completion(
        &self,
        request: &ProviderRequest<'_>,
        messages: &[vesicle_compact::VesicleMessage],
        stream: bool,
        include_usage: bool,
    ) -> Result<Response, ProviderError> {
        let body = to_chat_completion_body(
            request,
            messages,
            stream,
            include_usage,
            &self.config.provider_id,
        )?;
        let payload = serde_json::to_vec(&body).map_err(|err| {
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                format!("Failed to serialize OpenAI chat request: {err}"),
            )
            .with_provider(&self.config.provider_id)
        })?;
        let url = format!("{}/chat/completions", self.config.base_url);
        let headers = self.headers()?;
        let secrets = [self.config.api_key.as_str()];
        let options = TransportOptions {
            provider_id: &self.config.provider_id,
            retry_policy: self.config.retry_policy,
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

    fn headers(&self) -> Result<HeaderMap, ProviderError> {
        let mut headers = open_ai_chat_headers(self.config.user_agent.as_deref())?;
        match self.config.auth_method.unwrap_or(AuthMethod::Bearer) {
            AuthMethod::Bearer => {
                insert_sensitive(
                    &mut headers,
                    "authorization",
                    &format!("Bearer {}", self.config.api_key),
                )?;
            }
            AuthMethod::XApiKey => {
                insert_sensitive(&mut headers, "x-api-key", &self.config.api_key)?;
            }
            AuthMethod::XGoogApiKey => {
                insert_sensitive(&mut headers, "x-goog-api-key", &self.config.api_key)?;
            }
        }
        Ok(headers)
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
}
