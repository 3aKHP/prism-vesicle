use std::{borrow::Cow, collections::BTreeSet, path::Path};

use crate::{
    ConfigError, Dotenv,
    files::read_text,
    paths::provider_file,
    source::{entries, significant_lines},
};

pub(super) mod model;
pub use model::ProviderModel;
use model::read_models;

const PROTOCOLS: [&str; 4] = [
    "openai-chat-compatible",
    "openai-responses",
    "anthropic-messages",
    "gemini-generate-content",
];
const RESPONSES_PROFILES: [&str; 6] = [
    "openai-public",
    "codex-http-relay",
    "codex-beta-2026-02-06",
    "mimo-subset-2026-07-30",
    "deepseek-subset-2026-07-31",
    "deepseek-subset-2026-08-19",
];

#[derive(Default)]
pub struct ProviderRegistry {
    pub default_provider: String,
    pub default_model: String,
    pub providers: Vec<ProviderProfile>,
}

#[derive(Default)]
pub struct ProviderProfile {
    pub id: String,
    pub protocol: String,
    pub base_url: String,
    pub api_key_env: String,
    pub auth_method: Option<String>,
    pub user_agent: Option<String>,
    pub responses_profile: Option<String>,
    pub responses_transport: Option<String>,
    pub default_model: Option<String>,
    pub models: Vec<ProviderModel>,
}

/// The selected provider and model are borrowed from the registry.
/// Consumers obtain a credential explicitly from the separately loaded file.
pub struct ProviderConfig<'a> {
    pub profile: &'a ProviderProfile,
    pub model: &'a ProviderModel,
    pub base_url: &'a str,
}

impl ProviderConfig<'_> {
    pub fn credential<'a>(&self, environment: &'a Dotenv) -> Option<Cow<'a, str>> {
        environment.effective_value(&self.profile.api_key_env)
    }
}

impl ProviderRegistry {
    pub fn load() -> Result<Self, ConfigError> {
        let file = provider_file()?;
        let source = read_text(Path::new(&file))?.ok_or("config.providers_missing")?;
        Self::parse(&source)
    }

    pub fn parse(source: &str) -> Result<Self, ConfigError> {
        let lines = significant_lines(source);
        let mut registry = Self::default();
        let mut seen = BTreeSet::new();
        for section in entries(&lines, 0)? {
            let name = section.line.text;
            if !seen.insert(name) {
                return Err(section.error("config.duplicate_section"));
            }
            match name {
                "default:" => {
                    let mut fields = BTreeSet::new();
                    for item in entries(section.body, 2)? {
                        let (key, value) = item.field()?;
                        if !fields.insert(key.to_owned()) {
                            return Err(item.error("config.duplicate_field"));
                        }
                        match key {
                            "provider" => registry.default_provider = value,
                            "model" => registry.default_model = value,
                            _ => return Err(item.error("config.unknown_default_field")),
                        }
                    }
                }
                "providers:" => {
                    let mut ids = BTreeSet::new();
                    for provider in entries(section.body, 2)? {
                        let id = provider.header()?;
                        if !ids.insert(id.to_owned()) {
                            return Err(provider.error("config.duplicate_provider"));
                        }
                        registry.providers.push(read_provider(id, provider.body)?);
                    }
                }
                _ => return Err(section.error("config.unknown_section")),
            }
        }
        if registry.default_provider.is_empty() || registry.default_model.is_empty() {
            return Err("config.default_missing".into());
        }
        registry.select(
            Some(&registry.default_provider),
            Some(&registry.default_model),
        )?;
        Ok(registry)
    }

    pub fn select(
        &self,
        provider: Option<&str>,
        model: Option<&str>,
    ) -> Result<ProviderConfig<'_>, ConfigError> {
        let provider = provider.unwrap_or(&self.default_provider);
        let profile = self
            .providers
            .iter()
            .find(|entry| entry.id == provider)
            .ok_or("config.unknown_provider")?;
        let selected = model
            .or(profile.default_model.as_deref())
            .unwrap_or_else(|| {
                if provider == self.default_provider {
                    &self.default_model
                } else {
                    profile.models.first().map_or("", |model| model.id.as_str())
                }
            });
        if selected.is_empty() {
            return Err("config.unknown_model".into());
        }
        let model = profile
            .models
            .iter()
            .find(|entry| entry.id == selected)
            .ok_or("config.unknown_model")?;
        Ok(ProviderConfig {
            profile,
            model,
            base_url: profile.base_url.trim_end_matches('/'),
        })
    }
}

