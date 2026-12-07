//! Durable session JSONL, history projection, and S1 inspection.

mod append_store;
mod checkpoint_state;
mod compact_checkpoint;
mod error;
mod fields;
mod interaction_payloads;
mod interactions;
mod message_fields;
mod migration;
mod projector;
mod quality_state;
mod repair;
mod segmentation;
mod selection;
mod session_paths;
mod stage;
mod store;
pub mod title;

mod host_state;
mod identity;
mod json;
mod preferences;
mod provider_state;
mod records;
mod recovery;

pub use append_store::{HeadWriter, SessionStore};
pub use checkpoint_state::{
    CandidateFileState, CheckpointEntries, EntryKind, FileCheckpointEntry, is_checkpoint_hash,
    parse_candidate_file_state,
};
pub use compact_checkpoint::{
    COMPACT_CHECKPOINT_KIND, NATIVE_KIND as PROVIDER_NATIVE_CHECKPOINT_KIND,
    parse_compact_checkpoint,
};
pub use error::SessionError;
pub use message_fields::images as parse_image_attachments;
pub use migration::{MigrationPlan, migrate_session, rollback_session_migration};
pub use provider_state::validate as validate_provider_state;
pub use segmentation::{
    SegmentedRound, SegmentedTurn, SessionSegmentation, is_authored_prompt, is_round_complete,
    segment_session, tool_call_ids, tool_result_id,
};
pub use selection::{
    append_candidate_selection, build_candidate_tree, candidate_post_states,
    enumerate_candidate_leaves, owner_fork_of_leaf, validate_candidate_leaf,
};
pub use store::{
    SnapshotHead, SnapshotOptions, active_session_branch, list_sessions, load_session_records,
    load_session_snapshot, project_session_records,
};
/// Project provider-visible history without synthesizing tool results.
pub fn project_session_history(records: &[Value]) -> Result<Vec<Value>, SessionError> {
    Ok(projector::project(records)?.messages)
}

/// Apply the same tool-result repair used when a portable checkpoint is reloaded.
pub fn repair_compact_replacement(messages: &mut Vec<Value>, source_records: &[Value]) {
    repair::repair(messages, source_records, &std::collections::HashSet::new());
}

/// Parse JSON with the same opaque-map handling as durable records.
pub fn parse_session_json(text: &str) -> Result<Value, SessionError> {
    Ok(json::parse(text, 0)?)
}

pub use recovery::{CandidatePlan, plan_candidate_recovery};

use serde_json::{Value, json};

pub const MAX_INPUT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub struct InspectError {
    pub code: &'static str,
    pub line: Option<usize>,
}

impl InspectError {
    fn new(code: &'static str) -> Self {
        Self { code, line: None }
    }
}

/// Normalize legacy links, select an ancestor chain, and inspect physical-order
/// host preferences. Preserve metadata without interpreting provider payloads.
pub fn inspect(input: &str, head: Option<&str>) -> Result<Value, InspectError> {
    if input.len() > MAX_INPUT_BYTES {
        return Err(InspectError::new("session.input_too_large"));
    }
    let records = records::parse(input, records::Scope::Inspect)?;
    let branch = records::branch(&records, head)?;
    let preferences = preferences::project(&records);
    let host_state = host_state::project(&records, preferences.clone())?;
    Ok(json!({
        "schemaVersion": 1,
        "mode": "read-only-inspection",
        "attachmentsVerified": false,
        "records": records,
        "activeBranch": branch,
        "hostPreferences": preferences,
        "hostState": host_state,
    }))
}
