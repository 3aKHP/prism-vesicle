//! Durable session JSONL, history projection, and S1 inspection.

mod append_store;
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
mod selection;
mod session_paths;
mod stage;
mod store;
mod title;

mod host_state;
mod identity;
mod json;
mod preferences;
mod provider_state;
mod records;
mod recovery;

pub use append_store::SessionStore;
pub use error::SessionError;
pub use migration::{MigrationPlan, migrate_session, rollback_session_migration};
pub use selection::{build_candidate_tree, candidate_post_states};
pub use store::{
    SnapshotHead, SnapshotOptions, list_sessions, load_session_records, load_session_snapshot,
    project_session_records,
};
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
