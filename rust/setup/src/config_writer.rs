use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use url::Url;
use vesicle_config::{
    ConfigError, Dotenv, McpRegistry, ProviderModel, ProviderProfile, ProviderRegistry,
};

use crate::state::{SetupMcpAuth, SetupMcpServer, SetupPermissionChoice, SetupProviderPreset};

const SHELL_INTERPRETERS: [&str; 10] = [
    "auto",
    "posix-sh",
    "bash",
    "zsh",
    "fish",
    "nushell",
    "powershell-7",
    "windows-powershell-5.1",
    "cmd",
    "git-bash",
];

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupConfiguration {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_preset: Option<SetupProviderPreset>,
    pub base_url: String,
    pub api_key: String,
    pub model_ids: Vec<String>,
    pub default_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tavily_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<SetupMcpServer>,
    pub permission_mode: SetupPermissionChoice,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_directory: Option<String>,
}

impl fmt::Debug for SetupConfiguration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetupConfiguration")
            .field("provider_preset", &self.provider_preset)
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("model_ids", &self.model_ids)
            .field("default_model", &self.default_model)
            .field(
                "tavily_api_key",
                &self.tavily_api_key.as_ref().map(|_| "<redacted>"),
            )
            .field("mcp_servers", &self.mcp_servers)
            .field("permission_mode", &self.permission_mode)
            .field("project_directory", &self.project_directory)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupWriteResult {
    pub provider_id: String,
    pub provider_path: PathBuf,
    pub env_path: PathBuf,
    pub permissions_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_directory: Option<PathBuf>,
    pub backups: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupConfigError {
    message: String,
}

impl SetupConfigError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for SetupConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SetupConfigError {}

impl From<ConfigError> for SetupConfigError {
    fn from(error: ConfigError) -> Self {
        match error.line {
            Some(line) => Self::new(format!(
                "Configuration validation failed ({}, line {line}).",
                error.code
            )),
            None => Self::new(format!("Configuration validation failed ({}).", error.code)),
        }
    }
}

pub struct SetupConfigPaths {
    pub config_dir: PathBuf,
    pub provider_path: PathBuf,
    pub env_path: PathBuf,
    pub permissions_path: PathBuf,
    pub mcp_path: PathBuf,
}

const LOCK_FILE_NAME: &str = ".vesicle-config.lock";

fn nonempty_parent(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

pub fn resolve_setup_config_paths(
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<SetupConfigPaths, SetupConfigError> {
    let nonempty = |key: &str| env(key).filter(|v| !v.is_empty());

    let config_dir = if let Some(provider_override) = nonempty("VESICLE_PROVIDERS_FILE") {
        nonempty_parent(Path::new(&provider_override)).to_path_buf()
    } else if let Some(dir) =
        nonempty("VESICLE_CONFIG_DIR").or_else(|| nonempty("VESICLE_HOST_CONFIG_DIR"))
    {
        PathBuf::from(dir)
    } else if let Some(base) = nonempty("APPDATA").or_else(|| nonempty("XDG_CONFIG_HOME")) {
        PathBuf::from(base).join("prism-vesicle")
    } else {
        let home = nonempty("USERPROFILE")
            .or_else(|| nonempty("HOME"))
            .map(PathBuf::from)
            .or_else(std::env::home_dir)
            .ok_or_else(|| SetupConfigError::new("Could not determine user config directory."))?;
        home.join(".config").join("prism-vesicle")
    };

    let provider_path = nonempty("VESICLE_PROVIDERS_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| config_dir.join("providers.yaml"));
    let provider_dir = nonempty_parent(&provider_path).to_path_buf();
    let env_path = provider_dir.join(".env");
    let permissions_path = nonempty("VESICLE_PERMISSIONS_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| config_dir.join("permissions.yaml"));
    let mcp_path = nonempty("VESICLE_MCP_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| provider_dir.join("mcp.yaml"));

    Ok(SetupConfigPaths {
        config_dir,
        provider_path,
        env_path,
        permissions_path,
        mcp_path,
    })
}

pub fn write_setup_configuration(
    input: &SetupConfiguration,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<SetupWriteResult, SetupConfigError> {
    validate_setup_input(input)?;
    let paths = resolve_setup_config_paths(env)?;
    fs::create_dir_all(&paths.config_dir).map_err(|err| {
        SetupConfigError::new(format!("Could not create config directory: {err}"))
    })?;
    let _lock = lock_config_directory(&paths.config_dir)?;

    let existing_registry = load_existing_registry(&paths.provider_path)?;
    let merged = merge_provider(existing_registry, input)?;
    let existing_env = read_optional_text(&paths.env_path)?;
    let existing_permissions = load_existing_permissions(&paths.permissions_path)?;

    let mut env_updates: Vec<(String, String)> =
        vec![(merged.api_key_env.clone(), input.api_key.clone())];
    if let Some(tavily) = input
        .tavily_api_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        env_updates.push(("TAVILY_API_KEY".into(), tavily.to_owned()));
    }

    let should_write_mcp = !input.mcp_servers.is_empty();
    let mut mcp_source = if should_write_mcp {
        read_optional_text(&paths.mcp_path)?
    } else {
        None
    };

    for server in &input.mcp_servers {
        let base_env = existing_env.as_deref().unwrap_or("");
        let (next_source, server_env_updates) =
            mcp_addition(server, mcp_source.as_deref(), base_env, &env_updates)?;
        mcp_source = Some(next_source);
        env_updates.extend(server_env_updates);
    }

    let provider_source = serialize_provider_registry(&merged.registry);
    let env_source = set_env_values(existing_env.as_deref().unwrap_or(""), &env_updates);
    let permissions_source = format!(
        "version: 1\ndefaultMode: {}\nshellExec: {}\nshellInterpreter: {}\n",
        input.permission_mode.as_str(),
        if existing_permissions.exists {
            existing_permissions.shell_exec
        } else {
            false
        },
        if existing_permissions.exists {
            existing_permissions.shell_interpreter.as_str()
        } else {
            "auto"
        }
    );

    // Validate every staged file before writing any target.
    let staged_dotenv = Dotenv::parse(&env_source)?;
    ProviderRegistry::parse(&provider_source)?;
    parse_permissions_yaml(&permissions_source)?;
    if let Some(ref mcp) = mcp_source {
        McpRegistry::parse(mcp, &staged_dotenv)?;
    }

    let mut writes = vec![
        StagedWrite {
            path: paths.provider_path.clone(),
            source: provider_source,
            secret: false,
        },
        StagedWrite {
            path: paths.env_path.clone(),
            source: env_source,
            secret: true,
        },
        StagedWrite {
            path: paths.permissions_path.clone(),
            source: permissions_source,
            secret: false,
        },
    ];
    if should_write_mcp && let Some(source) = mcp_source {
        writes.push(StagedWrite {
            path: paths.mcp_path.clone(),
            source,
            secret: false,
        });
    }

    let project_directory = if let Some(ref dir) = input.project_directory {
        let path = PathBuf::from(dir);
        fs::create_dir_all(&path).map_err(|err| {
            SetupConfigError::new(format!("Could not create project directory: {err}"))
        })?;
        Some(path)
    } else {
        None
    };

    let backups = replace_files_transaction(&writes)?;

    Ok(SetupWriteResult {
        provider_id: merged.provider_id,
        provider_path: paths.provider_path,
        env_path: paths.env_path,
        permissions_path: paths.permissions_path,
        mcp_path: should_write_mcp.then_some(paths.mcp_path),
        project_directory,
        backups,
    })
}

pub fn provider_id_from_base_url(base_url: &str) -> Result<String, SetupConfigError> {
    let url =
        Url::parse(base_url).map_err(|_| SetupConfigError::new("Base URL must be a valid URL."))?;
    let host = url
        .host_str()
        .ok_or_else(|| SetupConfigError::new("Base URL must include a hostname."))?
        .to_ascii_lowercase();
    let labels: Vec<&str> = host.split('.').filter(|part| !part.is_empty()).collect();
    let without_common: Vec<&str> = labels
        .into_iter()
        .enumerate()
        .filter(|&(index, part)| !(index == 0 && (part == "api" || part == "www")))
        .map(|(_, part)| part)
        .collect();
    let meaningful = if without_common.len() > 1 {
        &without_common[..without_common.len() - 1]
    } else {
        &without_common[..]
    };
    let joined = meaningful.join("-");
    Ok(sanitize_id(if joined.is_empty() {
        "provider"
    } else {
        &joined
    }))
}

pub fn set_env_values(source: &str, updates: &[(String, String)]) -> String {
    let mut remaining: Vec<(String, String)> = Vec::new();
    for (key, value) in updates {
        if let Some(existing) = remaining.iter_mut().find(|(k, _)| k == key) {
            existing.1 = value.clone();
        } else {
            remaining.push((key.clone(), value.clone()));
        }
    }

    let normalized = source.replace("\r\n", "\n");
    let mut output: Vec<String> = if normalized.is_empty() {
        Vec::new()
    } else {
        normalized
            .split('\n')
            .map(|line| {
                if let Some(key) = env_assignment_key(line)
                    && let Some(pos) = remaining.iter().position(|(k, _)| k == key)
                {
                    let (k, val) = remaining.remove(pos);
                    return format!("{k}={}", dotenv_scalar(&val));
                }
                line.to_owned()
            })
            .collect()
    };

    while output.last().is_some_and(String::is_empty) {
        output.pop();
    }
    for (key, value) in remaining {
        output.push(format!("{key}={}", dotenv_scalar(&value)));
    }
    format!("{}\n", output.join("\n"))
}

pub fn serialize_provider_registry(registry: &ProviderRegistry) -> String {
    let mut lines = vec![
        "default:".to_owned(),
        format!("  provider: {}", yaml_scalar(&registry.default_provider)),
        format!("  model: {}", yaml_scalar(&registry.default_model)),
        String::new(),
        "providers:".to_owned(),
    ];
    for provider in &registry.providers {
        lines.extend(serialize_provider_lines(provider));
    }
    format!("{}\n", lines.join("\n"))
}

struct MergedProvider {
    registry: ProviderRegistry,
    provider_id: String,
    api_key_env: String,
}

fn merge_provider(
    existing: Option<ProviderRegistry>,
    input: &SetupConfiguration,
) -> Result<MergedProvider, SetupConfigError> {
    let base_url = input.base_url.trim().trim_end_matches('/').to_owned();
    let mut existing_providers = existing.map(|reg| reg.providers).unwrap_or_default();

    let current_index = existing_providers
        .iter()
        .position(|provider| provider.base_url.trim_end_matches('/') == base_url);

    let used_ids: BTreeSet<String> = existing_providers.iter().map(|p| p.id.clone()).collect();
    let provider_id = match current_index {
        Some(idx) => existing_providers[idx].id.clone(),
        None => unique_id(&provider_id_from_base_url(&base_url)?, &used_ids),
    };
    let api_key_env = match current_index {
        Some(idx) => existing_providers[idx].api_key_env.clone(),
        None => format!("{}_API_KEY", env_key_segment(&provider_id)),
    };

    let current = current_index.map(|idx| &existing_providers[idx]);
    if let Some(curr) = current
        && curr.protocol == "openai-responses"
        && input.provider_preset == Some(SetupProviderPreset::ChatCompatible)
    {
        return Err(SetupConfigError::new(format!(
            "Setup will not replace existing Responses provider \"{}\" with Chat Completions. Select its Responses protocol or use a different endpoint.",
            curr.id
        )));
    }

    let existing_preset = current.and_then(preset_from_provider);
    let preset = input
        .provider_preset
        .or(existing_preset)
        .unwrap_or(SetupProviderPreset::ChatCompatible);

    let preserve_existing_responses = current
        .is_some_and(|curr| curr.protocol == "openai-responses")
        && (input.provider_preset.is_none() || input.provider_preset == existing_preset);

    let mut seen_models = BTreeSet::new();
    let mut unique_model_ids = Vec::new();
    for raw in &input.model_ids {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen_models.insert(trimmed.to_owned()) {
            unique_model_ids.push(trimmed.to_owned());
        }
    }
    if preset == SetupProviderPreset::DeepSeekResponses
        && unique_model_ids
            .iter()
            .any(|id| id != "deepseek-v4-flash" && id != "deepseek-v4-pro")
    {
        return Err(SetupConfigError::new(
            "DeepSeek Responses currently supports only deepseek-v4-flash and deepseek-v4-pro; deselect other models before saving.",
        ));
    }

    let mut existing_models: BTreeMap<String, ProviderModel> = current_index
        .map(|idx| {
            std::mem::take(&mut existing_providers[idx].models)
                .into_iter()
                .map(|m| (m.id.clone(), m))
                .collect()
        })
        .unwrap_or_default();

    let models: Vec<ProviderModel> = unique_model_ids
        .into_iter()
        .map(|id| {
            existing_models
                .remove(&id)
                .unwrap_or_else(|| ProviderModel {
                    id,
                    ..Default::default()
                })
        })
        .collect();

    let (auth_method, user_agent, responses_profile, responses_transport) =
        if preserve_existing_responses {
            let curr = &existing_providers[current_index.expect("current exists")];
            (
                curr.auth_method.clone(),
                curr.user_agent.clone(),
                curr.responses_profile.clone(),
                curr.responses_transport.clone(),
            )
        } else {
            match preset {
                SetupProviderPreset::ChatCompatible => (None, None, None, None),
                SetupProviderPreset::OpenAiResponses => (
                    None,
                    None,
                    Some("openai-public".into()),
                    Some("http".into()),
                ),
                SetupProviderPreset::MimoResponses => (
                    Some("x-api-key".into()),
                    None,
                    Some("mimo-subset-2026-07-30".into()),
                    Some("http".into()),
                ),
                SetupProviderPreset::DeepSeekResponses => (
                    None,
                    None,
                    Some("deepseek-subset-2026-08-19".into()),
                    Some("http".into()),
                ),
            }
        };

    let protocol = match preset {
        SetupProviderPreset::ChatCompatible => "openai-chat-compatible".to_owned(),
        SetupProviderPreset::OpenAiResponses
        | SetupProviderPreset::MimoResponses
        | SetupProviderPreset::DeepSeekResponses => "openai-responses".to_owned(),
    };

    let profile = ProviderProfile {
        id: provider_id.clone(),
        protocol,
        base_url,
        api_key_env: api_key_env.clone(),
        auth_method,
        user_agent,
        responses_profile,
        responses_transport,
        default_model: Some(input.default_model.clone()),
        models,
    };

    if let Some(idx) = current_index {
        existing_providers[idx] = profile;
    } else {
        existing_providers.push(profile);
    }

    Ok(MergedProvider {
        registry: ProviderRegistry {
            default_provider: provider_id.clone(),
            default_model: input.default_model.clone(),
            providers: existing_providers,
        },
        provider_id,
        api_key_env,
    })
}

fn preset_from_provider(provider: &ProviderProfile) -> Option<SetupProviderPreset> {
    if provider.protocol == "openai-chat-compatible" {
        return Some(SetupProviderPreset::ChatCompatible);
    }
    if provider.protocol != "openai-responses" {
        return None;
    }
    match provider.responses_profile.as_deref() {
        Some("openai-public" | "codex-http-relay" | "codex-beta-2026-02-06") => {
            Some(SetupProviderPreset::OpenAiResponses)
        }
        Some("mimo-subset-2026-07-30") => Some(SetupProviderPreset::MimoResponses),
        Some("deepseek-subset-2026-07-31" | "deepseek-subset-2026-08-19") => {
            Some(SetupProviderPreset::DeepSeekResponses)
        }
        _ => None,
    }
}

fn mcp_addition(
    server: &SetupMcpServer,
    existing_source: Option<&str>,
    existing_env: &str,
    prior_env_updates: &[(String, String)],
) -> Result<(String, Vec<(String, String)>), SetupConfigError> {
    validate_mcp_server(server)?;
    let prior_dotenv = Dotenv::parse(&set_env_values(existing_env, prior_env_updates))?;
    let parsed = match existing_source {
        Some(source) => Some(McpRegistry::parse(source, &prior_dotenv)?),
        None => None,
    };
    let used_ids: BTreeSet<String> = parsed
        .as_ref()
        .map(|reg| reg.servers.iter().map(|entry| entry.id.clone()).collect())
        .unwrap_or_default();
    let id = unique_id(&sanitize_id(&server.name), &used_ids);

    let mut env_updates = Vec::new();
    let mut block_lines = vec![
        format!("  {}:", yaml_key(&id)),
        "    enabled: true".to_owned(),
        "    transport: streamable-http".to_owned(),
        format!("    url: {}", yaml_scalar(server.url.trim())),
        "    negotiation: auto".to_owned(),
    ];

    if server.auth != SetupMcpAuth::None {
        let env_key = mcp_token_env_key(&id);
        let secret = server
            .secret
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| SetupConfigError::new("MCP authentication secret is required."))?;
        env_updates.push((env_key.clone(), secret.to_owned()));
        let (header, prefix) = match server.auth {
            SetupMcpAuth::Bearer => ("Authorization", "Bearer "),
            SetupMcpAuth::CustomHeader => (
                server
                    .header_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| SetupConfigError::new("MCP custom header name is required."))?,
                "",
            ),
            SetupMcpAuth::None => unreachable!(),
        };
        let header_value = format!("{prefix}${{{env_key}}}");
        block_lines.push("    headers:".to_owned());
        block_lines.push(format!(
            "      {}: {}",
            yaml_key(header),
            yaml_scalar(&header_value)
        ));
    }

    if !server.enabled_engines.is_empty() {
        block_lines.push("    enabledEngines:".to_owned());
        for engine in &server.enabled_engines {
            block_lines.push(format!("      - {engine}"));
        }
    }

    let source = append_mcp_server_block(existing_source, &block_lines);
    let mut combined_updates = prior_env_updates.to_vec();
    combined_updates.extend(env_updates.iter().cloned());
    let validation_dotenv = Dotenv::parse(&set_env_values(existing_env, &combined_updates))?;
    McpRegistry::parse(&source, &validation_dotenv)?;
    Ok((source, env_updates))
}

fn append_mcp_server_block(existing: Option<&str>, block_lines: &[String]) -> String {
    let mut result = existing.unwrap_or("").replace("\r\n", "\n");
    while result.ends_with(|ch: char| ch.is_whitespace()) {
        result.pop();
    }
    if result.is_empty() {
        result = "enabled: true\n\nservers:".to_owned();
    } else {
        let updated_lines: Vec<String> = result
            .split('\n')
            .map(|line| {
                let trimmed = line.trim_end();
                if is_root_enabled_false(trimmed) {
                    "enabled: true".to_owned()
                } else {
                    line.to_owned()
                }
            })
            .collect();
        result = updated_lines.join("\n");
        let has_servers = result.split('\n').any(|line| {
            let without_comment = line.split('#').next().unwrap_or(line).trim_end();
            without_comment == "servers:"
        });
        if !has_servers {
            result.push_str("\n\nservers:");
        }
    }
    format!("{result}\n{}\n", block_lines.join("\n"))
}

fn is_root_enabled_false(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("enabled:") else {
        return false;
    };
    let rest = rest.trim_start();
    if rest == "false" {
        return true;
    }
    rest.strip_prefix("false").is_some_and(|tail| {
        let trimmed = tail.trim_start();
        tail.len() > trimmed.len() && trimmed.starts_with('#')
    })
}

fn serialize_provider_lines(provider: &ProviderProfile) -> Vec<String> {
    let mut lines = vec![
        format!("  {}:", yaml_key(&provider.id)),
        format!("    protocol: {}", provider.protocol),
        format!("    baseUrl: {}", yaml_scalar(&provider.base_url)),
        format!("    apiKeyEnv: {}", provider.api_key_env),
    ];
    if let Some(ref auth) = provider.auth_method {
        lines.push(format!("    authMethod: {auth}"));
    }
    if let Some(ref ua) = provider.user_agent {
        lines.push(format!("    userAgent: {}", yaml_scalar(ua)));
    }
    if let Some(ref profile) = provider.responses_profile {
        lines.push(format!("    responsesProfile: {profile}"));
    }
    if let Some(ref transport) = provider.responses_transport {
        lines.push(format!("    responsesTransport: {transport}"));
    }
    if let Some(ref default_model) = provider.default_model {
        lines.push(format!("    defaultModel: {}", yaml_scalar(default_model)));
    }
    lines.push("    models:".to_owned());
    for model in &provider.models {
        lines.extend(serialize_provider_model_lines(model));
    }
    lines
}

fn serialize_provider_model_lines(model: &ProviderModel) -> Vec<String> {
    let structured = model.generation.is_some()
        || !model.capabilities.is_empty()
        || model.limits.is_some()
        || model.web_search_default.is_some();
    if !structured {
        return vec![format!("      - {}", yaml_scalar(&model.id))];
    }
    let mut lines = vec![format!("      - id: {}", yaml_scalar(&model.id))];
    if let Some(ref generation) = model.generation {
        lines.push("        generation:".to_owned());
        if let Some(temperature) = generation.temperature {
            lines.push(format!("          temperature: {temperature}"));
        }
        if let Some(max_tokens) = generation.max_tokens {
            lines.push(format!("          maxTokens: {max_tokens}"));
        }
    }
    if !model.capabilities.is_empty() {
        lines.push("        capabilities:".to_owned());
        for (key, value) in &model.capabilities {
            lines.push(format!("          {key}: {value}"));
        }
    }
    if let Some(ref limits) = model.limits {
        lines.push("        limits:".to_owned());
        if let Some(context_window) = limits.context_window {
            lines.push(format!("          contextWindow: {context_window}"));
        }
        if let Some(max_output_tokens) = limits.max_output_tokens {
            lines.push(format!("          maxOutputTokens: {max_output_tokens}"));
        }
        if let Some(ref compact) = limits.auto_compact {
            lines.push("          autoCompact:".to_owned());
            if let Some(enabled) = compact.enabled {
                lines.push(format!("            enabled: {enabled}"));
            }
            if let Some(threshold) = compact.threshold {
                lines.push(format!("            threshold: {threshold}"));
            }
            if let Some(reserve) = compact.reserve_output_tokens {
                lines.push(format!("            reserveOutputTokens: {reserve}"));
            }
        }
    }
    if let Some(web_search_default) = model.web_search_default {
        lines.push(format!("        webSearchDefault: {web_search_default}"));
    }
    lines
}

struct ExistingPermissions {
    exists: bool,
    shell_exec: bool,
    shell_interpreter: String,
}

fn load_existing_permissions(path: &Path) -> Result<ExistingPermissions, SetupConfigError> {
    let Some(source) = read_optional_text(path)? else {
        return Ok(ExistingPermissions {
            exists: false,
            shell_exec: false,
            shell_interpreter: "auto".into(),
        });
    };
    let parsed = parse_permissions_yaml(&source)?;
    Ok(ExistingPermissions {
        exists: true,
        shell_exec: parsed.shell_exec,
        shell_interpreter: parsed.shell_interpreter,
    })
}

struct ParsedPermissions {
    shell_exec: bool,
    shell_interpreter: String,
}

fn parse_permissions_yaml(source: &str) -> Result<ParsedPermissions, SetupConfigError> {
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    for (idx, raw) in source.split('\n').enumerate() {
        let stripped = strip_yaml_comment_after_space(raw).trim();
        if stripped.is_empty() || stripped.starts_with('#') {
            continue;
        }
        let Some((key, value)) = stripped.split_once(':') else {
            return Err(SetupConfigError::new(format!(
                "permissions.yaml line {} must be key: value.",
                idx + 1
            )));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(SetupConfigError::new(format!(
                "permissions.yaml line {} has an empty key.",
                idx + 1
            )));
        }
        let val = value.trim();
        let unquoted = val
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| val.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(val);
        fields.insert(key.to_owned(), unquoted.to_owned());
    }

    for key in fields.keys() {
        if !matches!(
            key.as_str(),
            "version" | "defaultMode" | "shellExec" | "shellInterpreter"
        ) {
            return Err(SetupConfigError::new(format!(
                "Unknown permissions.yaml field: {key}."
            )));
        }
    }
    if fields.get("version").map(String::as_str) != Some("1") {
        return Err(SetupConfigError::new(
            "permissions.yaml requires version: 1.",
        ));
    }
    let mode = fields
        .get("defaultMode")
        .map(String::as_str)
        .unwrap_or("MOMENTUM")
        .to_ascii_uppercase();
    if mode == "YOLO" {
        return Err(SetupConfigError::new(
            "YOLO cannot be configured as defaultMode.",
        ));
    }
    if !matches!(mode.as_str(), "MANUAL" | "INERTIA" | "MOMENTUM") {
        return Err(SetupConfigError::new(format!(
            "Invalid permissions defaultMode: {mode}."
        )));
    }
    let shell_exec = match fields
        .get("shellExec")
        .map(String::as_str)
        .unwrap_or("false")
    {
        "true" => true,
        "false" => false,
        other => {
            return Err(SetupConfigError::new(format!(
                "Invalid permissions shellExec: {other}."
            )));
        }
    };
    let shell_interpreter = fields
        .get("shellInterpreter")
        .map(String::as_str)
        .unwrap_or("auto");
    if !SHELL_INTERPRETERS.contains(&shell_interpreter) {
        return Err(SetupConfigError::new(format!(
            "Invalid permissions shellInterpreter: {shell_interpreter}."
        )));
    }

    Ok(ParsedPermissions {
        shell_exec,
        shell_interpreter: shell_interpreter.to_owned(),
    })
}

fn strip_yaml_comment_after_space(line: &str) -> &str {
    let mut prev_space = false;
    for (idx, ch) in line.char_indices() {
        if ch == '#' && prev_space {
            return &line[..idx];
        }
        prev_space = ch.is_whitespace();
    }
    line
}

fn load_existing_registry(path: &Path) -> Result<Option<ProviderRegistry>, SetupConfigError> {
    let Some(source) = read_optional_text(path)? else {
        return Ok(None);
    };
    Ok(Some(ProviderRegistry::parse(&source)?))
}

fn is_direct_regular_file(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return false;
        }
    }
    true
}

fn reject_symlink_or_reparse(path: &Path) -> Result<(), SetupConfigError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(SetupConfigError::new(format!(
                    "Refusing to read or replace symlink at {}.",
                    path.display()
                )));
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
                if (metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    return Err(SetupConfigError::new(format!(
                        "Refusing to read or replace reparse point at {}.",
                        path.display()
                    )));
                }
            }
            if !metadata.is_file() {
                return Err(SetupConfigError::new(format!(
                    "Expected a regular file at {}.",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(SetupConfigError::new(format!(
            "Could not inspect {}: {err}",
            path.display()
        ))),
    }
}

fn lock_config_directory(directory: &Path) -> Result<File, SetupConfigError> {
    let lock_path = directory.join(LOCK_FILE_NAME);
    reject_symlink_or_reparse(&lock_path)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000);
    }
    let lock = options.open(&lock_path).map_err(|err| {
        SetupConfigError::new(format!(
            "Could not open configuration lock {}: {err}",
            lock_path.display()
        ))
    })?;
    let metadata = lock.metadata().map_err(|err| {
        SetupConfigError::new(format!("Could not verify configuration lock: {err}"))
    })?;
    if !is_direct_regular_file(&metadata) {
        return Err(SetupConfigError::new(format!(
            "Refusing non-regular configuration lock at {}.",
            lock_path.display()
        )));
    }
    lock.try_lock().map_err(|err| match err {
        fs::TryLockError::WouldBlock => SetupConfigError::new(
            "Another configuration update is currently in progress. Please try again.",
        ),
        fs::TryLockError::Error(io_err) => {
            SetupConfigError::new(format!("Could not lock configuration directory: {io_err}"))
        }
    })?;
    Ok(lock)
}

fn read_optional_text(path: &Path) -> Result<Option<String>, SetupConfigError> {
    match fs::symlink_metadata(path) {
        Ok(_) => reject_symlink_or_reparse(path)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(SetupConfigError::new(format!(
                "Could not inspect {}: {err}",
                path.display()
            )));
        }
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000);
    }
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(SetupConfigError::new(format!(
                "Could not read {}: {err}",
                path.display()
            )));
        }
    };
    let metadata = file.metadata().map_err(|err| {
        SetupConfigError::new(format!("Could not inspect {}: {err}", path.display()))
    })?;
    if !is_direct_regular_file(&metadata) {
        return Err(SetupConfigError::new(format!(
            "Refusing to read non-regular file at {}.",
            path.display()
        )));
    }
    let mut content = String::new();
    file.read_to_string(&mut content).map_err(|err| {
        SetupConfigError::new(format!("Could not read {}: {err}", path.display()))
    })?;
    Ok(Some(content))
}

