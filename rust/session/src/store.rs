use std::{collections::HashSet, fs::File, io::Read, path::Path};

use serde_json::{Map, Value, json};

use crate::{
    SessionError,
    fields::{array, kind, pick, put},
    host_state, interactions, projector, quality_state, records, repair, session_paths as paths,
    stage, title,
};

pub(crate) const MAX_SESSION_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Default, Clone, Copy)]
pub enum SnapshotHead<'a> {
    #[default]
    Latest,
    At(&'a str),
    Empty,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SnapshotOptions<'a> {
    pub head: SnapshotHead<'a>,
    pub synthesize_dangling_tool_results: bool,
}

/// Resolve a head to its normalized ancestor records without projecting provider history.
pub fn active_session_branch<'a>(
    records: &'a [Value],
    head: SnapshotHead<'_>,
) -> Result<Vec<&'a Value>, SessionError> {
    Ok(match head {
        SnapshotHead::Latest => records::branch_refs(records, None)?,
        SnapshotHead::At(uuid) => records::branch_refs(records, Some(uuid))?,
        SnapshotHead::Empty => Vec::new(),
    })
}

pub fn load_session_records(root: &Path, session_id: &str) -> Result<Vec<Value>, SessionError> {
    paths::validate_id(session_id)?;
    let directory = paths::Directory::open(root, false)?;
    load_records(&directory, session_id)
}

pub(crate) fn load_records(
    directory: &paths::Directory,
    session_id: &str,
) -> Result<Vec<Value>, SessionError> {
    let mut file = directory.open_file(&format!("{session_id}.jsonl"), paths::FileAccess::Read)?;
    let text = read_session_text(&mut file)?;
    parse_session(&text, session_id)
}

