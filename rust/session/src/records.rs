use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use crate::{InspectError, provider_state};

#[derive(Clone, Copy)]
pub(super) enum Scope {
    Inspect,
    Full,
    CandidateRecovery,
}

pub(super) fn parse(input: &str, scope: Scope) -> Result<Vec<Value>, InspectError> {
    let mut records = Vec::new();
    let mut ids = HashMap::new();
    let mut session_id = None;
    let mut previous = Value::Null;
    let parsed = input
        .lines()
        .enumerate()
        .filter(|(_, text)| {
            !(if matches!(scope, Scope::Full) {
                crate::fields::trim(text)
            } else {
                text.trim()
            })
            .is_empty()
        })
        .map(|(line, text)| {
            let value = parse_line(text, scope).map_err(|mut error| {
                error.line = Some(line + 1);
                error
            })?;
            Ok((line, value))
        });
    // TypeScript parses all JSON lines before normalizing records. Preserve
    // that error precedence in Full while retaining the S1 inspection order.
    let parsed: Box<dyn Iterator<Item = Result<(usize, Value), InspectError>>> =
        if matches!(scope, Scope::Full) {
            Box::new(parsed.collect::<Result<Vec<_>, _>>()?.into_iter().map(Ok))
        } else {
            Box::new(parsed)
        };
    for raw in parsed {
        let (line, value) = raw?;
        let record = normalize(value, records.len(), &previous, &mut session_id, scope).map_err(
            |mut error| {
                error.line = Some(line + 1);
                error
            },
        )?;
        let uuid = record["uuid"].as_str().expect("normalized UUID");
        if ids.contains_key(uuid) {
            return Err(InspectError {
                code: "session.duplicate_uuid",
                line: Some(line + 1),
            });
        }
        if !matches!(scope, Scope::Full) {
            // S1 requires backward links throughout the physical record stream.
            if let Some(parent) = record["parentUuid"].as_str()
                && !ids.contains_key(parent)
            {
                return Err(InspectError {
                    code: "session.invalid_parent",
                    line: Some(line + 1),
                });
            }
            validate_selection(&record, &records, &ids).map_err(|mut error| {
                error.line = Some(line + 1);
                error
            })?;
        }
        ids.insert(uuid.to_owned(), records.len());
        previous = record["uuid"].clone();
        records.push(record);
    }
    if records.is_empty() && !matches!(scope, Scope::Full) {
        return Err(InspectError::new("session.empty"));
    }
    Ok(records)
}

pub(super) fn parse_line(text: &str, scope: Scope) -> Result<Value, InspectError> {
    crate::json::parse(text, 0).or_else(|error| {
        if matches!(scope, Scope::Full)
            && let Some(repaired) = replace_lone_surrogates(text)
        {
            return crate::json::parse(&repaired, 0);
        }
        Err(error)
    })
}

// JSON.stringify can emit a lone surrogate after truncating a UTF-16 string.
fn replace_lone_surrogates(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut repaired = String::new();
    let mut copied = 0;
    let mut in_string = false;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => in_string = !in_string,
            b'\\' if in_string => {
                if let Some(high) = surrogate_escape(&bytes[index..]) {
                    if high && surrogate_escape(&bytes[index + 6..]) == Some(false) {
                        index += 12;
                        continue;
                    }
                    repaired.push_str(&text[copied..index]);
                    repaired.push_str(r"\uFFFD");
                    index += 6;
                    copied = index;
                    continue;
                }
                index += 1;
            }
            _ => {}
        }
        index += 1;
    }
    (copied != 0).then(|| {
        repaired.push_str(&text[copied..]);
        repaired
    })
}

// Some(true) is a high surrogate, Some(false) a low surrogate.
fn surrogate_escape(bytes: &[u8]) -> Option<bool> {
    match bytes {
        [b'\\', b'u', b'd' | b'D', digit, a, b, ..]
            if a.is_ascii_hexdigit() && b.is_ascii_hexdigit() =>
        {
            match digit.to_ascii_lowercase() {
                b'8'..=b'b' => Some(true),
                b'c'..=b'f' => Some(false),
                _ => None,
            }
        }
        _ => None,
    }
}

