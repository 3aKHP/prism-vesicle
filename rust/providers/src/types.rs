//! Normalized provider configuration, request options, and runtime controls.

use std::{
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use url::Url;
use vesicle_compact::{
    GenerationDefaults, ModelRef, ToolDefinition, VesicleMessage, VesicleRequest,
};
use vesicle_config::ProviderConfig;

use crate::{
    error::{ProviderError, ProviderErrorKind},
    proxy::{
        DirectReason, ProviderProxyPolicy, ProviderProxyRoute, ProxyAuth, ProxySource,
        resolve_proxy_route, validate_proxy_url,
    },
};

pub const PROVIDER_NATIVE_CHECKPOINT_KIND: &str = "provider-native-checkpoint";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ProviderProtocol {
    #[serde(rename = "openai-chat-compatible")]
    OpenAiChatCompatible,
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    #[serde(rename = "anthropic-messages")]
    AnthropicMessages,
    #[serde(rename = "gemini-generate-content")]
    GeminiGenerateContent,
}

impl ProviderProtocol {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChatCompatible => "openai-chat-compatible",
            Self::OpenAiResponses => "openai-responses",
            Self::AnthropicMessages => "anthropic-messages",
            Self::GeminiGenerateContent => "gemini-generate-content",
        }
    }
}

impl fmt::Display for ProviderProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProviderProtocol {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim() {
            "openai-chat-compatible" => Ok(Self::OpenAiChatCompatible),
            "openai-responses" => Ok(Self::OpenAiResponses),
            "anthropic-messages" => Ok(Self::AnthropicMessages),
            "gemini-generate-content" => Ok(Self::GeminiGenerateContent),
            other => Err(format!("Unsupported provider protocol: {other}")),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub enum ResponsesProfile {
    #[serde(rename = "openai-public")]
    OpenAiPublic,
    #[serde(rename = "codex-http-relay")]
    CodexHttpRelay,
    #[serde(rename = "codex-beta-2026-02-06")]
    CodexBeta20260206,
    #[serde(rename = "mimo-subset-2026-07-30")]
    MimoSubset20260730,
    #[serde(rename = "deepseek-subset-2026-07-31")]
    DeepSeekSubset20260731,
    #[serde(rename = "deepseek-subset-2026-08-19")]
    DeepSeekSubset20260819,
}

impl ResponsesProfile {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiPublic => "openai-public",
            Self::CodexHttpRelay => "codex-http-relay",
            Self::CodexBeta20260206 => "codex-beta-2026-02-06",
            Self::MimoSubset20260730 => "mimo-subset-2026-07-30",
            Self::DeepSeekSubset20260731 => "deepseek-subset-2026-07-31",
            Self::DeepSeekSubset20260819 => "deepseek-subset-2026-08-19",
        }
    }

    pub const fn is_deepseek_subset(self) -> bool {
        matches!(
            self,
            Self::DeepSeekSubset20260731 | Self::DeepSeekSubset20260819
        )
    }

    pub const fn is_stateless_http_subset(self) -> bool {
        matches!(self, Self::MimoSubset20260730) || self.is_deepseek_subset()
    }

    pub const fn is_reasoning_text_profile(self) -> bool {
        self.is_stateless_http_subset()
    }

    pub const fn supports_web_search(self) -> bool {
        matches!(self, Self::OpenAiPublic | Self::DeepSeekSubset20260819)
    }

    pub const fn admits_encrypted_reasoning_token(self) -> bool {
        matches!(self, Self::DeepSeekSubset20260819)
    }

    pub const fn supports_websocket(self) -> bool {
        matches!(self, Self::OpenAiPublic | Self::CodexBeta20260206)
    }
}

impl fmt::Display for ResponsesProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ResponsesProfile {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim() {
            "openai-public" => Ok(Self::OpenAiPublic),
            "codex-http-relay" => Ok(Self::CodexHttpRelay),
            "codex-beta-2026-02-06" => Ok(Self::CodexBeta20260206),
            "mimo-subset-2026-07-30" => Ok(Self::MimoSubset20260730),
            "deepseek-subset-2026-07-31" => Ok(Self::DeepSeekSubset20260731),
            "deepseek-subset-2026-08-19" => Ok(Self::DeepSeekSubset20260819),
            other => Err(format!("Unsupported responses profile: {other}")),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ResponsesTransport {
    Http,
    WebSocket,
}

impl ResponsesTransport {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::WebSocket => "websocket",
        }
    }
}

impl fmt::Display for ResponsesTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ResponsesTransport {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim() {
            "http" => Ok(Self::Http),
            "websocket" => Ok(Self::WebSocket),
            other => Err(format!("Unsupported responses transport: {other}")),
        }
    }
}

