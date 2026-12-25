use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::{
    ConfigError,
    dotenv::config_space,
    files::{lock_directory, parent, publish_text, read_for_edit, read_text},
    flat::strip_after_space,
};

pub const DEFAULT_EXPERIMENTAL_QUALITY_TIMEOUT_MS: u32 = 15_000;
pub const MIN_EXPERIMENTAL_QUALITY_TIMEOUT_MS: u32 = 1_000;
pub const MAX_EXPERIMENTAL_QUALITY_TIMEOUT_MS: u32 = 180_000;

const KNOWN_FIELDS: [&str; 5] = [
    "version",
    "mode",
    "providerAlias",
    "modelId",
    "judgeTimeoutMs",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ExperimentalQualityMode {
    Off,
    Observe,
    Rewrite,
}

impl ExperimentalQualityMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Observe => "observe",
            Self::Rewrite => "rewrite",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "observe" => Some(Self::Observe),
            "rewrite" => Some(Self::Rewrite),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExperimentalQualitySettings {
    pub mode: ExperimentalQualityMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_alias: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judge_timeout_ms: Option<u32>,
    pub path: PathBuf,
    pub exists: bool,
    pub identity: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExperimentalQualitySettingsInput {
    pub mode: ExperimentalQualityMode,
    pub provider_alias: Option<String>,
    pub model_id: Option<String>,
    pub judge_timeout_ms: Option<u32>,
}

pub struct ProviderIdentityInput<'a> {
    pub protocol: &'a str,
    pub provider_id: &'a str,
    pub base_url: &'a str,
    pub model: &'a str,
    pub auth_method: Option<&'a str>,
    pub api_key_label: Option<&'a str>,
    pub user_agent: Option<&'a str>,
    pub temperature_supported: bool,
    pub reasoning_tier_supported: bool,
}

pub fn quality_settings_path(user_config_dir: &Path) -> PathBuf {
    if let Ok(explicit) = std::env::var("VESICLE_QUALITY_FILE")
        && !explicit.is_empty()
    {
        return PathBuf::from(explicit);
    }
    user_config_dir.join("quality.yaml")
}

pub fn load_experimental_quality_settings(
    path: &Path,
) -> Result<ExperimentalQualitySettings, ConfigError> {
    match read_text(path)? {
        Some(source) => parse_experimental_quality_settings(&source, path),
        None => Ok(disabled_settings(path.to_path_buf(), false)),
    }
}

pub fn parse_experimental_quality_settings(
    source: &str,
    path: &Path,
) -> Result<ExperimentalQualitySettings, ConfigError> {
    let mut values = BTreeMap::<String, String>::new();
    for (index, raw) in source.split('\n').enumerate() {
        let stripped = strip_after_space(raw).trim_matches(config_space);
        if stripped.is_empty() || stripped.starts_with('#') {
            continue;
        }
        let line_error = |code| ConfigError {
            code,
            line: Some(index + 1),
        };
        let Some((key, value)) = stripped.split_once(':') else {
            return Err(line_error("config.invalid_field"));
        };
        let key = key.trim_matches(config_space);
        if key.is_empty() {
            return Err(line_error("config.invalid_field"));
        }
        if values.contains_key(key) {
            return Err(line_error("config.duplicate_field"));
        }
        values.insert(key.to_owned(), unquote(value.trim_matches(config_space)));
    }
    for key in values.keys() {
        if !KNOWN_FIELDS.contains(&key.as_str()) {
            return Err("config.unknown_field".into());
        }
    }
    let version = values.get("version").map(String::as_str);
    if !matches!(version, Some("1" | "2")) {
        return Err("config.unsupported_version".into());
    }
    let mode = values
        .get("mode")
        .and_then(|value| ExperimentalQualityMode::parse(value))
        .ok_or("config.invalid_quality_mode")?;
    let provider_alias = values.get("providerAlias").map(String::as_str);
    let model_id = values.get("modelId").map(String::as_str);
    let timeout_value = values.get("judgeTimeoutMs").map(String::as_str);

    let present = [provider_alias, model_id, timeout_value]
        .into_iter()
        .filter(|value| value.is_some_and(|v| !v.is_empty()))
        .count();

    if mode == ExperimentalQualityMode::Off && present == 0 {
        return Ok(disabled_settings(path.to_path_buf(), true));
    }
    if present != 3 || (mode == ExperimentalQualityMode::Off && version == Some("1")) {
        return Err("config.invalid_quality_tuple".into());
    }

    let timeout_str = timeout_value.ok_or("config.invalid_quality_timeout")?;
    if !timeout_str.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("config.invalid_quality_timeout".into());
    }
    let judge_timeout_ms = timeout_str
        .parse::<u32>()
        .ok()
        .filter(|value| {
            (MIN_EXPERIMENTAL_QUALITY_TIMEOUT_MS..=MAX_EXPERIMENTAL_QUALITY_TIMEOUT_MS)
                .contains(value)
        })
        .ok_or("config.invalid_quality_timeout")?;

    let provider_alias = provider_alias.map(str::to_owned);
    let model_id = model_id.map(str::to_owned);
    let identity = settings_identity(
        mode,
        provider_alias.as_deref(),
        model_id.as_deref(),
        Some(judge_timeout_ms),
    );
    Ok(ExperimentalQualitySettings {
        mode,
        provider_alias,
        model_id,
        judge_timeout_ms: Some(judge_timeout_ms),
        path: path.to_path_buf(),
        exists: true,
        identity,
    })
}

