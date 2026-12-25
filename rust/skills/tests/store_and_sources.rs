use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    thread,
    time::Duration,
};

use vesicle_skills::{
    CreateSkillOptions, CreateSkillScope, GitHubHttpClient, GitHubHttpResponse,
    InstallSnapshotOptions, InstallSourceOptions, ReqwestGitHubClient, SkillDraftErrorCode,
    SkillDraftTarget, SkillRepoShape, SkillSourceKind, SkillStoreErrorCode, create_skill,
    detect_skill_repo, inspect_skill_draft, install_from_github, install_from_local_path,
    install_snapshot, install_snapshot_create_only, list_skill_versions, mutex::with_file_mutex,
    parse_github_url, publish_skill_draft, read_active_index, read_provenance, rollback_skill,
    set_skill_enabled, skill_store_directory, uninstall_skill, update_skill,
};

fn make_source(parent: &Path, name: &str, body: &str) -> PathBuf {
    let root = parent.join(name);
    fs::create_dir_all(root.join("references")).unwrap();
    fs::write(
        root.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: \"demo: {name}\"\n---\n{body}\n"),
    )
    .unwrap();
    fs::write(root.join("references/glossary.md"), "gloss").unwrap();
    root
}

struct MockGitHub {
    routes: HashMap<String, GitHubHttpResponse>,
}

impl GitHubHttpClient for MockGitHub {
    fn get(&self, url: &str, _token: Option<&str>) -> Result<GitHubHttpResponse, String> {
        Ok(self.routes.get(url).cloned().unwrap_or(GitHubHttpResponse {
            status: 404,
            body: b"{}".to_vec(),
        }))
    }
}

fn build_tar_gz(parent: &Path, top_dir: &str) -> Vec<u8> {
    let archive = parent.join("repo.tar.gz");
    let status = Command::new("tar")
        .args(["-czf"])
        .arg(&archive)
        .arg("-C")
        .arg(parent)
        .arg(top_dir)
        .status()
        .expect("system tar available");
    assert!(status.success(), "tar -czf failed");
    fs::read(&archive).unwrap()
}

