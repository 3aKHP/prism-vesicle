use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::types::{QualityError, sha256_hex};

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
) -> Result<ExperimentalQualitySettings, QualityError> {
    match fs::read_to_string(path) {
        Ok(source) => parse_experimental_quality_settings(&source, path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(disabled_settings(path.to_path_buf(), false))
        }
        Err(error) => Err(QualityError::new(
            "quality.settings_read_failed",
            format!("Cannot read quality.yaml: {error}"),
        )),
    }
}

pub fn parse_experimental_quality_settings(
    source: &str,
    path: &Path,
) -> Result<ExperimentalQualitySettings, QualityError> {
    let mut values = BTreeMap::<String, String>::new();
    for (index, raw) in source.split('\n').enumerate() {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let stripped = strip_inline_comment(raw).trim();
        if stripped.is_empty() || stripped.starts_with('#') {
            continue;
        }
        let Some((key, value)) = stripped.split_once(':') else {
            return Err(QualityError::new(
                "quality.invalid_settings",
                format!("quality.yaml line {} must be key: value.", index + 1),
            ));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(QualityError::new(
                "quality.invalid_settings",
                format!("quality.yaml line {} must be key: value.", index + 1),
            ));
        }
        if values.contains_key(key) {
            return Err(QualityError::new(
                "quality.duplicate_settings_field",
                format!("quality.yaml duplicates field: {key}."),
            ));
        }
        values.insert(key.to_owned(), unquote(value.trim()));
    }
    for key in values.keys() {
        if !KNOWN_FIELDS.contains(&key.as_str()) {
            return Err(QualityError::new(
                "quality.unknown_settings_field",
                format!("Unknown quality.yaml field: {key}."),
            ));
        }
    }
    let version = values.get("version").map(String::as_str);
    if !matches!(version, Some("1" | "2")) {
        return Err(QualityError::new(
            "quality.unsupported_settings_version",
            "quality.yaml requires version: 1 or version: 2.",
        ));
    }
    let mode = values
        .get("mode")
        .and_then(|value| ExperimentalQualityMode::parse(value))
        .ok_or_else(|| {
            QualityError::new(
                "quality.invalid_mode",
                "Invalid quality mode. Available: off, observe, rewrite.",
            )
        })?;
    let provider_alias = values.get("providerAlias").map(String::as_str);
    let model_id = values.get("modelId").map(String::as_str);
    let timeout_value = values.get("judgeTimeoutMs").map(String::as_str);

    if version == Some("1") {
        parse_version_one(mode, provider_alias, model_id, timeout_value, path)
    } else {
        parse_version_two(mode, provider_alias, model_id, timeout_value, path)
    }
}

pub fn render_experimental_quality_settings(
    input: &ExperimentalQualitySettingsInput,
) -> Result<String, QualityError> {
    let has_provider = input.provider_alias.is_some();
    let has_model = input.model_id.is_some();
    let has_timeout = input.judge_timeout_ms.is_some();
    let tuple_present = has_provider && has_model && has_timeout;
    if (has_provider || has_model || has_timeout) && !tuple_present {
        return Err(QualityError::new(
            "quality.incomplete_tuple",
            "quality.yaml providerAlias, modelId, and judgeTimeoutMs must appear together.",
        ));
    }
    if input.mode == ExperimentalQualityMode::Off && !tuple_present {
        return Ok("version: 2\nmode: off\n".into());
    }
    if input.mode != ExperimentalQualityMode::Off && !tuple_present {
        return Err(QualityError::new(
            "quality.incomplete_tuple",
            "Enabled experimental quality settings require providerAlias, modelId, and judgeTimeoutMs.",
        ));
    }
    let provider = input.provider_alias.as_deref().unwrap_or_default();
    let model = input.model_id.as_deref().unwrap_or_default();
    let timeout = input
        .judge_timeout_ms
        .unwrap_or(DEFAULT_EXPERIMENTAL_QUALITY_TIMEOUT_MS);
    let rendered = format!(
        "version: 2\nmode: {}\nproviderAlias: {}\nmodelId: {}\njudgeTimeoutMs: {}\n",
        serde_json::to_string(input.mode.as_str()).unwrap_or_default(),
        serde_json::to_string(provider).unwrap_or_default(),
        serde_json::to_string(model).unwrap_or_default(),
        timeout,
    );
    // Validate the rendered document through the canonical parser before returning.
    parse_experimental_quality_settings(&rendered, Path::new("quality.yaml"))?;
    Ok(rendered)
}

