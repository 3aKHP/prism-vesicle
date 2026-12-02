use std::{borrow::Cow, collections::BTreeMap, env, fmt::Write, path::Path};

use url::Url;

use crate::{ConfigError, files::read_text, paths::environment_file};

pub(super) const PROXY_KEY: &str = "VESICLE_PROVIDER_PROXY";

/// User-level file values. Deliberately omit Debug to keep values out of diagnostics.
pub struct Dotenv(BTreeMap<String, String>);

impl Dotenv {
    pub fn load() -> Result<Self, ConfigError> {
        let path = environment_file()?;
        let source = read_text(Path::new(&path))?;
        Self::parse(source.as_deref().unwrap_or_default())
    }

    pub fn parse(source: &str) -> Result<Self, ConfigError> {
        let mut values = BTreeMap::new();
        for (index, raw) in source.split('\n').enumerate() {
            let line = without_comment(raw).trim_matches(config_space);
            if line.is_empty() {
                continue;
            }
            let assignment = line
                .strip_prefix("export ")
                .map_or(line, |value| value.trim_start_matches(config_space));
            let (key, value) = assignment
                .split_once('=')
                .filter(|(key, _)| valid_key(key.trim_matches(config_space)))
                .ok_or(ConfigError {
                    code: "config.invalid_env_assignment",
                    line: Some(index + 1),
                })?;
            values.insert(
                key.trim_matches(config_space).to_owned(),
                unquote(value.trim_matches(config_space)),
            );
        }
        Ok(Self(values))
    }

    pub fn file_value(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    pub(super) fn count(&self) -> usize {
        self.0.len()
    }

    pub fn effective_value(&self, key: &str) -> Option<Cow<'_, str>> {
        self.file_value(key)
            .map(Cow::Borrowed)
            .or_else(|| env::var(key).ok().map(Cow::Owned))
    }

    pub fn explicit_provider_proxy(&self) -> Option<Cow<'_, str>> {
        self.file_value(PROXY_KEY)
            .map(|value| value.trim_matches(config_space))
            .filter(|value| !value.is_empty())
            .map(Cow::Borrowed)
            .or_else(|| {
                env::var(PROXY_KEY)
                    .ok()
                    .map(|value| value.trim_matches(config_space).to_owned())
                    .filter(|value| !value.is_empty())
                    .map(Cow::Owned)
            })
    }
}

pub(super) fn valid_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes
        .next()
        .is_some_and(|first| first == b'_' || first.is_ascii_alphabetic())
        && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
}

pub(super) fn config_space(value: char) -> bool {
    // ECMAScript trim includes a BOM and excludes Unicode NEL.
    value == '\u{feff}' || (value.is_whitespace() && value != '\u{0085}')
}

pub(super) fn without_comment(line: &str) -> &str {
    let mut quote = None;
    let mut previous = None;
    for (index, byte) in line.bytes().enumerate() {
        match byte {
            b'\'' | b'"' if previous != Some(b'\\') => {
                quote = if quote == Some(byte) {
                    None
                } else {
                    quote.or(Some(byte))
                };
            }
            b'#' if quote.is_none() => return &line[..index],
            _ => {}
        }
        previous = Some(byte);
    }
    line
}

pub(super) fn unquote(value: &str) -> String {
    if let Some(inner) = quoted(value, '"') {
        return serde_json::from_str(value).unwrap_or_else(|_| inner.to_owned());
    }
    if let Some(inner) = quoted(value, '\'') {
        return inner.replace("''", "'");
    }
    value.to_owned()
}

fn quoted(value: &str, quote: char) -> Option<&str> {
    value.strip_prefix(quote)?.strip_suffix(quote)
}

pub fn show_environment() -> Result<String, ConfigError> {
    let path = environment_file()?;
    let Some(source) = read_text(Path::new(&path))? else {
        return Ok(format!("# .env: not configured ({path})\n"));
    };
    let mut output = format!("# .env — sanitized view ({path})\n");
    output.push_str(
        "# Secret values are never displayed. <set> = has value, <empty> = no value.\n\n",
    );
    for line in source.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let trimmed = line.trim_matches(config_space);
        if trimmed.is_empty() || (trimmed.starts_with('#') && !trimmed.contains('=')) {
            let _ = writeln!(output, "{line}");
        } else if trimmed.starts_with('#') {
            output.push_str("<comment>\n");
        } else if let Some((key, value)) = trimmed
            .split_once('=')
            .filter(|(key, _)| valid_key(key.trim_matches(config_space)))
        {
            let key = key.trim_matches(config_space);
            let value = value.trim_matches(config_space);
            let value = quoted(value, '"')
                .or_else(|| quoted(value, '\''))
                .unwrap_or(value)
                .trim_matches(config_space);
            let marker = match (key, value.is_empty()) {
                (_, true) => Cow::Borrowed("<empty>"),
                (PROXY_KEY, false) => Cow::Owned(proxy_description(value)),
                _ => Cow::Borrowed("<set>"),
            };
            let _ = writeln!(output, "{key}={marker}");
        } else {
            output.push_str("<unparseable-line>\n");
        }
    }
    Ok(output)
}

pub(super) fn proxy_description(value: &str) -> String {
    let Ok(url) = Url::parse(value) else {
        return "<invalid-url>".into();
    };
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
        return "<invalid-url>".into();
    }
    let auth = if url.username().is_empty() && url.password().is_none() {
        ""
    } else {
        "<credentials>@"
    };
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{}://{auth}{host}:{port}", url.scheme()),
        None => format!("{}://{auth}{host}", url.scheme()),
    }
}
