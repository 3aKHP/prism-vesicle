use std::{collections::HashMap, path::Path};

use serde::Serialize;
use serde_json::Value;
use vesicle_session::{
    CheckpointEntries, FileCheckpointEntry, SessionError, SnapshotHead, active_session_branch,
    load_session_records,
};
use vesicle_tools::roots::{is_scratch_project_path, is_writable_project_path};

use super::{diff_disk_against_entries, entry_content};
use crate::{diff::DiffAccumulator, disk::Disk, error};

pub const MAX_FILE_HISTORY_SNAPSHOTS: usize = 100;
pub(super) const SNAPSHOT_KIND: &str = "file-history-snapshot";

type Result<T> = std::result::Result<T, SessionError>;

pub(crate) fn parse_entries(value: &Value) -> Option<CheckpointEntries> {
    if value.as_array().is_some_and(Vec::is_empty) {
        return Some(CheckpointEntries::new());
    }
    value
        .as_object()?
        .iter()
        .filter(|(path, _)| !is_scratch_project_path(path))
        .map(|(path, value)| {
            is_writable_project_path(path).then_some(())?;
            Some((path.clone(), FileCheckpointEntry::parse(value)?))
        })
        .collect()
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Snapshot {
    pub(super) message_id: String,
    pub(super) files: CheckpointEntries,
    pub(super) timestamp: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) tainted_by_host_process: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileCheckpointDiffStats {
    pub files_changed: Vec<String>,
    pub insertions: usize,
    pub deletions: usize,
}

pub(crate) struct Ledger(pub(super) Vec<Snapshot>);

impl Ledger {
    pub fn from_branch(branch: &[&Value]) -> Result<Self> {
        let mut indices = HashMap::new();
        let mut snapshots = Vec::new();
        for record in branch {
            let metadata = &record["metadata"];
            if metadata["kind"] != SNAPSHOT_KIND {
                continue;
            }
            let value = &metadata["snapshot"];
            let Some(message_id) = metadata["messageId"].as_str() else {
                continue;
            };
            if value["messageId"] != message_id
                || !(value["files"].is_object() || value["files"].is_array())
            {
                continue;
            }
            if metadata["isSnapshotUpdate"] == true
                && let Some(&i) = indices.get(message_id)
            {
                snapshots[i] = (message_id, value);
            } else {
                indices.insert(message_id, snapshots.len());
                snapshots.push((message_id, value));
            }
        }
        let first = snapshots.len().saturating_sub(MAX_FILE_HISTORY_SNAPSHOTS);
        Ok(Self(
            snapshots
                .into_iter()
                .skip(first)
                .map(|(message_id, value)| {
                    let files = parse_entries(&value["files"]).ok_or_else(|| {
                        error(
                            "checkpoint.invalid_snapshot",
                            "Invalid checkpoint snapshot path or entry.",
                        )
                    })?;
                    Ok(Snapshot {
                        message_id: message_id.into(),
                        files,
                        timestamp: value["timestamp"].as_str().unwrap_or_default().into(),
                        tainted_by_host_process: value["taintedByHostProcess"] == true,
                    })
                })
                .collect::<Result<_>>()?,
        ))
    }

    pub(super) fn load(root: &Path, session: &str, head: SnapshotHead<'_>) -> Result<Self> {
        let records = load_session_records(root, session)?;
        Self::from_branch(&active_session_branch(&records, head)?)
    }

    pub fn has_snapshot(&self, message: &str) -> bool {
        self.snapshot(message).is_some()
    }

    pub(super) fn snapshot(&self, message: &str) -> Option<&Snapshot> {
        self.0
            .iter()
            .rev()
            .find(|snapshot| snapshot.message_id == message)
    }

    pub fn state(&self, message: &str) -> Option<CheckpointEntries> {
        let target = self.snapshot(message)?;
        let mut state = CheckpointEntries::new();
        for snapshot in &self.0 {
            for (path, entry) in &snapshot.files {
                state
                    .entry(path.clone())
                    .or_insert_with(|| target.files.get(path).unwrap_or(entry).clone());
            }
        }
        Some(state)
    }

    pub fn file_checkpoint_is_tainted(&self, message: &str) -> bool {
        self.snapshot(message)
            .is_some_and(|snapshot| snapshot.tainted_by_host_process)
    }

    pub fn file_checkpoint_diff_stats(
        &self,
        disk: &Disk,
        session: &str,
        message: &str,
    ) -> Result<Option<FileCheckpointDiffStats>> {
        self.state(message)
            .map(|state| diff_disk_against_entries(disk, session, &state, &[]))
            .transpose()
    }

    pub fn file_checkpoint_turn_diff_stats(
        &self,
        disk: &Disk,
        session: &str,
        message: &str,
        next: &str,
    ) -> Result<Option<FileCheckpointDiffStats>> {
        let (Some(before), Some(after)) = (self.state(message), self.state(next)) else {
            return Ok(None);
        };
        let absent = FileCheckpointEntry::absent();
        let mut diff = DiffAccumulator::default();
        for path in before
            .keys()
            .chain(after.keys().filter(|path| !before.contains_key(*path)))
        {
            let old = before.get(path).unwrap_or(&absent);
            let new = after.get(path).unwrap_or(&absent);
            let old_content = entry_content(disk, session, old)?;
            let new_content = entry_content(disk, session, new)?;
            if old.kind() != new.kind() || old_content != new_content {
                diff.add(path, old_content.as_deref(), new_content.as_deref());
            }
        }
        Ok(Some(diff.stats))
    }
}
