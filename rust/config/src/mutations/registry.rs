use std::path::Path;

use serde_json::{Map, Value, json};
use url::Url;

use crate::{
    ConfigError, ConfigView, ProviderRegistry,
    dotenv::{config_space, valid_key},
    flat,
    paths::{environment_file, provider_file},
    providers::model::read_model,
    source::{Entry, Line, entries, significant_lines},
};

use super::{
    after_owned_notes, insert_block, remove_owner, transaction::EditTransaction, yaml_scalar,
};

type Object = Map<String, Value>;
const INVALID: &str = "config.invalid_entry";

pub fn add_provider(input: &str) -> Result<Value, ConfigError> {
    let source = object(input)?;
    let id = string(source.get("id"))?;
    if !provider_id(id) {
        return Err("config.invalid_provider_id".into());
    }
    let base = string(source.get("baseUrl"))?;
    http_url(base)?;
    let key = string(source.get("apiKeyEnv"))?;
    if !valid_key(key) {
        return Err("config.invalid_env_key".into());
    }
    let models = source
        .get("models")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
        .ok_or(INVALID)?;
    let mut block = vec![
        format!("  {id}:"),
        format!(
            "    protocol: {}",
            yaml_scalar(string(source.get("protocol"))?)
        ),
        format!("    baseUrl: {}", yaml_scalar(base.trim_end_matches('/'))),
        format!("    apiKeyEnv: {key}"),
    ];
    for field in [
        "authMethod",
        "userAgent",
        "responsesProfile",
        "responsesTransport",
        "defaultModel",
    ] {
        if let Some(value) = source.get(field).filter(|value| !value.is_null()) {
            let value = value.as_str().ok_or(INVALID)?.trim_matches(config_space);
            if !value.is_empty() {
                block.push(format!("    {field}: {}", yaml_scalar(value)));
            }
        }
    }
    if source.contains_key("apiKey") {
        return Err("config.secret_in_registry".into());
    }
    block.push("    models:".into());
    for model in models {
        let id = model
            .as_str()
            .or_else(|| model.get("id").and_then(Value::as_str))
            .ok_or(INVALID)?;
        nonempty(id)?;
        block.push(format!("      - {}", bare_model(id)));
    }
    let edit = open()?;
    let original = original(&edit)?;
    let registry = ProviderRegistry::parse(original)?;
    if registry.providers.iter().any(|provider| provider.id == id) {
        return Err("config.duplicate_provider".into());
    }
    let lines = significant_lines(original);
    let providers = section(&lines, "providers:")?;
    let candidate = insert_block(original, after_owned_notes(original, &providers), &block);
    ProviderRegistry::parse(&candidate)?;
    let old_env = edit.environment()?;
    let existing = old_env.file_value(key).is_some();
    let slots = [key];
    let updated = (!existing).then(|| edit.with_slots(&slots));
    edit.publish(&candidate, updated.as_deref())?;
    let introduction = format!("Provider \"{id}\" added with {} model(s). ", models.len());
    let guidance = if existing {
        format!(
            "{key} already has a value in .env — no changes made to it. Restart Vesicle to use the new provider."
        )
    } else {
        format!(
            "{key} created in .env with empty value — edit {} and paste your API key, then restart Vesicle.",
            edit.environment.path
        )
    };
    Ok(json!({
        "ok": true, "operation": "add-provider", "providerId": id, "apiKeyEnv": key,
        "path": edit.config.path, "envPath": edit.environment.path,
        "summary": introduction + &guidance, "restartRequired": true,
    }))
}

pub fn add_model(provider: &str, input: &str) -> Result<Value, ConfigError> {
    let source = object(input)?;
    let id = string(source.get("id"))?;
    if id.chars().any(config_space) {
        return Err("config.invalid_model_id".into());
    }
    let block = model_block(&source, id)?;
    edit_models(provider, id, "add-model", false, |original, models| {
        Ok(insert_block(
            original,
            after_owned_notes(original, models),
            &block,
        ))
    })
}

pub fn remove_model(provider: &str, id: &str) -> Result<Value, ConfigError> {
    edit_models(provider, id, "remove-model", true, |original, models| {
        let model = entries(models.body, 6)?
            .into_iter()
            .find(|item| read_model(item).is_ok_and(|model| model.id == id))
            .ok_or("config.unknown_model")?;
        Ok(remove_owner(original, &model))
    })
}

pub fn remove_provider(id: &str) -> Result<Value, ConfigError> {
    let edit = open()?;
    let original = original(&edit)?;
    let registry = ProviderRegistry::parse(original)?;
    if registry.default_provider == id {
        return Err("config.selected_provider".into());
    }
    let quality = ConfigView::Quality;
    if let Some(source) = quality.read_at(Path::new(&quality.path()?))?
        && flat::quality_provider(&source)?.as_deref() == Some(id)
    {
        return Err("config.quality_provider_in_use".into());
    }
    let lines = significant_lines(original);
    let owner = provider_owner(&lines, id)?;
    let candidate = remove_owner(original, &owner);
    ProviderRegistry::parse(&candidate)?;
    edit.environment()?;
    edit.publish(&candidate, None)?;
    Ok(
        json!({ "ok": true, "operation": "remove-provider", "providerId": id,
        "path": edit.config.path, "restartRequired": true }),
    )
}

