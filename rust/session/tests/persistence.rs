use std::fs;

use serde_json::json;
use vesicle_session::{
    SessionStore, SnapshotHead, SnapshotOptions, build_candidate_tree, load_session_records,
    load_session_snapshot,
};

#[test]
fn append_many_checks_all_inputs_before_writing() {
    let project = tempfile::tempdir().unwrap();
    let store = SessionStore::create(project.path(), "batch").unwrap();
    let root = store
        .append_if_head(None, json!({"role":"system","content":"root"}))
        .unwrap();
    let session_path = project.path().join(".vesicle/sessions/batch.jsonl");
    let before = fs::read(&session_path).unwrap();
    let error = store
        .append_many(vec![
            json!({"role":"user","content":"would be valid"}),
            json!({"role":"unrecognized","content":"invalid record"}),
        ])
        .unwrap_err();
    assert_eq!(error.code, "session.invalid_record");
    assert_eq!(fs::read(&session_path).unwrap(), before);

    for (metadata, expected_error) in [
        (
            json!({"kind": "session-migration", "migration": {}}),
            "session.invalid_migration",
        ),
        (
            json!({"kind": "compact-checkpoint-v1", "checkpoint": {"version": 99}}),
            "session.unsupported_compact_version",
        ),
        (json!({"harness": {}}), "session.invalid_harness_identity"),
    ] {
        let record = json!({"role": "system", "content": "", "metadata": metadata});
        assert_eq!(store.append(record).unwrap_err().code, expected_error);
        assert_eq!(fs::read(&session_path).unwrap(), before);
    }
    let unreadable = json!({
        "role": "assistant", "content": "reply", "metadata": {"providerState": null}
    });
    assert_eq!(
        store.append(unreadable).unwrap_err().code,
        "session.invalid_provider_state"
    );
    assert_eq!(fs::read(&session_path).unwrap(), before);

    let batch = store
        .append_many(vec![
            json!({"role":"user","content":"user"}),
            json!({"role":"assistant","content":"assistant"}),
        ])
        .unwrap();
    assert_eq!(batch[0]["parentUuid"], root["uuid"]);
    assert_eq!(batch[1]["parentUuid"], batch[0]["uuid"]);
    let reopened = SessionStore::open(project.path(), "batch").unwrap();
    assert_eq!(
        reopened.head_uuid().unwrap().as_deref(),
        batch[1]["uuid"].as_str()
    );
    assert_eq!(
        load_session_records(project.path(), "batch").unwrap(),
        [root, batch[0].clone(), batch[1].clone()]
    );
    assert!(fs::read(&session_path).unwrap().starts_with(&before));
}

#[test]
fn appended_image_uses_the_typescript_wire_fields() {
    let project = tempfile::tempdir().unwrap();
    let store = SessionStore::create(project.path(), "images").unwrap();
    let image = vesicle_attachments::store_attachment(
        project.path(),
        b"GIF89a",
        "image/gif",
        "project",
        "sample.gif",
    )
    .unwrap();
    let record = json!({"role": "user", "content": "image", "metadata": {"images": [image]}});
    let written = store.append(record.clone()).unwrap();
    let images = &written["metadata"]["images"];
    assert_eq!(
        images[0],
        json!({
            "id": image["id"], "sha256": image["sha256"], "bytes": image["bytes"],
            "path": image["path"], "mediaType": "image/gif",
            "source": "project", "filename": "sample.gif"
        })
    );
    let materialized =
        vesicle_attachments::materialize_message_images(project.path(), images.as_array().unwrap())
            .unwrap();
    assert_eq!(materialized[0].base64, "R0lGODlh");
    let mut inline = record;
    inline["metadata"]["images"][0]["data"] = json!("R0lGODlh");
    assert_eq!(
        store.append(inline).unwrap_err().code,
        "attachment.inline_data_unsupported"
    );
    let invalid_container = json!({
        "role": "user", "content": "", "metadata": {"images": {"data": "R0lGODlh"}}
    });
    assert_eq!(
        store.append(invalid_container).unwrap_err().code,
        "attachment.invalid_reference"
    );
    let mut invalid_path = image;
    invalid_path["path"] = json!(".vesicle/attachments/other.gif");
    let invalid_checkpoint_image = json!({
        "role": "system", "content": "", "metadata": {
            "kind": "compact-checkpoint-v1",
            "checkpoint": {"replacementMessages": [{"role": "user", "images": [invalid_path]}]}
        }
    });
    assert_eq!(
        store.append(invalid_checkpoint_image).unwrap_err().code,
        "attachment.unsafe_path"
    );
    assert_eq!(
        load_session_records(project.path(), "images").unwrap(),
        [written]
    );
}

