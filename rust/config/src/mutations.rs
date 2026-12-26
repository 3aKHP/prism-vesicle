use std::path::Path;

use serde::Serialize;
use url::Url;

use crate::{
    ConfigError, ConfigView, ProviderRegistry,
    dotenv::{config_space, valid_key, without_comment},
    files::{lock_directory, parent, publish_text, read_for_edit, remove_text},
    flat,
    project_preferences::pin_write_directory,
    source::{Entry, entries, significant_lines, yaml_field},
};

mod mcp_entry;
mod registry;
mod transaction;

pub use mcp_entry::{add_mcp, remove_mcp};
pub use registry::{add_model, add_provider, remove_model, remove_provider};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetResult<'a> {
    ok: bool,
    operation: &'static str,
    file: &'a str,
    key: &'a str,
    value: &'a str,
    path: String,
    restart_required: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnsetResult<'a> {
    ok: bool,
    operation: &'static str,
    file: &'a str,
    key: &'a str,
    path: String,
    removed: bool,
    restart_required: bool,
}

pub fn set_config<'a>(
    file: &'a str,
    key: &'a str,
    value: &'a str,
) -> Result<SetResult<'a>, ConfigError> {
    let view = set_view(file, key)?;
    if value.is_empty() || value.contains(['\r', '\n', '\0']) || !valid_input(view, key, value) {
        return Err("config.invalid_value".into());
    }
    let path = view.path()?;
    let pinned = matches!(view, ConfigView::Preferences)
        .then(|| pin_write_directory(Path::new(&path)))
        .transpose()?;
    let resolved = pinned.as_ref().map_or_else(
        || Path::new(&path).to_owned(),
        |held| held.path.join("preferences.yaml"),
    );
    let target = resolved.as_path();
    let directory = parent(target)?;
    let _lock = lock_directory(directory)?;
    let original = read_for_edit(target)?;
    let candidate = match view {
        ConfigView::Providers => edit_provider(
            original.as_deref().ok_or("config.providers_missing")?,
            key,
            value,
        )
        .and_then(|candidate| {
            crate::Dotenv::load()?;
            Ok(candidate)
        })?,
        _ => {
            if let Some(original) = &original {
                validate_flat(view, original)?;
            }
            let default = match view {
                ConfigView::Permissions => {
                    "version: 1\ndefaultMode: MOMENTUM\nshellExec: false\nshellInterpreter: auto\n"
                }
                ConfigView::Quality => "version: 2\nmode: off\n",
                _ => "version: 1\n",
            };
            let source = original.as_deref().unwrap_or(default);
            let value = if matches!(view, ConfigView::Permissions) && key == "defaultMode" {
                value.to_uppercase()
            } else {
                value.to_owned()
            };
            let strip = if matches!(view, ConfigView::Preferences) {
                without_comment
            } else {
                flat::strip_after_space
            };
            let mut candidate = update_flat_field(source, key, &value, strip);
            if matches!(view, ConfigView::Quality) {
                candidate = update_flat_field(&candidate, "version", "2", strip);
            }
            validate_flat(view, &candidate)?;
            candidate
        }
    };
    publish_text(target, directory, original.as_deref(), &candidate, false)?;
    Ok(SetResult {
        ok: true,
        operation: "set",
        file,
        key,
        value,
        path,
        restart_required: !matches!(view, ConfigView::Preferences),
    })
}

pub fn unset_config<'a>(file: &'a str, key: &'a str) -> Result<UnsetResult<'a>, ConfigError> {
    let view = set_view(file, key)?;
    if !matches!(view, ConfigView::Preferences | ConfigView::Settings) {
        return Err("config.unsupported_unset".into());
    }
    let path = view.path()?;
    unset_at(view, file, key, &path)
}

/// Set a project preference field inside `<project_root>/.vesicle/preferences.yaml`.
pub fn set_project_preference_at<'a>(
    project_root: &Path,
    key: &'a str,
    value: &'a str,
) -> Result<SetResult<'a>, ConfigError> {
    let view = set_view("preferences", key)?;
    if value.is_empty() || value.contains(['\r', '\n', '\0']) || !valid_input(view, key, value) {
        return Err("config.invalid_value".into());
    }
    let pref_path = project_root.join(".vesicle").join("preferences.yaml");
    let path = pref_path
        .into_os_string()
        .into_string()
        .map_err(|_| ConfigError::from("config.non_unicode_path"))?;
    let pinned = pin_write_directory(Path::new(&path))?;
    let resolved = pinned.path.join("preferences.yaml");
    let target = resolved.as_path();
    let directory = parent(target)?;
    let _lock = lock_directory(directory)?;
    let original = read_for_edit(target)?;
    if let Some(original) = &original {
        validate_flat(view, original)?;
    }
    let source = original.as_deref().unwrap_or("version: 1\n");
    let candidate = update_flat_field(source, key, value, without_comment);
    validate_flat(view, &candidate)?;
    publish_text(target, directory, original.as_deref(), &candidate, false)?;
    Ok(SetResult {
        ok: true,
        operation: "set",
        file: "preferences",
        key,
        value,
        path,
        restart_required: false,
    })
}

