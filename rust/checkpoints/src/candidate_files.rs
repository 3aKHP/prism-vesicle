use std::{
    cell::Cell,
    collections::{BTreeSet, HashSet},
    path::Path,
};

use serde::Serialize;
use serde_json::{Value, json};
use vesicle_session::{
    CandidateFileState, SessionError, SessionStore, SnapshotHead, active_session_branch,
    append_candidate_selection, load_session_records, owner_fork_of_leaf,
    parse_candidate_file_state, validate_candidate_leaf,
};
use vesicle_tools::{
    guarded_fs::Kind,
    roots::{is_scratch_project_path, is_writable_project_path},
};

use crate::{
    disk::Disk,
    error,
    file_history::{
        CheckpointEntries, EntryKind, FileCheckpointDiffStats, FileCheckpointEntry, Ledger,
        apply_file_checkpoint_entries, capture_project_tree, diff_disk_against_entries,
        file_checkpointing_enabled, fork_turn_pre_state,
    },
    system_record, timestamp,
};

type Result<T> = std::result::Result<T, SessionError>;

const BUNDLE: &str = "candidate-file-state";
const RESTORED: &str = "candidate-file-restored";
const DEGRADED: &str = "candidate-file-degraded";

/// Identifies the exact bundle preserved before restoring a regenerate baseline.
pub struct PreservedCandidate {
    pub bundle_uuid: String,
}

fn parse_manifest(metadata: &Value) -> Option<CandidateFileState> {
    let mut manifest = parse_candidate_file_state(metadata, is_writable_project_path)?;
    manifest
        .files
        .retain(|path, _| !is_scratch_project_path(path));
    manifest
        .untracked
        .retain(|path| !is_scratch_project_path(path));
    Some(manifest)
}

#[derive(Default, Serialize)]
pub struct CandidateFileStateOutcome {
    pub restored: bool,
    pub changed: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tainted: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub untracked: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

enum FileEvent<'a> {
    Bundle(&'a str),
    Restored,
    Degraded,
}

fn latest_candidate_file_event<'a>(records: &'a [Value], leaf: &str) -> Option<FileEvent<'a>> {
    records.iter().rev().find_map(|record| {
        let metadata = &record["metadata"];
        if metadata["leafUuid"] != leaf {
            return None;
        }
        match metadata["kind"].as_str()? {
            RESTORED => Some(FileEvent::Restored),
            DEGRADED => Some(FileEvent::Degraded),
            BUNDLE if parse_manifest(metadata).is_some() => Some(FileEvent::Bundle(uuid(record))),
            _ => None,
        }
    })
}

fn find_manifest(records: &[Value], leaf: &str) -> Option<CandidateFileState> {
    records
        .iter()
        .rev()
        .map(|record| &record["metadata"])
        .filter(|metadata| metadata["leafUuid"] == leaf)
        .find_map(parse_manifest)
}

fn uuid(record: &Value) -> &str {
    record["uuid"].as_str().expect("normalized UUID")
}

fn physical_head(records: &[Value]) -> String {
    uuid(records.last().expect("session with a candidate")).to_owned()
}

pub fn ensure_candidate_post_state(
    root: &Path,
    session: &str,
    leaf: &str,
) -> Result<Option<PreservedCandidate>> {
    let store = SessionStore::open(root, session)?;
    let mut head = store
        .head_uuid()?
        .ok_or_else(|| error("checkpoint.inactive_candidate", "The session is empty."))?;
    ensure_candidate_post_state_if_head(root, session, leaf, &mut head)
}

pub fn ensure_candidate_post_state_if_head(
    root: &Path,
    session: &str,
    leaf: &str,
    expected_head: &mut String,
) -> Result<Option<PreservedCandidate>> {
    if !file_checkpointing_enabled() {
        return Ok(None);
    }
    let disk = Disk::open(root)?;
    let _lock = disk.lock()?;
    let store = SessionStore::open(root, session)?;
    let records = load_session_records(root, session)?;
    require_physical_head(&records, expected_head)?;
    let fork = validate_candidate_leaf(&records, leaf)?;
    let branch = active_session_branch(&records, SnapshotHead::Latest)?;
    if content_leaf(&branch) != Some(leaf) {
        return Err(error(
            "checkpoint.inactive_candidate",
            "Only the active candidate can be captured.",
        ));
    }
    capture_departing(&disk, &store, session, &records, expected_head, fork, leaf)
}