pub fn render_experimental_quality_settings(
    input: &ExperimentalQualitySettingsInput,
) -> Result<String, ConfigError> {
    let has_provider = input.provider_alias.is_some();
    let has_model = input.model_id.is_some();
    let has_timeout = input.judge_timeout_ms.is_some();
    let tuple_present = has_provider && has_model && has_timeout;
    if (has_provider || has_model || has_timeout) && !tuple_present {
        return Err("config.invalid_quality_tuple".into());
    }
    if input.mode == ExperimentalQualityMode::Off && !tuple_present {
        return Ok("version: 2\nmode: off\n".into());
    }
    if input.mode != ExperimentalQualityMode::Off && !tuple_present {
        return Err("config.invalid_quality_tuple".into());
    }
    let provider = input.provider_alias.as_deref().unwrap_or_default();
    let model = input.model_id.as_deref().unwrap_or_default();
    let timeout = input
        .judge_timeout_ms
        .unwrap_or(DEFAULT_EXPERIMENTAL_QUALITY_TIMEOUT_MS);
    let rendered = format!(
        "version: 2\nmode: {}\nproviderAlias: {}\nmodelId: {}\njudgeTimeoutMs: {}\n",
        serde_json::to_string(input.mode.as_str()).map_err(|_| "config.output_failed")?,
        serde_json::to_string(provider).map_err(|_| "config.output_failed")?,
        serde_json::to_string(model).map_err(|_| "config.output_failed")?,
        timeout,
    );
    parse_experimental_quality_settings(&rendered, Path::new("quality.yaml"))?;
    Ok(rendered)
}

pub fn write_experimental_quality_settings(
    path: &Path,
    input: &ExperimentalQualitySettingsInput,
) -> Result<ExperimentalQualitySettings, ConfigError> {
    let source = render_experimental_quality_settings(input)?;
    let parsed = parse_experimental_quality_settings(&source, path)?;
    let directory = parent(path)?;
    let _lock = lock_directory(directory)?;
    let previous = read_for_edit(path)?;
    publish_text(path, directory, previous.as_deref(), &source, false)?;
    Ok(parsed)
}

pub fn resolved_profile_identity(
    settings: &ExperimentalQualitySettings,
    provider: &ProviderIdentityInput<'_>,
) -> String {
    let payload = json!({
        "settings": {
            "mode": settings.mode.as_str(),
            "providerAlias": settings.provider_alias,
            "modelId": settings.model_id,
            "judgeTimeoutMs": settings.judge_timeout_ms,
        },
        "provider": {
            "provider": provider.protocol,
            "providerId": provider.provider_id,
            "baseUrl": provider.base_url,
            "model": provider.model,
            "authMethod": provider.auth_method,
            "apiKeyLabel": provider.api_key_label,
            "userAgent": provider.user_agent,
            "temperatureSupported": provider.temperature_supported,
            "reasoningTierSupported": provider.reasoning_tier_supported,
        }
    });
    sha256_hex(payload.to_string().as_bytes())
}

fn disabled_settings(path: PathBuf, exists: bool) -> ExperimentalQualitySettings {
    ExperimentalQualitySettings {
        mode: ExperimentalQualityMode::Off,
        provider_alias: None,
        model_id: None,
        judge_timeout_ms: None,
        path,
        exists,
        identity: settings_identity(ExperimentalQualityMode::Off, None, None, None),
    }
}

fn settings_identity(
    mode: ExperimentalQualityMode,
    provider_alias: Option<&str>,
    model_id: Option<&str>,
    judge_timeout_ms: Option<u32>,
) -> String {
    sha256_hex(
        json!({
            "mode": mode.as_str(),
            "providerAlias": provider_alias,
            "modelId": model_id,
            "judgeTimeoutMs": judge_timeout_ms,
        })
        .to_string()
        .as_bytes(),
    )
}

fn unquote(value: &str) -> String {
    ['"', '\'']
        .into_iter()
        .find_map(|quote| value.strip_prefix(quote)?.strip_suffix(quote))
        .unwrap_or(value)
        .to_owned()
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
