use std::{collections::BTreeMap, fmt::Write as _};

use sha2::{Digest, Sha256};

use crate::types::{
    ParseSkillResult, ParsedSkillMarkdown, SkillDiagnostic, SkillDiagnosticKind, SkillMetadata,
};

/// Maximum `SKILL.md` size accepted into the inventory.
pub const MAX_SKILL_FILE_BYTES: usize = 64 * 1024;

/// Maximum `SKILL.md` line count accepted into the inventory.
pub const MAX_SKILL_LINES: usize = 500;

/// Standard maximum `description` length in Unicode code points.
pub const MAX_DESCRIPTION_CHARS: usize = 1024;

/// Standard maximum `name` length.
pub const MAX_NAME_LENGTH: usize = 64;

const KNOWN_FRONTMATTER_KEYS: [&str; 6] = [
    "name",
    "description",
    "license",
    "compatibility",
    "metadata",
    "allowed-tools",
];

const PLAIN_PREFIX_ALWAYS: [char; 13] = [
    '[', ']', '{', '}', '&', '*', '!', '|', '>', '%', '@', '`', '#',
];
const PLAIN_PREFIX_IF_SPACE: [char; 3] = ['-', '?', ':'];

/// Validate the Skill `name` grammar: 1-64 lowercase alphanumeric segments
/// joined by single hyphens (no leading, trailing, or repeated hyphens).
pub fn is_valid_skill_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_NAME_LENGTH {
        return false;
    }
    name.split('-').all(|segment| {
        !segment.is_empty()
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    })
}

/// Pure strict parser and validator for decoded `SKILL.md` text.
pub fn parse_skill_markdown(content: &str, expected_name: Option<&str>) -> ParseSkillResult {
    let mut diagnostics = Vec::new();

    let bytes = content.len();
    if bytes > MAX_SKILL_FILE_BYTES {
        diagnostics.push(SkillDiagnostic::new(
            SkillDiagnosticKind::OversizedSkill,
            format!("SKILL.md is {bytes} bytes; the limit is {MAX_SKILL_FILE_BYTES}."),
        ));
        return ParseSkillResult::Err { diagnostics };
    }

    let lines = split_lines_crlf(content);
    if lines.len() > MAX_SKILL_LINES {
        diagnostics.push(SkillDiagnostic::new(
            SkillDiagnosticKind::OversizedSkill,
            format!(
                "SKILL.md has {} lines; the limit is {MAX_SKILL_LINES}.",
                lines.len()
            ),
        ));
        return ParseSkillResult::Err { diagnostics };
    }

    let (frontmatter_lines, body) = match split_frontmatter(&lines) {
        Ok(split) => split,
        Err(diagnostic) => {
            diagnostics.push(diagnostic);
            return ParseSkillResult::Err { diagnostics };
        }
    };

    let fields = match parse_frontmatter_yaml(frontmatter_lines) {
        Ok(fields) => fields,
        Err(message) => {
            diagnostics.push(SkillDiagnostic::new(
                SkillDiagnosticKind::ParseError,
                message,
            ));
            return ParseSkillResult::Err { diagnostics };
        }
    };

    for key in &fields.unknown_keys {
        diagnostics.push(SkillDiagnostic::new(
            SkillDiagnosticKind::UnsupportedField,
            format!("Unsupported frontmatter field \"{key}\" is preserved but ignored."),
        ));
    }

    let name = fields.scalars.get("name").map(String::as_str);
    let description = fields.scalars.get("description").map(String::as_str);

    if let Some(diagnostic) = validate_name(name, expected_name) {
        diagnostics.push(diagnostic);
        return ParseSkillResult::Err { diagnostics };
    }
    if let Some(diagnostic) = validate_description(description) {
        diagnostics.push(diagnostic);
        return ParseSkillResult::Err { diagnostics };
    }

    let valid_name = name.expect("validated name").to_owned();
    let valid_description = description.expect("validated description").to_owned();

    let allowed_tools = fields.scalars.get("allowed-tools").map(|raw| {
        diagnostics.push(SkillDiagnostic::new(
            SkillDiagnosticKind::AllowedToolsIgnored,
            "allowed-tools is parsed for compatibility but ignored; the Tool Permission Runtime remains authoritative.",
        ));
        raw.split_whitespace().map(str::to_owned).collect::<Vec<_>>()
    });

    let mut unknown_fields = fields.unknown_keys;
    unknown_fields.sort();

    let metadata = SkillMetadata {
        name: valid_name,
        description: valid_description,
        license: read_optional_string(&fields.scalars, "license"),
        compatibility: read_optional_string(&fields.scalars, "compatibility"),
        metadata: fields.metadata,
        allowed_tools,
        unknown_fields,
    };

    let body_sha256 = sha256_hex(body.as_bytes());
    ParseSkillResult::Ok(Box::new(ParsedSkillMarkdown {
        metadata,
        body,
        body_sha256,
        bytes,
        lines: lines.len(),
        diagnostics,
    }))
}

