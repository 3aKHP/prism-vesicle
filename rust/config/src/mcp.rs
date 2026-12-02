use std::collections::{BTreeMap, BTreeSet};

use crate::{
    ConfigError, Dotenv,
    dotenv::{config_space, unquote, valid_key},
    files::FILE_LIMIT,
    source::{Entry, entries, number, significant_lines, yaml_field},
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
        let mut expansion = Expansion {
            environment,
            remaining: FILE_LIMIT,
        };
        for section in entries(&lines, 0)? {
            if section.line.text == "servers:" {
                for item in entries(section.body, 2)? {
                    let id = item.header()?;
                    if !ids.insert(id.to_owned()) {
                        return Err(item.error("config.duplicate_mcp_server"));
                    }
                    registry
                        .servers
                        .push(read_server(id, &item, &mut expansion)?);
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
    owner: &Entry<'_>,
    expansion: &mut Expansion<'_>,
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
    for item in entries(owner.body, 4)? {
        let (key, value) =
            yaml_field(item.line.text).ok_or_else(|| item.error("config.invalid_field"))?;
        if item.line.text == "headers:" {
            for entry in entries(item.body, 6)? {
                let (key, value) = yaml_field(entry.line.text)
                    .filter(|_| entry.body.is_empty())
                    .ok_or_else(|| entry.error("config.invalid_mcp_header"))?;
                let value = expansion
                    .expand(&unquote(&value))
                    .map_err(|code| entry.error(code))?;
                server.headers.insert(key.to_owned(), value);
            }
            continue;
        }
        if let Some(kind) = list_kind(key) {
            let nested = item.line.text.strip_suffix(':') == Some(key) && value.is_empty();
            let values = read_list(&item, &value, nested, expansion)?;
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
            for (line, value) in values {
                if matches!(kind, "engines" | "revisions") {
                    let value = value.trim_matches(config_space);
                    if value.is_empty() {
                        continue;
                    }
                    if kind == "engines" && !ENGINES.contains(&value) {
                        return Err(list_error(line, "config.unknown_mcp_engine"));
                    }
                    if kind == "revisions" {
                        if !revision(value) {
                            return Err(list_error(line, "config.invalid_mcp_revision"));
                        }
                        if value != MODERN {
                            continue;
                        }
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
        let value = expansion
            .expand(&unquote(&value))
            .map_err(|code| item.error(code))?;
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
                server.timeout_seconds = number(&value)
                    .filter(|value| *value > 0.0)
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
        return Err(owner.error("config.mcp_url_missing"));
    }
    if explicit_versions {
        if server.supported_protocol_versions.is_empty() {
            return Err(owner.error("config.unsupported_mcp_revisions"));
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
    expansion: &mut Expansion<'_>,
) -> Result<Vec<(usize, String)>, ConfigError> {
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
                expansion
                    .expand(&unquote(text.trim_matches(config_space)))
                    .map(|value| (entry.line.number, value))
                    .map_err(|code| entry.error(code))
            })
            .collect();
    }
    if !item.body.is_empty() {
        return Err(item.error("config.invalid_mcp_list"));
    }
    let text = expansion
        .expand(&unquote(value))
        .map_err(|code| item.error(code))?;
    let inner = text
        .trim_matches(config_space)
        .strip_prefix('[')
        .and_then(|text| text.strip_suffix(']'))
        .ok_or_else(|| item.error("config.invalid_mcp_list"))?;
    Ok(inner
        .split(',')
        .map(|text| unquote(text.trim_matches(config_space)))
        .filter(|text| !text.is_empty())
        .map(|text| (item.line.number, text))
        .collect())
}

fn list_error(line: usize, code: &'static str) -> ConfigError {
    ConfigError {
        code,
        line: Some(line),
    }
}

struct Expansion<'a> {
    environment: &'a Dotenv,
    remaining: usize,
}

impl Expansion<'_> {
    fn expand(&mut self, mut input: &str) -> Result<String, &'static str> {
        const OPEN: &str = concat!("$", "{");
        let mut output = String::new();
        while let Some((prefix, rest)) = input.split_once(OPEN) {
            self.append(&mut output, prefix)?;
            let key_length = rest
                .bytes()
                .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
                .count();
            let (key, suffix) = rest.split_at(key_length);
            if valid_key(key) {
                let expression = if let Some(tail) = suffix.strip_prefix('}') {
                    Some((None, tail))
                } else if let Some(fallback) = suffix.strip_prefix(":-") {
                    let Some((fallback, tail)) = fallback.split_once('}') else {
                        self.append(&mut output, OPEN)?;
                        input = rest;
                        break;
                    };
                    Some((Some(fallback), tail))
                } else {
                    None
                };
                if let Some((fallback, tail)) = expression {
                    let value = self.environment.effective_value(key);
                    let value = value
                        .as_deref()
                        .or(fallback)
                        .ok_or("config.mcp_environment_missing")?;
                    self.append(&mut output, value)?;
                    input = tail;
                    continue;
                }
            }
            self.append(&mut output, OPEN)?;
            input = rest;
        }
        self.append(&mut output, input)?;
        Ok(output)
    }

    fn append(&mut self, output: &mut String, value: &str) -> Result<(), &'static str> {
        self.remaining = self
            .remaining
            .checked_sub(value.len())
            .ok_or("config.mcp_expansion_too_large")?;
        output.push_str(value);
        Ok(())
    }
}

pub(super) fn revision(value: &str) -> bool {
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
