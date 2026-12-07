use std::{collections::HashSet, ops::Range};

use indexmap::IndexMap;
use regress::Regex;
use serde::Deserialize;
use serde_saphyr::{
    DuplicateKeyPolicy, NonFiniteFloatPolicy, Options, from_str_with_options,
    granit_parser::{Event, Parser, ScalarStyle},
};

pub type Mapping = IndexMap<String, Value>;

#[derive(Deserialize)]
#[serde(untagged)]
pub enum Value {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<Value>),
    Object(Mapping),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        if let Self::String(value) = self {
            Some(value)
        } else {
            None
        }
    }

    pub fn as_array(&self) -> Option<&[Self]> {
        if let Self::Array(value) = self {
            Some(value)
        } else {
            None
        }
    }

    pub fn as_object(&self) -> Option<&Mapping> {
        if let Self::Object(value) = self {
            Some(value)
        } else {
            None
        }
    }
}

pub fn pattern(source: &str, flags: &str) -> Regex {
    Regex::with_flags(source, flags).expect("validator regex")
}

pub fn is_space(character: char) -> bool {
    character == '\u{feff}' || character.is_whitespace() && character != '\u{85}'
}

pub fn trim(text: &str) -> &str {
    text.trim_matches(is_space)
}

pub fn split_frontmatter(content: &str) -> Option<(&str, &str)> {
    let text = content.trim_start_matches(is_space).strip_prefix("---")?;
    let (yaml, body) = text.split_once("\n---")?;
    let yaml = trim(yaml);
    (!yaml.is_empty()).then(|| (yaml, body.trim_start_matches(is_space)))
}

pub fn parse_yaml(yaml: &str) -> Result<Mapping, &'static str> {
    const INVALID: &str = "frontmatter contains invalid YAML syntax.";
    let mut options = Options::default();
    options.duplicate_keys = DuplicateKeyPolicy::LastWins;
    options.non_finite_float_policy = NonFiniteFloatPolicy::PassThrough;
    let yaml = core_scalars(yaml).ok_or(INVALID)?;
    let parsed = from_str_with_options(&yaml, options).map_err(|_| INVALID)?;
    match parsed {
        Value::Object(mapping) => Ok(mapping),
        _ => Err("frontmatter root must be a YAML mapping."),
    }
}

// Keep Saphyr's mapping, sequence, alias, and merge handling. Resolve scalar
// tokens from their YAML style before its more permissive schema can coerce them.
fn core_scalars(yaml: &str) -> Option<String> {
    let mut normalized = String::with_capacity(yaml.len());
    let mut last = 0;
    for event in Parser::new_from_str(yaml) {
        let (Event::Scalar(value, style, _, tag), span) = event.ok()? else {
            continue;
        };
        if tag.is_none() && (style != ScalarStyle::Plain || value.is_empty() || value == "<<") {
            continue;
        }

        let mut replacement = None;
        if style == ScalarStyle::Plain {
            let kind = tag.as_ref().and_then(|tag| tag.core_suffix());
            if (tag.is_none() || kind == Some("null"))
                && matches!(value.as_ref(), "" | "~" | "null" | "Null" | "NULL")
            {
                replacement = Some("null".into());
            } else if tag.is_none() || kind == Some("bool") {
                replacement = match value.as_ref() {
                    "true" | "True" | "TRUE" => Some("true".into()),
                    "false" | "False" | "FALSE" => Some("false".into()),
                    _ => None,
                };
            }
            if replacement.is_none() && (tag.is_none() || matches!(kind, Some("int" | "float"))) {
                replacement = core_number(&value).map(|number| match number {
                    f64::INFINITY => ".inf".into(),
                    f64::NEG_INFINITY => "-.inf".into(),
                    number if number.is_nan() => ".nan".into(),
                    number => display_number(number),
                });
            }
        }
        if let Some(range) = span.tag_span().and_then(|tag| tag.byte_range()) {
            normalized.push_str(yaml.get(last..range.start)?);
            last = range.end;
        }
        let range = span.byte_range()?;
        normalized.push_str(yaml.get(last..range.start)?);
        match replacement {
            Some(value) => normalized.push_str(&value),
            None => normalized.push_str(&serde_json::to_string(&value).ok()?),
        }
        last = range.end;
    }
    normalized.push_str(&yaml[last..]);
    Some(normalized)
}

