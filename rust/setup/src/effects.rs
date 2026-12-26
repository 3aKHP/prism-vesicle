use std::{
    collections::{BTreeMap, HashMap},
    fs,
    future::Future,
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use vesicle_config::Dotenv;
use vesicle_mcp::{
    DEFAULT_LEGACY_PROTOCOL_VERSION, McpConnection, McpNegotiationMode, McpProtocolEra,
    McpServerConfig, McpTransport, SUPPORTED_MODERN_PROTOCOL_VERSIONS,
};
use vesicle_providers::{
    DiscoveryRequest, PROVIDER_PROXY_ENV_KEY, ProviderError, ProviderProtocol, ProviderProxyPolicy,
    discover_models, load_provider_proxy_policy, redact_secrets,
};

use crate::{
    config_writer::{resolve_setup_config_paths, write_setup_configuration},
    state::{
        McpTestOutput, ModelDiscoveryOutput, SetupEffect, SetupEffectResult, SetupMcpAuth,
        SetupMcpServer,
    },
};

const DEFAULT_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(12);
const DEFAULT_DISCOVERY_MAX_BYTES: usize = 1_000_000;
const DEFAULT_MCP_TEST_TIMEOUT_SECONDS: f64 = 12.0;

pub type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub fn process_env_lookup() -> EnvLookup {
    Arc::new(|key| std::env::var(key).ok())
}

pub trait SetupEffectExecutor: Send + Sync {
    fn execute(
        &self,
        effect: SetupEffect,
    ) -> Pin<Box<dyn Future<Output = SetupEffectResult> + Send + '_>>;
}

pub struct LiveSetupEffectExecutor {
    env: EnvLookup,
    discovery_timeout: Duration,
    discovery_max_bytes: usize,
    mcp_timeout_seconds: f64,
}

impl Default for LiveSetupEffectExecutor {
    fn default() -> Self {
        Self::new(process_env_lookup())
    }
}

impl LiveSetupEffectExecutor {
    pub fn new(env: EnvLookup) -> Self {
        Self {
            env,
            discovery_timeout: DEFAULT_DISCOVERY_TIMEOUT,
            discovery_max_bytes: DEFAULT_DISCOVERY_MAX_BYTES,
            mcp_timeout_seconds: DEFAULT_MCP_TEST_TIMEOUT_SECONDS,
        }
    }

    pub fn with_discovery_limits(mut self, timeout: Duration, max_bytes: usize) -> Self {
        self.discovery_timeout = timeout;
        self.discovery_max_bytes = max_bytes;
        self
    }

    pub fn with_mcp_timeout_seconds(mut self, seconds: f64) -> Self {
        self.mcp_timeout_seconds = seconds;
        self
    }

    fn resolve_proxy_policy(&self) -> Result<ProviderProxyPolicy, ProviderError> {
        let mut user_file_env = HashMap::new();
        if let Ok(paths) = resolve_setup_config_paths(&*self.env)
            && let Ok(source) = fs::read_to_string(&paths.env_path)
            && let Ok(dotenv) = Dotenv::parse(&source)
            && let Some(proxy) = dotenv.file_value(PROVIDER_PROXY_ENV_KEY)
        {
            user_file_env.insert(PROVIDER_PROXY_ENV_KEY.to_owned(), proxy.to_owned());
        }
        let mut process_env = HashMap::new();
        for key in [
            PROVIDER_PROXY_ENV_KEY,
            "https_proxy",
            "HTTPS_PROXY",
            "http_proxy",
            "HTTP_PROXY",
            "NO_PROXY",
            "no_proxy",
        ] {
            if let Some(value) = (self.env)(key) {
                process_env.insert(key.to_owned(), value);
            }
        }
        load_provider_proxy_policy(&user_file_env, &process_env)
    }
}

impl SetupEffectExecutor for LiveSetupEffectExecutor {
    fn execute(
        &self,
        effect: SetupEffect,
    ) -> Pin<Box<dyn Future<Output = SetupEffectResult> + Send + '_>> {
        Box::pin(async move {
            match effect {
                SetupEffect::DiscoverModels { base_url, api_key } => {
                    let proxy_policy = match self.resolve_proxy_policy() {
                        Ok(policy) => policy,
                        Err(err) => {
                            return SetupEffectResult::DiscoveryFailed(redact_secrets(
                                &err.message,
                                &[api_key.as_str()],
                            ));
                        }
                    };
                    let mut request = DiscoveryRequest::new(
                        ProviderProtocol::OpenAiChatCompatible,
                        base_url,
                        api_key.clone(),
                    );
                    request.timeout = self.discovery_timeout;
                    request.max_bytes = self.discovery_max_bytes;
                    request.proxy_policy = Some(proxy_policy);
                    match discover_models(&request).await {
                        Ok(result) => SetupEffectResult::DiscoverySucceeded(ModelDiscoveryOutput {
                            base_url: result.base_url,
                            endpoint: result.endpoint,
                            models: result.models,
                        }),
                        Err(err) => SetupEffectResult::DiscoveryFailed(redact_secrets(
                            &err.message,
                            &[api_key.as_str()],
                        )),
                    }
                }
                SetupEffect::TestMcp { server } => {
                    match test_mcp_server(&server, self.mcp_timeout_seconds).await {
                        Ok(output) => SetupEffectResult::McpTestSucceeded(output),
                        Err(error) => SetupEffectResult::McpTestFailed(error),
                    }
                }
                SetupEffect::SaveConfiguration { configuration } => {
                    let env = Arc::clone(&self.env);
                    let secret_refs: Vec<String> = collect_config_secrets(&configuration);
                    let outcome = tokio::task::spawn_blocking(move || {
                        write_setup_configuration(&configuration, &*env)
                    })
                    .await;
                    match outcome {
                        Ok(Ok(result)) => SetupEffectResult::SaveSucceeded(result),
                        Ok(Err(err)) => {
                            let refs: Vec<&str> = secret_refs.iter().map(String::as_str).collect();
                            SetupEffectResult::SaveFailed(redact_secrets(err.message(), &refs))
                        }
                        Err(join_err) => SetupEffectResult::SaveFailed(format!(
                            "Configuration save task failed: {join_err}"
                        )),
                    }
                }
            }
        })
    }
}