struct StagedWrite {
    path: PathBuf,
    source: String,
    secret: bool,
}

type BeforeRenameHook<'a> = &'a mut dyn FnMut(usize, &Path);

fn replace_files_transaction(writes: &[StagedWrite]) -> Result<Vec<PathBuf>, SetupConfigError> {
    replace_files_transaction_inner(writes, None)
}

fn replace_files_transaction_inner(
    writes: &[StagedWrite],
    mut before_rename: Option<BeforeRenameHook<'_>>,
) -> Result<Vec<PathBuf>, SetupConfigError> {
    let mut snapshots: Vec<(PathBuf, Option<String>, bool)> = Vec::with_capacity(writes.len());
    let mut temps: Vec<PathBuf> = Vec::with_capacity(writes.len());
    let mut backups: Vec<PathBuf> = Vec::new();
    let mut renamed_count: usize = 0;
    let stamp = Utc::now().format("%Y-%m-%dT%H-%M-%S-%3fZ").to_string();

    let result: Result<(), SetupConfigError> = (|| {
        for write in writes {
            let parent = nonempty_parent(&write.path);
            fs::create_dir_all(parent).map_err(|err| {
                SetupConfigError::new(format!("Could not create directory: {err}"))
            })?;
            let original = read_optional_text(&write.path)?;
            snapshots.push((write.path.clone(), original.clone(), write.secret));

            if let Some(ref original_content) = original {
                let backup =
                    create_backup_file(&write.path, &stamp, original_content, write.secret)?;
                backups.push(backup);
            }

            let temp = create_temp_file(&write.path, &write.source, write.secret)?;
            temps.push(temp);
        }

        for (idx, (temp, write)) in temps.iter().zip(writes.iter()).enumerate() {
            if let Some(hook) = before_rename.as_deref_mut() {
                hook(idx, &write.path);
            }
            reject_symlink_or_reparse(&write.path)?;
            fs::rename(temp, &write.path).map_err(|err| {
                SetupConfigError::new(format!("Could not replace {}: {err}", write.path.display()))
            })?;
            renamed_count = idx + 1;
        }
        Ok(())
    })();

    if let Err(err) = result {
        for temp in &temps {
            let _ = fs::remove_file(temp);
        }
        let mut all_restored = true;
        for (path, original, secret) in snapshots.iter().take(renamed_count) {
            let restore_res = match original {
                None => match fs::remove_file(path) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e),
                },
                Some(content) => restore_file_atomically(path, content, *secret),
            };
            if restore_res.is_err() {
                all_restored = false;
            }
        }
        if all_restored {
            for backup in &backups {
                let _ = fs::remove_file(backup);
            }
        }
        return Err(err);
    }

    Ok(backups)
}

