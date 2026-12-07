use std::fs;

use serde_json::{Value, json};
use vesicle_checkpoints::{
    candidate_files::{
        compensate_failed_regenerate_file_state, ensure_candidate_post_state,
        restore_fork_baseline, switch_candidate_file_state,
    },
    file_history::FileCheckpointManager,
};
use vesicle_session::{SessionStore, load_session_records};
use vesicle_tools::PreMutationHook;

fn original_candidate() -> (
    tempfile::TempDir,
    SessionStore,
    FileCheckpointManager,
    String,
    String,
) {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let path = root.join("workspace/note.txt");
    fs::create_dir(root.join("workspace")).unwrap();
    fs::write(&path, "baseline\n").unwrap();
    let store = SessionStore::create(root, "fixture").unwrap();
    store
        .append(json!({"role": "system", "content": "System"}))
        .unwrap();
    let user = store
        .append(json!({"role": "user", "content": "Create a note"}))
        .unwrap();
    let fork = user["uuid"].as_str().unwrap().to_owned();
    let mut checkpoint = FileCheckpointManager::open(root, "fixture", &fork).unwrap();
    checkpoint
        .before_mutate(&["workspace/note.txt".into()])
        .unwrap();
    fs::write(&path, "original candidate\n").unwrap();
    let reply = store
        .append(json!({"role": "assistant", "content": "Original reply"}))
        .unwrap();
    let previous = reply["uuid"].as_str().unwrap().to_owned();
    (project, store, checkpoint, fork, previous)
}

#[test]
fn failed_regenerate_restores_the_bundle_preserved_after_taking_the_pre_run_snapshot() {
    for recapture in [false, true] {
        verify_compensation(recapture);
    }
}

fn verify_compensation(recapture: bool) {
    let (project, store, mut checkpoint, fork, previous) = original_candidate();
    let root = project.path();
    let path = root.join("workspace/note.txt");
    if recapture {
        assert!(
            ensure_candidate_post_state(root, "fixture", &previous)
                .unwrap()
                .is_some()
        );
        store
            .append_at_parent(
                Some(&previous),
                json!({"role": "system", "content": "", "metadata": {
                    "kind": "candidate-file-restored", "leafUuid": previous, "forkPointUuid": fork,
                }}),
            )
            .unwrap();
        fs::write(
            &path,
            "manual edits before regenerating
",
        )
        .unwrap();
    }
    let before = load_session_records(root, "fixture").unwrap();
    let preserved = ensure_candidate_post_state(root, "fixture", &previous)
        .unwrap()
        .unwrap();

    restore_fork_baseline(root, "fixture", &fork).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "baseline\n");
    store
        .append_at_parent(Some(&fork), json!({"role": "system", "content": ""}))
        .unwrap();
    checkpoint
        .before_mutate(&["workspace/note.txt".into()])
        .unwrap();
    fs::write(&path, "partially completed regenerate\n").unwrap();
    let reply = store
        .append(json!({"role": "assistant", "content": "Regenerated reply"}))
        .unwrap();

    compensate_failed_regenerate_file_state(
        root,
        "fixture",
        &fork,
        &previous,
        &before,
        Some(&preserved),
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        if recapture {
            "manual edits before regenerating\n"
        } else {
            "original candidate\n"
        }
    );
    let after = load_session_records(root, "fixture").unwrap();
    let failed = after
        .iter()
        .find(|record| {
            record["metadata"]["kind"] == "candidate-file-state"
                && record["metadata"]["leafUuid"] == reply["uuid"]
        })
        .unwrap();
    let backup = failed["metadata"]["files"]["workspace/note.txt"]["backup"]
        .as_str()
        .unwrap();
    assert_eq!(
        fs::read_to_string(
            root.join(".vesicle/file-history/fixture/backups")
                .join(backup)
        )
        .unwrap(),
        "partially completed regenerate\n"
    );
    let selection = after.last().unwrap();
    assert_eq!(selection["metadata"]["kind"], "candidate-selection");
    assert_eq!(selection["parentUuid"], previous);
    assert_eq!(selection["metadata"]["selectedLeafUuid"], previous);
}

#[test]
fn a_session_append_during_file_restore_keeps_its_head() {
    let (project, store, mut checkpoint, fork, previous) = original_candidate();
    let root = project.path();
    assert!(
        ensure_candidate_post_state(root, "fixture", &previous)
            .unwrap()
            .is_some()
    );
    store
        .append_at_parent(Some(&fork), json!({"role": "system", "content": ""}))
        .unwrap();
    checkpoint
        .before_mutate(&["workspace/note.txt".into()])
        .unwrap();
    let path = root.join("workspace/note.txt");
    fs::write(&path, "second candidate").unwrap();
    let second = store
        .append(json!({"role": "assistant", "content": "Second reply"}))
        .unwrap();
    let mut concurrent = Value::Null;
    let result = switch_candidate_file_state(root, "fixture", &previous, || {
        concurrent = store.append(json!({"role": "system", "content": "Concurrent append"}))?;
        Ok(())
    });
    let failure = result.err().expect("stale switch should be refused");
    assert_eq!(failure.code, "session.head_changed");
    assert_eq!(failure.phase, Some("file-restore"));
    assert_eq!(fs::read_to_string(path).unwrap(), "original candidate\n");
    let records = load_session_records(root, "fixture").unwrap();
    assert_eq!(records.last(), Some(&concurrent));
    assert_eq!(records[records.len() - 2]["parentUuid"], second["uuid"]);
    assert!(
        !records
            .iter()
            .any(|record| record["metadata"]["kind"] == "candidate-selection")
    );
}
