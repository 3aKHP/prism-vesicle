use std::{ffi::OsString, path::Path};

use serde_json::{Value, json};
use vesicle_attachments::materialize_message_images;
use vesicle_session::{
    SessionError, SessionStore, SnapshotHead, SnapshotOptions, build_candidate_tree,
    candidate_post_states, list_sessions, load_session_records, load_session_snapshot,
    parse_session_json, rollback_session_migration,
};
use vesicle_tools::roots::is_writable_project_path;

pub(crate) fn run(args: &[OsString]) -> Result<Value, SessionError> {
    match args {
        [action, flag, data] if action == "budget-check" && flag == "--budget-json" => {
            crate::session_compaction::budget(string(data)?)
        }
        [action, title_action, root, id, args @ ..] if action == "title" => {
            crate::session_compaction::title(
                string(title_action)?,
                Path::new(root),
                string(id)?,
                args,
            )
        }
        [action, root, id, args @ ..]
            if matches!(
                action.to_str(),
                Some("segment" | "context-status" | "compact" | "compact-from-point")
            ) =>
        {
            crate::session_compaction::run(string(action)?, Path::new(root), string(id)?, args)
        }
        [action, root] if action == "list" => {
            list_sessions(Path::new(root), false).map(Value::Array)
        }
        [action, root, flag] if action == "list" && flag == "--include-subagents" => {
            list_sessions(Path::new(root), true).map(Value::Array)
        }
        [action, root, id] if action == "candidate-tree" => {
            let records = load_session_records(Path::new(root), string(id)?)?;
            Ok(json!({
                "candidateTree": build_candidate_tree(&records)?,
                "candidateBundles": candidate_post_states(&records, is_writable_project_path)
            }))
        }
        [action, root, id, flags @ ..] if action == "snapshot" => {
            snapshot(Path::new(root), string(id)?, flags)
        }
        [action, root, id, flags @ ..] if action == "append" => {
            append(Path::new(root), string(id)?, flags)
        }
        [action, root, id] if action == "migrate-preflight" => {
            Ok(crate::migration::preflight(Path::new(root), string(id)?))
        }
        [action, root, id, flags @ ..] if action == "migrate" => {
            crate::migration::commit(Path::new(root), string(id)?, flags)
        }
        [action, root, id, archive, flags @ ..] if action == "migrate-rollback" => {
            let mut paths = Vec::new();
            let mut flags = flags;
            while let [flag, path, rest @ ..] = flags {
                if flag != "--protect-path" {
                    return Err(usage());
                }
                paths.push(string(path)?);
                flags = rest;
            }
            if !flags.is_empty() {
                return Err(usage());
            }
            rollback_session_migration(Path::new(root), string(id)?, string(archive)?, &paths)
        }
        [action, root, id, args @ ..] => {
            crate::checkpoints::run(string(action)?, Path::new(root), string(id)?, args)
        }
        _ => Err(usage()),
    }
}

fn snapshot(root: &Path, id: &str, mut flags: &[OsString]) -> Result<Value, SessionError> {
    let mut options = SnapshotOptions::default();
    let mut materialize = false;
    while !flags.is_empty() {
        match flags {
            [flag, head, rest @ ..]
                if flag == "--head" && matches!(options.head, SnapshotHead::Latest) =>
            {
                options.head = SnapshotHead::At(string(head)?);
                flags = rest;
            }
            [flag, rest @ ..]
                if flag == "--synthesize-dangling" && !options.synthesize_dangling_tool_results =>
            {
                options.synthesize_dangling_tool_results = true;
                flags = rest;
            }
            [flag, rest @ ..] if flag == "--materialize-images" && !materialize => {
                materialize = true;
                flags = rest;
            }
            _ => return Err(usage()),
        }
    }
    let mut snapshot = load_session_snapshot(root, id, options)?;
    if materialize {
        let images: Vec<_> = snapshot["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|message| message["images"].as_array().into_iter().flatten())
            .cloned()
            .collect();
        let materialized =
            materialize_message_images(root, &images).map_err(SessionError::attachment)?;
        snapshot["materializedHashes"] = json!(
            materialized
                .into_iter()
                .map(|image| image.sha256)
                .collect::<Vec<_>>()
        );
    }
    Ok(snapshot)
}

fn append(root: &Path, id: &str, mut flags: &[OsString]) -> Result<Value, SessionError> {
    let mut input = None;
    let mut selection = None;
    while !flags.is_empty() {
        let [flag, value, rest @ ..] = flags else {
            return Err(usage());
        };
        if flag == "--json" && input.is_none() {
            input = Some(parse_session_json(string(value)?)?);
        } else if (flag == "--parent" || flag == "--expected-head") && selection.is_none() {
            selection = Some((flag == "--expected-head", string(value)?));
        } else {
            return Err(usage());
        }
        flags = rest;
    }
    let input = input.ok_or_else(usage)?;
    let store = SessionStore::create(root, id)?;
    match selection {
        Some((true, head)) => store.append_if_head(Some(head), input),
        Some((false, parent)) => store.append_at_parent(Some(parent), input),
        None => store.append(input),
    }
}

pub(super) fn string(value: &OsString) -> Result<&str, SessionError> {
    value
        .to_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(usage)
}

pub(super) fn usage() -> SessionError {
    SessionError::new(
        "session.invalid_arguments",
        "Invalid session arguments. See --help for available commands.",
    )
}