/// Unset a project preference field inside `<project_root>/.vesicle/preferences.yaml`.
pub fn unset_project_preference_at<'a>(
    project_root: &Path,
    key: &'a str,
) -> Result<UnsetResult<'a>, ConfigError> {
    let view = set_view("preferences", key)?;
    let pref_path = project_root.join(".vesicle").join("preferences.yaml");
    let path = pref_path
        .into_os_string()
        .into_string()
        .map_err(|_| ConfigError::from("config.non_unicode_path"))?;
    unset_at(view, "preferences", key, &path)
}

fn unset_at<'a>(
    view: ConfigView,
    file: &'a str,
    key: &'a str,
    path: &str,
) -> Result<UnsetResult<'a>, ConfigError> {
    let target = Path::new(path);
    let mut removed = false;
    if let Some(original) = view.read_at(target)? {
        validate_flat(view, &original)?;
        if owns_value(view, &original, key) {
            let pinned = matches!(view, ConfigView::Preferences)
                .then(|| pin_write_directory(target))
                .transpose()?;
            let resolved = pinned.as_ref().map_or_else(
                || target.to_owned(),
                |held| held.path.join("preferences.yaml"),
            );
            let target = resolved.as_path();
            let directory = parent(target)?;
            let _lock = lock_directory(directory)?;
            if let Some(current) = read_for_edit(target)? {
                validate_flat(view, &current)?;
                if owns_value(view, &current, key) {
                    let updated = remove_flat_field(&current, key);
                    if has_remaining_content(&updated) {
                        validate_flat(view, &updated)?;
                        publish_text(target, directory, Some(&current), &updated, false)?;
                    } else {
                        remove_text(target, &current)?;
                    }
                    removed = true;
                }
            }
        }
    }
    Ok(UnsetResult {
        ok: true,
        operation: "unset",
        file,
        key,
        path: path.to_owned(),
        removed,
        restart_required: removed && matches!(view, ConfigView::Settings),
    })
}

fn set_view(file: &str, key: &str) -> Result<ConfigView, ConfigError> {
    let view = ConfigView::from_target(file).ok_or("config.unsupported_set_file")?;
    let allowed = match view {
        ConfigView::Permissions => matches!(key, "defaultMode" | "shellExec" | "shellInterpreter"),
        ConfigView::Preferences => matches!(
            key,
            "theme" | "mcpOutputPersistence" | "mcpOutputAutoTruncate"
        ),
        ConfigView::Quality => key == "mode",
        ConfigView::Settings => matches!(key, "editor" | "sessionTitle" | "language"),
        ConfigView::Providers => {
            matches!(key, "default.provider" | "default.model") || key.starts_with("providers.")
        }
        _ => false,
    };
    if allowed {
        Ok(view)
    } else {
        Err("config.unsupported_key".into())
    }
}

fn validate_flat(view: ConfigView, source: &str) -> Result<(), ConfigError> {
    match view {
        ConfigView::Permissions => flat::permissions(source),
        ConfigView::Preferences => flat::preferences(source),
        ConfigView::Quality => flat::quality(source),
        ConfigView::Settings => flat::settings(source),
        _ => return Err("config.unsupported_set_file".into()),
    }
    .map(drop)
}

fn valid_input(view: ConfigView, key: &str, value: &str) -> bool {
    match (view, key) {
        (ConfigView::Permissions, "defaultMode") => {
            matches!(
                value.to_uppercase().as_str(),
                "MANUAL" | "INERTIA" | "MOMENTUM"
            )
        }
        (ConfigView::Permissions, "shellInterpreter") => flat::SHELLS.contains(&value),
        (ConfigView::Permissions, "shellExec")
        | (ConfigView::Preferences, "mcpOutputPersistence" | "mcpOutputAutoTruncate") => {
            matches!(value, "true" | "false")
        }
        (ConfigView::Preferences, "theme") => {
            matches!(value, "dark" | "light" | "default" | "auto")
        }
        (ConfigView::Quality, "mode") => matches!(value, "off" | "observe" | "rewrite"),
        (ConfigView::Settings, "sessionTitle") => matches!(value, "auto" | "off"),
        (ConfigView::Settings, "language") => matches!(value, "en" | "zh-CN"),
        _ => true,
    }
}