fn create_backup_file(
    target: &Path,
    stamp: &str,
    content: &str,
    secret: bool,
) -> Result<PathBuf, SetupConfigError> {
    let base = target.as_os_str().to_string_lossy();
    for attempt in 0u32..100 {
        let candidate = if attempt == 0 {
            PathBuf::from(format!("{base}.backup-{stamp}"))
        } else {
            PathBuf::from(format!("{base}.backup-{stamp}-{attempt}"))
        };
        match write_new_file(&candidate, content, secret) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(SetupConfigError::new(format!(
                    "Could not create backup {}: {err}",
                    candidate.display()
                )));
            }
        }
    }
    Err(SetupConfigError::new(
        "Could not allocate unique backup filename.",
    ))
}

fn create_temp_file(
    target: &Path,
    content: &str,
    secret: bool,
) -> Result<PathBuf, SetupConfigError> {
    let parent = nonempty_parent(target);
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    let pid = std::process::id();
    for _ in 0..32 {
        let nonce = random_hex_suffix();
        let temp = parent.join(format!(".{file_name}.{pid}.{nonce}.tmp"));
        match write_new_file(&temp, content, secret) {
            Ok(()) => return Ok(temp),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(SetupConfigError::new(format!(
                    "Could not stage temporary file {}: {err}",
                    temp.display()
                )));
            }
        }
    }
    Err(SetupConfigError::new(
        "Could not allocate unique temporary staging file.",
    ))
}

