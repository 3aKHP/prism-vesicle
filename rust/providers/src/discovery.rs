//! Model discovery across OpenAI-compatible, Anthropic Messages, and Gemini protocols.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    time::{Duration, Instant},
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
    proxy::{
        DirectReason, ProviderProxyPolicy, ProviderProxyRoute, ProxyAuth, ProxySource,
        resolve_proxy_route, validate_proxy_url,
    },
    transport::{
        build_http_client_for_route, is_proxy_auth_required_error, next_chunk_cancellable,
    },
    types::{AuthMethod, CancelToken, ProviderProtocol},
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(12);
const DEFAULT_MAX_BYTES: usize = 1_000_000;
const MAX_DISCOVERY_PAGES: usize = 10;

#[derive(Clone)]
pub struct DiscoveryRequest {
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub api_key: String,
    pub auth_method: Option<AuthMethod>,
    pub user_agent: Option<String>,
    pub proxy_url: Option<String>,
    pub proxy_policy: Option<ProviderProxyPolicy>,
    pub tls_ca_pems: Vec<String>,
    pub timeout: Duration,
    pub max_bytes: usize,
    pub cancel: Option<CancelToken>,
}

impl fmt::Debug for DiscoveryRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscoveryRequest")
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("auth_method", &self.auth_method)
            .field("user_agent", &self.user_agent)
            .field(
                "proxy_configured",
                &(self.proxy_url.is_some()
                    || matches!(
                        self.proxy_policy,
                        Some(
                            ProviderProxyPolicy::Explicit { .. }
                                | ProviderProxyPolicy::Environment { .. }
                        )
                    )),
            )
            .field("timeout", &self.timeout)
            .field("max_bytes", &self.max_bytes)
            .finish()
    }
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
            proxy_policy: None,
            tls_ca_pems: Vec::new(),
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
    let route = if let Some(policy) = request.proxy_policy.as_ref() {
        resolve_proxy_route(&endpoint, policy)
    } else if let Some(raw) = request.proxy_url.as_deref() {
        let secret_url = validate_proxy_url(raw)?;
        let auth = if secret_url.auth_configured() {
            ProxyAuth::Basic
        } else {
            ProxyAuth::None
        };
        ProviderProxyRoute::Proxy {
            secret_url,
            source: ProxySource::ProcessVesicle,
            auth,
        }
    } else {
        ProviderProxyRoute::Direct {
            reason: DirectReason::None,
        }
    };
    let client = build_http_client_for_route(
        request.timeout,
        request.timeout,
        &route,
        &request.tls_ca_pems,
    )?;
    let headers = discovery_headers(request)?;
    let proxy_active = route.is_proxy();
    let secrets = [request.api_key.as_str()];
    let deadline = Instant::now() + request.timeout;

    let mut seen = BTreeSet::new();
    let mut details = Vec::new();
    let mut total_bytes: usize = 0;
    let mut page_token: Option<String> = None;

    for _page in 0..MAX_DISCOVERY_PAGES {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| timeout_error(request.timeout))?;
        if remaining.is_zero() {
            return Err(timeout_error(request.timeout));
        }

        let mut page_url = endpoint.clone();
        if let Some(token) = &page_token {
            match request.protocol {
                ProviderProtocol::AnthropicMessages => {
                    page_url.query_pairs_mut().append_pair("after_id", token);
                }
                ProviderProtocol::GeminiGenerateContent => {
                    page_url.query_pairs_mut().append_pair("pageToken", token);
                }
                ProviderProtocol::OpenAiChatCompatible | ProviderProtocol::OpenAiResponses => {}
            }
        }

        let send_fut = client
            .request(Method::GET, page_url.as_str())
            .headers(headers.clone())
            .timeout(remaining)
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
            if proxy_active && is_proxy_auth_required_error(&err) {
                return ProviderError::new(
                    ProviderErrorKind::HttpError,
                    "Provider proxy authentication failed.",
                )
                .with_status(407)
                .with_code("proxy_authentication_required")
                .with_retryable(false);
            }
            let message = if proxy_active {
                "Could not reach the provider through the configured proxy.".to_owned()
            } else if err.is_timeout() {
                timeout_message(request.timeout)
            } else {
                format!(
                    "Could not reach the provider: {}",
                    redact_secrets(&err.to_string(), &secrets)
                )
            };
            let mut out =
                ProviderError::new(ProviderErrorKind::NetworkError, message).with_retryable(true);
            if proxy_active {
                out = out.with_code("proxy_connect_failed");
            }
            out
        })?;

        let status = response.status();
        if proxy_active && status.as_u16() == 407 {
            return Err(ProviderError::new(
                ProviderErrorKind::HttpError,
                "Provider proxy authentication failed.",
            )
            .with_status(407)
            .with_code("proxy_authentication_required")
            .with_retryable(false));
        }
        if !status.is_success() {
            let code = status.as_u16();
            let message = match code {
                300..=399 => {
                    "The provider attempted to redirect model discovery (refused).".to_owned()
                }
                401 | 403 => format!("The provider rejected the API key (HTTP {code})."),
                407 => "Provider proxy authentication failed.".to_owned(),
                404 => {
                    format!("The provider does not expose /models at this Base URL (HTTP {code}).")
                }
                429 => "The provider rate-limited model discovery (HTTP 429). Try again shortly."
                    .to_owned(),
                _ => format!("The provider model request failed with HTTP {code}."),
            };
            let mut error =
                ProviderError::new(ProviderErrorKind::HttpError, message).with_status(code);
            if code == 407 {
                error = error.with_code("proxy_authentication_required");
            }
            return Err(error);
        }

        let remaining_bytes = request.max_bytes.saturating_sub(total_bytes);
        if response
            .content_length()
            .is_some_and(|length| length > remaining_bytes as u64)
        {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "The provider model list is too large to read safely.",
            ));
        }

        let mut body = Vec::new();
        while let Some(chunk) = next_chunk_cancellable(
            &mut response,
            request.cancel.as_ref(),
            request.protocol.as_str(),
            &secrets,
            proxy_active,
        )
        .await
        .map_err(|err| {
            if err.kind == ProviderErrorKind::Cancelled {
                err
            } else if proxy_active {
                ProviderError::new(
                    ProviderErrorKind::NetworkError,
                    "Could not read the provider model list through the configured proxy.",
                )
                .with_retryable(true)
            } else {
                err
            }
        })? {
            if chunk.len() > request.max_bytes.saturating_sub(total_bytes + body.len()) {
                return Err(ProviderError::new(
                    ProviderErrorKind::MalformedResponse,
                    "The provider model list is too large to read safely.",
                ));
            }
            body.extend_from_slice(&chunk);
        }
        total_bytes += body.len();

        let document: Value = serde_json::from_slice(&body).map_err(|_| {
            ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "The provider returned an invalid JSON model list.",
            )
        })?;

        parse_discovered_models(
            request.protocol,
            &document,
            &request.api_key,
            &mut seen,
            &mut details,
        );

        let next = next_page_token(request.protocol, &document);
        match next {
            Some(token) if page_token.as_deref() != Some(token.as_str()) => {
                page_token = Some(token);
            }
            _ => break,
        }
    }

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