fn split_lines_crlf(content: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut start = 0;
    let bytes = content.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\r' && index + 1 < bytes.len() && bytes[index + 1] == b'\n' {
            result.push(&content[start..index]);
            index += 2;
            start = index;
        } else if bytes[index] == b'\n' {
            result.push(&content[start..index]);
            index += 1;
            start = index;
        } else {
            index += 1;
        }
    }
    result.push(&content[start..]);
    result
}

fn is_frontmatter_fence(line: &str) -> bool {
    line.strip_prefix("---")
        .is_some_and(|rest| rest.chars().all(char::is_whitespace))
}

fn split_frontmatter<'a>(lines: &'a [&'a str]) -> Result<(&'a [&'a str], String), SkillDiagnostic> {
    if lines.is_empty() || !is_frontmatter_fence(lines[0]) {
        return Err(SkillDiagnostic::new(
            SkillDiagnosticKind::MissingFrontmatter,
            "SKILL.md must start with a --- frontmatter fence.",
        ));
    }
    let Some(close_index) = lines
        .iter()
        .enumerate()
        .skip(1)
        .find_map(|(index, line)| is_frontmatter_fence(line).then_some(index))
    else {
        return Err(SkillDiagnostic::new(
            SkillDiagnosticKind::MissingClosingFence,
            "SKILL.md frontmatter is missing its closing --- fence.",
        ));
    };
    let frontmatter_lines = &lines[1..close_index];
    let body = lines[close_index + 1..].join("\n");
    Ok((frontmatter_lines, body))
}

struct ParsedFields {
    scalars: BTreeMap<String, String>,
    metadata: Option<BTreeMap<String, String>>,
    unknown_keys: Vec<String>,
}

fn parse_frontmatter_yaml(lines: &[&str]) -> Result<ParsedFields, String> {
    let mut scalars = BTreeMap::new();
    let mut metadata: Option<BTreeMap<String, String>> = None;
    let mut unknown_keys = Vec::new();
    let mut metadata_open = false;

    for (index, raw_line) in lines.iter().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let indent_len = raw_line
            .bytes()
            .take_while(|byte| *byte == b' ' || *byte == b'\t')
            .count();
        if indent_len > 0 {
            let indent = &raw_line[..indent_len];
            if indent.contains('\t') {
                return Err(format!(
                    "Frontmatter line {}: tabs are not valid indentation; use spaces.",
                    index + 1
                ));
            }
            if indent_len != 2 || !metadata_open {
                return Err(format!(
                    "Frontmatter line {}: unexpected indentation.",
                    index + 1
                ));
            }
            let (entry_key, entry_val) = parse_map_entry(&raw_line[2..], index)?;
            let map = metadata.get_or_insert_with(BTreeMap::new);
            if map.contains_key(&entry_key) {
                return Err(format!(
                    "Frontmatter line {}: duplicate metadata key \"{entry_key}\".",
                    index + 1
                ));
            }
            map.insert(entry_key, entry_val);
            continue;
        }

        metadata_open = false;
        let Some((raw_key, raw_value)) = raw_line.split_once(':') else {
            return Err(format!(
                "Frontmatter line {}: missing key colon in \"{raw_line}\".",
                index + 1
            ));
        };
        let key = raw_key.trim();
        if key.is_empty() {
            return Err(format!("Frontmatter line {}: empty key.", index + 1));
        }
        if scalars.contains_key(key) {
            return Err(format!(
                "Frontmatter line {}: duplicate key \"{key}\".",
                index + 1
            ));
        }

        if raw_value.trim().is_empty() {
            if key == "metadata" {
                metadata_open = true;
                scalars.insert(key.to_owned(), String::new());
                continue;
            }
            scalars.insert(key.to_owned(), String::new());
            if !KNOWN_FRONTMATTER_KEYS.contains(&key) {
                unknown_keys.push(key.to_owned());
            }
            continue;
        }

        let scalar = extract_scalar_value(raw_value, index)?;
        scalars.insert(key.to_owned(), scalar);
        if !KNOWN_FRONTMATTER_KEYS.contains(&key) {
            unknown_keys.push(key.to_owned());
        }
    }

    Ok(ParsedFields {
        scalars,
        metadata,
        unknown_keys,
    })
}

fn parse_map_entry(raw_line: &str, line_index: usize) -> Result<(String, String), String> {
    let Some((raw_key, raw_value)) = raw_line.split_once(':') else {
        return Err(format!(
            "Frontmatter line {}: metadata entry missing key colon.",
            line_index + 1
        ));
    };
    let key = raw_key.trim();
    if key.is_empty() {
        return Err(format!(
            "Frontmatter line {}: empty metadata key.",
            line_index + 1
        ));
    }
    if raw_value.trim().is_empty() {
        return Ok((key.to_owned(), String::new()));
    }
    Ok((key.to_owned(), extract_scalar_value(raw_value, line_index)?))
}

