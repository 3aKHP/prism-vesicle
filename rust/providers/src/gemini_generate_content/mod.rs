//! Gemini `generateContent` / `streamGenerateContent` adapter (`gemini-generate-content`).

pub mod request;
pub mod response;
pub mod stream;
pub mod types;

use reqwest::{Client, Method, Response, header::HeaderMap};
use vesicle_agent_loop::provider::{ProviderStreamEvent, VesicleResponse};

use crate::{
    attachments::prepare_provider_messages,
    error::{ProviderError, ProviderErrorKind, redact_secrets},
    gemini_generate_content::{
        request::to_gemini_generate_content_body,
        response::{extract_error_message, response_from_gemini_body},
        stream::read_gemini_generate_content_stream,
        types::GeminiResponse,
    },
    headers::{gemini_generate_content_headers, insert_sensitive},
    transport::{
        TransportOptions, build_http_client_for_route, read_bytes_cancellable, send_with_retry,
    },
    types::{AuthMethod, ProviderAdapterConfig, ProviderRequest},
};

#[derive(Clone)]
pub struct GeminiGenerateContentAdapter {
    config: ProviderAdapterConfig,
    client: Client,
    proxy_active: bool,
}

impl GeminiGenerateContentAdapter {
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
        let url = build_gemini_url(
            &self.config.base_url,
            &request.model.model,
            "generateContent",
            false,
        );
        let response = self.fetch_gemini(&url, request, &messages).await?;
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

        let parsed: Option<GeminiResponse> = serde_json::from_slice(&bytes).ok();
        response_from_gemini_body(parsed, request.id, &self.config.provider_id)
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
        let url = build_gemini_url(
            &self.config.base_url,
            &request.model.model,
            "streamGenerateContent",
            true,
        );
        let response = self.fetch_gemini(&url, request, &messages).await?;

        let cancel = request.cancel.or(Some(&self.config.cancel));
        let secrets = [self.config.api_key.as_str()];
        let proxy_active = self.proxy_active;

        if !response.status().is_success() {
            let status = response.status();
            let status_text = status.canonical_reason().unwrap_or("").to_owned();
            let bytes = read_bytes_cancellable(
                response,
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
                &secrets,
                proxy_active,
            )
            .await?;
            let parsed: Option<GeminiResponse> = serde_json::from_slice(&bytes).ok();
            let completed =
                response_from_gemini_body(parsed, request.id, &self.config.provider_id)?;
            emit(ProviderStreamEvent::Complete {
                attempt: None,
                response: Box::new(completed.clone()),
            });
            return Ok(completed);
        }

        read_gemini_generate_content_stream(
            response,
            request.id,
            &self.config.provider_id,
            cancel,
            &secrets,
            proxy_active,
            emit,
        )
        .await
    }

    async fn fetch_gemini(
        &self,
        url: &str,
        request: &ProviderRequest<'_>,
        messages: &[vesicle_compact::VesicleMessage],
    ) -> Result<Response, ProviderError> {
        let body = to_gemini_generate_content_body(request, messages, &self.config.provider_id)?;
        let payload = serde_json::to_vec(&body).map_err(|err| {
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                format!("Failed to serialize Gemini request: {err}"),
            )
            .with_provider(&self.config.provider_id)
        })?;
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
            url,
            &headers,
            Some(&payload),
            &options,
        )
        .await
    }

    fn headers(&self) -> Result<HeaderMap, ProviderError> {
        let mut headers = gemini_generate_content_headers(self.config.user_agent.as_deref())?;
        match self.config.auth_method.unwrap_or(AuthMethod::XGoogApiKey) {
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

pub(crate) fn build_gemini_url(base_url: &str, model: &str, action: &str, sse: bool) -> String {
    let model_path = if model.starts_with("models/") {
        model.to_owned()
    } else {
        format!("models/{model}")
    };
    let (base, query) = match base_url.split_once('?') {
        Some((prefix, q)) => (prefix.trim_end_matches('/'), Some(q)),
        None => (base_url.trim_end_matches('/'), None),
    };
    let mut url = format!("{base}/{model_path}:{action}");
    match (query, sse) {
        (Some(q), true) => {
            url.push('?');
            url.push_str(q);
            url.push_str("&alt=sse");
        }
        (Some(q), false) => {
            url.push('?');
            url.push_str(q);
        }
        (None, true) => {
            url.push_str("?alt=sse");
        }
        (None, false) => {}
    }
    url
}
