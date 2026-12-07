//! Harness migration storage transaction. The host supplies the offline preflight.

use std::{
    fmt::Write as _,
    fs, io,
    path::{Component, Path},
    time::SystemTime,
};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    SessionError, SessionStore,
    append_store::{Parent, SessionLock, head, new_uuid},
    fields::{kind, nonempty, trim},
    identity, records,
    session_paths::{self, Directory, FileAccess, StagedFile},
    store::{MAX_SESSION_BYTES, parse_session, read_session_text},
};

const ARCHIVE_PREFIX: &str = ".vesicle/sessions/archive/";

pub struct MigrationPlan {
    pub from: Value,
    pub to: Value,
    pub preflight: Value,
    pub skills: Option<Value>,
}

pub fn migrate_session(
    root: &Path,
    id: &str,
    expected_head: Option<&str>,
    fault_after_archive: bool,
    preflight: impl FnOnce(&[Value]) -> Result<MigrationPlan, SessionError>,
) -> Result<Value, SessionError> {
    session_paths::validate_id(id)?;
    let sessions = phased("lock", Directory::open(root, false))?;
    let _migration_lock = phased(
        "lock",
        SessionLock::acquire(&sessions, format!("{id}.migration.lock")),
    )?;
    let name = format!("{id}.jsonl");
    let store = SessionStore::at(root, id)?;
    let blocked = |error: SessionError| {
        SessionError::new(
            "migration.preflight_blocked",
            format!("resume: The session transcript cannot be read: {error}"),
        )
        .in_phase("preflight")
    };
    let source = read(&sessions, &name).map_err(blocked)?;
    let records = parse_session(&source, id).map_err(blocked)?;
    let plan = phased("preflight", preflight(&records))?;
    let validate = |identity| {
        phased(
            "preflight",
            identity::validate(identity).map_err(Into::into),
        )
    };
    validate(&plan.to)?;
    if !plan.from.is_null() {
        validate(&plan.from)?;
    }
    if plan.from == plan.to {
        return Err(SessionError::new(
            "migration.not_needed",
            "The session already uses the active Harness.",
        )
        .in_phase("preflight"));
    }
    if expected_head.is_some() {
        phased("commit", Parent::Compare(expected_head).resolve(&records))?;
    }
    let expected_head = head(&records);
    let digest = sha256(&source);

    let archives = phased("archive", sessions.archive(true))?;
    let archive_name = phased("archive", publish_archive(&archives, id, &source, &digest))?;
    let archive_path = format!("{ARCHIVE_PREFIX}{archive_name}");
    if fault_after_archive {
        return Err(SessionError::new(
            "migration.fault_injected",
            format!(
                "Interrupted after publishing {archive_path}, before committing the live rebind."
            ),
        )
        .in_phase("after-archive"));
    }

    let time =
        DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true);
    let migration = json!({
        "migratedAt": time, "from": plan.from, "to": plan.to, "archivePath": archive_path,
        "preflight": plan.preflight,
    });
    let mut metadata = json!({
        "kind": "session-migration", "harness": plan.to, "migration": migration, "archiveSha256": digest,
    });
    if let Some(skills) = plan.skills {
        metadata["skills"] = skills;
    }
    let from = if plan.from.is_null() {
        "an unrecorded Harness baseline".into()
    } else {
        label(&plan.from)
    };
    let target = label(&plan.to);
    let input = json!({
        "role": "system",
        "content": format!("Session Harness baseline migrated from {from} to {target}. Pre-migration transcript archived at {archive_path}."),
        "metadata": metadata,
    });
    let record = match store.append_migration_if_head(&sessions, &source, expected_head, input) {
        Ok(record) => record,
        Err(mut error) => {
            // If the replace reached disk but could not be synced, preserve its backup.
            if error.code != "session.commit_uncertain" {
                discard_archive(&archives, &archive_name, &mut error);
            }
            return Err(error.in_phase("commit"));
        }
    };

    let tag = json!({
        "ts": time, "parentUuid": expected_head, "sessionId": id, "role": "system",
        "content": format!("Session archived before migrating its Harness baseline to {target}."),
        "metadata": {
            "kind": "session-archive",
            "archive": { "archivedAt": time, "from": plan.from, "to": plan.to, "reason": "harness-migration" }
        },
    });
    let tag_error = tag_archive(&archives, &archive_name, &source, &records, tag).err();
    let mut result = json!({
        "archivePath": archive_path, "record": record, "archiveTagDegraded": tag_error.is_some(),
    });
    if let Some(error) = tag_error {
        result["archiveTagError"] = json!({"error": error.code, "message": error.message});
    }
    Ok(result)
}

