use std::{
    ffi::OsStr,
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use serde_json::json;
use sha2::{Digest, Sha256};
use vesicle_session::{InspectError, MAX_INPUT_BYTES, plan_candidate_recovery};

const SESSION: &[&str] = &[".vesicle", "sessions", "fixture.jsonl"];
const ARTIFACT: &str = "candidate.txt";
const ARTIFACT_LIMIT: usize = 64 * 1024;

fn error(code: &'static str) -> InspectError {
    InspectError { code, line: None }
}

fn is_redirected(info: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        info.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        info.file_type().is_symlink()
    }
}

fn entry(path: &Path, directory: bool) -> Result<(), InspectError> {
    let info = fs::symlink_metadata(path).map_err(|_| error("recovery.path_missing"))?;
    if is_redirected(&info) || (directory && !info.is_dir()) || (!directory && !info.is_file()) {
        return Err(error("recovery.unsafe_path"));
    }
    Ok(())
}

fn path(root: &Path, parts: &[&str], directory: bool) -> Result<PathBuf, InspectError> {
    let mut current = root.to_owned();
    for (index, part) in parts.iter().enumerate() {
        current.push(part);
        entry(&current, directory || index + 1 < parts.len())?;
    }
    Ok(current)
}

fn bounded(path: &Path, limit: usize) -> Result<Vec<u8>, InspectError> {
    let file = File::open(path).map_err(|_| error("recovery.read_failed"))?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| error("recovery.read_failed"))?;
    if bytes.len() > limit {
        return Err(error("recovery.input_limit"));
    }
    Ok(bytes)
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn create_synced(path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<(), InspectError> {
    let parent = path
        .parent()
        .ok_or_else(|| error("recovery.invalid_root"))?;
    let mut file = tempfile::Builder::new()
        .prefix(".candidate-recovery-work-")
        .tempfile_in(parent)
        .map_err(|_| error("recovery.create_failed"))?;
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|_| error("recovery.write_failed"))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    file.write_all(bytes)
        .and_then(|_| file.as_file().sync_all())
        .map_err(|_| error("recovery.write_failed"))?;
    file.persist_noclobber(path)
        .map_err(|_| error("recovery.publish_failed"))?;
    Ok(())
}

fn mode_matches(info: &Metadata, expected: u32) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        info.permissions().mode() & 0o7777 == expected
    }
    #[cfg(not(unix))]
    {
        let _ = (info, expected);
        true
    }
}

fn matches_or_missing(
    path: &Path,
    bytes: &[u8],
    limit: usize,
    mode: Option<u32>,
) -> Result<bool, InspectError> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Ok(info)
            if !is_redirected(&info)
                && info.is_file()
                && mode.is_none_or(|expected| mode_matches(&info, expected))
                && bounded(path, limit)? == bytes =>
        {
            Ok(true)
        }
        _ => Err(error("recovery.existing_state_conflict")),
    }
}

fn checked_backup(root: &Path, hash: &str) -> Result<Vec<u8>, InspectError> {
    let backup = path(
        root,
        &[".vesicle", "file-history", "fixture", "backups", hash],
        false,
    )?;
    let bytes = bounded(&backup, ARTIFACT_LIMIT)?;
    if digest(&bytes) != hash {
        return Err(error("recovery.backup_hash_mismatch"));
    }
    Ok(bytes)
}

pub(super) fn restore(
    source: &OsStr,
    copy: &OsStr,
    leaf: &OsStr,
    stage_only: bool,
) -> Result<String, InspectError> {
    let root = |value| {
        let root = Path::new(value);
        entry(root, true)?;
        root.canonicalize()
            .map_err(|_| error("recovery.invalid_root"))
    };
    let source = root(source)?;
    let copy = root(copy)?;
    if copy.starts_with(&source) || source.starts_with(&copy) {
        return Err(error("recovery.separate_copy_required"));
    }
    let leaf = leaf
        .to_str()
        .ok_or_else(|| error("recovery.invalid_candidate"))?;
    let transcript = bounded(&path(&source, SESSION, false)?, MAX_INPUT_BYTES)?;
    let text = std::str::from_utf8(&transcript).map_err(|_| error("session.invalid_utf8"))?;
    let plan = plan_candidate_recovery(text, leaf)?;
    if bounded(&path(&copy, SESSION, false)?, MAX_INPUT_BYTES)? != transcript {
        return Err(error("recovery.source_copy_mismatch"));
    }
    for root in [&source, &copy] {
        vesicle_attachments::verify(root, &plan.records).map_err(|err| error(err.code))?;
    }
    let before = checked_backup(&source, &plan.source_digest)?;
    let after = checked_backup(&source, &plan.target_digest)?;
    let source_file = path(&source, &["workspace", ARTIFACT], false)?;
    let source_info = fs::symlink_metadata(&source_file)
        .map_err(|_| error("recovery.source_artifact_mismatch"))?;
    if !mode_matches(&source_info, plan.source_mode)
        || bounded(&source_file, ARTIFACT_LIMIT)? != before
    {
        return Err(error("recovery.source_artifact_mismatch"));
    }

    let folder = path(&copy, &[".vesicle"], true)?;
    let workspace = path(&copy, &["workspace"], true)?;
    let lock = folder.join("candidate-recovery.lock");
    let handle = match File::create_new(&lock) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            entry(&lock, false)?;
            File::options()
                .write(true)
                .open(lock)
                .map_err(|_| error("recovery.lock_failed"))?
        }
        Err(_) => return Err(error("recovery.lock_failed")),
    };
    handle.try_lock().map_err(|_| error("recovery.busy"))?;

    let destination = path(&copy, &["workspace", ARTIFACT], false)?;
    let pending = folder.join("candidate-recovery.pending");
    let committed = folder.join("candidate-recovery.json");
    let stage = workspace.join(".candidate-recovery.stage");
    let report = json!({
        "schemaVersion":1,"sourceSessionSha256":digest(&transcript),
        "previousLeaf":plan.source_leaf,"activeLeaf":plan.target_leaf,"artifactSha256":plan.target_digest
    }).to_string() + "\n";
    let marker = report.as_bytes();
    let current_info =
        fs::symlink_metadata(&destination).map_err(|_| error("recovery.path_missing"))?;
    let current = bounded(&destination, ARTIFACT_LIMIT)?;
    let is_before = current == before && mode_matches(&current_info, plan.source_mode);
    let is_after = current == after && mode_matches(&current_info, plan.target_mode);
    if matches_or_missing(&committed, marker, 4096, None)? {
        if stage_only {
            return Err(error("recovery.already_committed"));
        }
        if !is_after {
            return Err(error("recovery.artifact_changed"));
        }
        return Ok(report);
    }
    let was_pending = matches_or_missing(&pending, marker, 4096, None)?;
    if !(is_before || was_pending && is_after) {
        return Err(error("recovery.artifact_changed"));
    }
    if !was_pending {
        create_synced(&pending, marker, None)?;
    }
    if !is_after && !matches_or_missing(&stage, &after, ARTIFACT_LIMIT, Some(plan.target_mode))? {
        create_synced(&stage, &after, Some(plan.target_mode))?;
    }
    if stage_only {
        return Err(error("recovery.interrupted_after_stage"));
    }
    if !is_after {
        fs::rename(&stage, &destination).map_err(|_| error("recovery.activate_failed"))?;
    }
    fs::rename(&pending, &committed).map_err(|_| error("recovery.commit_failed"))?;
    Ok(report)
}