fn capture_departing(
    disk: &Disk,
    store: &SessionStore,
    session: &str,
    records: &[Value],
    expected_head: &mut String,
    fork: &str,
    leaf: &str,
) -> Result<Option<PreservedCandidate>> {
    match latest_candidate_file_event(records, leaf) {
        Some(FileEvent::Bundle(bundle_uuid)) => {
            return Ok(Some(PreservedCandidate {
                bundle_uuid: bundle_uuid.into(),
            }));
        }
        Some(FileEvent::Degraded) => return Ok(None),
        _ => {}
    }
    let ledger = Ledger::from_branch(&active_session_branch(records, SnapshotHead::At(leaf))?)?;
    if !ledger.has_snapshot(fork) {
        return Ok(None);
    }
    let (files, untracked) = capture_project_tree(disk, session)?;
    let mut metadata = json!({
        "kind": BUNDLE, "version": 2, "forkPointUuid": fork, "leafUuid": leaf,
        "files": files, "timestamp": timestamp(),
    });
    if !untracked.is_empty() {
        metadata["untracked"] = json!(untracked);
    }
    if ledger.file_checkpoint_is_tainted(fork) {
        metadata["taintedByHostProcess"] = json!(true);
    }
    let appended = store.append_if_head(Some(expected_head), system_record(metadata))?;
    *expected_head = uuid(&appended).into();
    Ok(Some(PreservedCandidate {
        bundle_uuid: expected_head.clone(),
    }))
}

pub fn candidate_switch_preview(
    root: &Path,
    session: &str,
    target: &str,
) -> Result<Option<FileCheckpointDiffStats>> {
    if !file_checkpointing_enabled() {
        return Ok(None);
    }
    let records = load_session_records(root, session)?;
    let Some(manifest) = find_manifest(&records, target) else {
        return Ok(None);
    };
    let disk = Disk::open(root)?;
    let plan = ManifestPlan::new(&disk, manifest)?;
    Ok(Some(diff_disk_against_entries(
        &disk,
        session,
        &plan.files,
        &plan.deletions,
    )?))
}

/// Capture the active leaf and apply the target before publishing selection.
/// The observer runs after each completed path mutation and can interrupt the
/// apply at the same boundary as a filesystem error.
pub fn switch_candidate_file_state(
    root: &Path,
    session: &str,
    target: &str,
    after_change: impl FnMut() -> Result<()>,
) -> Result<CandidateFileStateOutcome> {
    let disk = Disk::open(root)?;
    let _lock = disk.lock()?;
    let store = SessionStore::open(root, session)?;
    let records = load_session_records(root, session)?;
    let target_fork = validate_candidate_leaf(&records, target)?;
    let branch = active_session_branch(&records, SnapshotHead::Latest)?;
    let source = content_leaf(&branch).ok_or_else(|| {
        error(
            "checkpoint.no_active_candidate",
            "The session has no active candidate.",
        )
    })?;
    let enabled = file_checkpointing_enabled();
    let target_bundle = enabled.then(|| find_manifest(&records, target)).flatten();
    if source == target {
        return Ok(match latest_candidate_file_event(&records, target) {
            Some(FileEvent::Restored) if enabled => CandidateFileStateOutcome {
                restored: true,
                ..Default::default()
            },
            _ => CandidateFileStateOutcome {
                reason: Some(if enabled { "missing" } else { "disabled" }),
                ..Default::default()
            },
        });
    }
    let source_fork = owner_fork_of_leaf(&records, source)?.unwrap_or_default();
    let mut expected_head = physical_head(&records);
    if enabled {
        capture_departing(
            &disk,
            &store,
            session,
            &records,
            &mut expected_head,
            source_fork,
            source,
        )?;
    }
    if let Some(manifest) = target_bundle {
        let disk_started = Cell::new(false);
        let applied = apply_manifest(
            &disk,
            session,
            manifest,
            guard_first_change(&store, &expected_head, &disk_started),
            after_change,
        )
        .and_then(|outcome| {
            append_candidate_selection(
                &store,
                &records,
                &expected_head,
                target_fork,
                target,
                vec![(target, file_event(RESTORED, source_fork, target))],
            )?;
            Ok(outcome)
        });
        return match applied {
            Err(failure) if disk_started.get() => {
                if failure.code == "session.head_changed" {
                    return Err(head_changed_during_restore(failure));
                }
                if failure.code != "session.commit_uncertain" {
                    let events = vec![
                        (target, file_event(DEGRADED, source_fork, target)),
                        // Keep the source active when both leaves lose authority.
                        (source, file_event(DEGRADED, source_fork, source)),
                    ];
                    store.append_at_parents_if_head(&expected_head, events).map_err(|marker| {
                        if marker.code == "session.head_changed" {
                            head_changed_during_restore(marker)
                        } else {
                            error("checkpoint.degradation_failed", format!(
                                "File restore failed ({failure}) and degradation could not be recorded ({marker})."
                            ))
                        }
                    })?;
                }
                Err(failure)
            }
            result => result,
        };
    }
    // Persist lost authority even when this invocation disabled file capture.
    append_candidate_selection(
        &store,
        &records,
        &expected_head,
        target_fork,
        target,
        vec![(target, file_event(DEGRADED, source_fork, target))],
    )?;
    Ok(CandidateFileStateOutcome {
        reason: Some(if enabled { "missing" } else { "disabled" }),
        ..Default::default()
    })
}

