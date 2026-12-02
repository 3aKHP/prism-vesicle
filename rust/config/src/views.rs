use std::path::Path;

use crate::{
    ConfigError,
    files::read_text,
    paths::{mcp_file, provider_file, user_file},
    project_preferences::{preferences_file, read_preferences},
    show_environment,
};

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
}

pub fn show_config(view: ConfigView) -> Result<String, ConfigError> {
    let (label, path) = match view {
        ConfigView::Providers => ("providers.yaml", provider_file()?),
        ConfigView::Env => return show_environment(),
        ConfigView::Permissions => (
            "permissions.yaml",
            user_file("permissions.yaml", Some("VESICLE_PERMISSIONS_FILE"))?,
        ),
        ConfigView::Mcp => ("mcp.yaml", mcp_file()?),
        ConfigView::Quality => (
            "quality.yaml",
            user_file("quality.yaml", Some("VESICLE_QUALITY_FILE"))?,
        ),
        ConfigView::Settings => ("settings.yaml", user_file("settings.yaml", None)?),
        ConfigView::Preferences => ("preferences.yaml (project)", preferences_file()?),
    };
    let source = if matches!(view, ConfigView::Preferences) {
        read_preferences(Path::new(&path))?
    } else {
        read_text(Path::new(&path))?
    };
    match source {
        Some(source) => Ok(format!("# {label} ({path})\n{source}\n")),
        None => Ok(format!("# {label}: not configured ({path})\n")),
    }
}