fn edit_models(
    provider: &str,
    id: &str,
    operation: &str,
    remove: bool,
    change: impl FnOnce(&str, &Entry<'_>) -> Result<String, ConfigError>,
) -> Result<Value, ConfigError> {
    let edit = open()?;
    let original = original(&edit)?;
    let registry = ProviderRegistry::parse(original)?;
    let profile = registry
        .providers
        .iter()
        .find(|profile| profile.id == provider)
        .ok_or("config.unknown_provider")?;
    let exists = profile.models.iter().any(|model| model.id == id);
    if remove && !exists {
        return Err("config.unknown_model".into());
    }
    if !remove && exists {
        return Err("config.duplicate_model".into());
    }
    if remove
        && (profile.default_model.as_deref() == Some(id)
            || registry.default_provider == provider && registry.default_model == id)
    {
        return Err("config.selected_model".into());
    }
    let lines = significant_lines(original);
    let owner = provider_owner(&lines, provider)?;
    let models = entries(owner.body, 4)?
        .into_iter()
        .find(|item| item.line.text == "models:")
        .ok_or("config.models_missing")?;
    let candidate = change(original, &models)?;
    ProviderRegistry::parse(&candidate)?;
    edit.environment()?;
    edit.publish(&candidate, None)?;
    Ok(
        json!({ "ok": true, "operation": operation, "providerId": provider, "modelId": id,
        "path": edit.config.path, "restartRequired": true }),
    )
}

fn model_block(source: &Object, id: &str) -> Result<Vec<String>, ConfigError> {
    if source.len() == 1 {
        return Ok(vec![format!("      - {}", bare_model(id))]);
    }
    known(
        source,
        &[
            "id",
            "generation",
            "capabilities",
            "limits",
            "webSearchDefault",
        ],
    )?;
    let mut block = vec![format!("      - id: {}", yaml_scalar(id))];
    for section in ["generation", "capabilities", "limits"] {
        let Some(fields) = source.get(section) else {
            continue;
        };
        let fields = fields.as_object().ok_or(INVALID)?;
        block.push(format!("        {section}:"));
        for (name, value) in fields {
            emit_model_scalar(&mut block, 10, name, value, section == "capabilities")?;
        }
    }
    if let Some(value) = source.get("webSearchDefault") {
        emit_model_scalar(&mut block, 8, "webSearchDefault", value, true)?;
    }
    Ok(block)
}

fn bare_model(id: &str) -> String {
    if id
        .split_once(':')
        .is_some_and(|(key, _)| key.trim_matches(config_space) == "id")
    {
        Value::String(id.to_owned()).to_string()
    } else {
        yaml_scalar(id)
    }
}

fn emit_model_scalar(
    block: &mut Vec<String>,
    indent: usize,
    key: &str,
    value: &Value,
    boolean: bool,
) -> Result<(), ConfigError> {
    if !key.bytes().all(|byte| byte.is_ascii_alphanumeric())
        || key.is_empty()
        || (boolean && !value.is_boolean())
        || (!boolean && value.as_f64().is_none_or(|value| !value.is_finite()))
    {
        return Err(INVALID.into());
    }
    block.push(format!("{}{key}: {value}", " ".repeat(indent)));
    Ok(())
}

fn open() -> Result<EditTransaction, ConfigError> {
    EditTransaction::open(provider_file()?, environment_file()?)
}

fn original(edit: &EditTransaction) -> Result<&str, ConfigError> {
    edit.config
        .source()
        .ok_or("config.providers_missing".into())
}

pub(super) fn section<'a>(lines: &'a [Line<'a>], name: &str) -> Result<Entry<'a>, ConfigError> {
    entries(lines, 0)?
        .into_iter()
        .find(|entry| entry.line.text == name)
        .ok_or("config.section_missing".into())
}

fn provider_owner<'a>(lines: &'a [Line<'a>], id: &str) -> Result<Entry<'a>, ConfigError> {
    entries(section(lines, "providers:")?.body, 2)?
        .into_iter()
        .find(|entry| entry.header().ok() == Some(id))
        .ok_or("config.unknown_provider".into())
}

pub(super) fn object(source: &str) -> Result<Object, ConfigError> {
    match serde_json::from_str(source).map_err(|_| "config.invalid_json")? {
        Value::Object(object) => Ok(object),
        _ => Err(INVALID.into()),
    }
}

pub(super) fn known(object: &Object, keys: &[&str]) -> Result<(), ConfigError> {
    if object.keys().any(|key| !keys.contains(&key.as_str())) {
        return Err("config.unknown_entry_field".into());
    }
    Ok(())
}

pub(super) fn string(value: Option<&Value>) -> Result<&str, ConfigError> {
    nonempty(
        value
            .and_then(Value::as_str)
            .ok_or(INVALID)?
            .trim_matches(config_space),
    )
}

fn nonempty(value: &str) -> Result<&str, ConfigError> {
    if value.is_empty() || value.contains(['\0', '\r', '\n']) {
        return Err(INVALID.into());
    }
    Ok(value)
}

fn provider_id(id: &str) -> bool {
    id.bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !id.starts_with('-')
        && !id.ends_with('-')
}

pub(super) fn http_url(value: &str) -> Result<(), ConfigError> {
    let parsed = Url::parse(value).map_err(|_| "config.invalid_url")?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err("config.invalid_url".into());
    }
    Ok(())
}