fn guard_first_change<'a>(
    store: &'a SessionStore,
    expected_head: &'a str,
    disk_started: &'a Cell<bool>,
) -> impl FnMut(&mut dyn FnMut() -> Result<()>) -> Result<()> + 'a {
    move |change| {
        if disk_started.get() {
            return change();
        }
        store.with_expected_head(expected_head, || {
            disk_started.set(true);
            change()
        })
    }
}

fn head_changed_during_restore(mut failure: SessionError) -> SessionError {
    failure.message = format!(
        "The candidate restore may already have changed project files. The concurrent session head was preserved. {failure}"
    );
    failure.in_phase("file-restore")
}

fn content_leaf<'a>(branch: &[&'a Value]) -> Option<&'a str> {
    branch
        .iter()
        .rev()
        .find(|record| record["role"] != "system")
        .and_then(|record| record["uuid"].as_str())
}

fn file_event(kind: &str, fork: &str, leaf: &str) -> Value {
    system_record(
        json!({"kind": kind, "forkPointUuid": fork, "leafUuid": leaf, "timestamp": timestamp()}),
    )
}

struct ManifestPlan {
    files: CheckpointEntries,
    deletions: Vec<String>,
    untracked: Vec<String>,
    tainted: bool,
}

impl ManifestPlan {
    fn new(disk: &Disk, manifest: CandidateFileState) -> Result<Self> {
        let mut paths = Vec::new();
        let mut untracked: BTreeSet<_> = manifest.untracked.into_iter().collect();
        disk.walk_content(|path, info| {
            if matches!(info.kind, Kind::File | Kind::Directory) {
                paths.push(path.to_owned());
            } else {
                untracked.insert(path.to_owned());
            }
            Ok(())
        })?;
        let manifest_ancestors = ancestors(manifest.files.keys());
        let untracked_ancestors = ancestors(untracked.iter());
        let files = manifest
            .files
            .into_iter()
            .filter(|(path, entry)| {
                !(is_exempt(path, &untracked)
                    || (entry.kind() == EntryKind::Absent && untracked_ancestors.contains(path)))
            })
            .collect::<CheckpointEntries>();
        let deletions = paths
            .into_iter()
            .filter(|path| {
                !files.contains_key(path)
                    && !manifest_ancestors.contains(path)
                    && !untracked_ancestors.contains(path)
                    && !is_exempt(path, &untracked)
            })
            .collect();
        Ok(Self {
            files,
            deletions,
            untracked: untracked.into_iter().collect(),
            tainted: manifest.tainted_by_host_process,
        })
    }
}

fn parents(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(index, _)| &path[..index])
}

fn ancestors<'a>(paths: impl Iterator<Item = &'a String>) -> HashSet<String> {
    paths
        .flat_map(|path| parents(path))
        .map(str::to_owned)
        .collect()
}

fn is_exempt(path: &str, untracked: &BTreeSet<String>) -> bool {
    untracked.contains(path) || parents(path).any(|parent| untracked.contains(parent))
}

fn apply_manifest(
    disk: &Disk,
    session: &str,
    manifest: CandidateFileState,
    apply_change: impl FnMut(&mut dyn FnMut() -> Result<()>) -> Result<()>,
    after_change: impl FnMut() -> Result<()>,
) -> Result<CandidateFileStateOutcome> {
    let plan = ManifestPlan::new(disk, manifest)?;
    let mut state: CheckpointEntries = plan
        .deletions
        .into_iter()
        .map(|path| (path, FileCheckpointEntry::absent()))
        .collect();
    state.extend(plan.files);
    let changed = apply_file_checkpoint_entries(disk, session, &state, apply_change, after_change)?;
    Ok(CandidateFileStateOutcome {
        restored: true,
        changed,
        tainted: plan.tainted.then_some(true),
        untracked: plan.untracked,
        reason: None,
    })
}