pub(super) fn yaml_scalar(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_./:@+$\x7b\x7d-".contains(&byte))
    {
        value.into()
    } else {
        serde_json::Value::String(value.into()).to_string()
    }
}

pub(super) fn set_flat_field(source: &str, key: &str, value: &str) -> String {
    let line = format!("{key}: {value}");
    let fields = significant_lines(source);
    match fields.iter().rfind(|field| {
        field.indent == 0 && yaml_field(field.text).is_some_and(|(name, _)| name == key)
    }) {
        Some(field) => replace_line(source, field.number - 1, &line, without_comment),
        None => insert_line(source, source.split_inclusive('\n').count(), &line),
    }
}

fn update_flat_field(source: &str, key: &str, value: &str, strip: fn(&str) -> &str) -> String {
    let line = format!("{key}: {value}");
    let fields = significant_lines(source);
    if let Some(field) = fields
        .iter()
        .rfind(|field| yaml_field(field.text).is_some_and(|(name, _)| name == key))
    {
        replace_line(source, field.number - 1, &line, strip)
    } else {
        insert_line(source, source.split_inclusive('\n').count(), &line)
    }
}

fn owns_value(view: ConfigView, source: &str, key: &str) -> bool {
    significant_lines(source)
        .iter()
        .rev()
        .find_map(|line| {
            yaml_field(line.text)
                .filter(|(name, _)| *name == key)
                .map(|(_, value)| value)
        })
        .is_some_and(|value| {
            !value.is_empty()
                && (!matches!(view, ConfigView::Preferences) || key == "theme" || value == "true")
        })
}

fn remove_flat_field(source: &str, key: &str) -> String {
    source
        .split_inclusive('\n')
        .filter(|line| yaml_field(without_comment(line)).is_none_or(|(name, _)| name != key))
        .collect()
}

fn has_remaining_content(source: &str) -> bool {
    source.lines().any(|line| {
        let line = line.trim_matches(config_space);
        !line.is_empty() && yaml_field(line).is_none_or(|(key, _)| key != "version")
    })
}

fn edit_provider(source: &str, key: &str, value: &str) -> Result<String, ConfigError> {
    let registry = ProviderRegistry::parse(source)?;
    let candidate = match key {
        "default.provider" => {
            let provider = registry
                .providers
                .iter()
                .find(|profile| profile.id == value)
                .ok_or("config.unknown_provider")?;
            let keep = provider
                .models
                .iter()
                .any(|model| model.id == registry.default_model);
            let selected = provider.default_model.as_deref().unwrap_or_else(|| {
                if keep {
                    &registry.default_model
                } else {
                    &provider.models[0].id
                }
            });
            let source = provider_field(source, None, "provider", value)?;
            provider_field(&source, None, "model", selected)?
        }
        "default.model" => provider_field(source, None, "model", value)?,
        _ => {
            let (id, field) = key
                .strip_prefix("providers.")
                .and_then(|tail| tail.split_once('.'))
                .ok_or("config.unsupported_key")?;
            if id.is_empty()
                || !id
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
                || id.starts_with('-')
                || id.ends_with('-')
            {
                return Err("config.unsupported_key".into());
            }
            if !matches!(
                field,
                "protocol"
                    | "baseUrl"
                    | "apiKeyEnv"
                    | "authMethod"
                    | "responsesProfile"
                    | "responsesTransport"
                    | "userAgent"
                    | "defaultModel"
            ) {
                return Err("config.unsupported_key".into());
            }
            let value = if field == "baseUrl" {
                let url = Url::parse(value).map_err(|_| "config.invalid_provider_url")?;
                if !matches!(url.scheme(), "http" | "https")
                    || !url.username().is_empty()
                    || url.password().is_some()
                {
                    return Err("config.invalid_provider_url".into());
                }
                value.trim_end_matches('/')
            } else {
                if field == "apiKeyEnv" && !valid_key(value) {
                    return Err("config.invalid_env_key".into());
                }
                value
            };
            let candidate = provider_field(source, Some(id), field, value)?;
            if field == "defaultModel" && registry.default_provider == id {
                provider_field(&candidate, None, "model", value)?
            } else {
                candidate
            }
        }
    };
    ProviderRegistry::parse(&candidate)?;
    Ok(candidate)
}

