use std::{fmt, fs::File, io};

use serde::Serialize;
use serde_json::json;
use vesicle_tools::guarded_fs::{Directory, Kind};

use crate::{
    ENGINES, INSTRUCTION_COMBINED_BUDGET_BYTES as LIMIT, InstructionEngine, InstructionRoots,
    InstructionScope, InstructionTarget, TargetLoadResult, directory_root, hash,
    load_instruction_target, normalized_bytes, open_root, select_scope, trim,
};

#[derive(Clone, Copy, Debug, serde::Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum InstructionOperation {
    Read,
    Write,
    Delete,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionToolEvent {
    pub kind: &'static str,
    pub operation: InstructionOperation,
    pub target: InstructionTarget,
    pub logical_name: String,
    pub before_sha256: Option<String>,
    pub after_sha256: Option<String>,
    pub bytes: usize,
    pub affected_engines: Vec<InstructionEngine>,
}

impl InstructionToolEvent {
    pub(crate) fn new(target: InstructionTarget, operation: InstructionOperation) -> Self {
        Self {
            kind: "instruction",
            operation,
            target,
            logical_name: target.engine.logical_name(),
            before_sha256: None,
            after_sha256: None,
            bytes: 0,
            affected_engines: Vec::new(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct UpdateOutcome {
    pub event: InstructionToolEvent,
    pub changed: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionUpdateError {
    pub code: &'static str,
    pub message: String,
    pub current_sha256: Option<String>,
}

impl InstructionUpdateError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            current_sha256: None,
        }
    }

    fn cas(message: &str, sha256: Option<String>) -> Self {
        Self {
            current_sha256: sha256,
            ..Self::new("cas_mismatch", message)
        }
    }

    fn io(error: impl fmt::Display) -> Self {
        Self::new("io_error", error.to_string())
    }
}

impl fmt::Display for InstructionUpdateError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "update_instructions {}: {}", self.code, self.message)?;
        if let Some(hash) = &self.current_sha256 {
            write!(out, " Current sha256: {}.", &hash[..8])?;
        } else if self.code == "cas_mismatch" {
            write!(out, " Current target is absent.")?;
        }
        Ok(())
    }
}