pub fn restore_fork_baseline(root: &Path, session: &str, fork: &str) -> Result<Vec<String>> {
    let store = SessionStore::open(root, session)?;
    let head = store
        .head_uuid()?
        .ok_or_else(|| error("checkpoint.invalid_turn", "The session is empty."))?;
    restore_fork_baseline_if_head(root, session, fork, &head)
}

pub fn restore_fork_baseline_if_head(
    root: &Path,
    session: &str,
    fork: &str,
    expected_head: &str,
) -> Result<Vec<String>> {
    if !file_checkpointing_enabled() {
        return Ok(Vec::new());
    }
    let disk = Disk::open(root)?;
    let _lock = disk.lock()?;
    let store = SessionStore::open(root, session)?;
    let records = load_session_records(root, session)?;
    let baseline = fork_turn_pre_state(&records, fork)?;
    store.with_expected_head(expected_head, || {
        apply_file_checkpoint_entries(&disk, session, &baseline, |change| change(), || Ok(()))
    })
}

/// Restore the departing state only while the failed regeneration owns the
/// physical head. The conversation can be restored without a file bundle.
pub fn compensate_failed_regenerate_file_state(
    root: &Path,
    session: &str,
    fork: &str,
    previous_head: &str,
    expected_head: &str,
    preserved_bundle_uuid: Option<&str>,
) -> Result<()> {
    let disk = Disk::open(root)?;
    let _lock = disk.lock()?;
    let store = SessionStore::open(root, session)?;
    let records = load_session_records(root, session)?;
    require_physical_head(&records, expected_head)?;
    let previous_branch = active_session_branch(&records, SnapshotHead::At(previous_head))?;
    let previous_candidate = content_leaf(&previous_branch).and_then(|leaf| {
        validate_candidate_leaf(&records, leaf)
            .ok()
            .map(|owner| (leaf, owner))
    });
    let mut expected = expected_head.to_owned();
    let mut events = Vec::new();
    let mut file_result: Result<()> = Ok(());
    if let Some(bundle_uuid) = preserved_bundle_uuid
        && let Some((previous, owner)) = previous_candidate
    {
        let failed_branch = active_session_branch(&records, SnapshotHead::At(expected_head))?;
        let failed = content_leaf(&failed_branch).filter(|leaf| {
            *leaf != previous
                && validate_candidate_leaf(&records, leaf).is_ok_and(|owner| owner == fork)
        });
        if let Some(failed) = failed
            && let Err(failure) = capture_departing(
                &disk,
                &store,
                session,
                &records,
                &mut expected,
                fork,
                failed,
            )
            && matches!(
                failure.code,
                "session.head_changed" | "session.commit_uncertain"
            )
        {
            return Err(failure);
        }
        file_result = (|| {
            let manifest = records
                .iter()
                .find(|record| {
                    uuid(record) == bundle_uuid && record["metadata"]["leafUuid"] == previous
                })
                .and_then(|record| parse_manifest(&record["metadata"]))
                .ok_or_else(|| {
                    error(
                        "checkpoint.missing_preserved_candidate",
                        "The preserved pre-regenerate file bundle is unavailable.",
                    )
                })?;
            store.with_expected_head(&expected, || {
                apply_manifest(&disk, session, manifest, |change| change(), || Ok(()))
            })?;
            Ok(())
        })();
        match &file_result {
            Err(failure) if failure.code == "session.head_changed" => {
                return file_result;
            }
            Err(_) => events.push((previous, file_event(DEGRADED, owner, previous))),
            Ok(()) => events.push((previous, file_event(RESTORED, owner, previous))),
        }
    }
    if let Some((previous, owner)) = previous_candidate {
        events.push((
            previous,
            system_record(json!({
                "kind": "candidate-selection", "forkPointUuid": owner, "selectedLeafUuid": previous,
            })),
        ));
    }
    if previous_candidate.is_none_or(|(leaf, _)| leaf != previous_head) {
        events.push((
            previous_head,
            system_record(json!({"kind": "regenerate-aborted"})),
        ));
    }
    store.append_at_parents_if_head(&expected, events)?;
    file_result
}

fn require_physical_head(records: &[Value], expected: &str) -> Result<()> {
    if records.last().map(uuid) != Some(expected) {
        return Err(error(
            "session.head_changed",
            "The session head changed before the checkpoint operation.",
        ));
    }
    Ok(())
}