pub(crate) fn read_session_text(file: &mut File) -> Result<String, SessionError> {
    if file.metadata().map_err(SessionError::io)?.len() > MAX_SESSION_BYTES {
        return Err(SessionError::input_too_large());
    }
    let mut bytes = Vec::new();
    file.take(MAX_SESSION_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(SessionError::io)?;
    if bytes.len() as u64 > MAX_SESSION_BYTES {
        return Err(SessionError::input_too_large());
    }
    String::from_utf8(bytes)
        .map_err(|_| SessionError::new("session.invalid_utf8", "Session file must be UTF-8."))
}

pub(crate) fn parse_session(text: &str, session_id: &str) -> Result<Vec<Value>, SessionError> {
    let records = records::parse(text, records::Scope::Full)?;
    if records
        .first()
        .is_some_and(|record| record["sessionId"] != session_id)
    {
        return Err(SessionError::new(
            "session.mixed_identity",
            "Record session ID does not match the session filename.",
        ));
    }
    Ok(records)
}

pub fn load_session_snapshot(
    root: &Path,
    session_id: &str,
    options: SnapshotOptions<'_>,
) -> Result<Value, SessionError> {
    project_session_records(
        session_id,
        &load_session_records(root, session_id)?,
        options,
    )
}

pub fn project_session_records(
    session_id: &str,
    all: &[Value],
    options: SnapshotOptions<'_>,
) -> Result<Value, SessionError> {
    let active = match options.head {
        SnapshotHead::Latest => records::branch(all, None)?,
        SnapshotHead::At(uuid) => records::branch(all, Some(uuid))?,
        SnapshotHead::Empty => Vec::new(),
    };
    let projector::History {
        mut messages,
        assets,
        harness,
    } = projector::project(&active)?;
    let mut snapshot = object(host_state::project_full(all)?);
    if !snapshot.contains_key("harness") {
        put(&mut snapshot, "harness", harness);
    }
    put(&mut snapshot, "assets", assets);
    put(&mut snapshot, "title", title::project_session_title(all));
    let usage = title::project_session_title_usage(all);
    put(
        &mut snapshot,
        "auxiliaryUsage",
        (!usage.is_empty()).then_some(Value::Array(usage)),
    );
    put(
        &mut snapshot,
        "stageBootstrap",
        active
            .iter()
            .filter(|record| record["role"] == "system")
            .find_map(|record| stage::parse_stage_bootstrap(&record["metadata"]["stageBootstrap"])),
    );
    let interaction = interactions::recover(&active);
    let preserved = if options.synthesize_dangling_tool_results {
        HashSet::new()
    } else {
        [
            "pendingGate",
            "pendingEngineSwitch",
            "pendingUserQuestion",
            "pendingPermission",
        ]
        .iter()
        .filter_map(|key| {
            interaction
                .get(*key)
                .and_then(|value| value["toolCallId"].as_str())
        })
        .collect()
    };
    repair::repair(&mut messages, &active, &preserved);
    snapshot.extend(interaction);
    snapshot.extend(quality_state::project(&active));
    snapshot.insert("sessionId".into(), json!(session_id));
    snapshot.insert(
        "headUuid".into(),
        json!(active.last().and_then(|record| record["uuid"].as_str())),
    );
    snapshot.insert("records".into(), Value::Array(active));
    snapshot.insert("messages".into(), Value::Array(messages));
    Ok(Value::Object(snapshot))
}

pub fn list_sessions(root: &Path, include_subagents: bool) -> Result<Vec<Value>, SessionError> {
    let directory = match paths::Directory::open(root, false) {
        Ok(directory) => directory,
        Err(error) if error.code == "session.not_found" => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut summaries = Vec::new();
    let mut files = directory.file_names()?;
    files.sort();
    for filename in files {
        let Some(id) = filename
            .to_str()
            .and_then(|name| name.strip_suffix(".jsonl"))
        else {
            continue;
        };
        paths::validate_id(id)?;
        #[cfg(unix)]
        let records = load_records(&directory, id)?;
        #[cfg(not(unix))]
        let records = load_session_records(root, id)?;
        if !include_subagents
            && records
                .first()
                .is_some_and(|record| kind(record) == "subagent-session")
        {
            continue;
        }
        if let Some(summary) = summarize(id, &records)? {
            summaries.push(summary);
        }
    }
    summaries.sort_by(|a, b| b["updatedAt"].as_str().cmp(&a["updatedAt"].as_str()));
    Ok(summaries)
}

fn summarize(session_id: &str, all: &[Value]) -> Result<Option<Value>, SessionError> {
    let records = records::branch(all, None)?;
    let (Some(first), Some(last)) = (records.first(), records.last()) else {
        return Ok(None);
    };
    let preview = records
        .iter()
        .filter(|record| record["role"] == "user")
        .filter_map(|record| record["content"].as_str())
        .find(|content| *content != "(no user message)")
        .unwrap_or("(no user message)");
    let preview = if preview.encode_utf16().count() > 80 {
        format!(
            "{}...",
            String::from_utf16_lossy(&preview.encode_utf16().take(77).collect::<Vec<_>>())
        )
    } else {
        preview.to_owned()
    };
    let mut summary = json!({
        "sessionId": session_id, "startedAt": first["ts"], "updatedAt": last["ts"],
        "recordCount": all.len(), "preview": preview
    });
    if let Some(title) = title::project_session_title(all) {
        summary["title"] = title["title"].clone();
        summary["titleSource"] = title["source"].clone();
    }
    summary
        .as_object_mut()
        .expect("summary object")
        .extend(pending_summary(&records));
    Ok(Some(summary))
}

fn pending_summary(records: &[Value]) -> Map<String, Value> {
    let interactions = interactions::recover(records);
    let mut summary = Map::new();
    for (key, field, keys) in [
        ("pendingGate", "gate", &["gate", "summary"][..]),
        (
            "pendingEngineSwitch",
            "request",
            &["targetEngine", "reason"][..],
        ),
    ] {
        if let Some(value) = interactions.get(key) {
            summary.insert(key.into(), Value::Object(pick(&value[field], keys)));
        }
    }
    if let Some(value) = interactions
        .get("pendingUserQuestion")
        .or_else(|| interactions.get("pendingDelegationDecisionRecovery"))
    {
        summary.insert(
            "pendingUserQuestion".into(),
            Value::Object(pick(&value["question"], &["header", "question"])),
        );
    }
    if let Some(value) = interactions.get("pendingPermission") {
        let mut permission = json!({"tool": value["toolName"]});
        if let Some(command) = value["executionPlan"].get("command") {
            permission["command"] = command.clone();
        }
        summary.insert("pendingPermission".into(), permission);
    }
    put(
        &mut summary,
        "pendingDelegationRetry",
        interactions.get("pendingDelegationRetry").cloned(),
    );
    if let Some(decision) = quality_state::pending_decision(records) {
        let request = &decision["request"];
        summary.insert("pendingQuality".into(), json!({"state": "decision", "producer": request["producer"], "findingCount": request["findingCount"]}));
    } else if let Some(rewrite) = quality_state::pending_rewrite(records) {
        let finding_count = quality_state::events(records)
            .last()
            .map_or(0, |event| array(&event["findingIds"]).len());
        summary.insert("pendingQuality".into(), json!({"state": "interrupted", "producer": rewrite["producer"], "findingCount": finding_count}));
    }
    summary
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(fields) => fields,
        _ => unreachable!("host state is an object"),
    }
}