fn write_new_file(path: &Path, content: &str, secret: bool) -> io::Result<()> {
    #[cfg(not(unix))]
    let _ = secret;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(if secret { 0o600 } else { 0o644 });
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    if secret {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

fn restore_file_atomically(path: &Path, content: &str, secret: bool) -> io::Result<()> {
    let temp = create_temp_file(path, content, secret)
        .map_err(|err| io::Error::other(err.message().to_owned()))?;
    if let Err(err) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }
    Ok(())
}

fn random_hex_suffix() -> String {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = Utc::now().timestamp_nanos_opt().unwrap_or_default() as u64;
        bytes = nanos.to_le_bytes();
    }
    let mut out = String::with_capacity(16);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn validate_setup_input(input: &SetupConfiguration) -> Result<(), SetupConfigError> {
    if input.base_url.trim().is_empty() {
        return Err(SetupConfigError::new("Base URL is required."));
    }
    if input.api_key.trim().is_empty() {
        return Err(SetupConfigError::new("API key is required."));
    }
    if input.model_ids.is_empty() {
        return Err(SetupConfigError::new("Select or add at least one model."));
    }
    if !input.model_ids.iter().any(|id| id == &input.default_model) {
        return Err(SetupConfigError::new(
            "Default model must be one of the selected models.",
        ));
    }
    if let Some(ref dir) = input.project_directory
        && dir.trim().is_empty()
    {
        return Err(SetupConfigError::new(
            "Project directory must not be empty when provided.",
        ));
    }
    Ok(())
}

fn validate_mcp_server(server: &SetupMcpServer) -> Result<(), SetupConfigError> {
    if server.name.trim().is_empty() {
        return Err(SetupConfigError::new("MCP server name is required."));
    }
    let url = Url::parse(server.url.trim())
        .map_err(|_| SetupConfigError::new("MCP URL must use http:// or https://."))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(SetupConfigError::new(
            "MCP URL must use http:// or https://.",
        ));
    }
    if server.auth != SetupMcpAuth::None
        && server
            .secret
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
    {
        return Err(SetupConfigError::new(
            "MCP authentication secret is required.",
        ));
    }
    if server.auth == SetupMcpAuth::CustomHeader
        && server
            .header_name
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
    {
        return Err(SetupConfigError::new("MCP custom header name is required."));
    }
    Ok(())
}

