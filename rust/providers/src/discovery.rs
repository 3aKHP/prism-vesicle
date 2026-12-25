//! Model discovery across OpenAI-compatible, Anthropic Messages, and Gemini protocols.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use reqwest::{Method, header::HeaderMap};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::{
    error::{ProviderError, ProviderErrorKind, redact_secrets},
    headers::{
        anthropic_messages_headers, gemini_generate_content_headers, insert_sensitive,
        open_ai_chat_headers,
    },
    transport::build_http_client,
    types::{AuthMethod, CancelToken, ProviderProtocol},
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(12);
const DEFAULT_MAX_BYTES: usize = 1_000_000;

#[derive(Clone, Debug)]
pub struct DiscoveryRequest {
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub api_key: String,
    pub auth_method: Option<AuthMethod>,
    pub user_agent: Option<String>,
    pub proxy_url: Option<String>,
    pub timeout: Duration,
    pub max_bytes: usize,
    pub cancel: Option<CancelToken>,
}

impl DiscoveryRequest {
    pub fn new(
        protocol: ProviderProtocol,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Self {
        Self {
            protocol,
            base_url: base_url.into(),
            api_key: api_key.into(),
            auth_method: None,
            user_agent: None,
            proxy_url: None,
            timeout: DEFAULT_TIMEOUT,
            max_bytes: DEFAULT_MAX_BYTES,
            cancel: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredModel {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub capabilities: BTreeMap<String, bool>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryResult {
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub endpoint: String,
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<DiscoveredModel>,
}

pub async fn discover_models(request: &DiscoveryRequest) -> Result<DiscoveryResult, ProviderError> {
    if request.api_key.trim().is_empty() {
        return Err(ProviderError::new(
            ProviderErrorKind::MissingCredentials,
            "Enter an API key before discovering models.",
        ));
    }

    let (base_url, endpoint) = normalize_discovery_endpoints(request.protocol, &request.base_url)?;
    let client = build_http_client(
        request.timeout,
        request.timeout,
        request.proxy_url.as_deref(),
    )?;
    let headers = discovery_headers(request)?;

    let send_fut = client
        .request(Method::GET, endpoint.as_str())
        .headers(headers)
        .send();

    let mut response = match &request.cancel {
        Some(cancel) => {
            if cancel.is_cancelled() {
                return Err(ProviderError::cancelled(None));
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::cancelled(None)),
                res = send_fut => res,
            }
        }
        None => send_fut.await,
    }
    .map_err(|err| {
        let message = if request.proxy_url.is_some() {
            "Could not reach the provider through the configured proxy.".to_owned()
        } else if err.is_timeout() {
            format!(
                "Model discovery timed out after {} seconds.",
                request.timeout.as_secs().max(1)
            )
        } else {
            format!(
                "Could not reach the provider: {}",
                redact_secrets(&err.to_string(), &[&request.api_key])
            )
        };
        ProviderError::new(ProviderErrorKind::NetworkError, message).with_retryable(true)
    })?;

    let status = response.status();
    if !status.is_success() {
        let code = status.as_u16();
        let message = match code {
            300..=399 => "The provider attempted to redirect model discovery (refused).".to_owned(),
            401 | 403 => format!("The provider rejected the API key (HTTP {code})."),
            407 => "Provider proxy authentication failed.".to_owned(),
            404 => format!("The provider does not expose /models at this Base URL (HTTP {code})."),
            429 => "The provider rate-limited model discovery (HTTP 429). Try again shortly."
                .to_owned(),
            _ => format!("The provider model request failed with HTTP {code}."),
        };
        let mut error = ProviderError::new(ProviderErrorKind::HttpError, message).with_status(code);
        if code == 407 {
            error = error.with_code("proxy_authentication_required");
        }
        return Err(error);
    }

    if response
        .content_length()
        .is_some_and(|length| length > request.max_bytes as u64)
    {
        return Err(ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            "The provider model list is too large to read safely.",
        ));
    }

    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|err| {
        ProviderError::new(
            ProviderErrorKind::NetworkError,
            redact_secrets(&err.to_string(), &[&request.api_key]),
        )
    })? {
        if chunk.len() > request.max_bytes.saturating_sub(body.len()) {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "The provider model list is too large to read safely.",
            ));
        }
        body.extend_from_slice(&chunk);
    }

    let document: Value = serde_json::from_slice(&body).map_err(|_| {
        ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            "The provider returned an invalid JSON model list.",
        )
    })?;

    let mut details = parse_discovered_models(request.protocol, &document, &request.api_key);
    if details.is_empty() {
        return Err(ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            "The provider returned no model ids. You can add a model manually.",
        ));
    }

    details.sort_by(|left, right| left.id.cmp(&right.id));
    let models = details.iter().map(|entry| entry.id.clone()).collect();

    Ok(DiscoveryResult {
        protocol: request.protocol,
        base_url: base_url.to_string().trim_end_matches('/').to_owned(),
        endpoint: endpoint.to_string(),
        models,
        details,
    })
}

