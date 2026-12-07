use std::{fs, path::Path};

use vesicle_harness::{AssetStack, load_selection};
use vesicle_tools::{PreMutationHook, execute, roots::ensure_writable_roots};

#[derive(Default)]
struct Capture {
    calls: Vec<Vec<String>>,
    reject: bool,
}

impl PreMutationHook for Capture {
    fn before_mutate(&mut self, paths: &[String]) -> Result<(), String> {
        self.calls.push(paths.to_vec());
        if self.reject {
            return Err("Capture failed.".into());
        }
        Ok(())
    }
}

#[test]
fn capture_failure_prevents_writes_and_scratch_is_outside_capture() {
    let project = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let bundle = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let root = project.path();
    fs::write(root.join("novels"), "keep").unwrap();
    let failures = ensure_writable_roots(root);
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].root, "novels");
    assert!(!root.join("assets").exists());
    assert_eq!(fs::read_to_string(root.join("novels")).unwrap(), "keep");
    let selection = load_selection(root, config.path(), &bundle).unwrap();
    let assets = AssetStack::new(&selection, root, config.path(), &bundle);
    let mut capture = Capture {
        reject: true,
        ..Capture::default()
    };
    let result = execute(
        root,
        &assets,
        "create_file",
        r#"{"path":"workspace/a/b/draft","content":"text"}"#,
        Some(&mut capture),
    );
    assert!(!result.ok);
    assert_eq!(result.result, "Capture failed.");
    assert!(!root.join("workspace/a").exists());
    assert_eq!(
        capture.calls,
        [vec!["workspace/a", "workspace/a/b", "workspace/a/b/draft"]]
    );

    let result = execute(
        root,
        &assets,
        "create_directory",
        r#"{"path":"tmp/scratch/empty"}"#,
        Some(&mut capture),
    );
    assert!(result.ok, "{}", result.result);
    assert!(root.join("tmp/scratch/empty").is_dir());
    assert_eq!(capture.calls.len(), 1);

    fs::create_dir_all(root.join("workspace/source/empty")).unwrap();
    capture.reject = false;
    let result = execute(
        root,
        &assets,
        "move_directory",
        r#"{"sourcePath":"workspace/source","targetPath":"tmp/retained"}"#,
        Some(&mut capture),
    );
    assert!(result.ok, "{}", result.result);
    assert_eq!(capture.calls[1], ["workspace/source"]);
    assert!(root.join("tmp/retained/empty").is_dir());
    assert!(!root.join("workspace/source").exists());

    let result = execute(
        root,
        &assets,
        "move_directory",
        r#"{"sourcePath":"tmp/retained","targetPath":"workspace/restored"}"#,
        Some(&mut capture),
    );
    assert!(result.ok, "{}", result.result);
    assert_eq!(capture.calls[2], ["workspace/restored"]);
    assert!(root.join("workspace/restored/empty").is_dir());
}

struct Action<F>(F);

impl<F: FnMut()> PreMutationHook for Action<F> {
    fn before_mutate(&mut self, _: &[String]) -> Result<(), String> {
        (self.0)();
        Ok(())
    }
}

#[test]
fn all_mutations_protect_fixed_roots_even_when_a_root_is_a_file() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let bundle = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let selection = load_selection(root, root, &bundle).unwrap();
    let assets = AssetStack::new(&selection, root, root, &bundle);
    for name in vesicle_tools::roots::MODEL_WRITABLE_ROOTS {
        fs::write(root.join(name), "fixed root").unwrap();
        let path = format!("{name}/.");
        let calls = [
            (
                "create_file",
                serde_json::json!({"path": path, "content": "new"}),
            ),
            (
                "write_file",
                serde_json::json!({"path": path, "content": "new"}),
            ),
            (
                "replace_in_file",
                serde_json::json!({"path": path, "oldText": "fixed", "newText": "new"}),
            ),
            (
                "append_file",
                serde_json::json!({"path": path, "content": "new"}),
            ),
            ("delete_file", serde_json::json!({"path": path})),
            (
                "copy_file",
                serde_json::json!({"sourcePath":"assets/engines/etl.profile.yaml", "targetPath":path, "overwrite":true}),
            ),
            (
                "move_file",
                serde_json::json!({"sourcePath":path, "targetPath":"workspace/new"}),
            ),
            (
                "move_file",
                serde_json::json!({"sourcePath":"workspace/new", "targetPath":path, "overwrite":true}),
            ),
            ("create_directory", serde_json::json!({"path": path})),
            (
                "move_directory",
                serde_json::json!({"sourcePath":path, "targetPath":"workspace/new"}),
            ),
            (
                "move_directory",
                serde_json::json!({"sourcePath":"workspace/new", "targetPath":path}),
            ),
            ("delete_directory", serde_json::json!({"path": path})),
        ];
        for (tool, args) in calls {
            let result = execute(root, &assets, tool, &args.to_string(), None);
            assert!(!result.ok, "{tool} {name}");
            assert!(
                result.result.starts_with("Fixed writable roots"),
                "{tool} {name}: {}",
                result.result
            );
            assert_eq!(fs::read_to_string(root.join(name)).unwrap(), "fixed root");
        }
        fs::remove_file(root.join(name)).unwrap();
        let args = serde_json::json!({"path":format!("{name}/nested/draft"), "content":"new"});
        let result = execute(root, &assets, "create_file", &args.to_string(), None);
        assert!(result.ok, "{}", result.result);
        assert_eq!(
            fs::read_to_string(root.join(name).join("nested/draft")).unwrap(),
            "new"
        );
    }
}