#[test]
fn missing_parent_only_rejects_its_selected_branch() {
    let project = tempfile::tempdir().unwrap();
    let directory = project.path().join(".vesicle/sessions");
    fs::create_dir_all(&directory).unwrap();
    let record = |uuid, parent| {
        json!({
            "uuid": uuid, "parentUuid": parent, "sessionId": "branches", "role": "user",
            "content": uuid, "ts": "2026-01-01T00:00:00.000Z"
        })
    };
    let text = [
        record("root", None),
        record("broken", Some("missing")),
        record("valid", Some("root")),
    ]
    .map(|record| record.to_string())
    .join("\n");
    let path = directory.join("branches.jsonl");
    fs::write(&path, &text).unwrap();

    assert_eq!(
        load_session_records(project.path(), "branches")
            .unwrap()
            .len(),
        3
    );
    let valid =
        load_session_snapshot(project.path(), "branches", SnapshotOptions::default()).unwrap();
    assert_eq!(valid["headUuid"], "valid");
    assert_eq!(valid["records"].as_array().unwrap().len(), 2);
    let error = load_session_snapshot(
        project.path(),
        "branches",
        SnapshotOptions {
            head: SnapshotHead::At("broken"),
            ..SnapshotOptions::default()
        },
    )
    .unwrap_err();
    assert_eq!(error.code, "session.invalid_parent");
    let store = SessionStore::open(project.path(), "branches").unwrap();
    let error = store
        .append_at_parent(
            Some("broken"),
            json!({"role": "assistant", "content": "reply"}),
        )
        .unwrap_err();
    assert_eq!(error.code, "session.invalid_parent");
    assert_eq!(fs::read_to_string(path).unwrap(), text);
}

#[test]
fn compact_checkpoint_requires_its_source_to_be_the_parent_and_current_head() {
    let project = tempfile::tempdir().unwrap();
    let store = SessionStore::create(project.path(), "compact").unwrap();
    let checkpoint = |source: &str| {
        json!({
            "role": "system", "content": "", "metadata": {
                "kind": "compact-checkpoint-v1", "checkpoint": {
                    "version": 1, "strategy": "portable-summary", "trigger": "manual",
                    "phase": "manual", "reason": "requested", "sourceHeadUuid": source,
                    "createdWith": {"providerId": "example", "model": "example", "engine": "example"},
                    "replacementMessages": [{
                        "kind": "compact-summary", "role": "user", "content": "[conversation summary]\nsummary"
                    }],
                    "summary": {"text": "summary", "evictedLogicalTurnIds": [], "evictedProviderRoundIds": []},
                    "retained": {"logicalTurnIds": [], "providerRoundIds": []},
                    "accounting": {"beforeSource": "unknown"}
                }
            }
        })
    };
    let path = project.path().join(".vesicle/sessions/compact.jsonl");
    assert_eq!(
        store.append(checkpoint("absent")).unwrap_err().code,
        "session.head_changed"
    );
    assert!(!path.exists());

    let first = store
        .append(json!({"role": "user", "content": "prompt"}))
        .unwrap();
    let latest = store
        .append(json!({"role": "assistant", "content": "reply"}))
        .unwrap();
    let first = first["uuid"].as_str().unwrap();
    let latest = latest["uuid"].as_str().unwrap();
    let before = fs::read(&path).unwrap();
    for (parent, source) in [(first, first), (latest, first), (first, latest)] {
        assert_eq!(
            store
                .append_at_parent(Some(parent), checkpoint(source))
                .unwrap_err()
                .code,
            "session.head_changed"
        );
        assert_eq!(fs::read(&path).unwrap(), before);
    }
    let committed = store
        .append_if_head(Some(latest), checkpoint(latest))
        .unwrap();
    assert_eq!(committed["parentUuid"], latest);
}

