use std::{fs::File, path::Path};

use serde_json::{Value, json};
use vesicle_session::{
    HeadWriter, SessionError, SessionStore, SnapshotHead, active_session_branch,
    enumerate_candidate_leaves,
};
use vesicle_tools::{PreMutationHook, guarded_fs::Kind, roots::is_scratch_project_path};

use crate::{diff::DiffAccumulator, disk::Disk, error, system_record, timestamp};

mod ledger;

pub(crate) use ledger::Ledger;
pub use ledger::{FileCheckpointDiffStats, MAX_FILE_HISTORY_SNAPSHOTS};
use ledger::{SNAPSHOT_KIND, Snapshot};
pub(crate) use vesicle_session::{CheckpointEntries, EntryKind, FileCheckpointEntry};

type Result<T> = std::result::Result<T, SessionError>;

pub fn file_checkpointing_enabled() -> bool {
    std::env::var_os("VESICLE_DISABLE_FILE_CHECKPOINTING").is_none_or(|value| value != "1")
}

/// A host may hold this lock across a guarded tool mutation or multi-step
/// candidate operation. Other Rust file-history operations on the same
/// project then observe the whole operation rather than a partial restore.
pub fn lock_file_history(root: &Path) -> Result<File> {
    Disk::open(root)?.lock()
}

pub struct FileCheckpointManager {
    disk: Disk,
    store: SessionStore,
    session: String,
    message: String,
}

impl FileCheckpointManager {
    pub fn open(root: &Path, session: &str, message: &str) -> Result<Self> {
        let disk = Disk::open(root)?;
        Ok(Self {
            store: SessionStore::open(disk.root(), session)?,
            disk,
            session: session.into(),
            message: message.into(),
        })
    }

    // Start the turn ledger under the same append lock as the guarded write.
    pub fn initialize_locked(&self, writer: &mut HeadWriter<'_>) -> Result<()> {
        self.begin(writer).map(|_| ())
    }

    fn begin(&self, writer: &mut HeadWriter<'_>) -> Result<Snapshot> {
        let records = writer.records();
        let branch = active_session_branch(records, SnapshotHead::Latest)?;
        if branch
            .iter()
            .rev()
            .find(|record| {
                crate::rewind::is_selectable_user_record(record)
                    && record["metadata"]["kind"] != "queued-user-message"
            })
            .and_then(|record| record["uuid"].as_str())
            != Some(&self.message)
        {
            return Err(error(
                "checkpoint.invalid_turn",
                "The checkpoint message must be the active user turn.",
            ));
        }
        let ledger = Ledger::from_branch(&branch)?;
        if let Some(current) = ledger.snapshot(&self.message) {
            return Ok(current.clone());
        }
        let mut current = Snapshot {
            message_id: self.message.clone(),
            files: CheckpointEntries::new(),
            timestamp: timestamp(),
            tainted_by_host_process: false,
        };
        let prior = Ledger::from_branch(&active_session_branch(
            records,
            SnapshotHead::At(&self.message),
        )?)?;
        if let Some(prior) = prior.0.last() {
            for path in prior.files.keys() {
                current
                    .files
                    .insert(path.clone(), capture_path(&self.disk, &self.session, path)?);
            }
        }
        Self::persist(writer, &current, false)?;
        Ok(current)
    }