fn normalize_discovery_endpoints(
    protocol: ProviderProtocol,
    input: &str,
) -> Result<(Url, Url), ProviderError> {
    let trimmed = input.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "Enter a Base URL.",
        ));
    }
    let mut url = Url::parse(trimmed).map_err(|_| {
        ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "Base URL must be a complete http:// or https:// URL.",
        )
    })?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "Base URL must not contain a username or password.",
        ));
    }
    match (url.scheme(), url.host_str()) {
        ("https", Some(_)) => {}
        ("http", Some(host)) if is_loopback_host(host) => {}
        ("http", Some(_)) => {
            return Err(ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "Use HTTPS for remote providers. HTTP is allowed only for a local provider.",
            ));
        }
        _ => {
            return Err(ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "Base URL must use http:// or https://.",
            ));
        }
    }

    url.set_query(None);
    url.set_fragment(None);

    let clean_path = url.path().trim_end_matches('/');
    let normalized_path = match protocol {
        ProviderProtocol::OpenAiChatCompatible | ProviderProtocol::AnthropicMessages => {
            if clean_path.to_ascii_lowercase().ends_with("/v1") {
                clean_path.to_owned()
            } else {
                let parts: Vec<_> = clean_path.split('/').filter(|p| !p.is_empty()).collect();
                if parts.is_empty() {
                    "/v1".to_owned()
                } else {
                    format!("/{}/v1", parts.join("/"))
                }
            }
        }
        ProviderProtocol::GeminiGenerateContent => {
            if clean_path.is_empty() {
                "/v1beta".to_owned()
            } else {
                clean_path.to_owned()
            }
        }
    };
    url.set_path(&normalized_path);

    let mut endpoint = url.clone();
    endpoint
        .path_segments_mut()
        .map_err(|_| {
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "Base URL cannot be used as an endpoint.",
            )
        })?
        .push("models");

    Ok((url, endpoint))
}

fn discovery_headers(request: &DiscoveryRequest) -> Result<HeaderMap, ProviderError> {
    let (mut headers, default_auth) = match request.protocol {
        ProviderProtocol::OpenAiChatCompatible => (
            open_ai_chat_headers(request.user_agent.as_deref())?,
            AuthMethod::Bearer,
        ),
        ProviderProtocol::AnthropicMessages => (
            anthropic_messages_headers(request.user_agent.as_deref())?,
            AuthMethod::XApiKey,
        ),
        ProviderProtocol::GeminiGenerateContent => (
            gemini_generate_content_headers(request.user_agent.as_deref())?,
            AuthMethod::XGoogApiKey,
        ),
    };

    match request.auth_method.unwrap_or(default_auth) {
        AuthMethod::Bearer => {
            insert_sensitive(
                &mut headers,
                "authorization",
                &format!("Bearer {}", request.api_key),
            )?;
        }
        AuthMethod::XApiKey => {
            insert_sensitive(&mut headers, "x-api-key", &request.api_key)?;
        }
        AuthMethod::XGoogApiKey => {
            insert_sensitive(&mut headers, "x-goog-api-key", &request.api_key)?;
        }
    }
    Ok(headers)
}

fn parse_discovered_models(
    protocol: ProviderProtocol,
    document: &Value,
    api_key: &str,
) -> Vec<DiscoveredModel> {
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();

    match protocol {
        ProviderProtocol::OpenAiChatCompatible | ProviderProtocol::AnthropicMessages => {
            let entries = document
                .get("data")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            for entry in entries {
                let Some(id) = entry
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                else {
                    continue;
                };
                if leaks_key(id, api_key) || !seen.insert(id.to_owned()) {
                    continue;
                }
                let display_name = entry
                    .get("display_name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned);
                let mut capabilities = BTreeMap::new();
                capabilities.insert("streaming".into(), true);
                capabilities.insert("tools".into(), true);
                models.push(DiscoveredModel {
                    id: id.to_owned(),
                    display_name,
                    capabilities,
                });
            }
        }
        ProviderProtocol::GeminiGenerateContent => {
            let entries = document
                .get("models")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            for entry in entries {
                if let Some(methods) = entry
                    .get("supportedGenerationMethods")
                    .and_then(Value::as_array)
                    && !methods
                        .iter()
                        .any(|method| method.as_str() == Some("generateContent"))
                {
                    continue;
                }
                let Some(raw_name) = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                else {
                    continue;
                };
                let id = raw_name.strip_prefix("models/").unwrap_or(raw_name);
                if id.is_empty() || leaks_key(id, api_key) || !seen.insert(id.to_owned()) {
                    continue;
                }
                let display_name = entry
                    .get("displayName")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned);
                let mut capabilities = BTreeMap::new();
                if let Some(methods) = entry
                    .get("supportedGenerationMethods")
                    .and_then(Value::as_array)
                {
                    capabilities.insert(
                        "streaming".into(),
                        methods
                            .iter()
                            .any(|method| method.as_str() == Some("streamGenerateContent")),
                    );
                } else {
                    capabilities.insert("streaming".into(), true);
                }
                capabilities.insert("tools".into(), true);
                if entry.get("thinking").and_then(Value::as_bool) == Some(true) {
                    capabilities.insert("reasoningTier".into(), true);
                    capabilities.insert("reasoningContent".into(), true);
                }
                models.push(DiscoveredModel {
                    id: id.to_owned(),
                    display_name,
                    capabilities,
                });
            }
        }
    }

    models
}

fn leaks_key(candidate: &str, api_key: &str) -> bool {
    candidate == api_key || (api_key.len() >= 8 && candidate.contains(api_key))
}

fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_matches(|ch| ch == '[' || ch == ']');
    bare.eq_ignore_ascii_case("localhost") || bare == "127.0.0.1" || bare == "::1"
}