fn sanitize_id(value: &str) -> String {
    let lower = value.trim().to_ascii_lowercase();
    let mut out = String::new();
    let mut pending_dash = false;
    for ch in lower.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '_' | '-') {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            out.push(ch);
            pending_dash = false;
        } else {
            pending_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "service".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn unique_id(base: &str, used: &BTreeSet<String>) -> String {
    if !used.contains(base) {
        return base.to_owned();
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !used.contains(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

fn env_key_segment(id: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in id.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_uppercase());
            prev_sep = false;
        } else if !prev_sep {
            out.push('_');
            prev_sep = true;
        }
    }
    out
}

fn mcp_token_env_key(id: &str) -> String {
    format!("MCP_{}_TOKEN", env_key_segment(id))
}

fn env_assignment_key(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let body = trimmed
        .strip_prefix("export")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map(str::trim_start)
        .unwrap_or(trimmed);
    let (key, _) = body.split_once('=')?;
    let key = key.trim_end();
    let mut bytes = key.bytes();
    let first = bytes.next()?;
    if !(first == b'_' || first.is_ascii_alphabetic()) {
        return None;
    }
    if bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric()) {
        Some(key)
    } else {
        None
    }
}

fn dotenv_scalar(value: &str) -> String {
    if !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'_' | b'.' | b'/' | b':' | b'@' | b'+' | b'-' | b'=')
        })
    {
        value.to_owned()
    } else {
        serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
    }
}

