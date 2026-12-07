use std::fs;

use serde_json::json;
use vesicle_session::{
    SessionStore, SnapshotHead, SnapshotOptions, load_session_records, load_session_snapshot,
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
    fs::write(directory.join("branches.jsonl"), text).unwrap();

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
}
