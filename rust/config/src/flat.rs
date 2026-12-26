use std::{collections::BTreeMap, env, path::Path, path::PathBuf};

use crate::{
    ConfigError,
    dotenv::{config_space, unquote, without_comment},
};

type Fields<'a> = BTreeMap<&'a str, String>;

pub(super) const SHELLS: [&str; 10] = [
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

pub(super) fn permissions(source: &str) -> Result<String, ConfigError> {
    let settings = read_permissions(source)?;
    let availability = if settings.available {
        String::new()
    } else {
        format!(" (runtime unavailable: {})", settings.shell_interpreter)
    };
    Ok(format!(
        "defaultMode={}, shellExec={}, shellInterpreter={}{availability}",
        settings.mode, settings.shell_exec, settings.shell_interpreter
    ))
}

pub struct PermissionSettings {
    pub mode: String,
    pub shell_exec: bool,
    pub shell_interpreter: String,
    pub available: bool,
    pub exists: bool,
}

pub fn permission_settings() -> Result<PermissionSettings, ConfigError> {
    use crate::ConfigView::Permissions;
    permission_settings_from_path(Path::new(&Permissions.path()?))
}

pub fn permission_settings_at(user_config_dir: &Path) -> Result<PermissionSettings, ConfigError> {
    permission_settings_from_path(&user_config_dir.join("permissions.yaml"))
}

fn permission_settings_from_path(path: &Path) -> Result<PermissionSettings, ConfigError> {
    use crate::ConfigView::Permissions;
    match Permissions.read_at(path)? {
        Some(source) => read_permissions(&source),
        None => Ok(PermissionSettings {
            mode: "MOMENTUM".into(),
            shell_exec: false,
            shell_interpreter: "auto".into(),
            available: shell_available("auto"),
            exists: false,
        }),
    }
}

fn read_permissions(source: &str) -> Result<PermissionSettings, ConfigError> {
    let fields = read_fields(source, false, false)?;
    known(
        &fields,
        &["version", "defaultMode", "shellExec", "shellInterpreter"],
    )?;
    version(&fields, &["1"], false)?;
    let mode = get(&fields, "defaultMode")
        .unwrap_or("MOMENTUM")
        .to_uppercase();
    if !matches!(mode.as_str(), "MANUAL" | "INERTIA" | "MOMENTUM") {
        return Err("config.invalid_permission_mode".into());
    }
    let shell = get(&fields, "shellExec").unwrap_or("false");
    if !matches!(shell, "true" | "false") {
        return Err("config.invalid_shell_exec".into());
    }
    let interpreter = get(&fields, "shellInterpreter").unwrap_or("auto");
    if !SHELLS.contains(&interpreter) {
        return Err("config.invalid_shell_interpreter".into());
    }
    Ok(PermissionSettings {
        mode,
        shell_exec: shell == "true",
        shell_interpreter: interpreter.into(),
        available: shell_available(interpreter),
        exists: true,
    })
}

fn on_path(name: &str) -> Option<PathBuf> {
    env::var_os("PATH").and_then(|paths| {
        env::split_paths(&paths)
            .map(|directory| directory.join(name))
            .find(|path| executable(path))
    })
}

fn executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    return rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok();
    #[cfg(not(unix))]
    true
}

#[cfg(not(windows))]
fn shell_available(interpreter: &str) -> bool {
    match interpreter {
        "auto" | "posix-sh" => Path::new("/bin/sh").is_file(),
        "bash" | "zsh" | "fish" => {
            on_path(interpreter).is_some()
                || Path::new("/bin").join(interpreter).is_file()
                || Path::new("/usr/bin").join(interpreter).is_file()
        }
        "nushell" => {
            on_path("nu").is_some()
                || ["/usr/bin/nu", "/usr/local/bin/nu"]
                    .iter()
                    .any(|path| Path::new(path).is_file())
                || env::var_os("HOME")
                    .is_some_and(|home| Path::new(&home).join(".cargo/bin/nu").is_file())
        }
        _ => false,
    }
}

