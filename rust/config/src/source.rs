use crate::{
    ConfigError,
    dotenv::{config_space, unquote, without_comment},
};

#[derive(Clone, Copy)]
pub(super) struct Line<'a> {
    pub number: usize,
    pub indent: usize,
    pub text: &'a str,
}

pub(super) fn significant_lines(source: &str) -> Vec<Line<'_>> {
    source
        .split('\n')
        .enumerate()
        .filter_map(|(index, raw)| {
            let raw = without_comment(raw);
            let text = raw.trim_matches(config_space);
            (!text.is_empty()).then(|| Line {
                number: index + 1,
                indent: raw.bytes().take_while(|byte| *byte == b' ').count(),
                text,
            })
        })
        .collect()
}

pub(super) struct Entry<'a> {
    pub line: Line<'a>,
    pub body: &'a [Line<'a>],
}

impl<'a> Entry<'a> {
    pub fn error(&self, code: &'static str) -> ConfigError {
        ConfigError {
            code,
            line: Some(self.line.number),
        }
    }

    pub fn header(&self) -> Result<&str, ConfigError> {
        self.line
            .text
            .strip_suffix(':')
            .map(|value| value.trim_matches(config_space))
            .filter(|name| !name.is_empty())
            .ok_or_else(|| self.error("config.expected_section"))
    }

    pub fn field(&self) -> Result<(&str, String), ConfigError> {
        if !self.body.is_empty() {
            return Err(self.error("config.unexpected_section"));
        }
        field(self.line.text).ok_or_else(|| self.error("config.invalid_field"))
    }
}

pub(super) fn field(text: &str) -> Option<(&str, String)> {
    yaml_field(text).filter(|(_, value)| !value.is_empty())
}

pub(super) fn yaml_field(text: &str) -> Option<(&str, String)> {
    let (key, value) = text.split_once(':')?;
    let key = key.trim_matches(config_space);
    let value = unquote(value.trim_matches(config_space));
    (!key.is_empty()).then_some((key, value))
}

pub(super) fn entries<'a>(
    mut lines: &'a [Line<'a>],
    indent: usize,
) -> Result<Vec<Entry<'a>>, ConfigError> {
    let mut entries = Vec::new();
    while let Some((&line, following)) = lines.split_first() {
        if line.indent != indent {
            return Err(ConfigError {
                code: "config.invalid_indentation",
                line: Some(line.number),
            });
        }
        let next = following
            .iter()
            .position(|line| line.indent <= indent)
            .unwrap_or(following.len());
        entries.push(Entry {
            line,
            body: &following[..next],
        });
        lines = &following[next..];
    }
    Ok(entries)
}