#[test]
fn full_session_reads_typescript_diagnostics_with_lone_surrogates() {
    let project = tempfile::tempdir().unwrap();
    let directory = project.path().join(".vesicle/sessions");
    fs::create_dir_all(&directory).unwrap();
    let padding = "a".repeat(246);
    let line = r#"{"uuid":"reply","parentUuid":null,"sessionId":"diagnostic","role":"assistant","content":"","ts":"2026-01-01T00:00:00.000Z","metadata":{"malformedToolArguments":[{"toolCallId":"call","name":"read_file","reason":"invalid-json","prefix":"\uD83D\uDE00\\uD800\uDc00PADDING\uD83D"}]}}"#
        .replace("PADDING", &padding);
    fs::write(directory.join("diagnostic.jsonl"), line).unwrap();
    let snapshot =
        load_session_snapshot(project.path(), "diagnostic", SnapshotOptions::default()).unwrap();
    assert_eq!(
        snapshot["records"][0]["metadata"]["malformedToolArguments"][0]["prefix"],
        format!("😀\\uD800�{padding}�")
    );
}

#[test]
fn candidate_tree_rejects_a_cycle_outside_the_active_branch() {
    let records = [
        json!({"uuid": "root", "parentUuid": null, "role": "system", "content": ""}),
        json!({"uuid": "cycle-a", "parentUuid": "cycle-b", "role": "system", "content": ""}),
        json!({"uuid": "cycle-b", "parentUuid": "cycle-a", "role": "assistant", "content": "inactive"}),
        json!({"uuid": "head", "parentUuid": "root", "role": "user", "content": "active"}),
    ];
    assert_eq!(
        build_candidate_tree(&records).unwrap_err().code,
        "session.parent_cycle"
    );
}

#[test]
fn marker_batches_keep_a_readers_snapshot_and_reject_a_stale_head() {
    let project = tempfile::tempdir().unwrap();
    let store = SessionStore::create(project.path(), "markers").unwrap();
    let first = store
        .append(json!({"role": "system", "content": "First"}))
        .unwrap();
    let second = store
        .append(json!({"role": "user", "content": "Second"}))
        .unwrap();
    let first_id = first["uuid"].as_str().unwrap();
    let second_id = second["uuid"].as_str().unwrap();
    let path = project.path().join(".vesicle/sessions/markers.jsonl");
    let before = fs::read(&path).unwrap();
    #[cfg(unix)]
    let mut reader = fs::File::open(&path).unwrap();
    let markers = || {
        vec![
            (
                first_id,
                json!({"role": "system", "content": "First marker"}),
            ),
            (
                second_id,
                json!({"role": "system", "content": "Second marker"}),
            ),
        ]
    };
    assert_eq!(
        store
            .append_at_parents_if_head(first_id, markers())
            .unwrap_err()
            .code,
        "session.head_changed"
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    let batch = store
        .append_at_parents_if_head(second_id, markers())
        .unwrap();
    #[cfg(unix)]
    {
        use std::io::Read;
        let mut old_snapshot = Vec::new();
        reader.read_to_end(&mut old_snapshot).unwrap();
        assert_eq!(old_snapshot, before);
    }
    assert_eq!(batch[0]["parentUuid"], first_id);
    assert_eq!(batch[1]["parentUuid"], second_id);
    assert_eq!(
        load_session_records(project.path(), "markers").unwrap(),
        [first, second, batch[0].clone(), batch[1].clone()]
    );
}

#[test]
fn candidate_endpoint_skips_an_unanswered_continuation() {
    use vesicle_session::{enumerate_candidate_leaves, validate_candidate_leaf};

    let project = tempfile::tempdir().unwrap();
    let store = SessionStore::create(project.path(), "candidates").unwrap();
    let fork = store
        .append(json!({"role": "user", "content": "Fork"}))
        .unwrap();
    let reply = store
        .append(json!({"role": "assistant", "content": "Reply"}))
        .unwrap();
    let trailing = store
        .append(json!({"role": "user", "content": "Unanswered"}))
        .unwrap();
    let records = load_session_records(project.path(), "candidates").unwrap();
    let fork = fork["uuid"].as_str().unwrap();
    let leaves = enumerate_candidate_leaves(&records, fork).unwrap();
    assert_eq!(leaves, vec![&reply]);
    assert_eq!(
        validate_candidate_leaf(&records, reply["uuid"].as_str().unwrap()).unwrap(),
        fork
    );
    assert_eq!(
        validate_candidate_leaf(&records, trailing["uuid"].as_str().unwrap())
            .unwrap_err()
            .code,
        "session.invalid_candidate"
    );
}