pub(crate) fn valid_match(value: &str) -> bool {
    value == "absent"
        || value.len() == 64
            && value
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn update_instruction_target(
    roots: InstructionRoots<'_>,
    target: InstructionTarget,
    action: InstructionOperation,
    content: Option<&str>,
    if_match_sha256: Option<&str>,
) -> Result<UpdateOutcome, InstructionUpdateError> {
    use InstructionOperation::{Delete, Write};
    let invalid = |message| InstructionUpdateError::new("invalid_argument", message);
    let content = match (action, content) {
        (Write, Some(content)) => Some(format!("{}\n", content.trim_end_matches(['\r', '\n']))),
        (Delete, None) => None,
        (Write, None) => return Err(invalid("update_instructions write requires content.")),
        (Delete, Some(_)) => {
            return Err(invalid(
                "update_instructions delete must not include content.",
            ));
        }
        _ => return Err(invalid("action must be 'write' or 'delete'.")),
    };
    if if_match_sha256.is_some_and(|value| !valid_match(value)) {
        return Err(invalid(
            "ifMatchSha256 must be 'absent' or 64 lowercase hex characters.",
        ));
    }

    // Both scopes contribute to the budget. Serialize cooperating writers across
    // projects through the user store, then through the shared project lock.
    let project = open_root(roots.project).map_err(InstructionUpdateError::io)?;
    let user = directory_root(roots.user, true).map_err(InstructionUpdateError::io)?;
    let user_backups = backup_directory(&user, "instruction-backups", 0o700)
        .map_err(InstructionUpdateError::io)?;
    let _user_lock = user_backups
        .lock_file("store.lock")
        .map_err(InstructionUpdateError::io)?;
    let (state, _project_lock) =
        lock_project_instructions(&project).map_err(InstructionUpdateError::io)?;

    let mut event = InstructionToolEvent::new(target, action);
    let name = &event.logical_name;
    let current = match load_instruction_target(roots, target) {
        TargetLoadResult::Absent => None,
        TargetLoadResult::File { file } => Some(file),
        TargetLoadResult::Invalid { diagnostic } => {
            return Err(InstructionUpdateError::new(
                "unsupported_target",
                if diagnostic.kind.starts_with("linked-") {
                    format!(
                        "{} instruction target is a symbolic link; refusing to follow it.",
                        target.scope
                    )
                } else {
                    format!(
                        "{name} exists but is not a valid instruction file; fix or remove it outside Vesicle before updating it."
                    )
                },
            ));
        }
    };
    event.before_sha256 = current.as_ref().map(|file| file.sha256.clone());
    if let Some(expected) = if_match_sha256 {
        match (expected, event.before_sha256.as_deref()) {
            ("absent", None) => {}
            ("absent", Some(_)) => {
                return Err(InstructionUpdateError::cas(
                    "Target already exists.",
                    event.before_sha256,
                ));
            }
            (hash, Some(actual)) if hash == actual => {}
            _ => {
                return Err(InstructionUpdateError::cas(
                    "Supplied hash does not match the current target.",
                    event.before_sha256,
                ));
            }
        }
    }
    if action == Delete && current.is_none() {
        return Ok(UpdateOutcome {
            event,
            changed: false,
        });
    }

    event.affected_engines = affected_engines(roots, target);
    let bytes = content
        .as_deref()
        .map_or(0, |text| normalized_bytes(text.as_bytes()).len());
    check_budget(roots, target, action, bytes, &event.affected_engines)?;
    let (dir, backups, mode) = match target.scope {
        InstructionScope::Project => (
            project,
            backup_directory(&state, "instruction-backups", 0o755)
                .map_err(InstructionUpdateError::io)?,
            0o644,
        ),
        InstructionScope::User => (user, user_backups, 0o600),
    };
    let payload = format!("{}-{name}.previous", target.scope);
    let meta = format!("{payload}.json");
    for backup in [&payload, &meta] {
        if backups
            .info(backup)
            .map_err(InstructionUpdateError::io)?
            .is_some_and(|entry| entry.kind != Kind::File)
        {
            return Err(InstructionUpdateError::new(
                "unsupported_target",
                "Instruction backup target is linked or is not a regular file.",
            ));
        }
    }
    let conflict = || {
        let sha256 = match load_instruction_target(roots, target) {
            TargetLoadResult::File { file } => Some(file.sha256),
            _ => None,
        };
        InstructionUpdateError::cas("Target changed while preparing the update.", sha256)
    };
    let staged_payload = current
        .as_ref()
        .map(|file| backups.stage_regular(&file.raw, mode))
        .transpose()
        .map_err(InstructionUpdateError::io)?;
    let prior_state = match &current {
        None => "absent",
        Some(file)
            if trim(std::str::from_utf8(&file.raw).expect("validated instruction encoding"))
                .is_empty() =>
        {
            "empty"
        }
        Some(_) => "content",
    };
    let metadata = json!({
        "target": target, "priorState": prior_state, "sha256": event.before_sha256,
        "bytes": current.as_ref().map_or(0, |file| file.bytes),
    });
    let staged_meta = backups
        .stage_regular(metadata.to_string().as_bytes(), mode)
        .map_err(InstructionUpdateError::io)?;
    let expected = if let Some(file) = &current {
        let (raw, entry) = dir.read_stable_regular(name).map_err(|_| conflict())?;
        if raw != file.raw {
            return Err(conflict());
        }
        Some(entry)
    } else {
        if dir
            .info(name)
            .map_err(InstructionUpdateError::io)?
            .is_some()
        {
            return Err(conflict());
        }
        None
    };
    if let Some(content) = content {
        if let Some(expected) = &expected {
            dir.replace_regular_if_unchanged(name, content.as_bytes(), mode, expected)
        } else {
            dir.publish_new_regular(name, content.as_bytes(), mode)
        }
        .map_err(InstructionUpdateError::io)?;
        event.after_sha256 = Some(hash(normalized_bytes(content.as_bytes())));
        event.bytes = bytes;
    } else {
        if dir.info(name).map_err(InstructionUpdateError::io)? != expected {
            return Err(conflict());
        }
        dir.remove(name, false)
            .map_err(InstructionUpdateError::io)?;
        dir.sync().map_err(InstructionUpdateError::io)?;
        event.bytes = current.map_or(0, |file| file.bytes);
    }
    if let Some(staged_payload) = staged_payload {
        staged_payload
            .promote(&payload)
            .map_err(InstructionUpdateError::io)?;
    } else if backups
        .info(&payload)
        .map_err(InstructionUpdateError::io)?
        .is_some()
    {
        backups
            .remove(&payload, false)
            .map_err(InstructionUpdateError::io)?;
    }
    staged_meta
        .promote(&meta)
        .map_err(InstructionUpdateError::io)?;
    Ok(UpdateOutcome {
        event,
        changed: true,
    })
}

pub(crate) fn lock_project_instructions(project: &Directory) -> Result<(Directory, File), String> {
    let state = backup_directory(project, ".vesicle", 0o777).map_err(|error| error.to_string())?;
    let lock = state.lock_file("instructions.lock")?;
    Ok((state, lock))
}

pub(crate) fn backup_directory(parent: &Directory, name: &str, mode: u32) -> io::Result<Directory> {
    match parent.create_with_mode(name, mode) {
        Ok(()) => parent.sync()?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let directory = parent.child(name)?;
    #[cfg(unix)]
    if mode == 0o700 {
        parent.set_directory_mode(name, mode)?;
    }
    Ok(directory)
}

fn affected_engines(
    roots: InstructionRoots<'_>,
    target: InstructionTarget,
) -> Vec<InstructionEngine> {
    if target.engine != InstructionEngine::All {
        return vec![target.engine];
    }
    ENGINES
        .into_iter()
        .filter(|&engine| {
            matches!(
                crate::load_target(roots, InstructionTarget { engine, ..target }, true),
                TargetLoadResult::Absent
            )
        })
        .collect()
}

fn check_budget(
    roots: InstructionRoots<'_>,
    target: InstructionTarget,
    action: InstructionOperation,
    written_bytes: usize,
    affected: &[InstructionEngine],
) -> Result<(), InstructionUpdateError> {
    let oversized = |message| InstructionUpdateError::new("oversized", message);
    if written_bytes > LIMIT {
        return Err(oversized(format!(
            "Content ({written_bytes} bytes) alone exceeds the {LIMIT}-byte instruction budget."
        )));
    }
    let other = match target.scope {
        InstructionScope::User => InstructionScope::Project,
        InstructionScope::Project => InstructionScope::User,
    };
    let scope_bytes = match (action, target.engine) {
        (InstructionOperation::Write, _) => written_bytes,
        (InstructionOperation::Delete, InstructionEngine::All) => return Ok(()),
        _ => select_scope(roots, target.scope, InstructionEngine::All).bytes(),
    };
    for &engine in affected {
        // Use the other scope's candidate before combined-budget filtering, so
        // writing project instructions cannot hide an already omitted user file.
        let other_bytes = select_scope(roots, other, engine).bytes();
        let combined =
            scope_bytes.saturating_add(if other_bytes <= LIMIT { other_bytes } else { 0 });
        if combined > LIMIT {
            return Err(oversized(match action {
                InstructionOperation::Write => format!(
                    "Writing this target would make engine \"{engine}\" instruction combination {combined} bytes (limit {LIMIT})."
                ),
                _ => format!(
                    "Deleting this override would activate a {combined}-byte combination for engine \"{engine}\" (limit {LIMIT})."
                ),
            }));
        }
    }
    Ok(())
}
