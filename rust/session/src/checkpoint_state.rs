use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    Absent,
    File,
    Directory,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct FileCheckpointEntry {
    pub backup: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<EntryKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
}

impl FileCheckpointEntry {
    pub fn absent() -> Self {
        Self {
            backup: None,
            kind: Some(EntryKind::Absent),
            mode: None,
        }
    }

    pub fn kind(&self) -> EntryKind {
        self.kind.unwrap_or(if self.backup.is_some() {
            EntryKind::File
        } else {
            EntryKind::Absent
        })
    }

    pub fn parse(value: &Value) -> Option<Self> {
        value.get("backup")?;
        let entry: Self = serde_json::from_value(value.clone()).ok()?;
        match (entry.kind(), &entry.backup) {
            (EntryKind::File, Some(hash)) if is_checkpoint_hash(hash) => Some(entry),
            (EntryKind::Absent | EntryKind::Directory, None) => Some(entry),
            _ => None,
        }
    }
}

pub type CheckpointEntries = IndexMap<String, FileCheckpointEntry>;

pub fn is_checkpoint_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

/// A full manifest decoded once for both session inspection and disk restore.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateFileState {
    kind: &'static str,
    version: u8,
    fork_point_uuid: String,
    leaf_uuid: String,
    pub files: CheckpointEntries,
    timestamp: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub untracked: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub tainted_by_host_process: bool,
}

pub fn parse_candidate_file_state(
    metadata: &Value,
    valid_path: impl Fn(&str) -> bool,
) -> Option<CandidateFileState> {
    if metadata["kind"] != "candidate-file-state" || metadata["version"].as_f64() != Some(2.0) {
        return None;
    }
    let files: CheckpointEntries = match &metadata["files"] {
        Value::Array(files) if files.is_empty() => CheckpointEntries::new(),
        Value::Object(files) => files
            .iter()
            .map(|(path, value)| {
                valid_path(path).then_some(())?;
                Some((path.clone(), FileCheckpointEntry::parse(value)?))
            })
            .collect::<Option<_>>()?,
        _ => return None,
    };
    if files.iter().any(|(path, entry)| {
        entry.kind() != EntryKind::Absent
            && path.match_indices('/').any(|(i, _)| {
                files
                    .get(&path[..i])
                    .is_some_and(|parent| parent.kind() != EntryKind::Directory)
            })
    }) {
        return None;
    }
    let untracked = metadata.get("untracked").map_or_else(
        || Some(Vec::new()),
        |paths| {
            paths
                .as_array()?
                .iter()
                .map(|value| {
                    let path = value.as_str()?;
                    valid_path(path).then(|| path.to_owned())
                })
                .collect::<Option<_>>()
        },
    )?;
    Some(CandidateFileState {
        kind: "candidate-file-state",
        version: 2,
        fork_point_uuid: metadata["forkPointUuid"].as_str()?.into(),
        leaf_uuid: metadata["leafUuid"].as_str()?.into(),
        files,
        timestamp: metadata["timestamp"].as_str().unwrap_or_default().into(),
        untracked,
        tainted_by_host_process: metadata["taintedByHostProcess"] == true,
    })
}