fn read_provider(
    id: &str,
    body: &[crate::source::Line<'_>],
) -> Result<ProviderProfile, ConfigError> {
    let mut profile = ProviderProfile {
        id: id.into(),
        ..Default::default()
    };
    let mut seen = BTreeSet::new();
    for item in entries(body, 4)? {
        if item.line.text == "models:" {
            if !seen.insert("models".to_owned()) {
                return Err(item.error("config.duplicate_field"));
            }
            profile.models = read_models(item.body)?;
            continue;
        }
        let (key, value) = item.field()?;
        if !seen.insert(key.to_owned()) {
            return Err(item.error("config.duplicate_field"));
        }
        match key {
            "protocol" if PROTOCOLS.contains(&value.as_str()) => profile.protocol = value,
            "protocol" => return Err(item.error("config.unsupported_provider_protocol")),
            "baseUrl" => profile.base_url = value,
            "apiKeyEnv" if !value.contains(['=', '\0']) => profile.api_key_env = value,
            "apiKeyEnv" => return Err(item.error("config.invalid_env_key")),
            "apiKey" => return Err(item.error("config.inline_api_key")),
            "authMethod" if matches!(value.as_str(), "bearer" | "x-api-key" | "x-goog-api-key") => {
                profile.auth_method = Some(value)
            }
            "authMethod" => return Err(item.error("config.unsupported_auth_method")),
            "userAgent" if !value.bytes().any(|byte| byte.is_ascii_control()) => {
                profile.user_agent = Some(value)
            }
            "userAgent" => return Err(item.error("config.invalid_user_agent")),
            "responsesProfile" if RESPONSES_PROFILES.contains(&value.as_str()) => {
                profile.responses_profile = Some(value)
            }
            "responsesProfile" => return Err(item.error("config.unsupported_responses_profile")),
            "responsesTransport" if matches!(value.as_str(), "http" | "websocket") => {
                profile.responses_transport = Some(value)
            }
            "responsesTransport" => {
                return Err(item.error("config.unsupported_responses_transport"));
            }
            "defaultModel" => profile.default_model = Some(value),
            _ => return Err(item.error("config.unknown_provider_field")),
        }
    }
    validate_provider(&profile)?;
    Ok(profile)
}

fn validate_provider(profile: &ProviderProfile) -> Result<(), ConfigError> {
    if profile.protocol.is_empty()
        || profile.base_url.is_empty()
        || profile.api_key_env.is_empty()
        || profile.models.is_empty()
    {
        return Err("config.provider_required_field".into());
    }
    if profile
        .default_model
        .as_ref()
        .is_some_and(|default| !profile.models.iter().any(|model| model.id == *default))
    {
        return Err("config.unknown_default_model".into());
    }
    let responses = profile.protocol == "openai-responses";
    let response_profile = profile.responses_profile.as_deref();
    if responses != response_profile.is_some()
        || (!responses && profile.responses_transport.is_some())
    {
        return Err("config.responses_profile_protocol_mismatch".into());
    }
    let deepseek = matches!(
        response_profile,
        Some("deepseek-subset-2026-07-31" | "deepseek-subset-2026-08-19")
    );
    let mimo = response_profile == Some("mimo-subset-2026-07-30");
    if profile.responses_transport.as_deref() == Some("websocket")
        && !matches!(
            response_profile,
            Some("openai-public" | "codex-beta-2026-02-06")
        )
    {
        return Err("config.responses_transport_profile_mismatch".into());
    }
    if responses
        && (profile.auth_method.as_deref() == Some("x-goog-api-key")
            || (!mimo && profile.auth_method.as_deref() == Some("x-api-key")))
    {
        return Err("config.responses_auth_profile_mismatch".into());
    }
    if (mimo || deepseek)
        && profile
            .models
            .iter()
            .any(|model| model.capabilities.get("remoteCompact") == Some(&true))
    {
        return Err("config.responses_remote_compact_unsupported".into());
    }
    if deepseek
        && profile
            .models
            .iter()
            .any(|model| !matches!(model.id.as_str(), "deepseek-v4-flash" | "deepseek-v4-pro"))
    {
        return Err("config.responses_model_unsupported".into());
    }
    Ok(())
}