pub(super) fn normalize(
    mut value: Value,
    index: usize,
    previous: &Value,
    session_id: &mut Option<String>,
    scope: Scope,
) -> Result<Value, InspectError> {
    let record = value
        .as_object_mut()
        .ok_or_else(|| InspectError::new("session.invalid_record"))?;
    let id = record
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| InspectError::new("session.invalid_record"))?
        .to_owned();
    if session_id.as_ref().is_some_and(|expected| expected != &id) {
        return Err(InspectError::new("session.mixed_identity"));
    }
    *session_id = Some(id.clone());
    if !record.get("ts").is_some_and(Value::is_string)
        || !record.get("content").is_some_and(Value::is_string)
        || !matches!(
            record.get("role").and_then(Value::as_str),
            Some("system" | "user" | "assistant" | "tool")
        )
    {
        return Err(InspectError::new("session.invalid_record"));
    }
    match record.get("uuid") {
        value if matches!(scope, Scope::Full) && !value.is_some_and(Value::is_string) => {
            record.insert("uuid".into(), json!(format!("{id}:legacy:{index}")));
        }
        None => {
            record.insert("uuid".into(), json!(format!("{id}:legacy:{index}")));
        }
        Some(Value::String(uuid)) if uuid.is_empty() => {
            record.insert("uuid".into(), json!(format!("{id}:legacy:{index}")));
        }
        Some(Value::String(_)) => {}
        _ => return Err(InspectError::new("session.invalid_record")),
    }
    match record.get("parentUuid") {
        None => {
            record.insert("parentUuid".into(), previous.clone());
        }
        Some(Value::Null) => {}
        Some(Value::String(parent)) if !parent.is_empty() || matches!(scope, Scope::Full) => {}
        _ if matches!(scope, Scope::Full) => {
            record.insert("parentUuid".into(), previous.clone());
        }
        _ => return Err(InspectError::new("session.invalid_parent")),
    }
    if matches!(scope, Scope::Full) {
        if record
            .get("metadata")
            .is_some_and(|value| !value.is_object())
        {
            return Err(InspectError::new("session.invalid_metadata"));
        }
        return Ok(value);
    }
    let recovery = matches!(scope, Scope::CandidateRecovery);
    if record["role"] == "tool" && !recovery {
        return Err(InspectError::new("session.unsupported_tool_history"));
    }
    if let Some(metadata) = record.get("metadata") {
        let metadata = metadata
            .as_object()
            .ok_or_else(|| InspectError::new("session.invalid_metadata"))?;
        if metadata.contains_key("toolCalls") && !recovery {
            return Err(InspectError::new("session.unsupported_tool_history"));
        }
        if let Some(kind) = metadata.get("kind") {
            let supported = matches!(
                kind.as_str(),
                Some(
                    "candidate-selection"
                        | "session-migration"
                        | "skill-catalog"
                        | "provider-switch"
                        | "engine-switch"
                        | "thinking-switch"
                        | "reasoning-switch"
                        | "permission-mode-switch"
                )
            ) || (recovery
                && matches!(
                    kind.as_str(),
                    Some(
                        "candidate-file-state"
                            | "candidate-file-restored"
                            | "file-history-snapshot"
                    )
                ));
            if record["role"] != "system" || !supported {
                return Err(InspectError::new("session.unsupported_kind"));
            }
            if kind == "candidate-selection"
                && (metadata
                    .get("forkPointUuid")
                    .and_then(Value::as_str)
                    .is_none_or(|id| id.is_empty())
                    || metadata
                        .get("selectedLeafUuid")
                        .and_then(Value::as_str)
                        .is_none_or(|id| id.is_empty())
                    || metadata.get("selectedLeafUuid") != record.get("parentUuid"))
            {
                return Err(InspectError::new("session.invalid_selection"));
            }
        }
        if let Some(state) = metadata.get("providerState") {
            provider_state::validate(state)?;
        }
    }
    Ok(value)
}

fn validate_selection(
    record: &Value,
    records: &[Value],
    ids: &HashMap<String, usize>,
) -> Result<(), InspectError> {
    if record["metadata"]["kind"] != "candidate-selection" {
        return Ok(());
    }
    let invalid = || InspectError::new("session.invalid_selection");
    let mut cursor = record["parentUuid"].as_str().ok_or_else(invalid)?;
    let leaf = &records[*ids.get(cursor).ok_or_else(invalid)?];
    if leaf["role"] == "system" {
        return Err(invalid());
    }
    loop {
        let ancestor = &records[*ids.get(cursor).ok_or_else(invalid)?];
        if ancestor["role"] == "user" {
            return if ancestor["uuid"] == record["metadata"]["forkPointUuid"] {
                Ok(())
            } else {
                Err(invalid())
            };
        }
        cursor = ancestor["parentUuid"].as_str().ok_or_else(invalid)?;
    }
}

pub(super) fn branch(records: &[Value], head: Option<&str>) -> Result<Vec<Value>, InspectError> {
    Ok(branch_refs(records, head)?.into_iter().cloned().collect())
}

pub(super) fn branch_refs<'a>(
    records: &'a [Value],
    head: Option<&str>,
) -> Result<Vec<&'a Value>, InspectError> {
    let mut selected = Vec::new();
    walk_ancestry(records, head, |record| selected.push(record))?;
    selected.reverse();
    Ok(selected)
}

pub(super) fn validate_ancestry(records: &[Value], head: Option<&str>) -> Result<(), InspectError> {
    walk_ancestry(records, head, |_| {})
}

fn walk_ancestry<'a>(
    records: &'a [Value],
    head: Option<&str>,
    mut visit: impl FnMut(&'a Value),
) -> Result<(), InspectError> {
    let by_id: HashMap<&str, &Value> = records
        .iter()
        .map(|record| (record["uuid"].as_str().expect("normalized UUID"), record))
        .collect();
    let mut cursor = head.or_else(|| records.last().and_then(|record| record["uuid"].as_str()));
    let mut visited = HashSet::new();
    while let Some(uuid) = cursor {
        let record = by_id.get(uuid).ok_or_else(|| {
            InspectError::new(if visited.is_empty() {
                "session.head_not_found"
            } else {
                "session.invalid_parent"
            })
        })?;
        if !visited.insert(uuid) {
            return Err(InspectError::new("session.parent_cycle"));
        }
        visit(record);
        cursor = record["parentUuid"].as_str();
    }
    Ok(())
}
