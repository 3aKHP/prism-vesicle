mod discovery;
mod dotenv;
mod editing;
mod files;
mod flat;
mod mcp;
mod mutations;
mod paths;
mod project_preferences;
mod providers;
mod proxy;
mod quality;
mod source;
mod validate;
mod views;

pub use discovery::{DiscoveryResult, discover_openai_models};
pub use dotenv::{Dotenv, show_environment};

pub fn diagnostic_origin(value: &str) -> String {
    dotenv::proxy_description(value)
}
pub use editing::{EnvEdit, EnvEditResult, edit_environment};
pub use flat::{
    PermissionSettings, ProjectPreferences, UserSettings, permission_settings,
    permission_settings_at, project_preferences_at, read_project_preferences, read_user_settings,
    user_settings, user_settings_at,
};
pub use mcp::{McpRegistry, McpServer};
pub use mutations::{
    SetResult, UnsetResult, add_mcp, add_model, add_provider, remove_mcp, remove_model,
    remove_provider, set_config, set_project_preference_at, unset_config,
    unset_project_preference_at,
};
pub use paths::user_directory;
pub use providers::{ProviderConfig, ProviderModel, ProviderProfile, ProviderRegistry};
pub use proxy::provider_proxy_diagnostic;
pub use quality::{
    DEFAULT_EXPERIMENTAL_QUALITY_TIMEOUT_MS, ExperimentalQualityMode, ExperimentalQualitySettings,
    ExperimentalQualitySettingsInput, MAX_EXPERIMENTAL_QUALITY_TIMEOUT_MS,
    MIN_EXPERIMENTAL_QUALITY_TIMEOUT_MS, ProviderIdentityInput, load_experimental_quality_settings,
    parse_experimental_quality_settings, quality_settings_path,
    render_experimental_quality_settings, resolved_profile_identity,
    write_experimental_quality_settings,
};
pub use validate::{ValidationReport, validate_configuration};
pub use views::{ConfigView, show_config};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub code: &'static str,
    pub line: Option<usize>,
}

impl ConfigError {
    fn new(code: &'static str) -> Self {
        Self { code, line: None }
    }
}

impl From<&'static str> for ConfigError {
    fn from(code: &'static str) -> Self {
        Self::new(code)
    }
}
