use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;
use vesicle_config::{
    ConfigError, ConfigView, Dotenv, McpRegistry as ConfigMcpRegistry,
    McpServer as ConfigMcpServer, add_mcp, remove_mcp,
};

use crate::types::{
    McpConfig, McpError, McpFailureKind, McpNegotiationMode, McpServerConfig, McpTransport,
};

#[derive(Clone, Debug, PartialEq)]
pub enum McpConfigLoadResult {
    Configured {
        config: McpConfig,
        env_path: String,
        has_env_file: bool,
    },
    Unconfigured {
        path: String,
        env_path: String,
        has_env_file: bool,
    },
}

/// Sanitized server summary safe for CLI listing and diagnostics (headers show
/// only header names with `<redacted>` placeholders, never expanded secrets).
#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RedactedMcpServerSummary {
    pub id: String,
    pub enabled: bool,
    pub transport: McpTransport,
    pub url: String,
    pub negotiation: McpNegotiationMode,
    pub protocol_version: String,
    pub supported_protocol_versions: Vec<String>,
    pub timeout_seconds: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_prefix: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub include_tools: Vec<String>,
    pub exclude_tools: Vec<String>,
    pub enabled_engines: Vec<String>,
}

impl From<&McpServerConfig> for RedactedMcpServerSummary {
    fn from(server: &McpServerConfig) -> Self {
        Self {
            id: server.id.clone(),
            enabled: server.enabled,
            transport: server.transport,
            url: redact_server_url(&server.url),
            negotiation: server.negotiation,
            protocol_version: server.protocol_version.clone(),
            supported_protocol_versions: server.supported_protocol_versions.clone(),
            timeout_seconds: server.timeout_seconds,
            tool_prefix: server.tool_prefix.clone(),
            headers: redact_headers(&server.headers),
            include_tools: server.include_tools.clone(),
            exclude_tools: server.exclude_tools.clone(),
            enabled_engines: server.enabled_engines.clone(),
        }
    }
}

/// Strip userinfo, query parameters, and fragments from a configured MCP URL so
/// `.env`-expanded query secrets never leak in list/status views.
pub fn redact_server_url(raw_url: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(raw_url) else {
        return "<invalid-url>".to_owned();
    };
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host().is_none() {
        return "<invalid-url>".to_owned();
    }
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_query(None);
    parsed.set_fragment(None);
    parsed.into()
}

pub fn redact_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .keys()
        .map(|name| (name.clone(), "<redacted>".to_owned()))
        .collect()
}

pub fn load_mcp_config() -> Result<McpConfigLoadResult, McpError> {
    let path = ConfigView::Mcp.path().map_err(from_config_error)?;
    let env_path = ConfigView::Env.path().map_err(from_config_error)?;
    let env_source = ConfigView::Env.read().map_err(from_config_error)?;
    let has_env_file = env_source.is_some();
    let dotenv =
        Dotenv::parse(env_source.as_deref().unwrap_or_default()).map_err(from_config_error)?;
    let Some(source) = ConfigView::Mcp.read().map_err(from_config_error)? else {
        return Ok(McpConfigLoadResult::Unconfigured {
            path,
            env_path,
            has_env_file,
        });
    };
    if source.is_empty() {
        return Ok(McpConfigLoadResult::Unconfigured {
            path,
            env_path,
            has_env_file,
        });
    }
    let config = parse_mcp_config(&source, &path, &dotenv)?;
    Ok(McpConfigLoadResult::Configured {
        config,
        env_path,
        has_env_file,
    })
}

pub fn parse_mcp_config(source: &str, path: &str, env: &Dotenv) -> Result<McpConfig, McpError> {
    let parsed = ConfigMcpRegistry::parse(source, env).map_err(from_config_error)?;
    from_config_registry(&parsed, path.to_owned())
}

pub fn from_config_registry(
    registry: &ConfigMcpRegistry,
    path: String,
) -> Result<McpConfig, McpError> {
    let servers = registry
        .servers
        .iter()
        .map(from_config_server)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(McpConfig {
        enabled: registry.enabled,
        path,
        servers,
    })
}

pub fn from_config_server(server: &ConfigMcpServer) -> Result<McpServerConfig, McpError> {
    let negotiation = McpNegotiationMode::parse(&server.negotiation).ok_or_else(|| {
        McpError::classified(
            McpFailureKind::Config,
            format!(
                "MCP server \"{}\" has invalid negotiation mode \"{}\".",
                server.id, server.negotiation
            ),
        )
    })?;
    Ok(McpServerConfig {
        id: server.id.clone(),
        enabled: server.enabled,
        transport: McpTransport::StreamableHttp,
        url: server.url.clone(),
        headers: server.headers.clone(),
        timeout_seconds: server.timeout_seconds,
        protocol_version: server.protocol_version.clone(),
        negotiation,
        supported_protocol_versions: server.supported_protocol_versions.clone(),
        tool_prefix: server.tool_prefix.clone(),
        include_tools: server.include_tools.clone(),
        exclude_tools: server.exclude_tools.clone(),
        enabled_engines: server.enabled_engines.clone(),
    })
}

/// Atomically add an MCP server entry to `mcp.yaml` (and create empty `.env`
/// slots when auth/headers reference missing env keys) via `vesicle-config`.
pub fn add_mcp_server(json_entry: &str) -> Result<Value, McpError> {
    add_mcp(json_entry).map_err(from_config_error)
}

/// Atomically remove an MCP server block from `mcp.yaml` while preserving
/// comments, ordering, and `.env` slots via `vesicle-config`.
pub fn remove_mcp_server(server_id: &str) -> Result<Value, McpError> {
    remove_mcp(server_id).map_err(from_config_error)
}

pub(crate) fn from_config_error(error: ConfigError) -> McpError {
    let message = match error.line {
        Some(line) => format!("{} on line {line}", error.code),
        None => error.code.to_owned(),
    };
    McpError::classified(McpFailureKind::Config, message)
}
