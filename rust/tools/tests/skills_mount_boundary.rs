use std::path::Path;

use chrono::{DateTime, Utc};
use serde_json::Value;
use vesicle_harness::{AssetStack, load_selection};
use vesicle_tools::{
    SkillMount, execute, execute_with_skills,
    skill_mount::{
        SkillMountEntry, SkillMountGrepFiles, SkillMountKind, SkillMountListing, SkillMountStat,
        SkillMountText,
    },
};

struct FixedMount;

impl SkillMount for FixedMount {
    fn stat(&self, logical_path: &str) -> Result<Option<SkillMountStat>, String> {
        let now = DateTime::<Utc>::UNIX_EPOCH;
        match logical_path {
            "skills" | "skills/demo" => Ok(Some(SkillMountStat {
                kind: SkillMountKind::Directory,
                size: Some(0),
                modified_at: now,
            })),
            "skills/demo/SKILL.md" => Ok(Some(SkillMountStat {
                kind: SkillMountKind::File,
                size: Some(12),
                modified_at: now,
            })),
            _ => Ok(None),
        }
    }

    fn list_directory(
        &self,
        logical_path: &str,
        _recursive: bool,
        _files_only: bool,
    ) -> Result<Option<SkillMountListing>, String> {
        let now = DateTime::<Utc>::UNIX_EPOCH;
        if logical_path == "skills/demo" {
            return Ok(Some(SkillMountListing {
                entries: vec![SkillMountEntry {
                    path: "skills/demo/SKILL.md".into(),
                    kind: SkillMountKind::File,
                    size: Some(12),
                    modified_at: now,
                }],
                truncated: false,
                file_count: 1,
                directory_count: 0,
            }));
        }
        Ok(None)
    }

    fn grep_files(&self, _prefix: &str, _recursive: bool) -> Result<SkillMountGrepFiles, String> {
        Ok(SkillMountGrepFiles {
            files: vec!["skills/demo/SKILL.md".into()],
            notes: vec!["skipped skills/demo/references/big.md (oversized)".into()],
        })
    }

    fn read_text(&self, logical_path: &str) -> Result<SkillMountText, String> {
        if logical_path == "skills/demo/SKILL.md" {
            return Ok(SkillMountText {
                text: "line1\nneedle\nline3".into(),
                bytes: 18,
                truncated: false,
                note: None,
            });
        }
        Err(format!("Not found: {logical_path}"))
    }

    fn read_bytes(&self, logical_path: &str) -> Result<Vec<u8>, String> {
        Err(format!("Not an image: {logical_path}"))
    }

    fn grep_read_text(&self, logical_path: &str) -> Result<String, String> {
        Ok(self.read_text(logical_path)?.text)
    }
}

#[test]
fn skills_mount_is_read_only_and_fails_closed_when_unmounted() {
    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let bundle = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let selection = load_selection(project.path(), config.path(), &bundle).unwrap();
    let assets = AssetStack::new(&selection, project.path(), config.path(), &bundle);

    // Without a mount: virtual root omits `skills`, and reading `skills/` fails closed.
    let unmounted_root = execute(
        project.path(),
        &assets,
        "list_directory",
        r#"{"path":"."}"#,
        None,
    );
    assert!(unmounted_root.ok);
    let parsed: Value = serde_json::from_str(&unmounted_root.result).unwrap();
    let names: Vec<&str> = parsed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert!(!names.contains(&"skills"));

    let unmounted_read = execute(
        project.path(),
        &assets,
        "read_file",
        r#"{"path":"skills/demo/SKILL.md"}"#,
        None,
    );
    assert!(!unmounted_read.ok);
    assert!(
        unmounted_read
            .result
            .contains("skills/ mount is unavailable")
    );

    // With a mount: virtual root exposes `skills` readOnly, read/list/stat/grep work.
    let mount = FixedMount;
    let mounted_root = execute_with_skills(
        project.path(),
        &assets,
        Some(&mount),
        "list_directory",
        r#"{"path":"."}"#,
        None,
    );
    assert!(mounted_root.ok);
    let parsed: Value = serde_json::from_str(&mounted_root.result).unwrap();
    let skills_entry = parsed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"] == "skills")
        .expect("virtual root includes skills when mounted");
    assert_eq!(skills_entry["readOnly"], true);

    let read = execute_with_skills(
        project.path(),
        &assets,
        Some(&mount),
        "read_file",
        r#"{"path":"skills/demo/SKILL.md","startLine":2,"endLine":2}"#,
        None,
    );
    assert!(read.ok);
    assert_eq!(read.result, "needle");
    assert_eq!(read.file_event.as_ref().unwrap()["operation"], "read");

    let grep = execute_with_skills(
        project.path(),
        &assets,
        Some(&mount),
        "grep_files",
        r#"{"path":"skills/demo","pattern":"needle"}"#,
        None,
    );
    assert!(grep.ok);
    let grep_json: Value = serde_json::from_str(&grep.result).unwrap();
    assert_eq!(grep_json["matches"].as_array().unwrap().len(), 1);
    assert_eq!(grep_json["notes"].as_array().unwrap().len(), 1);

    // Byte-slice reads remain refused on the skills mount.
    let slice = execute_with_skills(
        project.path(),
        &assets,
        Some(&mount),
        "read_file",
        r#"{"path":"skills/demo/SKILL.md","offsetBytes":0,"maxBytes":5}"#,
        None,
    );
    assert!(!slice.ok);
    assert!(
        slice
            .result
            .contains("offsetBytes/maxBytes is not supported")
    );

    // All mutations targeting or copying from `skills/` are rejected as read-only.
    for (tool, args) in [
        (
            "write_file",
            r#"{"path":"skills/demo/SKILL.md","content":"x"}"#,
        ),
        (
            "create_file",
            r#"{"path":"skills/demo/new.md","content":"x"}"#,
        ),
        (
            "replace_in_file",
            r#"{"path":"skills/demo/SKILL.md","oldText":"line1","newText":"x"}"#,
        ),
        (
            "append_file",
            r#"{"path":"skills/demo/SKILL.md","content":"x"}"#,
        ),
        ("delete_file", r#"{"path":"skills/demo/SKILL.md"}"#),
        (
            "move_file",
            r#"{"sourcePath":"skills/demo/SKILL.md","targetPath":"workspace/out.md"}"#,
        ),
        (
            "move_file",
            r#"{"sourcePath":"workspace/in.md","targetPath":"skills/demo/out.md"}"#,
        ),
        (
            "copy_file",
            r#"{"sourcePath":"skills/demo/SKILL.md","targetPath":"workspace/out.md"}"#,
        ),
        (
            "copy_file",
            r#"{"sourcePath":"workspace/in.md","targetPath":"skills/demo/out.md"}"#,
        ),
        ("create_directory", r#"{"path":"skills/demo/sub"}"#),
        (
            "move_directory",
            r#"{"sourcePath":"skills/demo","targetPath":"workspace/demo"}"#,
        ),
        (
            "move_directory",
            r#"{"sourcePath":"workspace/demo","targetPath":"skills/demo2"}"#,
        ),
        ("delete_directory", r#"{"path":"skills/demo"}"#),
    ] {
        let res = execute_with_skills(project.path(), &assets, Some(&mount), tool, args, None);
        assert!(!res.ok, "{tool} should reject skills/ path");
        assert!(
            res.result.contains("read-only mount"),
            "{tool} gave unexpected error: {}",
            res.result
        );
    }
}
