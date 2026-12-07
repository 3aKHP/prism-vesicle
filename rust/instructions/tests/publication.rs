use std::{fs, path::Path};

use vesicle_instructions::{
    InstructionEngine, InstructionOperation, InstructionRoots, InstructionScope, InstructionTarget,
    generate_project_instructions, update_instruction_target,
};

const PROJECT: InstructionTarget = InstructionTarget {
    scope: InstructionScope::Project,
    engine: InstructionEngine::All,
};

fn update(
    roots: InstructionRoots<'_>,
    target: InstructionTarget,
    text: &str,
) -> Result<(), String> {
    update_instruction_target(roots, target, InstructionOperation::Write, Some(text), None)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn init(project: &Path, text: &str) -> Result<(), String> {
    generate_project_instructions(project, true, None, |_| Ok(text.into())).map(|_| ())
}

#[cfg(unix)]
#[test]
fn root_links_are_rejected_but_host_ancestor_links_are_allowed() {
    use std::os::unix::fs::symlink;
    use vesicle_instructions::{TargetLoadResult, load_instruction_target};

    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real");
    fs::create_dir_all(real.join("project")).unwrap();
    fs::create_dir_all(real.join("user")).unwrap();
    let ancestor = temp.path().join("ancestor");
    symlink(&real, &ancestor).unwrap();
    let project = ancestor.join("project");
    let user = ancestor.join("user");
    let roots = InstructionRoots {
        project: &project,
        user: &user,
    };
    update(roots, PROJECT, "project rules").unwrap();
    let user_target = InstructionTarget {
        scope: InstructionScope::User,
        ..PROJECT
    };
    update(roots, user_target, "user rules").unwrap();

    let project_leaf = temp.path().join("project-link");
    let user_leaf = temp.path().join("user-link");
    symlink(real.join("project"), &project_leaf).unwrap();
    symlink(real.join("user"), &user_leaf).unwrap();
    let dangling = temp.path().join("dangling-user-link");
    let missing_target = temp.path().join("must-not-create");
    symlink(&missing_target, &dangling).unwrap();
    for (linked, target) in [
        (
            InstructionRoots {
                project: &project_leaf,
                ..roots
            },
            PROJECT,
        ),
        (
            InstructionRoots {
                user: &user_leaf,
                ..roots
            },
            user_target,
        ),
        (
            InstructionRoots {
                user: &dangling,
                ..roots
            },
            user_target,
        ),
    ] {
        assert!(matches!(
            load_instruction_target(linked, target),
            TargetLoadResult::Invalid { .. }
        ));
        assert!(update(linked, target, "must not write").is_err());
    }
    assert!(init(&project_leaf, "must not write").is_err());
    assert!(!missing_target.exists());
    assert_eq!(
        fs::read_to_string(project.join("VESICLE.md")).unwrap(),
        "project rules\n"
    );
    assert_eq!(
        fs::read_to_string(user.join("VESICLE.md")).unwrap(),
        "user rules\n"
    );
}

#[cfg(unix)]
#[test]
fn backup_parent_links_do_not_redirect_publication() {
    use std::os::unix::fs::symlink;

    for (parent, run_init) in [
        (".vesicle", false),
        (".vesicle/instruction-backups", false),
        (".vesicle/init-backups", true),
        ("user/instruction-backups", false),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let user = project.join("user");
        let outside = temp.path().join("outside");
        let link = project.join(parent);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        fs::create_dir(&outside).unwrap();
        symlink(&outside, link).unwrap();
        fs::write(project.join("VESICLE.md"), "existing").unwrap();
        let roots = InstructionRoots {
            project: &project,
            user: &user,
        };
        let result = if run_init {
            init(&project, "replacement")
        } else {
            update(roots, PROJECT, "replacement")
        };
        assert!(result.is_err(), "accepted linked {parent}");
        assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
        assert_eq!(
            fs::read_to_string(project.join("VESICLE.md")).unwrap(),
            "existing"
        );
    }
}

#[test]
fn failed_publication_preserves_both_recovery_points() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let user = temp.path().join("user");
    fs::create_dir(&project).unwrap();
    let roots = InstructionRoots {
        project: &project,
        user: &user,
    };
    init(&project, "previous init").unwrap();
    init(&project, "latest init").unwrap();
    update(roots, PROJECT, "latest update").unwrap();

    let files = [
        ".vesicle/instruction-backups/project-VESICLE.md.previous",
        ".vesicle/instruction-backups/project-VESICLE.md.previous.json",
        ".vesicle/init-backups/VESICLE.md.previous",
    ];
    let previous = files.map(|path| fs::read(project.join(path)).unwrap());
    let target = project.join("VESICLE.md");
    let (failed_update, failed_init) = {
        // Deny the target rename while allowing the staged recovery files to
        // be written in their existing directories.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&project, fs::Permissions::from_mode(0o555)).unwrap();
            let results = (
                update(roots, PROJECT, "failed update"),
                init(&project, "failed init"),
            );
            fs::set_permissions(&project, fs::Permissions::from_mode(0o755)).unwrap();
            results
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _held = fs::File::options()
                .read(true)
                .share_mode(0x0001 | 0x0002)
                .open(&target)
                .unwrap();
            (
                update(roots, PROJECT, "failed update"),
                init(&project, "failed init"),
            )
        }
    };
    assert!(failed_update.is_err());
    assert!(failed_init.is_err());
    assert_eq!(fs::read_to_string(target).unwrap(), "latest update\n");
    assert_eq!(
        files.map(|path| fs::read(project.join(path)).unwrap()),
        previous
    );
    for directory in [".vesicle/instruction-backups", ".vesicle/init-backups"] {
        assert!(fs::read_dir(project.join(directory)).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".vesicle-stage-")
        }));
    }
}
