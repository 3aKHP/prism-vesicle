use std::path::Path;

use crate::{
    ConfigError,
    files::read_text,
    paths::{environment_file, mcp_file, provider_file, user_file},
    project_preferences::{preferences_file, read_preferences},
    show_environment,
};

#[derive(Clone, Copy)]
pub enum ConfigView {
    Providers,
    Env,
    Permissions,
    Mcp,
    Quality,
    Settings,
    Preferences,
}

impl ConfigView {
    pub fn from_target(target: &str) -> Option<Self> {
        match target {
            "providers" => Some(Self::Providers),
            "env" => Some(Self::Env),
            "permissions" => Some(Self::Permissions),
            "mcp" => Some(Self::Mcp),
            "quality" => Some(Self::Quality),
            "settings" => Some(Self::Settings),
            "preferences" => Some(Self::Preferences),
            _ => None,
        }
    }

    pub fn path(self) -> Result<String, ConfigError> {
        Ok(match self {
            Self::Providers => provider_file()?,
            Self::Env => environment_file()?,
            Self::Permissions => user_file("permissions.yaml", Some("VESICLE_PERMISSIONS_FILE"))?,
            Self::Mcp => mcp_file()?,
            Self::Quality => user_file("quality.yaml", Some("VESICLE_QUALITY_FILE"))?,
            Self::Settings => user_file("settings.yaml", None)?,
            Self::Preferences => preferences_file()?,
        })
    }

    pub fn read(self) -> Result<Option<String>, ConfigError> {
        self.read_at(Path::new(&self.path()?))
    }

    pub(super) fn read_at(self, path: &Path) -> Result<Option<String>, ConfigError> {
        if matches!(self, Self::Preferences) {
            read_preferences(path)
        } else {
            read_text(path)
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Providers => "providers.yaml",
            Self::Env => ".env",
            Self::Permissions => "permissions.yaml",
            Self::Mcp => "mcp.yaml",
            Self::Quality => "quality.yaml",
            Self::Settings => "settings.yaml",
            Self::Preferences => "preferences.yaml (project)",
        }
    }
}

pub fn show_config(view: ConfigView) -> Result<String, ConfigError> {
    if matches!(view, ConfigView::Env) {
        return show_environment();
    }
    let label = view.label();
    let path = view.path()?;
    match view.read_at(Path::new(&path))? {
        Some(source) => Ok(format!("# {label} ({path})\n{source}\n")),
        None => Ok(format!("# {label}: not configured ({path})\n")),
    }
}
