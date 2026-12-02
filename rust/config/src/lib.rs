mod dotenv;
mod editing;
mod files;
mod paths;
mod project_preferences;
mod providers;
mod source;
mod views;

pub use dotenv::{Dotenv, show_environment};
pub use editing::{EnvEdit, EnvEditResult, edit_environment};
pub use paths::user_directory;
pub use providers::{ProviderConfig, ProviderModel, ProviderProfile, ProviderRegistry};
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
