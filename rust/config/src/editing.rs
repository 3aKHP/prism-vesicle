use std::path::Path;

use serde::Serialize;
use url::Url;

use crate::{
    ConfigError, Dotenv,
    dotenv::{PROXY_KEY, config_space, proxy_description, valid_key},
    files::{lock_directory, parent, read_text, write_secret},
    paths::environment_file,
};

pub enum EnvEdit<'a> {
    SetEmpty(&'a str),
    SetProxy(&'a str),
    Remove(&'a str),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvEditResult<'a> {
    pub ok: bool,
    pub operation: &'static str,
    pub key: &'a str,
    pub path: String,
    pub summary: String,
    pub restart_required: bool,
}

pub fn edit_environment(edit: EnvEdit<'_>) -> Result<EnvEditResult<'_>, ConfigError> {
    let (key, updated_value, operation) = match edit {
        EnvEdit::SetEmpty(PROXY_KEY) => return Err("config.use_proxy_command".into()),
        EnvEdit::SetEmpty(key) => (key, Some(""), "env-set-empty"),
        EnvEdit::SetProxy(value) => {
            let url = Url::parse(value).map_err(|_| "config.invalid_proxy")?;
            if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
                return Err("config.invalid_proxy".into());
            }
            if !url.username().is_empty() || url.password().is_some() {
                return Err("config.proxy_credentials".into());
            }
            (PROXY_KEY, Some(value), "env-set")
        }
        EnvEdit::Remove(key) => (key, None, "env-remove"),
    };
    if !valid_key(key) {
        return Err("config.invalid_env_key".into());
    }
    let path = environment_file()?;
    let target = Path::new(&path);
    let directory = parent(target)?;
    if updated_value.is_none() {
        let existing = read_text(target)?;
        let source = existing.as_deref().unwrap_or_default();
        if !source.lines().any(|line| assignment_key(line) == Some(key)) {
            return Ok(result(key, path, operation, false, source.is_empty(), None));
        }
    }
    let _lock = lock_directory(directory)?;
    let existing = read_text(target)?;
    let source = existing.as_deref().unwrap_or_default();
    if updated_value == Some("")
        && Dotenv::parse(source)?
            .file_value(key)
            .is_some_and(|value| !value.is_empty())
    {
        return Err("config.env_value_exists".into());
    }
    let updated = match updated_value {
        Some(value) => Some(set_assignment(source, key, value)),
        None => remove_assignments(source, key),
    };
    if let Some(updated) = &updated {
        write_secret(target, directory, existing.as_deref(), updated)?;
    }
    Ok(result(
        key,
        path,
        operation,
        updated.is_some(),
        source.is_empty(),
        updated_value,
    ))
}

fn assignment_key(line: &str) -> Option<&str> {
    let line = line.trim_start_matches(config_space);
    let line = line
        .strip_prefix("export")
        .filter(|rest| rest.starts_with(config_space))
        .map_or(line, |rest| rest.trim_start_matches(config_space));
    let (key, _) = line.split_once('=')?;
    let key = key.trim_end_matches(config_space);
    valid_key(key).then_some(key)
}

fn set_assignment(source: &str, key: &str, value: &str) -> String {
    let (bom, source) = split_bom(source);
    let scalar = if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_./:@+-=".contains(&byte))
    {
        value.to_owned()
    } else {
        serde_json::Value::String(value.into()).to_string()
    };
    let assignment = format!("{key}={scalar}");
    let mut lines = source.split_inclusive('\n').collect::<Vec<_>>();
    if let Some(index) = lines
        .iter()
        .rposition(|line| assignment_key(line) == Some(key))
    {
        let original = lines[index];
        let ending = match (original.ends_with("\r\n"), original.ends_with('\n')) {
            (true, _) => "\r\n",
            (_, true) => "\n",
            _ => "",
        };
        let replacement = format!("{assignment}{ending}");
        lines[index] = &replacement;
        return bom.to_owned() + &lines.concat();
    }
    let ending = if source
        .find('\n')
        .is_some_and(|index| source[..index].ends_with('\r'))
    {
        "\r\n"
    } else {
        "\n"
    };
    let separator = if source.is_empty() || source.ends_with('\n') {
        ""
    } else {
        ending
    };
    format!("{bom}{source}{separator}{assignment}{ending}")
}

fn remove_assignments(source: &str, key: &str) -> Option<String> {
    let (bom, source) = split_bom(source);
    let mut removed = false;
    let updated: String = source
        .split_inclusive('\n')
        .filter(|line| {
            let keep = assignment_key(line) != Some(key);
            removed |= !keep;
            keep
        })
        .collect();
    removed.then(|| bom.to_owned() + &updated)
}

fn split_bom(source: &str) -> (&str, &str) {
    source
        .strip_prefix('\u{feff}')
        .map_or(("", source), |text| ("\u{feff}", text))
}

fn result<'a>(
    key: &'a str,
    path: String,
    operation: &'static str,
    changed: bool,
    empty: bool,
    value: Option<&str>,
) -> EnvEditResult<'a> {
    let summary = match (changed, value) {
        (true, Some("")) => format!(
            "{key} created with empty value. Edit {path} and paste the value after the = sign, then restart Vesicle."
        ),
        (true, Some(value)) => format!(
            "Proxy set to {}. Restart Vesicle to apply.",
            proxy_description(value)
        ),
        (true, None) => format!("{key} removed. Restart Vesicle to apply."),
        (false, _) if empty => format!("{key} was not set (no .env file)."),
        (false, _) => format!("{key} was not set in .env."),
    };
    EnvEditResult {
        ok: true,
        operation,
        key,
        path,
        summary,
        restart_required: changed,
    }
}