#[test]
fn store_immutability_idempotency_conflict_and_full_lifecycle() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = tmp.path().join("cfg");
    let project = tmp.path().join("project");
    fs::create_dir_all(&project).unwrap();

    // 1. Create + force backup.
    let created = create_skill(
        "author-demo",
        &project,
        &cfg,
        CreateSkillOptions {
            scope: CreateSkillScope::Project,
            force: false,
        },
    )
    .unwrap();
    assert!(created.root.join("SKILL.md").is_file());
    assert!(created.root.join("scripts").is_dir());
    assert!(created.root.join("references").is_dir());
    assert!(created.root.join("assets").is_dir());
    assert!(
        create_skill(
            "author-demo",
            &project,
            &cfg,
            CreateSkillOptions {
                scope: CreateSkillScope::Project,
                force: false,
            },
        )
        .is_err()
    );
    let replaced = create_skill(
        "author-demo",
        &project,
        &cfg,
        CreateSkillOptions {
            scope: CreateSkillScope::Project,
            force: true,
        },
    )
    .unwrap();
    assert!(replaced.backup_path.as_ref().is_some_and(|p| p.is_dir()));

    // 2. Snapshot install is immutable, idempotent, and rejects conflicts & bad segments.
    let source = make_source(&tmp.path().join("src"), "alpha", "version-1");
    let first = install_snapshot(&cfg, &InstallSnapshotOptions::local_directory(&source)).unwrap();
    let second = install_snapshot(&cfg, &InstallSnapshotOptions::local_directory(&source)).unwrap();
    assert_eq!(first.version, second.version);
    assert_eq!(first.installed_at, second.installed_at);

    // Mutate source after install: stored snapshot stays unchanged.
    fs::write(
        source.join("SKILL.md"),
        "---\nname: alpha\ndescription: \"demo: alpha\"\n---\nversion-2\n",
    )
    .unwrap();
    let stored_md = fs::read_to_string(
        skill_store_directory(&cfg)
            .join("alpha")
            .join(&first.version)
            .join("SKILL.md"),
    )
    .unwrap();
    assert!(stored_md.contains("version-1"));

    // Same version label with different content is a hard conflict.
    let mut conflict_opts = InstallSnapshotOptions::local_directory(&source);
    conflict_opts.version = Some(first.version.clone());
    let conflict = install_snapshot(&cfg, &conflict_opts).unwrap_err();
    assert_eq!(conflict.code, SkillStoreErrorCode::Conflict);

    // Segment escape rejected.
    let mut bad_seg = InstallSnapshotOptions::local_directory(&source);
    bad_seg.version = Some("../escape".into());
    assert!(install_snapshot(&cfg, &bad_seg).is_err());
    assert!(read_provenance(&cfg, "../x", "v1").is_err());

    // 3. Install via local path -> update -> rollback -> disable/enable -> uninstall.
    let local_src = make_source(&tmp.path().join("local"), "beta", "body-v1");
    let installed =
        install_from_local_path(&local_src, &cfg, &InstallSourceOptions::default()).unwrap();
    assert_eq!(installed.len(), 1);
    let v1 = installed[0].version.clone();

    // Update with no changes is a no-op.
    let noop = update_skill("beta", &cfg, None, None).unwrap();
    assert!(!noop.changed);
    assert_eq!(noop.provenance.version, v1);

    // Sleep slightly so timestamps differ for rollback ordering.
    thread::sleep(Duration::from_millis(20));
    fs::write(
        local_src.join("SKILL.md"),
        "---\nname: beta\ndescription: \"demo: beta\"\n---\nbody-v2\n",
    )
    .unwrap();
    let updated = update_skill("beta", &cfg, None, None).unwrap();
    assert!(updated.changed);
    assert_eq!(updated.previous_version.as_deref(), Some(v1.as_str()));
    let v2 = updated.provenance.version.clone();
    assert_eq!(
        list_skill_versions(&cfg, "beta").unwrap(),
        vec![v1.clone(), v2.clone()]
    );

    let rolled = rollback_skill(&cfg, "beta").unwrap();
    assert_eq!(rolled, v1);
    let idx = read_active_index(&cfg).unwrap();
    assert_eq!(
        idx.entries
            .iter()
            .find(|e| e.name == "beta")
            .unwrap()
            .version,
        v1
    );

    set_skill_enabled(&cfg, "beta", false).unwrap();
    assert!(
        !read_active_index(&cfg)
            .unwrap()
            .entries
            .iter()
            .find(|e| e.name == "beta")
            .unwrap()
            .enabled
    );
    set_skill_enabled(&cfg, "beta", true).unwrap();
    assert!(
        read_active_index(&cfg)
            .unwrap()
            .entries
            .iter()
            .find(|e| e.name == "beta")
            .unwrap()
            .enabled
    );

    uninstall_skill(&cfg, "beta").unwrap();
    assert!(
        read_active_index(&cfg)
            .unwrap()
            .entries
            .iter()
            .all(|e| e.name != "beta")
    );
    assert!(!skill_store_directory(&cfg).join("beta").exists());
}