    fn with_current_head<T>(
        &self,
        apply: impl FnOnce(&mut HeadWriter<'_>) -> Result<T>,
    ) -> Result<T> {
        let head = self.store.head_uuid()?.ok_or_else(|| {
            error(
                "checkpoint.invalid_turn",
                "A checkpoint requires an active user turn.",
            )
        })?;
        self.store.with_expected_head_writer(&head, apply)
    }

    pub fn initialize(&self) -> Result<()> {
        if file_checkpointing_enabled() {
            self.with_current_head(|writer| self.initialize_locked(writer))?;
        }
        Ok(())
    }

    pub fn mark_tainted_by_host_process(&self) -> Result<()> {
        if file_checkpointing_enabled() {
            self.with_current_head(|writer| self.mark_tainted_locked(writer))?;
        }
        Ok(())
    }

    pub fn mark_tainted_locked(&self, writer: &mut HeadWriter<'_>) -> Result<()> {
        let mut snapshot = self.begin(writer)?;
        if !snapshot.tainted_by_host_process {
            snapshot.tainted_by_host_process = true;
            Self::persist(writer, &snapshot, true)?;
        }
        Ok(())
    }

    pub fn track_before_mutation(
        &self,
        writer: &mut HeadWriter<'_>,
        paths: &[String],
    ) -> Result<()> {
        if paths.iter().all(|path| is_scratch_project_path(path)) {
            return Ok(());
        }
        let mut snapshot = self.begin(writer)?;
        let initial_count = snapshot.files.len();
        for path in paths {
            if is_scratch_project_path(path) || snapshot.files.contains_key(path) {
                continue;
            }
            let mut found = false;
            self.disk.walk_path(path, |child, info| {
                found = true;
                if !snapshot.files.contains_key(child) {
                    snapshot.files.insert(
                        child.into(),
                        capture_entry(&self.disk, &self.session, child, info)?,
                    );
                }
                Ok(())
            })?;
            if !found {
                snapshot
                    .files
                    .insert(path.clone(), FileCheckpointEntry::absent());
            }
        }
        if snapshot.files.len() != initial_count {
            Self::persist(writer, &snapshot, true)?;
        }
        Ok(())
    }

    fn persist(writer: &mut HeadWriter<'_>, snapshot: &Snapshot, update: bool) -> Result<()> {
        writer.append(system_record(json!({
            "kind": SNAPSHOT_KIND, "messageId": snapshot.message_id, "snapshot": snapshot, "isSnapshotUpdate": update,
        })))
    }
}

impl PreMutationHook for FileCheckpointManager {
    fn before_mutate(&mut self, paths: &[String]) -> std::result::Result<(), String> {
        if !file_checkpointing_enabled() || paths.iter().all(|path| is_scratch_project_path(path)) {
            return Ok(());
        }
        self.with_current_head(|writer| self.track_before_mutation(writer, paths))
            .map_err(|error| error.to_string())
    }
}

fn capture_path(disk: &Disk, session: &str, path: &str) -> Result<FileCheckpointEntry> {
    disk.stat(path)?.map_or_else(
        || Ok(FileCheckpointEntry::absent()),
        |info| capture_entry(disk, session, path, &info),
    )
}

fn capture_entry(
    disk: &Disk,
    session: &str,
    path: &str,
    info: &vesicle_tools::guarded_fs::EntryInfo,
) -> Result<FileCheckpointEntry> {
    let (kind, backup) = match info.kind {
        Kind::File => {
            let bytes = disk.content(path)?.ok_or_else(|| {
                error(
                    "checkpoint.path_changed",
                    format!("Checkpoint file changed during capture: {path}"),
                )
            })?;
            (EntryKind::File, Some(disk.save_backup(session, &bytes)?))
        }
        Kind::Directory => (EntryKind::Directory, None),
        _ => {
            return Err(error(
                "checkpoint.unsafe_path",
                format!("Checkpoint path is a link, reparse point or special file: {path}"),
            ));
        }
    };
    Ok(FileCheckpointEntry {
        backup,
        kind: Some(kind),
        mode: info.mode(),
    })
}

pub(crate) fn capture_project_tree(
    disk: &Disk,
    session: &str,
) -> Result<(CheckpointEntries, Vec<String>)> {
    let mut files = CheckpointEntries::new();
    let mut untracked = Vec::new();
    disk.walk_content(|path, info| {
        if matches!(info.kind, Kind::File | Kind::Directory) {
            files.insert(path.into(), capture_entry(disk, session, path, info)?);
        } else {
            untracked.push(path.into());
        }
        Ok(())
    })?;
    Ok((files, untracked))
}

pub fn restore_file_checkpoint(
    root: &Path,
    session: &str,
    message: &str,
    head: SnapshotHead<'_>,
) -> Result<Vec<String>> {
    if !file_checkpointing_enabled() {
        return Ok(Vec::new());
    }
    let disk = Disk::open(root)?;
    let _lock = disk.lock()?;
    let state = Ledger::load(disk.root(), session, head)?
        .state(message)
        .ok_or_else(|| {
            error(
                "checkpoint.not_found",
                "The selected file checkpoint was not found.",
            )
        })?;
    apply_file_checkpoint_entries(&disk, session, &state, |change| change(), || Ok(()))
}

pub(crate) fn fork_turn_pre_state(records: &[Value], fork: &str) -> Result<CheckpointEntries> {
    let mut state = CheckpointEntries::new();
    for leaf in enumerate_candidate_leaves(records, fork)? {
        let head = SnapshotHead::At(leaf["uuid"].as_str().expect("normalized UUID"));
        let ledger = Ledger::from_branch(&active_session_branch(records, head)?)?;
        if let Some(pre_state) = ledger.state(fork) {
            for (path, entry) in pre_state {
                state.entry(path).or_insert(entry);
            }
        }
    }
    Ok(state)
}

pub(crate) fn apply_file_checkpoint_entries(
    disk: &Disk,
    session: &str,
    entries: &CheckpointEntries,
    mut apply_change: impl FnMut(&mut dyn FnMut() -> Result<()>) -> Result<()>,
    mut after_change: impl FnMut() -> Result<()>,
) -> Result<Vec<String>> {
    let mut absent = Vec::new();
    let mut directories = Vec::new();
    let mut files = Vec::new();
    for (path, entry) in entries {
        match entry.kind() {
            EntryKind::Absent => absent.push((path, entry)),
            EntryKind::Directory => directories.push((path, entry)),
            EntryKind::File => files.push((path, entry)),
        }
    }
    let mut verified = std::collections::HashSet::new();
    for (_, entry) in &files {
        let hash = entry.backup.as_deref().expect("file backup");
        if verified.insert(hash) {
            disk.read_backup(session, hash)?;
        }
    }
    absent.sort_by_key(|(path, _)| std::cmp::Reverse(path.matches('/').count()));
    directories.sort_by_key(|(path, _)| path.matches('/').count());
    let mut changed = Vec::new();
    for (path, entry) in absent.into_iter().chain(directories).chain(files) {
        let target = entry_content(disk, session, entry)?;
        if path_matches(disk, path, entry, target.as_deref())? {
            continue;
        }
        apply_change(&mut || match entry.kind() {
            EntryKind::Absent => disk.remove(path),
            EntryKind::Directory => disk.directory(path, entry.mode),
            EntryKind::File => {
                disk.write(path, target.as_deref().expect("file backup"), entry.mode)
            }
        })?;
        changed.push(path.clone());
        after_change()?;
    }
    Ok(changed)
}

pub(crate) fn diff_disk_against_entries(
    disk: &Disk,
    session: &str,
    state: &CheckpointEntries,
    extra_deletions: &[String],
) -> Result<FileCheckpointDiffStats> {
    let mut diff = DiffAccumulator::default();
    for (path, entry) in state {
        let target = entry_content(disk, session, entry)?;
        if path_matches(disk, path, entry, target.as_deref())? {
            continue;
        }
        let current = disk.content(path)?;
        diff.add(path, current.as_deref(), target.as_deref());
    }
    for path in extra_deletions {
        if let Some(content) = disk.content(path)? {
            diff.add(path, Some(&content), None);
        }
    }
    Ok(diff.stats)
}

fn entry_content(
    disk: &Disk,
    session: &str,
    entry: &FileCheckpointEntry,
) -> Result<Option<Vec<u8>>> {
    entry
        .backup
        .as_deref()
        .map(|hash| disk.read_backup(session, hash))
        .transpose()
}

fn path_matches(
    disk: &Disk,
    path: &str,
    entry: &FileCheckpointEntry,
    target: Option<&[u8]>,
) -> Result<bool> {
    let info = disk.stat(path)?;
    Ok(match (entry.kind(), info) {
        (EntryKind::Absent, None) => true,
        (EntryKind::Directory, Some(info)) if info.kind == Kind::Directory => {
            mode_matches(info.mode(), entry.mode)
        }
        (EntryKind::File, Some(info)) if info.kind == Kind::File => {
            mode_matches(info.mode(), entry.mode) && disk.content(path)?.as_deref() == target
        }
        _ => false,
    })
}

fn mode_matches(actual: Option<u32>, expected: Option<u32>) -> bool {
    // Windows can round-trip only the owner-write bit. Type bits and special
    // Unix permissions do not affect equality of the ordinary mode bits.
    let mask = if cfg!(windows) { 0o200 } else { 0o777 };
    actual
        .zip(expected)
        .is_none_or(|(actual, expected)| actual & mask == expected & mask)
}