pub async fn test_mcp_server(
    draft: &SetupMcpServer,
    timeout_seconds: f64,
) -> Result<McpTestOutput, String> {
    let config = McpServerConfig {
        id: "setup-test".to_owned(),
        enabled: true,
        transport: McpTransport::StreamableHttp,
        url: draft.url.trim().to_owned(),
        headers: auth_headers(draft),
        timeout_seconds,
        protocol_version: DEFAULT_LEGACY_PROTOCOL_VERSION.to_owned(),
        negotiation: McpNegotiationMode::Auto,
        supported_protocol_versions: SUPPORTED_MODERN_PROTOCOL_VERSIONS
            .iter()
            .map(|v| (*v).to_owned())
            .collect(),
        tool_prefix: None,
        include_tools: Vec::new(),
        exclude_tools: Vec::new(),
        enabled_engines: draft.enabled_engines.clone(),
    };
    let trimmed_secret = draft
        .secret
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let secret_slice: Vec<&str> = trimmed_secret.into_iter().collect();
    let connection = McpConnection::connect(config, None)
        .await
        .map_err(|err| redact_secrets(&err.message, &secret_slice))?;
    let list_result = connection.list_tools(None).await;
    let info = connection.info().await;
    let _ = connection.close().await;

    let tools = list_result.map_err(|err| redact_secrets(&err.message, &secret_slice))?;
    let server_name = info
        .server_info
        .as_ref()
        .and_then(|value| value.get("name"))
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let era = match info.era {
        McpProtocolEra::Legacy => "legacy",
        McpProtocolEra::Modern => "modern",
        McpProtocolEra::Unknown => "unknown",
    };

    Ok(McpTestOutput {
        tool_count: tools.len(),
        server_name,
        era: Some(era.to_owned()),
        protocol_version: Some(info.protocol_version),
    })
}

fn auth_headers(draft: &SetupMcpServer) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    let secret = draft.secret.as_deref().map(str::trim).unwrap_or("");
    match draft.auth {
        SetupMcpAuth::None => {}
        SetupMcpAuth::Bearer => {
            headers.insert("Authorization".to_owned(), format!("Bearer {secret}"));
        }
        SetupMcpAuth::CustomHeader => {
            let name = draft
                .header_name
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("Authorization")
                .to_owned();
            headers.insert(name, secret.to_owned());
        }
    }
    headers
}

fn collect_config_secrets(config: &crate::config_writer::SetupConfiguration) -> Vec<String> {
    let mut secrets = vec![config.api_key.clone()];
    if let Some(ref tavily) = config.tavily_api_key {
        secrets.push(tavily.clone());
    }
    for server in &config.mcp_servers {
        if let Some(ref secret) = server.secret {
            secrets.push(secret.clone());
        }
    }
    secrets
}