fn extract_scalar_value(raw_value: &str, line_index: usize) -> Result<String, String> {
    let trimmed = raw_value.trim();
    if trimmed.starts_with('"') {
        parse_double_quoted(trimmed, line_index)
    } else if trimmed.starts_with('\'') {
        parse_single_quoted(trimmed, line_index)
    } else {
        parse_plain_scalar(trimmed, line_index)
    }
}

fn parse_double_quoted(trimmed: &str, line_index: usize) -> Result<String, String> {
    if trimmed.len() < 2 || !trimmed.ends_with('"') {
        return Err(format!(
            "Frontmatter line {}: double-quoted value is not closed on one line.",
            line_index + 1
        ));
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let mut result = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let Some(next) = chars.next() else {
                return Err(format!(
                    "Frontmatter line {}: trailing backslash in double-quoted value.",
                    line_index + 1
                ));
            };
            result.push(match next {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'b' => '\u{0008}',
                'f' => '\u{000c}',
                '0' => '\0',
                '"' => '"',
                '\\' => '\\',
                '/' => '/',
                other => other,
            });
        } else {
            result.push(ch);
        }
    }
    Ok(result)
}

fn parse_single_quoted(trimmed: &str, line_index: usize) -> Result<String, String> {
    if trimmed.len() < 2 || !trimmed.ends_with('\'') {
        return Err(format!(
            "Frontmatter line {}: single-quoted value is not closed on one line.",
            line_index + 1
        ));
    }
    Ok(trimmed[1..trimmed.len() - 1].replace("''", "'"))
}

fn parse_plain_scalar(trimmed: &str, line_index: usize) -> Result<String, String> {
    for indicator in PLAIN_PREFIX_ALWAYS {
        if trimmed.starts_with(indicator) {
            return Err(format!(
                "Frontmatter line {}: a value starting with \"{indicator}\" must be quoted.",
                line_index + 1
            ));
        }
    }
    for indicator in PLAIN_PREFIX_IF_SPACE {
        if let Some(rest) = trimmed.strip_prefix(indicator)
            && (rest.is_empty() || rest.starts_with(' '))
        {
            return Err(format!(
                "Frontmatter line {}: a value starting with \"{indicator} \" must be quoted.",
                line_index + 1
            ));
        }
    }
    if trimmed.contains(": ") || trimmed.ends_with(':') {
        return Err(format!(
            "Frontmatter line {}: value contains \": \"; use quotes to include a colon.",
            line_index + 1
        ));
    }
    if trimmed.contains(" #") {
        return Err(format!(
            "Frontmatter line {}: value contains \" #\"; use quotes or remove the comment.",
            line_index + 1
        ));
    }
    Ok(trimmed.to_owned())
}

fn read_optional_string(scalars: &BTreeMap<String, String>, key: &str) -> Option<String> {
    scalars.get(key).filter(|value| !value.is_empty()).cloned()
}

fn validate_name(name: Option<&str>, expected_name: Option<&str>) -> Option<SkillDiagnostic> {
    let Some(name) = name.filter(|value| !value.is_empty()) else {
        return Some(SkillDiagnostic::new(
            SkillDiagnosticKind::NameMissing,
            "SKILL.md frontmatter is missing a non-empty name.",
        ));
    };
    if !is_valid_skill_name(name) {
        return Some(SkillDiagnostic::new(
            SkillDiagnosticKind::NameInvalid,
            format!(
                "Skill name \"{name}\" must be 1-{MAX_NAME_LENGTH} lowercase alphanumeric segments joined by single hyphens."
            ),
        ));
    }
    if let Some(expected) = expected_name
        && name != expected
    {
        return Some(SkillDiagnostic::new(
            SkillDiagnosticKind::NameDirectoryMismatch,
            format!("Skill name \"{name}\" does not match its directory name \"{expected}\"."),
        ));
    }
    None
}

fn validate_description(description: Option<&str>) -> Option<SkillDiagnostic> {
    let Some(description) = description else {
        return Some(SkillDiagnostic::new(
            SkillDiagnosticKind::DescriptionMissing,
            "SKILL.md frontmatter is missing a description.",
        ));
    };
    if description.trim().is_empty() {
        return Some(SkillDiagnostic::new(
            SkillDiagnosticKind::DescriptionEmpty,
            "Skill description must not be empty.",
        ));
    }
    let chars = description.chars().count();
    if chars > MAX_DESCRIPTION_CHARS {
        return Some(SkillDiagnostic::new(
            SkillDiagnosticKind::DescriptionOversized,
            format!(
                "Skill description is {chars} characters; the limit is {MAX_DESCRIPTION_CHARS}."
            ),
        ));
    }
    None
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}