fn next_page_token(protocol: ProviderProtocol, document: &Value) -> Option<String> {
    match protocol {
        ProviderProtocol::AnthropicMessages => {
            if document.get("has_more").and_then(Value::as_bool) != Some(true) {
                return None;
            }
            document
                .get("last_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        }
        ProviderProtocol::GeminiGenerateContent => document
            .get("nextPageToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        ProviderProtocol::OpenAiChatCompatible | ProviderProtocol::OpenAiResponses => None,
    }
}

fn timeout_error(timeout: Duration) -> ProviderError {
    ProviderError::new(ProviderErrorKind::NetworkError, timeout_message(timeout))
        .with_retryable(true)
}

fn timeout_message(timeout: Duration) -> String {
    format!(
        "Model discovery timed out after {} seconds.",
        timeout.as_secs().max(1)
    )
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
        ProviderProtocol::OpenAiChatCompatible
        | ProviderProtocol::OpenAiResponses
        | ProviderProtocol::AnthropicMessages => {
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
        ProviderProtocol::OpenAiChatCompatible | ProviderProtocol::OpenAiResponses => (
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
    seen: &mut BTreeSet<String>,
    models: &mut Vec<DiscoveredModel>,
) {
    match protocol {
        ProviderProtocol::OpenAiChatCompatible
        | ProviderProtocol::OpenAiResponses
        | ProviderProtocol::AnthropicMessages => {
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
                models.push(DiscoveredModel {
                    id: id.to_owned(),
                    display_name,
                    capabilities: BTreeMap::new(),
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
                let methods = entry
                    .get("supportedGenerationMethods")
                    .and_then(Value::as_array);
                if let Some(methods) = methods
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
                if let Some(methods) = methods {
                    capabilities.insert(
                        "streaming".into(),
                        methods
                            .iter()
                            .any(|method| method.as_str() == Some("streamGenerateContent")),
                    );
                }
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
}

fn leaks_key(candidate: &str, api_key: &str) -> bool {
    candidate == api_key || (api_key.len() >= 8 && candidate.contains(api_key))
}

fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_matches(|ch| ch == '[' || ch == ']');
    bare.eq_ignore_ascii_case("localhost") || bare == "127.0.0.1" || bare == "::1"
}
