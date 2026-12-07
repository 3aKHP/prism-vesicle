use std::fs;

use serde_json::json;
use vesicle_attachments::{materialize_message_images, store_attachment};

#[test]
fn attachment_store_round_trip() {
    let project = tempfile::tempdir().unwrap();
    let bytes = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff!\xf9\x04\x01\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;";
    let expected_base64 = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAICRAEAOw==";
    let expected_hash = "693d949d8c3fdc7fd4ace7c340b5f177a9f0c5be7bafee8bc93a7d88b7523d75";
    let image = store_attachment(
        project.path(),
        bytes,
        "image/gif",
        "clipboard",
        "input/sample.gif",
    )
    .unwrap();
    assert_eq!(
        image,
        json!({
            "id": format!("img_{}", &expected_hash[..12]), "sha256": expected_hash,
            "mediaType": "image/gif", "bytes": bytes.len(), "source": "clipboard",
            "filename": "sample.gif", "path": format!(".vesicle/attachments/{expected_hash}.gif")
        })
    );
    let stored = project.path().join(image["path"].as_str().unwrap());
    assert_eq!(fs::read(&stored).unwrap(), bytes);
    assert_eq!(
        store_attachment(
            project.path(),
            bytes,
            "image/gif",
            "clipboard",
            "sample.gif"
        )
        .unwrap(),
        image
    );
    let unnamed = store_attachment(project.path(), bytes, "image/gif", "clipboard", "").unwrap();
    assert!(unnamed.get("filename").is_none());
    let payload = materialize_message_images(project.path(), std::slice::from_ref(&image)).unwrap();
    assert_eq!(payload[0].sha256, expected_hash);
    assert_eq!(payload[0].base64, expected_base64);

    let mut inline = image.clone();
    inline["data"] = json!(expected_base64);
    assert_eq!(
        materialize_message_images(project.path(), &[inline])
            .unwrap_err()
            .code,
        "attachment.inline_data_unsupported"
    );
    assert_eq!(
        store_attachment(
            project.path(),
            bytes,
            "image/png",
            "clipboard",
            "sample.gif"
        )
        .unwrap_err()
        .code,
        "attachment.media_mismatch"
    );
    let corrupt = vec![0; bytes.len()];
    fs::write(&stored, &corrupt).unwrap();
    assert_eq!(
        store_attachment(
            project.path(),
            bytes,
            "image/gif",
            "clipboard",
            "sample.gif"
        )
        .unwrap_err()
        .code,
        "attachment.hash_mismatch"
    );
    assert_eq!(fs::read(stored).unwrap(), corrupt);
}