#[cfg(windows)]
fn shell_available(interpreter: &str) -> bool {
    let system = env::var_os("SystemRoot")
        .or_else(|| env::var_os("WINDIR"))
        .unwrap_or_else(|| r"C:\Windows".into());
    let system = Path::new(&system);
    let programs = env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
    let programs = Path::new(&programs);
    match interpreter {
        "auto" => shell_available("powershell-7") || shell_available("windows-powershell-5.1"),
        "powershell-7" => {
            programs.join("PowerShell/7/pwsh.exe").is_file() || on_path("pwsh.exe").is_some()
        }
        "windows-powershell-5.1" => {
            system
                .join("System32/WindowsPowerShell/v1.0/powershell.exe")
                .is_file()
                || on_path("powershell.exe").is_some()
        }
        "cmd" => {
            system.join("System32/cmd.exe").is_file()
                || env::var_os("ComSpec").is_some_and(|path| Path::new(&path).is_file())
                || on_path("cmd.exe").is_some()
        }
        "git-bash" => [
            Some(programs.join("Git/bin/bash.exe")),
            on_path("git.exe")
                .and_then(|p| p.parent()?.parent().map(|root| root.join("bin/bash.exe"))),
            on_path("bash.exe"),
        ]
        .into_iter()
        .flatten()
        .any(|bash| {
            bash.is_file()
                && bash.parent().is_some_and(|bin| {
                    bin.file_name()
                        .is_some_and(|part| part.eq_ignore_ascii_case("bin"))
                        && bin.parent().is_some_and(|parent| {
                            let root = if parent
                                .file_name()
                                .is_some_and(|part| part.eq_ignore_ascii_case("usr"))
                            {
                                parent.parent().unwrap_or(parent)
                            } else {
                                parent
                            };
                            root.join("cmd/git.exe").is_file()
                        })
                })
        }),
        "nushell" => {
            on_path("nu.exe").is_some()
                || env::var_os("USERPROFILE")
                    .or_else(|| env::var_os("HOME"))
                    .is_some_and(|home| Path::new(&home).join(".cargo/bin/nu.exe").is_file())
        }
        _ => false,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserSettings {
    pub editor: Option<String>,
    pub session_title: String,
    pub language: Option<String>,
}

impl Default for UserSettings {
    fn default() -> Self {
        Self {
            editor: None,
            session_title: "auto".into(),
            language: None,
        }
    }
}

pub fn user_settings() -> Result<UserSettings, ConfigError> {
    use crate::ConfigView::Settings;
    user_settings_from_path(Path::new(&Settings.path()?))
}

pub fn user_settings_at(user_config_dir: &Path) -> Result<UserSettings, ConfigError> {
    user_settings_from_path(&user_config_dir.join("settings.yaml"))
}

fn user_settings_from_path(path: &Path) -> Result<UserSettings, ConfigError> {
    match crate::ConfigView::Settings.read_at(path)? {
        Some(source) => read_user_settings(&source),
        None => Ok(UserSettings::default()),
    }
}

pub fn read_user_settings(source: &str) -> Result<UserSettings, ConfigError> {
    let fields = read_fields(source, false, false)?;
    version(&fields, &["1"], true)?;
    let title = get(&fields, "sessionTitle").unwrap_or("auto");
    if !matches!(title, "auto" | "off") {
        return Err("config.invalid_session_title".into());
    }
    let editor = get(&fields, "editor")
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let language = match get(&fields, "language").filter(|value| !value.is_empty()) {
        None => None,
        Some(value @ ("en" | "zh-CN")) => Some(value.to_owned()),
        Some(_) => return Err("config.invalid_language".into()),
    };
    Ok(UserSettings {
        editor,
        session_title: title.into(),
        language,
    })
}

pub(super) fn settings(source: &str) -> Result<String, ConfigError> {
    let parsed = read_user_settings(source)?;
    let prefix = parsed
        .editor
        .as_deref()
        .map_or_else(String::new, |editor| format!("editor={editor}, "));
    let suffix = parsed
        .language
        .as_deref()
        .map_or_else(String::new, |language| format!(", language={language}"));
    Ok(format!(
        "{prefix}sessionTitle={}{suffix}",
        parsed.session_title
    ))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectPreferences {
    pub theme: Option<String>,
    pub mcp_output_persistence: bool,
    pub mcp_output_auto_truncate: bool,
}

pub fn read_project_preferences(source: &str) -> Result<ProjectPreferences, ConfigError> {
    let fields = read_fields(source, true, true)?;
    known(
        &fields,
        &[
            "version",
            "theme",
            "mcpOutputPersistence",
            "mcpOutputAutoTruncate",
        ],
    )?;
    version(&fields, &["1"], false)?;
    let theme = match get(&fields, "theme") {
        None => None,
        Some(value @ ("dark" | "light" | "default" | "auto")) => Some(value.to_owned()),
        Some(_) => return Err("config.invalid_theme".into()),
    };
    let parse_bool = |key: &str| match get(&fields, key) {
        None | Some("false") => Ok(false),
        Some("true") => Ok(true),
        _ => Err(ConfigError::from("config.invalid_preference_boolean")),
    };
    Ok(ProjectPreferences {
        theme,
        mcp_output_persistence: parse_bool("mcpOutputPersistence")?,
        mcp_output_auto_truncate: parse_bool("mcpOutputAutoTruncate")?,
    })
}

pub fn project_preferences_at(project_root: &Path) -> Result<ProjectPreferences, ConfigError> {
    let Some(source) = crate::project_preferences::read_preferences_in(project_root)? else {
        return Ok(ProjectPreferences::default());
    };
    read_project_preferences(&source)
}

pub(super) fn preferences(source: &str) -> Result<String, ConfigError> {
    let parsed = read_project_preferences(source)?;
    let mut summary = Vec::new();
    if let Some(theme) = parsed.theme {
        summary.push(format!("theme={theme}"));
    }
    if parsed.mcp_output_persistence {
        summary.push("mcpOutputPersistence=true".into());
    }
    if parsed.mcp_output_auto_truncate {
        summary.push("mcpOutputAutoTruncate=true".into());
    }
    if summary.is_empty() {
        Ok("not configured".into())
    } else {
        Ok(summary.join(", "))
    }
}

pub(super) fn quality(source: &str) -> Result<String, ConfigError> {
    let parsed =
        crate::quality::parse_experimental_quality_settings(source, Path::new("quality.yaml"))?;
    Ok(format!("mode={}", parsed.mode.as_str()))
}

pub(super) fn quality_provider(source: &str) -> Result<Option<String>, ConfigError> {
    let parsed =
        crate::quality::parse_experimental_quality_settings(source, Path::new("quality.yaml"))?;
    Ok(parsed.provider_alias)
}

fn get<'a>(fields: &'a Fields<'_>, key: &str) -> Option<&'a str> {
    fields.get(key).map(String::as_str)
}

fn version(fields: &Fields<'_>, accepted: &[&str], optional: bool) -> Result<(), ConfigError> {
    if get(fields, "version").map_or(optional, |value| accepted.contains(&value)) {
        Ok(())
    } else {
        Err("config.unsupported_version".into())
    }
}

fn known(fields: &Fields<'_>, accepted: &[&str]) -> Result<(), ConfigError> {
    if fields.keys().all(|key| accepted.contains(key)) {
        Ok(())
    } else {
        Err("config.unknown_field".into())
    }
}

fn read_fields(source: &str, unique: bool, yaml_quotes: bool) -> Result<Fields<'_>, ConfigError> {
    let mut fields = BTreeMap::new();
    for (index, raw) in source.split('\n').enumerate() {
        let raw = if yaml_quotes {
            without_comment(raw)
        } else {
            strip_after_space(raw)
        };
        let line = raw.trim_matches(config_space);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let error = |code| ConfigError {
            code,
            line: Some(index + 1),
        };
        let (key, value) = line
            .split_once(':')
            .ok_or_else(|| error("config.invalid_field"))?;
        let key = key.trim_matches(config_space);
        if key.is_empty() {
            return Err(error("config.invalid_field"));
        }
        let value = value.trim_matches(config_space);
        let value = if yaml_quotes {
            unquote(value)
        } else {
            ['"', '\'']
                .into_iter()
                .find_map(|quote| value.strip_prefix(quote)?.strip_suffix(quote))
                .unwrap_or(value)
                .to_owned()
        };
        if fields.insert(key, value).is_some() && unique {
            return Err(error("config.duplicate_field"));
        }
    }
    Ok(fields)
}

pub(super) fn strip_after_space(line: &str) -> &str {
    let mut previous_space = false;
    for (index, ch) in line.char_indices() {
        if ch == '#' && previous_space {
            return &line[..index];
        }
        previous_space = config_space(ch);
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn user_settings_parses_optional_language_and_keeps_summary_compatible() {
        let legacy = "version: 1\neditor: code --wait\nsessionTitle: off\n";
        let parsed = read_user_settings(legacy).expect("legacy settings valid");
        assert_eq!(
            parsed,
            UserSettings {
                editor: Some("code --wait".into()),
                session_title: "off".into(),
                language: None,
            }
        );
        assert_eq!(
            settings(legacy).unwrap(),
            "editor=code --wait, sessionTitle=off"
        );

        let localized = "version: 1\nsessionTitle: auto\nlanguage: zh-CN\n";
        let parsed = read_user_settings(localized).expect("localized settings valid");
        assert_eq!(parsed.language.as_deref(), Some("zh-CN"));
        assert_eq!(
            settings(localized).unwrap(),
            "sessionTitle=auto, language=zh-CN"
        );

        let err = read_user_settings("version: 1\nlanguage: fr-FR\n").unwrap_err();
        assert_eq!(err.code, "config.invalid_language");

        let cfg_dir = tempfile::TempDir::new().unwrap();
        assert_eq!(
            user_settings_at(cfg_dir.path()).unwrap().session_title,
            "auto"
        );
        fs::write(
            cfg_dir.path().join("settings.yaml"),
            "version: 1\nsessionTitle: off\n",
        )
        .unwrap();
        assert_eq!(
            user_settings_at(cfg_dir.path()).unwrap().session_title,
            "off"
        );
    }

    #[test]
    fn project_preferences_reads_and_validates_theme() {
        let dir = tempfile::TempDir::new().unwrap();
        assert_eq!(
            project_preferences_at(dir.path()).unwrap(),
            ProjectPreferences::default()
        );

        let vesicle_dir = dir.path().join(".vesicle");
        fs::create_dir_all(&vesicle_dir).unwrap();
        fs::write(
            vesicle_dir.join("preferences.yaml"),
            "version: 1\ntheme: auto\nmcpOutputPersistence: true\n",
        )
        .unwrap();
        assert_eq!(
            project_preferences_at(dir.path()).unwrap(),
            ProjectPreferences {
                theme: Some("auto".into()),
                mcp_output_persistence: true,
                mcp_output_auto_truncate: false,
            }
        );

        fs::write(
            vesicle_dir.join("preferences.yaml"),
            "version: 1\ntheme: neon\n",
        )
        .unwrap();
        assert_eq!(
            project_preferences_at(dir.path()).unwrap_err().code,
            "config.invalid_theme"
        );
    }
}
