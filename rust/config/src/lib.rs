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
mod source;
mod validate;
mod views;

pub use discovery::{DiscoveryResult, discover_openai_models};
pub use dotenv::{Dotenv, show_environment};

pub fn diagnostic_origin(value: &str) -> String {
    dotenv::proxy_description(value)
}
pub use editing::{EnvEdit, EnvEditResult, edit_environment};
pub use flat::{PermissionSettings, permission_settings};
pub use mcp::{McpRegistry, McpServer};
pub use mutations::{
    SetResult, UnsetResult, add_mcp, add_model, add_provider, remove_mcp, remove_model,
    remove_provider, set_config, unset_config,
};
pub use paths::user_directory;
pub use providers::{ProviderConfig, ProviderModel, ProviderProfile, ProviderRegistry};
pub use proxy::provider_proxy_diagnostic;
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
