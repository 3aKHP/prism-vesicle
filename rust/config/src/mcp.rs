use std::collections::{BTreeMap, BTreeSet};

use crate::{
    ConfigError, Dotenv,
    dotenv::{config_space, unquote, valid_key},
    files::FILE_LIMIT,
    source::{Entry, Line, entries, significant_lines, yaml_field},
};

const MODERN: &str = "2026-07-28";
const ENGINES: [&str; 7] = [
    "etl",
    "runtime",
    "evaluate",
    "weaver",
    "weaver-orch",
    "dyad",
    "stage",
];

pub struct McpRegistry {
    pub enabled: bool,
    pub servers: Vec<McpServer>,
}

pub struct McpServer {
    pub id: String,
    pub enabled: bool,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub timeout_seconds: f64,
    pub protocol_version: String,
    pub negotiation: String,
    pub supported_protocol_versions: Vec<String>,
    pub tool_prefix: Option<String>,
    pub include_tools: Vec<String>,
    pub exclude_tools: Vec<String>,
    pub enabled_engines: Vec<String>,
}

impl McpRegistry {
    pub fn parse(source: &str, environment: &Dotenv) -> Result<Self, ConfigError> {
        let lines = significant_lines(source);
        let mut registry = Self {
            enabled: true,
            servers: Vec::new(),
        };
        let mut ids = BTreeSet::new();
        for section in entries(&lines, 0)? {
            if section.line.text == "servers:" {
                for item in entries(section.body, 2)? {
                    let id = item.header()?;
                    if !ids.insert(id.to_owned()) {
                        return Err(item.error("config.duplicate_mcp_server"));
                    }
                    registry
                        .servers
                        .push(read_server(id, item.body, environment)?);
                }
            } else {
                let (key, value) = section.field()?;
                if key != "enabled" {
                    return Err(section.error("config.unknown_mcp_field"));
                }
                registry.enabled =
                    boolean(&value).ok_or_else(|| section.error("config.invalid_boolean"))?;
            }
        }
        Ok(registry)
    }
}

fn read_server(
    id: &str,
    lines: &[Line<'_>],
    environment: &Dotenv,
) -> Result<McpServer, ConfigError> {
    let mut server = McpServer {
        id: id.to_owned(),
        enabled: true,
        url: String::new(),
        headers: BTreeMap::new(),
        timeout_seconds: 30.0,
        protocol_version: "2025-03-26".into(),
        negotiation: "legacy".into(),
        supported_protocol_versions: Vec::new(),
        tool_prefix: None,
        include_tools: Vec::new(),
        exclude_tools: Vec::new(),
        enabled_engines: Vec::new(),
    };
    let mut explicit_versions = false;
    for item in entries(lines, 4)? {
        let (key, value) =
            yaml_field(item.line.text).ok_or_else(|| item.error("config.invalid_field"))?;
        if item.line.text == "headers:" {
            for entry in entries(item.body, 6)? {
                let (key, value) = yaml_field(entry.line.text)
                    .filter(|_| entry.body.is_empty())
                    .ok_or_else(|| entry.error("config.invalid_mcp_header"))?;
                let value =
                    expand(&unquote(&value), environment).map_err(|code| entry.error(code))?;
                server.headers.insert(key.to_owned(), value);
            }
            continue;
        }
        if let Some(kind) = list_kind(key) {
            let nested = item.line.text.strip_suffix(':') == Some(key) && value.is_empty();
            let values = read_list(&item, &value, nested, environment)?;
            let field = match kind {
                "include" => &mut server.include_tools,
                "exclude" => &mut server.exclude_tools,
                "engines" => &mut server.enabled_engines,
                _ => {
                    explicit_versions = true;
                    &mut server.supported_protocol_versions
                }
            };
            if !nested {
                field.clear();
            }
            for value in values {
                if matches!(kind, "engines" | "revisions") {
                    let value = value.trim_matches(config_space);
                    if value.is_empty() {
                        continue;
                    }
                    if kind == "engines" && !ENGINES.contains(&value) {
                        return Err(item.error("config.unknown_mcp_engine"));
                    }
                    if kind == "revisions" && !revision(value) {
                        return Err(item.error("config.invalid_mcp_revision"));
                    }
                    if !field.iter().any(|existing| existing == value) {
                        field.push(value.to_owned());
                    }
                } else {
                    field.push(value);
                }
            }
            continue;
        }
        if !item.body.is_empty() {
            return Err(item.error("config.unexpected_section"));
        }
        let value = expand(&unquote(&value), environment).map_err(|code| item.error(code))?;
        match key {
            "enabled" => {
                server.enabled =
                    boolean(&value).ok_or_else(|| item.error("config.invalid_boolean"))?
            }
            "transport"
                if matches!(value.trim_matches(config_space), "streamable-http" | "http") => {}
            "transport" => return Err(item.error("config.unsupported_mcp_transport")),
            "url" => server.url = value,
            "timeoutSeconds" | "timeout_seconds" => {
                server.timeout_seconds = value
                    .trim_matches(config_space)
                    .parse::<f64>()
                    .ok()
                    .filter(|value| value.is_finite() && *value > 0.0)
                    .ok_or_else(|| item.error("config.invalid_mcp_timeout"))?;
            }
            "protocolVersion" | "protocol_version" => server.protocol_version = value,
            "toolPrefix" | "tool_prefix" => {
                server.tool_prefix = (!value.is_empty()).then_some(value)
            }
            "negotiation"
                if matches!(
                    value.trim_matches(config_space),
                    "legacy" | "modern" | "auto"
                ) =>
            {
                server.negotiation = value.trim_matches(config_space).to_owned();
            }
            "negotiation" => return Err(item.error("config.invalid_mcp_negotiation")),
            _ => return Err(item.error("config.unknown_mcp_server_field")),
        }
    }
    if server.url.is_empty() {
        return Err("config.mcp_url_missing".into());
    }
    if explicit_versions {
        server
            .supported_protocol_versions
            .retain(|version| version == MODERN);
        if server.supported_protocol_versions.is_empty() {
            return Err("config.unsupported_mcp_revisions".into());
        }
    } else {
        server.supported_protocol_versions.push(MODERN.into());
    }
    Ok(server)
}

fn list_kind(key: &str) -> Option<&'static str> {
    match key {
        "includeTools" | "include_tools" | "allowedTools" | "allowed_tools" => Some("include"),
        "excludeTools" | "exclude_tools" => Some("exclude"),
        "enabledEngines" | "enabled_engines" => Some("engines"),
        "supportedProtocolVersions" | "supported_protocol_versions" => Some("revisions"),
        _ => None,
    }
}