pub fn rollback_session_migration(
    root: &Path,
    id: &str,
    archive_path: &str,
    protect_paths: &[&str],
) -> Result<Value, SessionError> {
    rollback(root, id, archive_path, protect_paths).map_err(|error| error.in_phase("rollback"))
}

fn rollback(
    root: &Path,
    id: &str,
    archive_path: &str,
    protect_paths: &[&str],
) -> Result<Value, SessionError> {
    session_paths::validate_id(id)?;
    let name = format!("{id}.jsonl");
    let archive_name = archive_path
        .strip_prefix(ARCHIVE_PREFIX)
        .filter(|candidate| {
            *candidate == name
                || candidate
                    .strip_prefix(id)
                    .and_then(|suffix| suffix.strip_prefix(".migrated-"))
                    .and_then(|suffix| suffix.strip_suffix(".jsonl"))
                    .and_then(|number| {
                        number
                            .parse::<u64>()
                            .ok()
                            .filter(|n| *n >= 2 && n.to_string() == number)
                    })
                    .is_some()
        })
        .ok_or_else(|| {
            rollback_conflict("Expected a project-relative migration archive for this session.")
        })?;

    let root = fs::canonicalize(root).map_err(SessionError::io)?;
    let sessions = Directory::open(&root, false)?;
    let _migration_lock = SessionLock::acquire(&sessions, format!("{id}.migration.lock"))?;
    let _append_lock = SessionLock::acquire(&sessions, format!("{name}.lock"))?;
    check_protected_paths(&root, protect_paths)?;

    let live = read(&sessions, &name)?;
    let records = parse_session(&live, id)?;
    let archives = sessions.archive(false)?;
    let archive = read(&archives, archive_name)?;
    if archive == live {
        return Ok(json!({"archivePath": archive_path, "restored": false}));
    }

    let migration = records
        .last()
        .filter(|record| {
            record["role"] == "system"
                && kind(record) == "session-migration"
                && record["metadata"]["migration"]["archivePath"] == archive_path
        })
        .ok_or_else(|| {
            rollback_conflict("The live tip is no longer the migration for this archive.")
        })?;
    let metadata = &migration["metadata"];
    let payload = &metadata["migration"];
    identity::validate_migration(payload).map_err(rollback_conflict)?;
    let archived_records = parse_session(&archive, id)?;
    let mut restored = archived_records.as_slice();
    let mut source = archive.as_str();
    if let Some(tag) = archived_records
        .last()
        .filter(|record| kind(record) == "session-archive")
    {
        let tag_metadata = &tag["metadata"]["archive"];
        source = without_last_line(source);
        // TypeScript tags the physical tail before legacy UUID normalization.
        let legacy_parent = tag["parentUuid"].is_null()
            && tag["parentUuid"] != migration["parentUuid"]
            && source
                .lines()
                .rev()
                .find(|line| !trim(line).is_empty())
                .map(|line| records::parse_line(line, records::Scope::Full))
                .transpose()?
                .is_some_and(|tail| nonempty(&tail["uuid"]).is_none());
        if tag["role"] != "system"
            || (!legacy_parent && tag["parentUuid"] != migration["parentUuid"])
            || tag_metadata["reason"] != "harness-migration"
            || tag_metadata["from"] != payload["from"]
            || tag_metadata["to"] != payload["to"]
        {
            return Err(rollback_conflict(
                "The archive tag does not match the live migration.",
            ));
        }
        restored = &restored[..restored.len() - 1];
    }
    let prior = without_last_line(&live);
    let verified = if let Some(digest) = metadata.get("archiveSha256") {
        // A Rust append inserts a separator for a legacy file without a final newline.
        if digest != &sha256(source)
            && let Some(prefix) = source.strip_suffix('\n')
        {
            source = prefix;
        }
        digest == &sha256(source) && (source == prior || prior.strip_suffix('\n') == Some(source))
    } else {
        // TypeScript migrations predate the digest and append to newline-terminated JSONL.
        source == prior
    };
    if !verified {
        return Err(rollback_conflict(
            "The archive bytes do not match the pre-migration transcript.",
        ));
    }
    if json!(head(restored)) != migration["parentUuid"] {
        return Err(rollback_conflict(
            "The archive head does not match the migration parent.",
        ));
    }
    let staged = StagedFile::write(&sessions, &[source.as_bytes()])?;
    check_protected_paths(&root, protect_paths)?;
    staged.replace(&name)?;
    Ok(json!({"archivePath": archive_path, "restored": true}))
}