fn yaml_key(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        value.to_owned()
    } else {
        yaml_scalar(value)
    }
}

fn yaml_scalar(value: &str) -> String {
    if !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'.' | b'/' | b':' | b'@' | b'+' | b'$' | b'{' | b'}' | b'-'
                )
        })
    {
        value.to_owned()
    } else {
        serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_mid_transaction_rename_failure_restores_renamed_files_atomically_and_cleans_up() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let providers_path = dir.path().join("providers.yaml");
        let env_path = dir.path().join(".env");
        let permissions_path = dir.path().join("permissions.yaml");
        let mcp_path = dir.path().join("mcp.yaml");

        fs::write(&providers_path, "original-providers\n").unwrap();
        fs::write(&env_path, "SECRET=original\n").unwrap();
        fs::write(&permissions_path, "original-permissions\n").unwrap();

        let writes = vec![
            StagedWrite {
                path: providers_path.clone(),
                source: "updated-providers\n".into(),
                secret: false,
            },
            StagedWrite {
                path: env_path.clone(),
                source: "SECRET=updated\n".into(),
                secret: true,
            },
            StagedWrite {
                path: permissions_path.clone(),
                source: "updated-permissions\n".into(),
                secret: false,
            },
            StagedWrite {
                path: mcp_path.clone(),
                source: "created-mcp\n".into(),
                secret: false,
            },
        ];

        let mut observed_replaced = false;
        let mut hook = |idx: usize, target: &Path| {
            if idx == 2 {
                // Verify files 0 and 1 were genuinely renamed before injecting failure at file 2.
                assert_eq!(
                    fs::read_to_string(&providers_path).unwrap(),
                    "updated-providers\n"
                );
                assert_eq!(fs::read_to_string(&env_path).unwrap(), "SECRET=updated\n");
                observed_replaced = true;
                // Turn target 2 into a directory so fs::rename(temp, target) fails mid-publish.
                fs::remove_file(target).unwrap();
                fs::create_dir(target).unwrap();
            }
        };

        let err = replace_files_transaction_inner(&writes, Some(&mut hook)).unwrap_err();
        assert!(observed_replaced);
        assert!(
            err.message().contains("Expected a regular file")
                || err.message().contains("Could not replace")
        );

        // Renamed files 0 and 1 are atomically restored to exact original contents.
        assert_eq!(
            fs::read_to_string(&providers_path).unwrap(),
            "original-providers\n"
        );
        assert_eq!(fs::read_to_string(&env_path).unwrap(), "SECRET=original\n");
        // Untouched file 3 was never created.
        assert!(!mcp_path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&env_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "restored .env must keep 0o600 permissions");
        }

        // No lingering temp files or backup files remain.
        let leftovers: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp") || name.contains(".backup-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover artifacts: {leftovers:?}");
    }

    #[test]
    fn advisory_lock_blocks_concurrent_configuration_write() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let _held_lock = lock_config_directory(dir.path()).expect("acquire first lock");
        let config_dir = dir.path().to_str().unwrap().to_owned();
        let env = move |key: &str| (key == "VESICLE_CONFIG_DIR").then(|| config_dir.clone());

        let err = write_setup_configuration(
            &SetupConfiguration {
                provider_preset: None,
                base_url: "https://api.example.com/v1".into(),
                api_key: "secret".into(),
                model_ids: vec!["model-a".into()],
                default_model: "model-a".into(),
                tavily_api_key: None,
                mcp_servers: Vec::new(),
                permission_mode: SetupPermissionChoice::Momentum,
                project_directory: None,
            },
            &env,
        )
        .unwrap_err();
        assert!(err.message().contains("already") || err.message().contains("in progress"));
    }
}