fn provider_field(
    source: &str,
    provider: Option<&str>,
    key: &str,
    value: &str,
) -> Result<String, ConfigError> {
    let lines = significant_lines(source);
    let section_name = if provider.is_some() {
        "providers:"
    } else {
        "default:"
    };
    let section = entries(&lines, 0)?
        .into_iter()
        .find(|entry| entry.line.text == section_name)
        .ok_or("config.default_missing")?;
    let (owner, indent) = if let Some(id) = provider {
        let owner = entries(section.body, 2)?
            .into_iter()
            .find(|entry| entry.header().ok() == Some(id))
            .ok_or("config.unknown_provider")?;
        (owner, 4)
    } else {
        (section, 2)
    };
    let line = format!("{}{key}: {}", " ".repeat(indent), yaml_scalar(value));
    let children = entries(owner.body, indent)?;
    if let Some(item) = children
        .iter()
        .find(|item| yaml_field(item.line.text).is_some_and(|(name, _)| name == key))
    {
        return Ok(replace_line(
            source,
            item.line.number - 1,
            &line,
            without_comment,
        ));
    }
    let before_models = children
        .iter()
        .find(|item| item.line.text == "models:")
        .map(|item| item.line.number - 1);
    let boundary = before_models.map_or_else(
        || after_owned_notes(source, &owner),
        |index| {
            let comments = source
                .split_inclusive('\n')
                .take(index)
                .map(|line| line.trim_end_matches(['\r', '\n']))
                .collect::<Vec<_>>();
            let before = comments
                .iter()
                .rev()
                .take_while(|line| {
                    line.strip_prefix("    ")
                        .is_some_and(|text| text.starts_with('#'))
                })
                .count();
            let start = index - before;
            if comments[start..].iter().any(|line| {
                line.trim()
                    .trim_start_matches('#')
                    .trim_start()
                    .strip_prefix(key)
                    .is_some_and(|tail| tail.starts_with(':'))
            }) {
                index
            } else {
                start
            }
        },
    );
    Ok(insert_line(source, boundary, &line))
}

pub(super) fn after_owner(owner: &Entry<'_>) -> usize {
    owner
        .body
        .last()
        .map_or(owner.line.number, |line| line.number)
}

pub(super) fn after_owned_notes(source: &str, owner: &Entry<'_>) -> usize {
    let end = after_owner(owner);
    source
        .split_inclusive('\n')
        .enumerate()
        .skip(end)
        .take_while(|(_, line)| without_comment(line).trim_matches(config_space).is_empty())
        .filter(|(_, line)| !line.trim_matches(config_space).is_empty())
        .last()
        .map_or(end, |(index, _)| index + 1)
}

fn replace_line(source: &str, index: usize, line: &str, strip: fn(&str) -> &str) -> String {
    let mut lines: Vec<_> = source.split_inclusive('\n').map(str::to_owned).collect();
    let original = &lines[index];
    let ending = match (original.ends_with("\r\n"), original.ends_with('\n')) {
        (true, _) => "\r\n",
        (_, true) => "\n",
        _ => "",
    };
    let bom = if original.starts_with('\u{feff}') {
        "\u{feff}"
    } else {
        ""
    };
    let raw = original.trim_end_matches(['\r', '\n']);
    let meaningful = strip(raw);
    let comment = if meaningful.len() == raw.len() {
        ""
    } else {
        &raw[meaningful.trim_end_matches(config_space).len()..]
    };
    lines[index] = format!("{bom}{line}{comment}{ending}");
    lines.concat()
}

pub(super) fn insert_line(source: &str, index: usize, line: &str) -> String {
    insert_block(source, index, &[line.to_owned()])
}

pub(super) fn insert_block(source: &str, index: usize, block: &[String]) -> String {
    let ending = if source
        .find('\n')
        .is_some_and(|index| source[..index].ends_with('\r'))
    {
        "\r\n"
    } else {
        "\n"
    };
    let mut lines: Vec<_> = source.split_inclusive('\n').map(str::to_owned).collect();
    let predecessor = index
        .checked_sub(1)
        .and_then(|previous| lines.get_mut(previous));
    if let Some(previous) = predecessor
        && !previous.ends_with('\n')
    {
        previous.push_str(ending);
    }
    lines.insert(index, format!("{}{ending}", block.join(ending)));
    lines.concat()
}

pub(super) fn remove_owner(source: &str, owner: &Entry<'_>) -> String {
    let end = after_owner(owner);
    source
        .split_inclusive('\n')
        .enumerate()
        .filter_map(|(index, line)| {
            let row = index + 1;
            let outside = row < owner.line.number || row > end;
            let sibling_note = row > owner.line.number
                && without_comment(line).trim_matches(config_space).is_empty()
                && line.bytes().take_while(|byte| *byte == b' ').count() <= owner.line.indent;
            (outside || sibling_note).then_some(line)
        })
        .collect()
}