fn check_protected_paths(root: &Path, protect_paths: &[&str]) -> Result<(), SessionError> {
    for path in protect_paths {
        let relative = Path::new(path);
        if path.is_empty()
            || !relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(rollback_conflict(
                "Protected paths must be project-relative.",
            ));
        }
        let mut parts = relative.components().peekable();
        let mut current = root.to_owned();
        while let Some(part) = parts.next() {
            current.push(part.as_os_str());
            match fs::symlink_metadata(&current) {
                Ok(metadata) if session_paths::redirected(&metadata) => {
                    return Err(rollback_conflict(format!(
                        "Protected path crosses a symlink or reparse point: {path}."
                    )));
                }
                Ok(metadata) if parts.peek().is_some() && metadata.is_dir() => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                _ => {
                    return Err(rollback_conflict(format!(
                        "Protected artifact exists or cannot be checked: {path}."
                    )));
                }
            }
        }
    }
    Ok(())
}

fn publish_archive(
    directory: &Directory,
    id: &str,
    source: &str,
    digest: &str,
) -> Result<String, SessionError> {
    let staged = StagedFile::write(directory, &[source.as_bytes()])?;
    let mut attempt = 1;
    loop {
        let candidate = if attempt == 1 {
            format!("{id}.jsonl")
        } else {
            format!("{id}.migrated-{attempt}.jsonl")
        };
        attempt += 1;
        directory.check_file(&candidate)?;
        match staged.publish(&candidate) {
            Ok(()) => {
                drop(staged);
                let verify = || {
                    if sha256(&read(directory, &candidate)?) != digest {
                        return Err(SessionError::new(
                            "migration.archive_mismatch",
                            "Published archive does not match the live transcript.",
                        ));
                    }
                    directory.sync().map_err(SessionError::io)
                };
                if let Err(mut error) = verify() {
                    discard_archive(directory, &candidate, &mut error);
                    return Err(error);
                }
                return Ok(candidate);
            }
            Err(error) if error.code == "session.already_exists" => {
                directory.check_file(&candidate)?
            }
            Err(error) => return Err(error),
        }
    }
}

fn discard_archive(directory: &Directory, name: &str, error: &mut SessionError) {
    if let Err(cleanup) = directory
        .remove(name)
        .and_then(|()| directory.sync().map_err(SessionError::io))
    {
        error.message.push_str(&format!(
            " Could not clean up {ARCHIVE_PREFIX}{name}: {cleanup}"
        ));
    }
}

fn tag_archive(
    directory: &Directory,
    name: &str,
    source: &str,
    records: &[Value],
    mut tag: Value,
) -> Result<(), SessionError> {
    if read(directory, name)? != source {
        return Err(SessionError::new(
            "migration.archive_mismatch",
            "The archive changed before tagging.",
        ));
    }
    let uuid = loop {
        let uuid = new_uuid()?;
        if !records.iter().any(|record| record["uuid"] == uuid) {
            break uuid;
        }
    };
    tag["uuid"] = json!(uuid);
    let line = format!(
        "{}{}\n",
        if source.is_empty() || source.ends_with('\n') {
            ""
        } else {
            "\n"
        },
        tag
    );
    if (source.len() + line.len()) as u64 > MAX_SESSION_BYTES {
        return Err(SessionError::input_too_large());
    }
    StagedFile::write(directory, &[source.as_bytes(), line.as_bytes()])?.replace(name)
}

fn read(directory: &Directory, name: &str) -> Result<String, SessionError> {
    read_session_text(&mut directory.open_file(name, FileAccess::Read)?)
}

fn without_last_line(text: &str) -> &str {
    let line = text.trim_end();
    &text[..line.rfind('\n').map_or(0, |index| index + 1)]
}

fn sha256(text: &str) -> String {
    let mut digest = String::with_capacity(64);
    for byte in Sha256::digest(text.as_bytes()) {
        let _ = write!(digest, "{byte:02x}");
    }
    digest
}

fn label(identity: &Value) -> String {
    format!(
        "{}@{}",
        identity["packId"].as_str().unwrap_or_default(),
        identity["packVersion"].as_str().unwrap_or_default()
    )
}

fn rollback_conflict(message: impl Into<String>) -> SessionError {
    SessionError::new("migration.rollback_conflict", message)
}

fn phased<T>(phase: &'static str, result: Result<T, SessionError>) -> Result<T, SessionError> {
    result.map_err(|error| error.in_phase(phase))
}
