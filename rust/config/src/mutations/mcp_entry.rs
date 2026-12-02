use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use crate::{
    ConfigError, Dotenv, McpRegistry,
    dotenv::{config_space, valid_key},
    mcp::revision,
    paths::{environment_file, mcp_file},
    source::{entries, significant_lines},
};

use super::{
    after_owner, insert_block,
    registry::{http_url, known, object, section, string},
    remove_owner, set_flat_field,
    transaction::EditTransaction,
    yaml_scalar,
};

const INVALID: &str = "config.invalid_mcp_entry";
const REFERENCE: &str = concat!("$", "{");

pub fn add_mcp(input: &str) -> Result<Value, ConfigError> {
    let source = object(input)?;
    known(
        &source,
        &[
            "name",
            "id",
            "url",
            "auth",
            "headerName",
            "enabled",
            "timeoutSeconds",
            "protocolVersion",
            "negotiation",
            "supportedProtocolVersions",
            "toolPrefix",
            "includeTools",
            "excludeTools",
            "enabledEngines",
            "headers",
        ],
    )?;
    let url = string(source.get("url"))?;
    http_url(url)?;
    let edit = open()?;
    let original = edit.config.source().unwrap_or_default();
    let env = edit.environment()?;
    let registry = McpRegistry::parse(original, &env)?;
    let id = server_id(&source, &registry)?;
    let mut block = server_lines(&source, &id, url)?;
    let header_values = headers(&source, &id)?;
    if !header_values.is_empty() {
        block.push("    headers:".into());
        for (name, value) in &header_values {
            block.push(format!(
                "      {}: {}",
                yaml_scalar(name),
                yaml_scalar(value)
            ));
        }
    }
    for key in ["includeTools", "excludeTools", "enabledEngines"] {
        append_list(&mut block, &source, key)?;
    }
    let env_keys = header_values
        .iter()
        .try_fold(Vec::new(), |mut keys, (_, value)| {
            for key in env_references(value)? {
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
            Ok::<_, ConfigError>(keys)
        })?;
    let created: Vec<_> = env_keys
        .iter()
        .copied()
        .filter(|key| env.effective_value(key).is_none())
        .collect();
    let next_env = (!created.is_empty()).then(|| edit.with_slots(&created));
    let candidate = append_server(original, &block, registry.enabled)?;
    let effective = Dotenv::parse(
        next_env
            .as_deref()
            .or(edit.environment.source())
            .unwrap_or_default(),
    )?;
    McpRegistry::parse(&candidate, &effective)?;
    edit.publish(&candidate, next_env.as_deref())?;
    let env_path = &edit.environment.path;
    let summary = if created.is_empty() {
        format!("MCP server \"{id}\" added. Restart Vesicle to use it.")
    } else {
        format!(
            "MCP server \"{id}\" added with {} env slot(s) created in .env. Edit {env_path} and paste the token value(s) after \"=\", then restart Vesicle.",
            created.len()
        )
    };
    Ok(json!({
        "ok": true, "operation": "add-mcp", "serverId": id, "path": edit.config.path,
        "envPath": env_path, "envKeys": env_keys, "createdEnvKeys": created,
        "summary": summary, "restartRequired": true,
    }))
}

pub fn remove_mcp(id: &str) -> Result<Value, ConfigError> {
    let edit = open()?;
    let original = edit.config.source().ok_or("config.mcp_missing")?;
    let env = edit.environment()?;
    let registry = McpRegistry::parse(original, &env)?;
    if !registry.servers.iter().any(|server| server.id == id) {
        return Err("config.unknown_mcp_server".into());
    }
    let path = &edit.config.path;
    let env_path = &edit.environment.path;
    let removed = registry.servers.len() == 1;
    let summary = if removed {
        edit.config.remove()?;
        format!(
            "MCP server \"{id}\" was the only configured server, so {path} was deleted. Any token slots in {env_path} were left untouched. Restart Vesicle to apply."
        )
    } else {
        let lines = significant_lines(original);
        let mut found = None;
        for servers in entries(&lines, 0)?
            .into_iter()
            .filter(|entry| entry.line.text == "servers:")
        {
            if let Some(server) = entries(servers.body, 2)?
                .into_iter()
                .find(|server| server.header().ok() == Some(id))
            {
                found = Some(server);
                break;
            }
        }
        let server = found.ok_or("config.unknown_mcp_server")?;
        let candidate = remove_owner(original, &server);
        McpRegistry::parse(&candidate, &env)?;
        edit.publish(&candidate, None)?;
        format!(
            "MCP server \"{id}\" removed. Token slots in {env_path} were left untouched. Restart Vesicle to apply."
        )
    };
    Ok(json!({
        "ok": true, "operation": "remove-mcp", "serverId": id, "path": path,
        "envPath": env_path, "removedFile": removed, "summary": summary, "restartRequired": true,
    }))
}

fn open() -> Result<EditTransaction, ConfigError> {
    EditTransaction::open(mcp_file()?, environment_file()?)
}

fn append_server(original: &str, block: &[String], enabled: bool) -> Result<String, ConfigError> {
    let mut source = if significant_lines(original).is_empty() {
        insert_block(
            original,
            original.split_inclusive('\n').count(),
            &["enabled: true".into(), "".into(), "servers:".into()],
        )
    } else {
        original.to_owned()
    };
    if !enabled {
        source = set_flat_field(&source, "enabled", "true");
    }
    let lines = significant_lines(&source);
    match section(&lines, "servers:") {
        Ok(servers) => Ok(insert_block(&source, after_owner(&servers), block)),
        Err(error) if error.code == "config.section_missing" => {
            let mut new = vec!["".into(), "servers:".into()];
            new.extend(block.iter().cloned());
            Ok(insert_block(
                &source,
                source.split_inclusive('\n').count(),
                &new,
            ))
        }
        Err(error) => Err(error),
    }
}

fn server_id(source: &Map<String, Value>, registry: &McpRegistry) -> Result<String, ConfigError> {
    let used: BTreeSet<_> = registry
        .servers
        .iter()
        .map(|server| server.id.as_str())
        .collect();
    let name = source
        .get("name")
        .filter(|value| !value.is_null())
        .map(|value| string(Some(value)))
        .transpose()?;
    if let Some(raw) = source.get("id").filter(|value| !value.is_null()) {
        let explicit = string(Some(raw))?;
        if explicit != canonical(explicit) {
            return Err("config.invalid_mcp_id".into());
        }
        if used.contains(explicit) {
            return Err("config.duplicate_mcp_server".into());
        }
        return Ok(explicit.into());
    }
    let base = canonical(name.ok_or(INVALID)?);
    if !used.contains(base.as_str()) {
        return Ok(base);
    }
    (2..=used.len() + 1)
        .map(|suffix| format!("{base}-{suffix}"))
        .find(|id| !used.contains(id.as_str()))
        .ok_or(INVALID.into())
}

fn canonical(source: &str) -> String {
    let lower = source.to_lowercase();
    let mut result = String::new();
    let mut separator = false;
    for letter in lower.chars() {
        if letter.is_ascii_lowercase() || letter.is_ascii_digit() || matches!(letter, '-' | '_') {
            if separator && !result.is_empty() {
                result.push('-');
            }
            result.push(letter);
            separator = false;
        } else {
            separator = true;
        }
    }
    let result = result.trim_matches('-');
    if result.is_empty() {
        "service".into()
    } else {
        result.into()
    }
}

fn server_lines(
    source: &Map<String, Value>,
    id: &str,
    url: &str,
) -> Result<Vec<String>, ConfigError> {
    let enabled = source
        .get("enabled")
        .map_or(Ok(true), |value| value.as_bool().ok_or(INVALID))?;
    let mut block = vec![
        format!("  {id}:"),
        format!("    enabled: {enabled}"),
        "    transport: streamable-http".into(),
        format!("    url: {}", yaml_scalar(url)),
    ];
    if let Some(timeout) = source.get("timeoutSeconds") {
        if timeout
            .as_f64()
            .is_none_or(|value| !value.is_finite() || value <= 0.0)
        {
            return Err(INVALID.into());
        }
        block.push(format!("    timeoutSeconds: {timeout}"));
    }
    for key in ["protocolVersion", "toolPrefix"] {
        if let Some(value) = source.get(key) {
            let value = string(Some(value))?;
            if key == "protocolVersion" && !revision(value) {
                return Err(INVALID.into());
            }
            block.push(format!("    {key}: {}", yaml_scalar(value)));
        }
    }
    let negotiation = source
        .get("negotiation")
        .map_or(Ok("auto"), |value| value.as_str().ok_or(INVALID))?;
    if !matches!(negotiation, "legacy" | "modern" | "auto") {
        return Err(INVALID.into());
    }
    block.push(format!("    negotiation: {negotiation}"));
    append_list(&mut block, source, "supportedProtocolVersions")?;
    Ok(block)
}

fn append_list(
    block: &mut Vec<String>,
    source: &Map<String, Value>,
    key: &str,
) -> Result<(), ConfigError> {
    let Some(value) = source.get(key) else {
        return Ok(());
    };
    let values = value.as_array().ok_or(INVALID)?;
    if values.is_empty() {
        return if key == "supportedProtocolVersions" {
            Err(INVALID.into())
        } else {
            Ok(())
        };
    }
    block.push(format!("    {key}:"));
    let mut seen = BTreeSet::new();
    for value in values {
        let value = string(Some(value))?;
        if seen.insert(value) {
            block.push(format!("      - {}", yaml_scalar(value)));
        }
    }
    Ok(())
}

fn headers(source: &Map<String, Value>, id: &str) -> Result<Vec<(String, String)>, ConfigError> {
    let auth = source
        .get("auth")
        .map_or(Ok("none"), |value| value.as_str().ok_or(INVALID))?;
    let header = source
        .get("headerName")
        .filter(|value| !value.is_null())
        .map(|value| string(Some(value)))
        .transpose()?;
    if auth == "none" && header.is_none() {
        return source.get("headers").map_or_else(
            || Ok(Vec::new()),
            |value| {
                value
                    .as_object()
                    .ok_or(INVALID)?
                    .iter()
                    .map(|(name, value)| {
                        let name = name.trim_matches(config_space);
                        let value = string(Some(value))?;
                        if !http_token(name) {
                            return Err(INVALID.into());
                        }
                        Ok((name.to_owned(), value.to_owned()))
                    })
                    .collect()
            },
        );
    }
    let (header, prefix) = match (auth, header) {
        ("bearer", None) => ("Authorization", "Bearer "),
        ("custom-header", Some(header)) if http_token(header) => (header, ""),
        _ => return Err(INVALID.into()),
    };
    if source.contains_key("headers") {
        return Err(INVALID.into());
    }
    let mut token = "MCP_".to_owned();
    let mut separator = false;
    for letter in id.chars() {
        if letter.is_ascii_alphanumeric() {
            token.push(letter.to_ascii_uppercase());
            separator = false;
        } else if !separator {
            token.push('_');
            separator = true;
        }
    }
    token.push_str("_TOKEN");
    Ok(vec![(
        header.to_owned(),
        format!("{prefix}{REFERENCE}{token}}}"),
    )])
}

fn http_token(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

fn env_references(mut value: &str) -> Result<Vec<&str>, ConfigError> {
    let mut keys = Vec::new();
    while let Some((_, tail)) = value.split_once(REFERENCE) {
        let (key, rest) = tail.split_once('}').ok_or(INVALID)?;
        if !valid_key(key) {
            return Err(INVALID.into());
        }
        keys.push(key);
        value = rest;
    }
    if keys.is_empty() {
        return Err("config.mcp_header_requires_env_reference".into());
    }
    Ok(keys)
}