fn core_number(text: &str) -> Option<f64> {
    match text {
        ".nan" | ".NaN" | ".NAN" => return Some(f64::NAN),
        _ => {}
    }
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let negative = text.starts_with('-');
    if matches!(unsigned, ".inf" | ".Inf" | ".INF") {
        return Some(if negative {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    for (prefix, radix) in [("0x", 16), ("0o", 8)] {
        if let Some(digits) = unsigned.strip_prefix(prefix) {
            let magnitude = u64::from_str_radix(digits, radix).ok()? as f64;
            return Some(if negative { -magnitude } else { magnitude });
        }
    }

    let (mantissa, exponent) =
        unsigned
            .split_once(['e', 'E'])
            .map_or((unsigned, None), |(mantissa, exponent)| {
                (
                    mantissa,
                    Some(exponent.strip_prefix(['+', '-']).unwrap_or(exponent)),
                )
            });
    let mut digits = 0;
    let mut dot = false;
    for byte in mantissa.bytes() {
        match byte {
            b'0'..=b'9' => digits += 1,
            b'.' if !dot => dot = true,
            _ => return None,
        }
    }
    if digits == 0
        || exponent.is_some_and(|digits| !digits.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    // Bun treats a trailing exponent marker or sign as an exponent of zero.
    if exponent == Some("") {
        text.split_once(['e', 'E'])?.0.parse().ok()
    } else {
        text.parse().ok()
    }
}

pub fn display_number(number: f64) -> String {
    match number {
        f64::INFINITY => "Infinity".into(),
        f64::NEG_INFINITY => "-Infinity".into(),
        0.0 => "0".into(),
        number if number.is_finite() && !(1e-6..1e21).contains(&number.abs()) => {
            let scientific = format!("{number:e}");
            let (mantissa, exponent) = scientific.split_once('e').expect("scientific notation");
            if exponent.starts_with('-') {
                scientific
            } else {
                format!("{mantissa}e+{exponent}")
            }
        }
        _ => number.to_string(),
    }
}

pub fn duplicate_keys(yaml: &str) -> Vec<&str> {
    let mut seen = HashSet::new();
    let mut reported = HashSet::new();
    pattern("^([A-Za-z_][A-Za-z0-9_]*):", "m")
        .find_iter(yaml)
        .filter_map(|found| found.group(1).map(|range| &yaml[range]))
        .filter(|field| !seen.insert(*field) && reported.insert(*field))
        .collect()
}

pub fn nonempty_string(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !trim(text).is_empty())
}

pub fn leaked_tags(content: &str) -> impl Iterator<Item = &'static str> {
    ["L1", "L2", "L3-A", "L3-B", "L4", "L4-A", "L4-B", "L5"]
        .into_iter()
        .filter(move |tag| {
            pattern(&format!("(^|[^A-Za-z0-9-]){tag}([^A-Za-z0-9-]|$)"), "")
                .find(content)
                .is_some()
        })
}

pub fn slice_section<'a>(body: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let first = body.find(start)?;
    let last = body[first + start.len()..]
        .find(end)
        .map_or(body.len(), |relative| first + start.len() + relative);
    Some(&body[first..last])
}

pub fn list_items(block: &str) -> usize {
    pattern(r"^\s*[-*]\s+", "m").find_iter(block).count()
}

pub fn escape_regex(text: &str) -> String {
    let mut escaped = String::new();
    for ch in text.chars() {
        if ".*+?^$()|[]{}\\".contains(ch) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

pub fn markdown_headings<'a>(
    content: &'a str,
    headings: &[&str],
) -> Vec<(Vec<Range<usize>>, Option<&'a str>)> {
    headings
        .iter()
        .enumerate()
        .map(|(index, heading)| {
            let matches: Vec<_> = pattern(&format!(r"^{}\s*$", escape_regex(heading)), "m")
                .find_iter(content)
                .map(|found| found.range())
                .collect();
            let body = if let [range] = matches.as_slice() {
                let rest = &content[range.end..];
                // Emptiness is reported only if the next expected heading is found.
                if let Some(next) = headings.get(index + 1) {
                    rest.split_once(next).map(|(body, _)| body)
                } else {
                    Some(rest)
                }
            } else {
                None
            };
            (matches, body)
        })
        .collect()
}