fn read_list(
    item: &Entry<'_>,
    value: &str,
    nested: bool,
    environment: &Dotenv,
) -> Result<Vec<String>, ConfigError> {
    if nested {
        return entries(item.body, 6)?
            .into_iter()
            .map(|entry| {
                let text = entry
                    .line
                    .text
                    .strip_prefix("- ")
                    .filter(|_| entry.body.is_empty())
                    .ok_or_else(|| entry.error("config.invalid_mcp_list"))?;
                expand(&unquote(text.trim_matches(config_space)), environment)
                    .map_err(|code| entry.error(code))
            })
            .collect();
    }
    if !item.body.is_empty() {
        return Err(item.error("config.invalid_mcp_list"));
    }
    let text = expand(&unquote(value), environment).map_err(|code| item.error(code))?;
    let inner = text
        .trim_matches(config_space)
        .strip_prefix('[')
        .and_then(|text| text.strip_suffix(']'))
        .ok_or_else(|| item.error("config.invalid_mcp_list"))?;
    Ok(inner
        .split(',')
        .map(|text| unquote(text.trim_matches(config_space)))
        .filter(|text| !text.is_empty())
        .collect())
}

fn expand(mut input: &str, environment: &Dotenv) -> Result<String, &'static str> {
    const OPEN: &str = concat!("$", "{");
    let mut output = String::new();
    while let Some((prefix, rest)) = input.split_once(OPEN) {
        append_expansion(&mut output, prefix)?;
        if let Some((expression, tail)) = rest.split_once('}') {
            let (key, fallback) = expression
                .split_once(":-")
                .map_or((expression, None), |(key, text)| (key, Some(text)));
            if valid_key(key) {
                if let Some(value) = environment.effective_value(key) {
                    append_expansion(&mut output, &value)?;
                } else if let Some(value) = fallback {
                    append_expansion(&mut output, value)?;
                } else {
                    return Err("config.mcp_environment_missing");
                }
                input = tail;
                continue;
            }
        }
        append_expansion(&mut output, OPEN)?;
        input = rest;
    }
    append_expansion(&mut output, input)?;
    Ok(output)
}

fn append_expansion(output: &mut String, value: &str) -> Result<(), &'static str> {
    if value.len() > FILE_LIMIT - output.len() {
        return Err("config.mcp_expansion_too_large");
    }
    output.push_str(value);
    Ok(())
}

fn revision(value: &str) -> bool {
    value.len() == 10
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 4 | 7) {
                byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        })
}

fn boolean(value: &str) -> Option<bool> {
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}