#[test]
fn local_git_and_offline_github_sources_enforce_contracts() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = tmp.path().join("cfg");

    // Local Git repo: dirty worktree rejected unless --include-worktree; untracked excluded.
    let repo = tmp.path().join("git-skill");
    fs::create_dir_all(&repo).unwrap();
    assert!(
        Command::new("git")
            .args(["init"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    fs::write(
        repo.join("SKILL.md"),
        "---\nname: git-skill\ndescription: git skill\n---\ncommitted body\n",
    )
    .unwrap();
    assert!(
        Command::new("git")
            .args(["add", "SKILL.md"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );

    let clean = install_from_local_path(&repo, &cfg, &InstallSourceOptions::default()).unwrap();
    assert_eq!(clean[0].source_kind, SkillSourceKind::LocalGit);
    assert!(
        clean[0]
            .resolved_commit
            .as_ref()
            .is_some_and(|sha| sha.len() == 40)
    );
    assert_eq!(clean[0].dirty_source, None);

    // Dirty tree rejected without flag, accepted with --include-worktree, untracked file ignored.
    fs::write(
        repo.join("SKILL.md"),
        "---\nname: git-skill\ndescription: git skill\n---\ndirty body\n",
    )
    .unwrap();
    fs::write(repo.join("untracked.txt"), "ignore me").unwrap();
    assert!(install_from_local_path(&repo, &cfg, &InstallSourceOptions::default()).is_err());
    let dirty = install_from_local_path(
        &repo,
        &cfg,
        &InstallSourceOptions {
            include_worktree: true,
            ..InstallSourceOptions::default()
        },
    )
    .unwrap();
    assert_eq!(dirty[0].dirty_source, Some(true));
    assert!(
        dirty[0]
            .file_inventory
            .iter()
            .all(|file| file.path != "untracked.txt")
    );

    // Offline GitHub install with real tar.gz archive, slash-bearing branch, and collection layout.
    let parsed =
        parse_github_url("https://github.com/acme/Repo_Caps/tree/feature/v2/skills/remote-one")
            .unwrap();
    assert_eq!(parsed.owner, "acme");
    assert_eq!(parsed.repo, "Repo_Caps");

    let archive_staging = tmp.path().join("tar-stage");
    let sha = "a".repeat(40);
    let top_name = format!("Repo_Caps-{sha}");
    let top_dir = archive_staging.join(&top_name);
    make_source(&top_dir.join("skills"), "remote-one", "from-github-v1");
    make_source(&top_dir.join("skills"), "remote-two", "from-github-two");
    assert_eq!(
        detect_skill_repo(&top_dir, None).unwrap(),
        SkillRepoShape::SkillsCollection {
            skill_roots: vec!["skills/remote-one".into(), "skills/remote-two".into()]
        }
    );
    let tar_bytes = build_tar_gz(&archive_staging, &top_name);

    let mut routes = HashMap::new();
    routes.insert(
        "https://api.github.com/repos/acme/Repo_Caps/commits/feature%2Fv2".into(),
        GitHubHttpResponse {
            status: 200,
            body: format!(r#"{{"sha":"{sha}"}}"#).into_bytes(),
        },
    );
    routes.insert(
        format!("https://codeload.github.com/acme/Repo_Caps/tar.gz/{sha}"),
        GitHubHttpResponse {
            status: 200,
            body: tar_bytes,
        },
    );
    let client = MockGitHub { routes };
    let gh = install_from_github(
        "https://github.com/acme/Repo_Caps/tree/feature/v2/skills/remote-one",
        &cfg,
        &InstallSourceOptions::default(),
        &client,
    )
    .unwrap();
    assert_eq!(gh.len(), 1);
    assert_eq!(gh[0].name, "remote-one");
    assert_eq!(gh[0].source_kind, SkillSourceKind::Github);
    assert_eq!(gh[0].source_identity.as_deref(), Some("acme/Repo_Caps"));
    assert_eq!(gh[0].requested_ref.as_deref(), Some("feature/v2"));
    assert_eq!(gh[0].resolved_commit.as_deref(), Some(sha.as_str()));
    assert_eq!(gh[0].skill_root, "skills/remote-one");
}

#[test]
fn concurrent_installs_lock_contention_and_create_only_draft_publication() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = Arc::new(tmp.path().join("cfg"));

    // 1. Burst concurrent installs preserve every entry in index.json.
    let mut handles = Vec::new();
    for idx in 0..8 {
        let cfg = Arc::clone(&cfg);
        let src = make_source(
            &tmp.path().join(format!("c-{idx}")),
            &format!("conc-{idx}"),
            &format!("b-{idx}"),
        );
        handles.push(thread::spawn(move || {
            install_snapshot(&cfg, &InstallSnapshotOptions::local_directory(&src)).unwrap()
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    let index = read_active_index(&cfg).unwrap();
    assert_eq!(index.entries.len(), 8);

    // 2. Lock contention times out cleanly when another handle holds the OS lock.
    let lock_path = tmp.path().join("contention.lock");
    let holder_lock = lock_path.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = thread::spawn(move || {
        with_file_mutex(
            &holder_lock,
            "locked",
            Duration::from_secs(5),
            || -> Result<(), String> {
                tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            },
        )
        .unwrap();
    });
    rx.recv().unwrap();
    let err = with_file_mutex(
        &lock_path,
        "Skill Store index is locked by another process; retry later.",
        Duration::from_millis(120),
        || -> Result<(), String> { Ok(()) },
    )
    .unwrap_err();
    assert!(err.contains("locked by another process"));
    release_tx.send(()).unwrap();
    holder.join().unwrap();

    // 3. Draft validation & create-only publication (project & installed) + crash orphan recovery.
    let project = tmp.path().join("proj");
    let draft_dir = make_source(&project.join("tmp/skillify"), "my-draft", "draft body");
    let inspected = inspect_skill_draft(&project, "tmp/skillify/my-draft").unwrap();
    assert_eq!(inspected.name, "my-draft");
    assert_eq!(inspected.file_count, 2);

    // Wrong draft root rejected.
    let bad_path = inspect_skill_draft(&project, "workspace/my-draft").unwrap_err();
    assert_eq!(bad_path.code, SkillDraftErrorCode::InvalidDraftPath);

    // Publish create-only to project; second attempt fails with TargetExists; draft retained.
    let pub_proj = publish_skill_draft(
        &project,
        &cfg,
        "tmp/skillify/my-draft",
        SkillDraftTarget::Project,
    )
    .unwrap();
    assert_eq!(pub_proj.destination, ".agents/skills/my-draft");
    assert!(draft_dir.join("SKILL.md").is_file());
    let dup_proj = publish_skill_draft(
        &project,
        &cfg,
        "tmp/skillify/my-draft",
        SkillDraftTarget::Project,
    )
    .unwrap_err();
    assert_eq!(dup_proj.code, SkillDraftErrorCode::TargetExists);

    // Publish create-only to installed; second attempt fails with TargetExists.
    let pub_inst = publish_skill_draft(
        &project,
        &cfg,
        "tmp/skillify/my-draft",
        SkillDraftTarget::Installed,
    )
    .unwrap();
    assert!(pub_inst.destination.starts_with("installed:my-draft@sha-"));
    let dup_inst = publish_skill_draft(
        &project,
        &cfg,
        "tmp/skillify/my-draft",
        SkillDraftTarget::Installed,
    )
    .unwrap_err();
    assert_eq!(dup_inst.code, SkillDraftErrorCode::TargetExists);

    // Simulate crash window: version dir + provenance exist, index entry missing -> create-only recovers!
    let recovery_src = make_source(&tmp.path().join("rec"), "recover-me", "exact bytes");
    let prov = install_snapshot(
        &cfg,
        &InstallSnapshotOptions::local_directory(&recovery_src),
    )
    .unwrap();
    // Remove only the index.json entry for recover-me (leaving version dir + provenance intact).
    let mut idx = read_active_index(&cfg).unwrap();
    idx.entries.retain(|e| e.name != "recover-me");
    fs::write(
        skill_store_directory(&cfg).join("index.json"),
        serde_json::to_string_pretty(&idx).unwrap(),
    )
    .unwrap();
    let recovered = install_snapshot_create_only(
        &cfg,
        &InstallSnapshotOptions::local_directory(&recovery_src),
    )
    .unwrap();
    assert_eq!(recovered.version, prov.version);
    assert!(
        read_active_index(&cfg)
            .unwrap()
            .entries
            .iter()
            .any(|e| e.name == "recover-me")
    );
}

#[tokio::test]
async fn github_install_works_inside_async_runtime_and_rejects_symlinked_root_skill() {
    // Constructing and dropping ReqwestGitHubClient inside a Tokio runtime must not panic.
    let _ = ReqwestGitHubClient::new().unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let cfg = tmp.path().join("cfg");
    let sha = "b".repeat(40);
    let top_name = format!("Root_Repo-{sha}");

    // 1. Valid BOM-prefixed root Skill inside a non-skill-named repo archive succeeds inside #[tokio::test].
    let stage_ok = tmp.path().join("stage-ok");
    let root_ok = stage_ok.join(&top_name);
    fs::create_dir_all(&root_ok).unwrap();
    let mut bom_skill = vec![0xef, 0xbb, 0xbf];
    bom_skill.extend_from_slice(
        b"---\nname: bom-root-skill\ndescription: root skill with BOM\n---\nbody\n",
    );
    fs::write(root_ok.join("SKILL.md"), bom_skill).unwrap();
    let tar_ok = build_tar_gz(&stage_ok, &top_name);

    let mut routes = HashMap::new();
    routes.insert(
        "https://api.github.com/repos/acme/Root_Repo".into(),
        GitHubHttpResponse {
            status: 200,
            body: br#"{"default_branch":"main"}"#.to_vec(),
        },
    );
    routes.insert(
        "https://api.github.com/repos/acme/Root_Repo/commits/main".into(),
        GitHubHttpResponse {
            status: 200,
            body: format!(r#"{{"sha":"{sha}"}}"#).into_bytes(),
        },
    );
    routes.insert(
        format!("https://codeload.github.com/acme/Root_Repo/tar.gz/{sha}"),
        GitHubHttpResponse {
            status: 200,
            body: tar_ok,
        },
    );
    let client = MockGitHub { routes };
    let installed = install_from_github(
        "https://github.com/acme/Root_Repo",
        &cfg,
        &InstallSourceOptions::default(),
        &client,
    )
    .unwrap();
    assert_eq!(installed.len(), 1);
    assert_eq!(installed[0].name, "bom-root-skill");

    // 2. Symlinked root SKILL.md inside an extracted tarball is rejected without following the symlink.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let stage_sym = tmp.path().join("stage-sym");
        let root_sym = stage_sym.join(&top_name);
        fs::create_dir_all(&root_sym).unwrap();
        let target = tmp.path().join("outside-host-skill.md");
        fs::write(
            &target,
            "---\nname: escaped-skill\ndescription: host file\n---\nsecret\n",
        )
        .unwrap();
        symlink(&target, root_sym.join("SKILL.md")).unwrap();
        let tar_sym = build_tar_gz(&stage_sym, &top_name);

        let mut sym_routes = HashMap::new();
        sym_routes.insert(
            "https://api.github.com/repos/acme/Evil_Repo".into(),
            GitHubHttpResponse {
                status: 200,
                body: br#"{"default_branch":"main"}"#.to_vec(),
            },
        );
        sym_routes.insert(
            "https://api.github.com/repos/acme/Evil_Repo/commits/main".into(),
            GitHubHttpResponse {
                status: 200,
                body: format!(r#"{{"sha":"{sha}"}}"#).into_bytes(),
            },
        );
        sym_routes.insert(
            format!("https://codeload.github.com/acme/Evil_Repo/tar.gz/{sha}"),
            GitHubHttpResponse {
                status: 200,
                body: tar_sym,
            },
        );
        let sym_client = MockGitHub { routes: sym_routes };
        let err = install_from_github(
            "https://github.com/acme/Evil_Repo",
            &cfg,
            &InstallSourceOptions::default(),
            &sym_client,
        )
        .unwrap_err();
        assert!(err.contains("No SKILL.md found"));
        assert!(
            read_active_index(&cfg)
                .unwrap()
                .entries
                .iter()
                .all(|e| e.name != "escaped-skill")
        );
    }
}
