use std::{env, fs, io, path::Path};

use crate::{
    ConfigError,
    files::read_text,
    paths::{environment_file, mcp_file, provider_file, user_file},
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

    pub(super) fn path(self) -> Result<String, ConfigError> {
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
    match read_text(Path::new(&path))? {
        Some(source) => Ok(format!("# {label} ({path})\n{source}\n")),
        None => Ok(format!("# {label}: not configured ({path})\n")),
    }
}

pub(super) fn preferences_file() -> Result<String, ConfigError> {
    let folder = env::current_dir()
        .map_err(|_| "config.project_unavailable")?
        .join(".vesicle");
    let file = folder.join("preferences.yaml");
    for path in [&folder, &file] {
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if metadata.file_attributes() & 0x400 != 0 {
                        return Err("config.preferences_redirected".into());
                    }
                }
                if metadata.file_type().is_symlink() {
                    return Err("config.preferences_redirected".into());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(_) => return Err("config.read_failed".into()),
        }
    }
    file.into_os_string()
        .into_string()
        .map_err(|_| "config.non_unicode_path".into())
}