pub fn write_experimental_quality_settings(
    path: &Path,
    input: &ExperimentalQualitySettingsInput,
) -> Result<ExperimentalQualitySettings, QualityError> {
    let source = render_experimental_quality_settings(input)?;
    let parsed = parse_experimental_quality_settings(&source, path)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(|error| {
        QualityError::new(
            "quality.settings_write_failed",
            format!("Cannot prepare quality.yaml directory: {error}"),
        )
    })?;
    let mut staged = tempfile::Builder::new()
        .prefix(".quality-yaml-")
        .tempfile_in(parent)
        .map_err(|error| {
            QualityError::new(
                "quality.settings_write_failed",
                format!("Cannot stage quality.yaml: {error}"),
            )
        })?;
    staged
        .write_all(source.as_bytes())
        .and_then(|_| staged.as_file().sync_all())
        .map_err(|error| {
            QualityError::new(
                "quality.settings_write_failed",
                format!("Cannot write quality.yaml: {error}"),
            )
        })?;
    staged.persist(path).map_err(|error| {
        QualityError::new(
            "quality.settings_write_failed",
            format!("Cannot persist quality.yaml: {}", error.error),
        )
    })?;
    Ok(parsed)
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

fn parse_version_one(
    mode: ExperimentalQualityMode,
    provider_alias: Option<&str>,
    model_id: Option<&str>,
    timeout_value: Option<&str>,
    path: &Path,
) -> Result<ExperimentalQualitySettings, QualityError> {
    if mode == ExperimentalQualityMode::Off {
        if provider_alias.is_some_and(|v| !v.is_empty())
            || model_id.is_some_and(|v| !v.is_empty())
            || timeout_value.is_some_and(|v| !v.is_empty())
        {
            return Err(QualityError::new(
                "quality.invalid_settings",
                "quality.yaml mode off cannot retain a Judge provider, model, or timeout.",
            ));
        }
        return Ok(disabled_settings(path.to_path_buf(), true));
    }
    let timeout = require_complete_tuple(mode, provider_alias, model_id, timeout_value)?;
    let provider_alias = provider_alias.map(str::to_owned);
    let model_id = model_id.map(str::to_owned);
    let identity = settings_identity(
        mode,
        provider_alias.as_deref(),
        model_id.as_deref(),
        Some(timeout),
    );
    Ok(ExperimentalQualitySettings {
        mode,
        provider_alias,
        model_id,
        judge_timeout_ms: Some(timeout),
        path: path.to_path_buf(),
        exists: true,
        identity,
    })
}

fn parse_version_two(
    mode: ExperimentalQualityMode,
    provider_alias: Option<&str>,
    model_id: Option<&str>,
    timeout_value: Option<&str>,
    path: &Path,
) -> Result<ExperimentalQualitySettings, QualityError> {
    let present = [provider_alias, model_id, timeout_value]
        .into_iter()
        .filter(|value| value.is_some_and(|v| !v.is_empty()))
        .count();
    if present != 0 && present != 3 {
        return Err(QualityError::new(
            "quality.incomplete_tuple",
            "quality.yaml providerAlias, modelId, and judgeTimeoutMs must appear together.",
        ));
    }
    if mode == ExperimentalQualityMode::Off && present == 0 {
        return Ok(disabled_settings(path.to_path_buf(), true));
    }
    let timeout = require_complete_tuple(mode, provider_alias, model_id, timeout_value)?;
    let provider_alias = provider_alias.map(str::to_owned);
    let model_id = model_id.map(str::to_owned);
    let identity = settings_identity(
        mode,
        provider_alias.as_deref(),
        model_id.as_deref(),
        Some(timeout),
    );
    Ok(ExperimentalQualitySettings {
        mode,
        provider_alias,
        model_id,
        judge_timeout_ms: Some(timeout),
        path: path.to_path_buf(),
        exists: true,
        identity,
    })
}

fn require_complete_tuple(
    mode: ExperimentalQualityMode,
    provider_alias: Option<&str>,
    model_id: Option<&str>,
    timeout_value: Option<&str>,
) -> Result<u32, QualityError> {
    if provider_alias.is_none_or(str::is_empty) {
        return Err(QualityError::new(
            "quality.missing_provider",
            format!(
                "quality.yaml requires providerAlias when mode is {}.",
                mode.as_str()
            ),
        ));
    }
    if model_id.is_none_or(str::is_empty) {
        return Err(QualityError::new(
            "quality.missing_model",
            format!(
                "quality.yaml requires modelId when mode is {}.",
                mode.as_str()
            ),
        ));
    }
    let timeout_str = timeout_value
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| {
            QualityError::new(
                "quality.invalid_timeout",
                format!(
                    "quality.yaml requires integer judgeTimeoutMs when mode is {}.",
                    mode.as_str()
                ),
            )
        })?;
    let timeout = timeout_str.parse::<u32>().ok().filter(|value| {
        (MIN_EXPERIMENTAL_QUALITY_TIMEOUT_MS..=MAX_EXPERIMENTAL_QUALITY_TIMEOUT_MS).contains(value)
    });
    timeout.ok_or_else(|| {
        QualityError::new(
            "quality.invalid_timeout",
            format!(
                "quality.yaml judgeTimeoutMs must be an integer from {MIN_EXPERIMENTAL_QUALITY_TIMEOUT_MS} to {MAX_EXPERIMENTAL_QUALITY_TIMEOUT_MS}."
            ),
        )
    })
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

fn strip_inline_comment(line: &str) -> &str {
    let mut prev_ws = false;
    for (idx, ch) in line.char_indices() {
        if ch == '#' && prev_ws {
            return &line[..idx];
        }
        prev_ws = ch.is_whitespace();
    }
    line
}

fn unquote(value: &str) -> String {
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        value[1..value.len() - 1].to_owned()
    } else {
        value.to_owned()
    }
}
