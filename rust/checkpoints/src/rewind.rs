use std::path::Path;

use serde::Serialize;
use serde_json::Value;
use vesicle_session::{
    SessionError, SnapshotHead, SnapshotOptions, active_session_branch, load_session_records,
    load_session_snapshot, parse_image_attachments, project_session_records,
};

use crate::{
    disk::Disk,
    error,
    file_history::{
        FileCheckpointDiffStats, Ledger, file_checkpointing_enabled, restore_file_checkpoint,
    },
};

type Result<T> = std::result::Result<T, SessionError>;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RewindPoint {
    uuid: String,
    parent_uuid: Option<String>,
    content: String,
    timestamp: String,
    branch_head_uuid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_diff_stats: Option<FileCheckpointDiffStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diff_stats: Option<FileCheckpointDiffStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    images: Option<Value>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    checkpoint_tainted: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    failed_turn: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationRewind {
    snapshot: Value,
    prompt: String,
    parent_uuid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    images: Option<Value>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CombinedRewind {
    #[serde(flatten)]
    conversation: ConversationRewind,
    restored_files: Vec<String>,
}

pub fn is_selectable_user_record(record: &Value) -> bool {
    record["role"] == "user"
        && !matches!(
            record["metadata"]["kind"].as_str(),
            Some(
                "gate-resolution"
                    | "user-question-answer"
                    | "compact-summary"
                    | "background-process-results"
                    | "subagent-results"
                    | "quality-rewrite-feedback"
                    | "skill-activation"
                    | "engine-handoff"
            )
        )
        && record["content"]
            .as_str()
            .is_some_and(|text| !text.trim_matches(js_whitespace).is_empty())
}

fn js_whitespace(ch: char) -> bool {
    matches!(ch, '\t'..='\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' |
        '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

impl RewindPoint {
    fn from_record(record: &Value, head: &Value) -> Self {
        Self {
            uuid: string(&record["uuid"]),
            parent_uuid: record["parentUuid"].as_str().map(str::to_owned),
            content: string(&record["content"]),
            timestamp: string(&record["ts"]),
            branch_head_uuid: head.as_str().map(str::to_owned),
            turn_diff_stats: None,
            diff_stats: None,
            images: parse_image_attachments(&record["metadata"]["images"]),
            checkpoint_tainted: false,
            failed_turn: false,
        }
    }
}

fn string(value: &Value) -> String {
    value.as_str().expect("normalized session record").into()
}

pub fn list_rewind_points(
    root: &Path,
    session: &str,
    head: SnapshotHead<'_>,
) -> Result<Vec<RewindPoint>> {
    let records = load_session_records(root, session)?;
    let snapshot = project_session_records(
        session,
        &records,
        SnapshotOptions {
            head,
            ..Default::default()
        },
    )?;
    let mut points: Vec<RewindPoint> = Vec::new();
    for record in snapshot["records"].as_array().expect("snapshot records") {
        if is_selectable_user_record(record) {
            points.push(RewindPoint::from_record(record, &snapshot["headUuid"]));
        }
        if record["metadata"]["kind"] == "failed-turn"
            && let Some(point) = points.last_mut()
        {
            point.failed_turn = true;
        }
    }
    if file_checkpointing_enabled() {
        let disk = Disk::open(root)?;
        let ledger = Ledger::from_branch(&active_session_branch(&records, head)?)?;
        for index in 0..points.len() {
            let (prefix, suffix) = points.split_at_mut(index + 1);
            let point = &mut prefix[index];
            point.diff_stats = ledger.file_checkpoint_diff_stats(&disk, session, &point.uuid)?;
            point.turn_diff_stats = if let Some(next) = suffix.first() {
                ledger.file_checkpoint_turn_diff_stats(&disk, session, &point.uuid, &next.uuid)?
            } else {
                point.diff_stats.clone()
            };
            point.checkpoint_tainted = ledger.file_checkpoint_is_tainted(&point.uuid);
        }
    }
    Ok(points)
}

/// Resolve a single point without reading any backups. Conversation rewind can
/// still recover the prompt when the file history is missing or damaged.
pub fn find_rewind_point(
    root: &Path,
    session: &str,
    head: SnapshotHead<'_>,
    message: &str,
) -> Result<RewindPoint> {
    let records = load_session_records(root, session)?;
    let branch = active_session_branch(&records, head)?;
    let record = branch
        .iter()
        .find(|record| record["uuid"] == message && is_selectable_user_record(record))
        .ok_or_else(|| {
            error(
                "checkpoint.invalid_rewind_point",
                "The selected user prompt was not found on that branch.",
            )
        })?;
    Ok(RewindPoint::from_record(
        record,
        &branch.last().expect("selected record")["uuid"],
    ))
}

pub fn rewind_conversation(
    root: &Path,
    session: &str,
    point: &RewindPoint,
) -> Result<ConversationRewind> {
    let head = point
        .parent_uuid
        .as_deref()
        .map_or(SnapshotHead::Empty, SnapshotHead::At);
    let snapshot = load_session_snapshot(
        root,
        session,
        SnapshotOptions {
            head,
            ..Default::default()
        },
    )?;
    Ok(ConversationRewind {
        snapshot,
        prompt: point.content.clone(),
        parent_uuid: point.parent_uuid.clone(),
        images: point.images.clone(),
    })
}

pub fn rewind_code(root: &Path, session: &str, point: &RewindPoint) -> Result<Vec<String>> {
    let head = point
        .branch_head_uuid
        .as_deref()
        .map_or(SnapshotHead::Empty, SnapshotHead::At);
    restore_file_checkpoint(root, session, &point.uuid, head)
}

pub fn rewind_code_and_conversation(
    root: &Path,
    session: &str,
    point: &RewindPoint,
) -> Result<CombinedRewind> {
    let restored_files = rewind_code(root, session, point)?;
    let conversation = rewind_conversation(root, session, point)?;
    Ok(CombinedRewind {
        conversation,
        restored_files,
    })
}