/// Returns true if the protocol/profile combination admits provider-native built-in web search.
pub const fn protocol_admits_builtin_web_search(
    protocol: ProviderProtocol,
    responses_profile: Option<ResponsesProfile>,
) -> bool {
    match protocol {
        ProviderProtocol::GeminiGenerateContent => true,
        ProviderProtocol::OpenAiResponses => match responses_profile {
            Some(profile) => profile.supports_web_search(),
            None => false,
        },
        ProviderProtocol::OpenAiChatCompatible | ProviderProtocol::AnthropicMessages => false,
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum AuthMethod {
    #[serde(rename = "bearer")]
    Bearer,
    #[serde(rename = "x-api-key")]
    XApiKey,
    #[serde(rename = "x-goog-api-key")]
    XGoogApiKey,
}

impl FromStr for AuthMethod {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim() {
            "bearer" => Ok(Self::Bearer),
            "x-api-key" => Ok(Self::XApiKey),
            "x-goog-api-key" => Ok(Self::XGoogApiKey),
            other => Err(format!("Unsupported auth method: {other}")),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningTier {
    Off,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl FromStr for ReasoningTier {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::Xhigh),
            "max" => Ok(Self::Max),
            other => Err(format!("Unsupported reasoning tier: {other}")),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 2,
            base_delay_ms: 500,
            max_delay_ms: 8_000,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRetryInfo {
    pub attempt: u32,
    pub max_retries: u32,
    pub delay_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
}

pub type RetryObserver = Arc<dyn Fn(ProviderRetryInfo) + Send + Sync>;

/// Cooperative host cancellation token shared across transport retries and SSE streams.
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        if !self.cancelled.swap(true, Ordering::SeqCst) {
            self.notify.notify_waiters();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSearchCitation {
    pub url: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_index: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_index: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSearchCallRecord {
    pub id: String,
    pub status: String,
    pub action: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSearchReport {
    pub provider: String,
    pub queries: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<WebSearchCitation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calls: Vec<WebSearchCallRecord>,
}

/// Runtime-only configuration for one core provider adapter instance.
/// Credentials and proxy URLs are never rendered in `Debug` output.
#[derive(Clone)]
pub struct ProviderAdapterConfig {
    pub provider_id: String,
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub api_key: String,
    pub api_key_label: Option<String>,
    pub auth_method: Option<AuthMethod>,
    pub user_agent: Option<String>,
    pub responses_profile: Option<ResponsesProfile>,
    pub responses_transport: Option<ResponsesTransport>,
    pub model: String,
    pub vision_enabled: bool,
    pub builtin_web_search_capable: bool,
    pub remote_compact_capable: bool,
    pub default_generation: Option<GenerationDefaults>,
    pub default_reasoning_tier: Option<ReasoningTier>,
    pub default_web_search: bool,
    pub project_root: Option<PathBuf>,
    pub session_id: Option<String>,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub websocket_request_timeout: Duration,
    pub retry_policy: RetryPolicy,
    pub streaming: bool,
    pub cancel: CancelToken,
    pub on_retry: Option<RetryObserver>,
    /// Optional explicit proxy URL override (prefer `proxy_policy` for full env/NO_PROXY support).
    pub proxy_url: Option<String>,
    /// Runtime-only resolved proxy policy; never serialized.
    pub proxy_policy: Option<ProviderProxyPolicy>,
    /// Test-only PEM root certificates for loopback TLS/proxy fixtures; empty in production.
    pub tls_ca_pems: Vec<String>,
}

impl fmt::Debug for ProviderAdapterConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderAdapterConfig")
            .field("provider_id", &self.provider_id)
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("api_key_label", &self.api_key_label)
            .field("auth_method", &self.auth_method)
            .field("user_agent", &self.user_agent)
            .field("responses_profile", &self.responses_profile)
            .field("responses_transport", &self.responses_transport)
            .field("model", &self.model)
            .field("vision_enabled", &self.vision_enabled)
            .field(
                "builtin_web_search_capable",
                &self.builtin_web_search_capable,
            )
            .field("remote_compact_capable", &self.remote_compact_capable)
            .field("default_generation", &self.default_generation)
            .field("default_reasoning_tier", &self.default_reasoning_tier)
            .field("default_web_search", &self.default_web_search)
            .field("project_root", &self.project_root)
            .field("session_id", &self.session_id)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("websocket_request_timeout", &self.websocket_request_timeout)
            .field("retry_policy", &self.retry_policy)
            .field("streaming", &self.streaming)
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
            .field("tls_ca_count", &self.tls_ca_pems.len())
            .finish()
    }
}

impl ProviderAdapterConfig {
    pub fn new(
        provider_id: impl Into<String>,
        protocol: ProviderProtocol,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            protocol,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            api_key: api_key.into(),
            api_key_label: None,
            auth_method: None,
            user_agent: None,
            responses_profile: None,
            responses_transport: None,
            model: model.into(),
            vision_enabled: false,
            builtin_web_search_capable: false,
            remote_compact_capable: false,
            default_generation: None,
            default_reasoning_tier: None,
            default_web_search: false,
            project_root: None,
            session_id: None,
            connect_timeout: Duration::from_secs(30),
            request_timeout: Duration::from_secs(300),
            websocket_request_timeout: Duration::from_secs(120),
            retry_policy: RetryPolicy::default(),
            streaming: true,
            cancel: CancelToken::new(),
            on_retry: None,
            proxy_url: None,
            proxy_policy: None,
            tls_ca_pems: Vec::new(),
        }
    }

    /// Resolve the effective proxy route for a destination URL (`http:`, `https:`, `ws:`, or `wss:`).
    pub fn effective_proxy_route(
        &self,
        destination: &str,
    ) -> Result<ProviderProxyRoute, ProviderError> {
        if let Some(policy) = self.proxy_policy.as_ref() {
            let parsed = Url::parse(destination).map_err(|_| {
                ProviderError::new(
                    ProviderErrorKind::InvalidRequest,
                    "Provider base URL must be a valid URL.",
                )
                .with_provider(&self.provider_id)
            })?;
            return Ok(resolve_proxy_route(&parsed, policy));
        }
        if let Some(raw) = self.proxy_url.as_deref() {
            let secret_url = validate_proxy_url(raw)?;
            let auth = if secret_url.auth_configured() {
                ProxyAuth::Basic
            } else {
                ProxyAuth::None
            };
            return Ok(ProviderProxyRoute::Proxy {
                secret_url,
                source: ProxySource::ProcessVesicle,
                auth,
            });
        }
        Ok(ProviderProxyRoute::Direct {
            reason: DirectReason::None,
        })
    }

    pub fn from_registry(
        selected: &ProviderConfig<'_>,
        api_key: impl Into<String>,
    ) -> Result<Self, String> {
        let protocol = ProviderProtocol::from_str(&selected.profile.protocol)?;
        let auth_method = selected
            .profile
            .auth_method
            .as_deref()
            .map(AuthMethod::from_str)
            .transpose()?;
        let responses_profile = selected
            .profile
            .responses_profile
            .as_deref()
            .map(ResponsesProfile::from_str)
            .transpose()?;
        let responses_transport = selected
            .profile
            .responses_transport
            .as_deref()
            .map(ResponsesTransport::from_str)
            .transpose()?;
        let default_generation =
            selected
                .model
                .generation
                .as_ref()
                .map(|gen_cfg| GenerationDefaults {
                    max_tokens: gen_cfg.max_tokens,
                    temperature: gen_cfg.temperature,
                });
        let vision_enabled = selected.model.capabilities.get("vision") == Some(&true);
        let builtin_web_search_capable =
            selected.model.capabilities.get("builtinWebSearch") == Some(&true);
        let remote_compact_capable =
            selected.model.capabilities.get("remoteCompact") == Some(&true);
        let streaming = selected.model.capabilities.get("streaming") != Some(&false);
        let default_web_search = selected.model.web_search_default == Some(true)
            && builtin_web_search_capable
            && protocol_admits_builtin_web_search(protocol, responses_profile);

        let mut config = Self::new(
            selected.profile.id.clone(),
            protocol,
            selected.base_url,
            api_key,
            selected.model.id.clone(),
        );
        config.api_key_label = Some(selected.profile.api_key_env.clone());
        config.auth_method = auth_method;
        config.user_agent = selected.profile.user_agent.clone();
        config.responses_profile = responses_profile;
        config.responses_transport = responses_transport;
        config.vision_enabled = vision_enabled;
        config.builtin_web_search_capable = builtin_web_search_capable;
        config.remote_compact_capable = remote_compact_capable;
        config.default_generation = default_generation;
        config.default_web_search = default_web_search;
        config.streaming = streaming;
        Ok(config)
    }
}

/// Normalized request passed to async adapter methods.
#[derive(Clone)]
pub struct ProviderRequest<'a> {
    pub id: &'a str,
    pub model: &'a ModelRef,
    pub system: &'a [String],
    pub messages: &'a [VesicleMessage],
    pub tools: &'a [ToolDefinition],
    pub generation: Option<GenerationDefaults>,
    pub reasoning_tier: Option<ReasoningTier>,
    pub web_search: bool,
    pub project_root: Option<&'a Path>,
    pub cancel: Option<&'a CancelToken>,
    pub on_retry: Option<&'a RetryObserver>,
}

impl<'a> ProviderRequest<'a> {
    pub fn from_vesicle(
        request: &'a VesicleRequest<'a>,
        defaults: &'a ProviderAdapterConfig,
    ) -> Self {
        let generation = merge_generation(defaults.default_generation, request.generation);
        Self {
            id: request.id,
            model: request.model,
            system: request.system,
            messages: request.messages,
            tools: request.tools,
            generation,
            reasoning_tier: defaults.default_reasoning_tier,
            web_search: defaults.default_web_search,
            project_root: defaults.project_root.as_deref(),
            cancel: Some(&defaults.cancel),
            on_retry: defaults.on_retry.as_ref(),
        }
    }
}

pub fn merge_generation(
    defaults: Option<GenerationDefaults>,
    override_value: Option<GenerationDefaults>,
) -> Option<GenerationDefaults> {
    match (defaults, override_value) {
        (None, None) => None,
        (Some(base), None) => Some(base),
        (None, Some(over)) => Some(over),
        (Some(base), Some(over)) => Some(GenerationDefaults {
            max_tokens: over.max_tokens.or(base.max_tokens),
            temperature: over.temperature.or(base.temperature),
        }),
    }
}