#[test]
fn no_replace_move_preserves_a_destination_created_after_preflight() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let bundle = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let selection = load_selection(root, root, &bundle).unwrap();
    let assets = AssetStack::new(&selection, root, root, &bundle);
    fs::create_dir(root.join("workspace")).unwrap();
    let source = root.join("workspace/source.txt");
    let target = root.join("workspace/target.txt");
    fs::write(&source, "source bytes").unwrap();
    let mut hook = Action(|| fs::write(&target, "concurrent destination").unwrap());
    let result = execute(
        root,
        &assets,
        "move_file",
        r#"{"sourcePath":"workspace/source.txt","targetPath":"workspace/target.txt","overwrite":false}"#,
        Some(&mut hook),
    );
    assert!(!result.ok);
    assert!(result.result.starts_with("Target file already exists"));
    assert_eq!(fs::read_to_string(&source).unwrap(), "source bytes");
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "concurrent destination"
    );
}

#[test]
fn append_keeps_an_existing_writer_on_the_same_file() {
    use std::io::Write;

    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let bundle = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let selection = load_selection(root, root, &bundle).unwrap();
    let assets = AssetStack::new(&selection, root, root, &bundle);
    fs::create_dir(root.join("workspace")).unwrap();
    let path = root.join("workspace/append.txt");
    fs::write(&path, "before\n").unwrap();
    let mut writer = fs::OpenOptions::new().append(true).open(&path).unwrap();
    let result = execute(
        root,
        &assets,
        "append_file",
        r#"{"path":"workspace/append.txt","content":"tool\n"}"#,
        None,
    );
    assert!(result.ok, "{}", result.result);
    writer.write_all(b"other writer\n").unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "before\ntool\nother writer\n"
    );
}

#[test]
fn ancestor_changes_cannot_redirect_a_mutation_after_capture() {
    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = project.path();
    let bundle = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let selection = load_selection(root, root, &bundle).unwrap();
    let assets = AssetStack::new(&selection, root, root, &bundle);
    let parent = root.join("workspace/parent");
    let moved = root.join("workspace/moved");
    fs::create_dir_all(&parent).unwrap();
    fs::write(outside.path().join("sentinel"), "outside").unwrap();
    let mut hook = Action(|| {
        #[cfg(unix)]
        {
            fs::rename(&parent, &moved).unwrap();
            std::os::unix::fs::symlink(outside.path(), &parent).unwrap();
        }
        #[cfg(windows)]
        assert!(
            fs::rename(&parent, &moved).is_err(),
            "checked parent must stay pinned"
        );
    });
    let result = execute(
        root,
        &assets,
        "write_file",
        r#"{"path":"workspace/parent/sentinel","content":"inside"}"#,
        Some(&mut hook),
    );
    assert!(result.ok, "{}", result.result);
    #[cfg(unix)]
    let parent = moved;
    assert_eq!(
        fs::read_to_string(parent.join("sentinel")).unwrap(),
        "inside"
    );
    assert_eq!(
        fs::read_to_string(outside.path().join("sentinel")).unwrap(),
        "outside"
    );
}

#[cfg(unix)]
#[test]
fn backup_publication_stays_in_the_verified_directory_after_rename() {
    use std::os::unix::fs::symlink;
    use vesicle_tools::guarded_fs::Directory;

    let project = tempfile::tempdir().unwrap();
    let original = project.path().join("backups");
    let moved = project.path().join("moved");
    let redirected = project.path().join("redirected");
    fs::create_dir(&original).unwrap();
    fs::create_dir(&redirected).unwrap();
    let directory = Directory::open(&original).unwrap();
    fs::rename(&original, &moved).unwrap();
    symlink(&redirected, &original).unwrap();

    directory.publish_backup("digest", b"captured").unwrap();
    directory.publish_backup("digest", b"collision").unwrap();
    assert_eq!(fs::read(moved.join("digest")).unwrap(), b"captured");
    assert_eq!(fs::read_dir(moved).unwrap().count(), 1);
    assert!(fs::read_dir(redirected).unwrap().next().is_none());
}
