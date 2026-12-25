use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::Duration,
};

use serde_json::{Value, json};
use vesicle_compact::{
    AutoCompactLimits, AutomaticCompactionOptions, AutomaticCompactionOutcome, BudgetInputs,
    Cancellation, CompactPhase, CompactSession, CompactionBackend, CompactionObservation,
    CompactionSummarizer, ModelLimits, ModelRef, SummaryError, VesicleRequest,
    compact_conversation, compact_conversation_with_skills, run_automatic_compaction,
};
use vesicle_harness::{AssetStack, load_selection};
use vesicle_process::runtime::ProcessCancellation;
use vesicle_session::{SessionStore, SnapshotHead, SnapshotOptions, load_session_snapshot};
use vesicle_skills::{
    ActivateSkillForSessionOptions, ActivationRegistry, MAX_TEXT_REFERENCE_BYTES,
    ResolveFilesystemSkillsOptions, SKILL_CATALOG_RECORD_KIND, SKILL_CONTEXT_LOST_KIND,
    SKILL_REATTACH_KIND, SessionCatalogRegistry, SessionSkillMount, SkillActivationMode,
    SkillCatalogDriftEvent, SkillToolEvent, SkillToolRuntimeOptions, activate_skill_for_session,
    compose_skill_catalog_block, derive_session_activations, eligible_catalog_hashes,
    execute_activate_skill, execute_read_skill_resource, execute_run_skill_script,
    parse_skill_catalog_snapshot, prepare_skill_compaction_reattach, refresh_session_skill_catalog,
    resolve_engine_eligible_catalog, snapshot_skill_catalog,
};
use vesicle_tools::execute_with_skills;

struct StubSummary;

impl CompactionSummarizer for StubSummary {
    fn summarize(
        &mut self,
        _: &VesicleRequest<'_>,
        _: Cancellation<'_>,
    ) -> Result<String, SummaryError> {
        Ok("<summary>Compacted conversation.</summary>".into())
    }
}

fn write_skill_with_files(
    parent: &Path,
    name: &str,
    description: &str,
    body: &str,
    extra_files: &[(&str, &[u8])],
) -> PathBuf {
    let root = parent.join(name);
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: \"{description}\"\n---\n{body}\n"),
    )
    .unwrap();
    for (rel, bytes) in extra_files {
        let path = root.join(rel);
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(&path, bytes).unwrap();
    }
    root
}

fn minimal_png() -> Vec<u8> {
    // 1x1 transparent PNG
    vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ]
}

#[test]
fn catalog_freeze_drift_refresh_and_engine_switch_pruning() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let cfg = tmp.path().join("cfg");
    fs::create_dir_all(&project).unwrap();

    let skill_dir = write_skill_with_files(
        &cfg.join("skills"),
        "outline",
        "Outline rubric",
        "Version 1 procedure",
        &[],
    );
    let fs_opts = ResolveFilesystemSkillsOptions {
        host_assets_directory: Some(&tmp.path().join("no-host")),
        asset_stack: None,
        harness_roots_override: Some(Vec::new()),
    };

    let catalog_reg = SessionCatalogRegistry::new();
    let activation_reg = ActivationRegistry::new();

    // Freeze at session start and persist snapshot in initial system record.
    let frozen =
        catalog_reg.resolve_session_catalog(&project, &cfg, "etl", "s1", None, None, &fs_opts);
    let snap_v1 = snapshot_skill_catalog(&frozen);
    assert!(compose_skill_catalog_block(&frozen.catalog).contains("<skill_catalog hash="));

    let store = SessionStore::create(&project, "s1").unwrap();
    store
        .append(json!({
            "role": "system",
            "content": "bootstrap",
            "metadata": { "engine": "etl", "skills": snap_v1 }
        }))
        .unwrap();

    // Activate via host path; second activation deduplicates.
    let act1 = activate_skill_for_session(
        &project,
        &cfg,
        "s1",
        "outline",
        &catalog_reg,
        &activation_reg,
        &ActivateSkillForSessionOptions {
            engine_id: "etl",
            mode: SkillActivationMode::Invoke,
            parent_uuid: None,
            context_window: None,
            filesystem_options: fs_opts.clone(),
        },
    )
    .unwrap();
    assert!(!act1.already_active);
    let act2 = activate_skill_for_session(
        &project,
        &cfg,
        "s1",
        "outline",
        &catalog_reg,
        &activation_reg,
        &ActivateSkillForSessionOptions {
            engine_id: "etl",
            mode: SkillActivationMode::Invoke,
            parent_uuid: None,
            context_window: None,
            filesystem_options: fs_opts.clone(),
        },
    )
    .unwrap();
    assert!(act2.already_active);

    // Mutate skill on disk -> new process resume drops drifted skill rather than substituting!
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: outline\ndescription: \"Outline rubric\"\n---\nVersion 2 procedure\n",
    )
    .unwrap();
    let fresh_reg = SessionCatalogRegistry::new();
    let peeked = fresh_reg
        .peek_session_catalog(&project, &cfg, "etl", Some("s1"), None, &fs_opts)
        .unwrap();
    assert!(peeked.catalog.entries.is_empty());
    assert!(!peeked.catalog.diagnostics.is_empty());

    // Explicit refresh appends `skill-catalog` record and reports drift + mustReactivate.
    let refresh =
        refresh_session_skill_catalog(&project, &cfg, "s1", None, &catalog_reg, &fs_opts).unwrap();
    assert!(refresh.appended);
    assert_eq!(
        refresh.drift.events,
        vec![SkillCatalogDriftEvent::Changed {
            name: "outline".into(),
            must_reactivate: true,
        }]
    );
    assert_eq!(refresh.drift.reactivate, vec!["outline"]);

    // Second refresh with no further drift is an idempotent no-op.
    let noop =
        refresh_session_skill_catalog(&project, &cfg, "s1", None, &catalog_reg, &fs_opts).unwrap();
    assert!(!noop.appended);

    // After refresh, session snapshot projects the new catalog hash; pruning retires stale v1 activation.
    let loaded = load_session_snapshot(&project, "s1", SnapshotOptions::default()).unwrap();
    let new_persisted = parse_skill_catalog_snapshot(&loaded["skillCatalogSnapshot"]).unwrap();
    assert_ne!(new_persisted.catalog_hash, snap_v1.catalog_hash);
    assert!(
        loaded["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["metadata"]["kind"] == SKILL_CATALOG_RECORD_KIND)
    );

    let refrozen = catalog_reg.resolve_session_catalog(
        &project,
        &cfg,
        "etl",
        "s1",
        Some(&new_persisted),
        None,
        &fs_opts,
    );
    activation_reg.prune("s1", &eligible_catalog_hashes(&refrozen));
    assert!(activation_reg.get("s1", "outline").is_none());

    // Engine switch to Stage empties eligible catalog and prunes activations.
    let v2_hash = refrozen.by_name["outline"]
        .parsed
        .ok()
        .unwrap()
        .body_sha256
        .clone();
    activation_reg.record("s1", "outline", &v2_hash);
    let stage_eligible = resolve_engine_eligible_catalog(&refrozen, "stage");
    assert!(stage_eligible.catalog.entries.is_empty());
    activation_reg.prune("s1", &eligible_catalog_hashes(&stage_eligible));
    assert!(activation_reg.get("s1", "outline").is_none());
}

#[tokio::test]
async fn model_tools_and_script_execution_via_argv_with_drift_timeout_cancel() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let cfg = tmp.path().join("cfg");
    fs::create_dir_all(&project).unwrap();

    let script_body = b"#!/bin/sh\nprintf 'ARG1=%s|SELF=%s|CFG=%s|SECRET=%s' \"$1\" \"$VESICLE_SELF_EXECUTABLE\" \"$VESICLE_HOST_CONFIG_DIR\" \"$OPENAI_API_KEY\"\n";
    let slow_script = b"#!/bin/sh\nsleep 5\necho done\n";
    let ps_echo = b"param([string]$Arg1)\nWrite-Output \"ARG1=$Arg1|SELF=$env:VESICLE_SELF_EXECUTABLE|SECRET=$env:OPENAI_API_KEY\"\n";
    let ps_slow = b"Start-Sleep -Seconds 5\nWrite-Output 'done'\n";
    let skill_dir = write_skill_with_files(
        &cfg.join("skills"),
        "runner",
        "Script runner skill",
        "Follow these steps.",
        &[
            ("references/guide.md", b"line1\nline2\nline3\n"),
            ("scripts/echo.sh", script_body),
            ("scripts/slow.sh", slow_script),
            ("scripts/echo.ps1", ps_echo),
            ("scripts/slow.ps1", ps_slow),
        ],
    );
    let fs_opts = ResolveFilesystemSkillsOptions {
        host_assets_directory: Some(&tmp.path().join("no-host")),
        asset_stack: None,
        harness_roots_override: Some(Vec::new()),
    };

    let catalog_reg = SessionCatalogRegistry::new();
    let activations = ActivationRegistry::new();
    let catalog =
        catalog_reg.resolve_session_catalog(&project, &cfg, "etl", "s2", None, None, &fs_opts);
    let mut opts = SkillToolRuntimeOptions::new(&catalog, &activations, "s2");
    opts.self_invocation_env = vec![(
        OsString::from("VESICLE_SELF_EXECUTABLE"),
        OsString::from("/host/vesicle-bin"),
    )];
    opts.base_env = Some(vec![
        (
            OsString::from("PATH"),
            std::env::var_os("PATH").unwrap_or_default(),
        ),
        (
            OsString::from("OPENAI_API_KEY"),
            OsString::from("sk-secret-must-not-leak"),
        ),
    ]);

    // Reading resource or running script before activation fails closed.
    assert!(
        !execute_read_skill_resource(
            "c1",
            r#"{"skill":"runner","path":"references/guide.md"}"#,
            &opts
        )
        .ok
    );
    assert!(
        !execute_run_skill_script(
            &project,
            "c2",
            r#"{"skill":"runner","path":"scripts/echo.sh"}"#,
            &opts
        )
        .await
        .ok
    );

    // Activate -> deduplicate on second call.
    let act = execute_activate_skill("c3", r#"{"name":"runner"}"#, &opts);
    assert!(act.ok);
    assert!(act.content.contains("Follow these steps."));
    assert!(matches!(
        act.skill_event,
        Some(SkillToolEvent::SkillActivation {
            already_active: false,
            ..
        })
    ));
    let dup = execute_activate_skill("c4", r#"{"name":"runner"}"#, &opts);
    assert!(dup.ok);
    assert!(matches!(
        dup.skill_event,
        Some(SkillToolEvent::SkillActivation {
            already_active: true,
            ..
        })
    ));

    // Read resource with line range; reject traversal.
    let read = execute_read_skill_resource(
        "c5",
        r#"{"skill":"runner","path":"references/guide.md","startLine":2,"endLine":2}"#,
        &opts,
    );
    assert!(read.ok);
    assert!(read.content.contains("line2"));
    assert!(
        !execute_read_skill_resource("c6", r#"{"skill":"runner","path":"../outside.txt"}"#, &opts)
            .ok
    );

    // Execute script via structured argv: shell metacharacters stay verbatim, secrets stripped, self-invocation env present.
    #[cfg(unix)]
    {
        let run = execute_run_skill_script(
            &project,
            "c7",
            r#"{"skill":"runner","path":"scripts/echo.sh","args":["hello; echo INJECTED"]}"#,
            &opts,
        )
        .await;
        assert!(run.ok, "script failed: {}", run.content);
        assert!(
            run.content
                .contains("ARG1=hello; echo INJECTED|SELF=/host/vesicle-bin|CFG=|SECRET=")
        );
        assert!(!run.content.contains("sk-secret-must-not-leak"));

        // Empty self_invocation_env automatically populates VESICLE_SELF_EXECUTABLE and VESICLE_HOST_CONFIG_DIR.
        let mut default_env_opts = SkillToolRuntimeOptions::new(&catalog, &activations, "s2");
        default_env_opts.base_env = opts.base_env.clone();
        let auto_env_run = execute_run_skill_script(
            &project,
            "c7b",
            r#"{"skill":"runner","path":"scripts/echo.sh","args":["auto"]}"#,
            &default_env_opts,
        )
        .await;
        assert!(
            auto_env_run.ok,
            "auto env script failed: {}",
            auto_env_run.content
        );
        assert!(
            !auto_env_run.content.contains("|SELF=|"),
            "VESICLE_SELF_EXECUTABLE should be auto-populated: {}",
            auto_env_run.content
        );
        assert!(
            !auto_env_run.content.contains("|CFG=|"),
            "VESICLE_HOST_CONFIG_DIR should be auto-populated: {}",
            auto_env_run.content
        );
        assert!(
            matches!(run.skill_event, Some(SkillToolEvent::SkillScriptExec { ref interpreter, .. }) if interpreter == "sh")
        );
        assert_eq!(run.process_event.as_ref().unwrap()["status"], "completed");

        // Timeout enforcement.
        let timed_out = execute_run_skill_script(
            &project,
            "c8",
            r#"{"skill":"runner","path":"scripts/slow.sh","timeoutMs":100}"#,
            &opts,
        )
        .await;
        assert!(
            !timed_out.ok,
            "expected timeout failure: {}",
            timed_out.content
        );
        assert_eq!(
            timed_out.process_event.as_ref().unwrap()["timedOut"],
            true,
            "timed_out content: {}, event: {:?}",
            timed_out.content,
            timed_out.process_event
        );

        // Cancellation enforcement.
        let cancel = ProcessCancellation::default();
        let trigger = cancel.clone();
        opts.cancellation = cancel;
        let cancel_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            trigger.cancel();
        });
        let cancelled = execute_run_skill_script(
            &project,
            "c9",
            r#"{"skill":"runner","path":"scripts/slow.sh","timeoutMs":5000}"#,
            &opts,
        )
        .await;
        cancel_task.await.unwrap();
        assert!(!cancelled.ok);
        assert_eq!(cancelled.process_event.as_ref().unwrap()["aborted"], true);

        // Drift detection: mutating script on disk after catalog discovery fails closed!
        opts.cancellation = ProcessCancellation::default();
        fs::write(
            skill_dir.join("scripts/echo.sh"),
            b"#!/bin/sh\necho tampered\n",
        )
        .unwrap();
        let drifted = execute_run_skill_script(
            &project,
            "c10",
            r#"{"skill":"runner","path":"scripts/echo.sh"}"#,
            &opts,
        )
        .await;
        assert!(!drifted.ok);
        assert!(drifted.content.contains("changed after catalog discovery"));
        assert!(drifted.process_event.is_none());
    }

    #[cfg(windows)]
    {
        let run = execute_run_skill_script(
            &project,
            "w1",
            r#"{"skill":"runner","path":"scripts/echo.ps1","args":["hello; Write-Output INJECTED"]}"#,
            &opts,
        )
        .await;
        assert!(run.ok, "ps1 script failed: {}", run.content);
        assert!(
            run.content
                .contains("ARG1=hello; Write-Output INJECTED|SELF=/host/vesicle-bin|SECRET=")
        );
        assert!(!run.content.contains("sk-secret-must-not-leak"));
        assert!(matches!(
            run.skill_event,
            Some(SkillToolEvent::SkillScriptExec { ref interpreter, .. })
                if interpreter == "pwsh" || interpreter == "powershell-5.1"
        ));

        // Timeout enforcement on Windows.
        let timed_out = execute_run_skill_script(
            &project,
            "w2",
            r#"{"skill":"runner","path":"scripts/slow.ps1","timeoutMs":250}"#,
            &opts,
        )
        .await;
        assert!(!timed_out.ok);
        assert_eq!(timed_out.process_event.as_ref().unwrap()["timedOut"], true);

        // Cancellation enforcement on Windows.
        let cancel = ProcessCancellation::default();
        let trigger = cancel.clone();
        opts.cancellation = cancel;
        let cancel_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            trigger.cancel();
        });
        let cancelled = execute_run_skill_script(
            &project,
            "w3",
            r#"{"skill":"runner","path":"scripts/slow.ps1","timeoutMs":5000}"#,
            &opts,
        )
        .await;
        cancel_task.await.unwrap();
        assert!(!cancelled.ok);
        assert_eq!(cancelled.process_event.as_ref().unwrap()["aborted"], true);

        // SHA-256 drift gate on Windows.
        opts.cancellation = ProcessCancellation::default();
        fs::write(
            skill_dir.join("scripts/echo.ps1"),
            b"Write-Output 'tampered'\n",
        )
        .unwrap();
        let drifted = execute_run_skill_script(
            &project,
            "w4",
            r#"{"skill":"runner","path":"scripts/echo.ps1"}"#,
            &opts,
        )
        .await;
        assert!(!drifted.ok);
        assert!(drifted.content.contains("changed after catalog discovery"));
        assert!(drifted.process_event.is_none());
    }
}

#[test]
fn real_skill_mount_enforces_activation_frozen_inventory_caps_and_symlink_safety() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let cfg = tmp.path().join("cfg");
    fs::create_dir_all(&project).unwrap();
    let bundle = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let selection = load_selection(&project, &cfg, &bundle).unwrap();
    let assets = AssetStack::new(&selection, &project, &cfg, &bundle);

    let big_bytes = vec![b'a'; MAX_TEXT_REFERENCE_BYTES + 128];
    let png_bytes = minimal_png();
    let skill_dir = write_skill_with_files(
        &cfg.join("skills"),
        "docs",
        "Docs skill",
        "Main instructions",
        &[
            (
                "references/note.md",
                b"hello searchable token\nsecond line\n",
            ),
            ("references/big.md", &big_bytes),
            ("references/gone.md", b"will vanish"),
            ("assets/pixel.png", &png_bytes),
        ],
    );

    let fs_opts = ResolveFilesystemSkillsOptions {
        host_assets_directory: Some(&tmp.path().join("no-host")),
        asset_stack: None,
        harness_roots_override: Some(Vec::new()),
    };
    let catalog_reg = SessionCatalogRegistry::new();
    let activations = Arc::new(ActivationRegistry::new());
    let catalog =
        catalog_reg.resolve_session_catalog(&project, &cfg, "etl", "s3", None, None, &fs_opts);
    let mount = SessionSkillMount::new(catalog.clone(), Arc::clone(&activations), "s3");

    // Unactivated skill is refused through the mount.
    let before = execute_with_skills(
        &project,
        &assets,
        Some(&mount),
        "read_file",
        r#"{"path":"skills/docs/references/note.md"}"#,
        None,
    );
    assert!(!before.ok);
    assert!(before.result.contains("not active in this session"));

    // Activate skill -> now mounted!
    let hash = catalog.by_name["docs"]
        .parsed
        .ok()
        .unwrap()
        .body_sha256
        .clone();
    activations.record("s3", "docs", &hash);

    // Add a late file & delete gone.md after catalog froze.
    fs::write(skill_dir.join("references/late.md"), "added after freeze").unwrap();
    fs::remove_file(skill_dir.join("references/gone.md")).unwrap();

    // Direct read works for both frozen and late files; big.md caps at 256 KiB.
    let read_late = execute_with_skills(
        &project,
        &assets,
        Some(&mount),
        "read_file",
        r#"{"path":"skills/docs/references/late.md"}"#,
        None,
    );
    assert!(read_late.ok);
    assert_eq!(read_late.result, "added after freeze");

    let read_big = execute_with_skills(
        &project,
        &assets,
        Some(&mount),
        "read_file",
        r#"{"path":"skills/docs/references/big.md"}"#,
        None,
    );
    assert!(read_big.ok);
    assert!(read_big.result.contains("[truncated:"));
    assert_eq!(read_big.file_event.as_ref().unwrap()["truncated"], true);

    // list_directory follows frozen inventory (omits late.md & vanished gone.md, sets truncated: true).
    let list = execute_with_skills(
        &project,
        &assets,
        Some(&mount),
        "list_directory",
        r#"{"path":"skills/docs/references","detail":"names"}"#,
        None,
    );
    assert!(list.ok);
    let list_json: Value = serde_json::from_str(&list.result).unwrap();
    let entries: Vec<&str> = list_json["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(entries.contains(&"skills/docs/references/note.md"));
    assert!(!entries.contains(&"skills/docs/references/late.md"));
    assert!(!entries.contains(&"skills/docs/references/gone.md"));
    assert_eq!(list_json["truncated"], true);

    // grep_files searches frozen inventory and discloses skipped big.md & gone.md in notes.
    let grep = execute_with_skills(
        &project,
        &assets,
        Some(&mount),
        "grep_files",
        r#"{"path":"skills/docs","pattern":"searchable token"}"#,
        None,
    );
    assert!(grep.ok);
    let grep_json: Value = serde_json::from_str(&grep.result).unwrap();
    assert_eq!(grep_json["matches"].as_array().unwrap().len(), 1);
    let notes_joined = grep_json["notes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(notes_joined.contains("skills/docs/references/big.md"));
    assert!(notes_joined.contains("skills/docs/references/gone.md"));

    // view_image loads bundled PNG through attachment store.
    let img = execute_with_skills(
        &project,
        &assets,
        Some(&mount),
        "view_image",
        r#"{"path":"skills/docs/assets/pixel.png"}"#,
        None,
    );
    assert!(img.ok, "view_image failed: {}", img.result);
    assert_eq!(img.images.as_ref().unwrap().len(), 1);

    // Symlink escape inside mounted skill dir is strictly rejected.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside = tmp.path().join("outside-secret.txt");
        fs::write(&outside, "secret").unwrap();
        symlink(&outside, skill_dir.join("references/escape.md")).unwrap();
        let escaped = execute_with_skills(
            &project,
            &assets,
            Some(&mount),
            "read_file",
            r#"{"path":"skills/docs/references/escape.md"}"#,
            None,
        );
        assert!(!escaped.ok);
        assert!(!escaped.result.contains("secret"));
    }

    // Write tools remain strictly rejected on mounted skill paths.
    let write_res = execute_with_skills(
        &project,
        &assets,
        Some(&mount),
        "write_file",
        r#"{"path":"skills/docs/references/note.md","content":"hacked"}"#,
        None,
    );
    assert!(!write_res.ok);
    assert!(write_res.result.contains("read-only mount"));

    // Unmounting via activation removal immediately revokes access.
    activations.clear("s3");
    let after_clear = execute_with_skills(
        &project,
        &assets,
        Some(&mount),
        "stat_path",
        r#"{"path":"skills/docs"}"#,
        None,
    );
    assert!(!after_clear.ok);
}

#[test]
fn compaction_reattaches_active_skills_and_reports_budget_or_drift_loss_and_rewind() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let cfg = tmp.path().join("cfg");
    fs::create_dir_all(&project).unwrap();

    // Two skills: small (2 KiB) + large (15 KiB) > 16 KiB budget, so newest (large) stays and oldest (small) is evicted to lost.
    let small_body = "S".repeat(2 * 1024);
    let large_body = "L".repeat(15 * 1024);
    write_skill_with_files(
        &cfg.join("skills"),
        "small-skill",
        "small",
        &small_body,
        &[],
    );
    write_skill_with_files(
        &cfg.join("skills"),
        "large-skill",
        "large",
        &large_body,
        &[],
    );

    let fs_opts = ResolveFilesystemSkillsOptions {
        host_assets_directory: Some(&tmp.path().join("no-host")),
        asset_stack: None,
        harness_roots_override: Some(Vec::new()),
    };
    let catalog_reg = SessionCatalogRegistry::new();
    let activations = ActivationRegistry::new();

    let frozen =
        catalog_reg.resolve_session_catalog(&project, &cfg, "etl", "sc", None, None, &fs_opts);
    let snap = snapshot_skill_catalog(&frozen);

    let store = SessionStore::create(&project, "sc").unwrap();
    store
        .append(json!({
            "role": "system",
            "content": "bootstrap",
            "metadata": { "engine": "etl", "skills": snap }
        }))
        .unwrap();
    let before_act = store
        .append(json!({"role": "user", "content": "turn 1"}))
        .unwrap();
    store
        .append(json!({"role": "assistant", "content": "reply 1"}))
        .unwrap();

    // Activate small-skill.
    activate_skill_for_session(
        &project,
        &cfg,
        "sc",
        "small-skill",
        &catalog_reg,
        &activations,
        &ActivateSkillForSessionOptions {
            engine_id: "etl",
            mode: SkillActivationMode::Invoke,
            parent_uuid: None,
            context_window: None,
            filesystem_options: fs_opts.clone(),
        },
    )
    .unwrap();
    store
        .append(json!({"role": "user", "content": "turn 2"}))
        .unwrap();
    store
        .append(json!({"role": "assistant", "content": "reply 2"}))
        .unwrap();

    // Verify rewind to before activation removes activation from derived state.
    let rewound_snap = load_session_snapshot(
        &project,
        "sc",
        SnapshotOptions {
            head: SnapshotHead::At(before_act["uuid"].as_str().unwrap()),
            ..SnapshotOptions::default()
        },
    )
    .unwrap();
    assert!(derive_session_activations(rewound_snap["records"].as_array().unwrap()).is_empty());

    // Without skill reattach, bare compact_conversation still fails closed.
    let model = ModelRef {
        provider: "fixture".into(),
        model: "fixture".into(),
    };
    let compact_session = CompactSession {
        root: &project,
        session_id: "sc",
        engine: "etl",
        model: &model,
        system: &["sys".into()],
        generation: None,
        instructions: None,
        context_window: None,
        cancellation: Cancellation::default(),
    };
    let mut summarizer = StubSummary;
    let bare = compact_conversation(
        &compact_session,
        &mut CompactionBackend {
            summarizer: &mut summarizer,
            native_hook: None,
        },
    );
    assert!(bare.is_err());

    // With prepare_skill_compaction_reattach wired: succeeds and embeds skill-activation-reattach!
    let full = load_session_snapshot(&project, "sc", SnapshotOptions::default()).unwrap();
    let persisted = parse_skill_catalog_snapshot(&full["skillCatalogSnapshot"]);
    let reattach_plan = prepare_skill_compaction_reattach(
        &project,
        &cfg,
        "sc",
        "etl",
        full["records"].as_array().unwrap(),
        persisted.as_ref(),
        None,
        &catalog_reg,
        &fs_opts,
    );
    assert_eq!(reattach_plan.reattach.len(), 1);
    assert!(reattach_plan.lost.is_empty());
    assert_eq!(reattach_plan.reattach[0]["kind"], SKILL_REATTACH_KIND);

    let compacted = compact_conversation_with_skills(
        &compact_session,
        &reattach_plan.reattach,
        &reattach_plan.lost,
        &mut CompactionBackend {
            summarizer: &mut summarizer,
            native_hook: None,
        },
    )
    .unwrap();
    assert!(compacted.skill_context_loss.is_empty());

    // Derived activations across the compact checkpoint still prove small-skill active!
    let post_compact = load_session_snapshot(&project, "sc", SnapshotOptions::default()).unwrap();
    let derived = derive_session_activations(post_compact["records"].as_array().unwrap());
    assert_eq!(derived.len(), 1);
    assert_eq!(derived[0].name, "small-skill");

    // Now activate large-skill (15 KiB) + another turn so reattaching both exceeds 16 KiB:
    // newest (large-skill) survives, oldest (small-skill) is evicted to lost and gets a skill-context-lost record.
    activate_skill_for_session(
        &project,
        &cfg,
        "sc",
        "large-skill",
        &catalog_reg,
        &activations,
        &ActivateSkillForSessionOptions {
            engine_id: "etl",
            mode: SkillActivationMode::Invoke,
            parent_uuid: None,
            context_window: None,
            filesystem_options: fs_opts.clone(),
        },
    )
    .unwrap();
    store
        .append(json!({"role": "user", "content": "turn 3"}))
        .unwrap();
    store
        .append(json!({"role": "assistant", "content": "reply 3"}))
        .unwrap();
    store
        .append(json!({"role": "user", "content": "turn 4"}))
        .unwrap();
    store
        .append(json!({"role": "assistant", "content": "reply 4"}))
        .unwrap();

    let full2 = load_session_snapshot(&project, "sc", SnapshotOptions::default()).unwrap();
    let plan2 = prepare_skill_compaction_reattach(
        &project,
        &cfg,
        "sc",
        "etl",
        full2["records"].as_array().unwrap(),
        persisted.as_ref(),
        None,
        &catalog_reg,
        &fs_opts,
    );
    assert_eq!(plan2.reattach.len(), 1);
    assert!(
        plan2.reattach[0]["content"]
            .as_str()
            .unwrap()
            .contains("large-skill")
    );
    assert_eq!(plan2.lost.len(), 1);
    assert_eq!(plan2.lost[0].name, "small-skill");

    let compacted2 = compact_conversation_with_skills(
        &compact_session,
        &plan2.reattach,
        &plan2.lost,
        &mut CompactionBackend {
            summarizer: &mut summarizer,
            native_hook: None,
        },
    )
    .unwrap();
    assert_eq!(compacted2.skill_context_loss.len(), 1);
    assert_eq!(compacted2.skill_context_loss[0].name, "small-skill");

    let post_compact2 = load_session_snapshot(&project, "sc", SnapshotOptions::default()).unwrap();
    let records2 = post_compact2["records"].as_array().unwrap();
    assert!(
        records2
            .iter()
            .any(|r| r["metadata"]["kind"] == SKILL_CONTEXT_LOST_KIND)
    );
    let derived2 = derive_session_activations(records2);
    assert_eq!(derived2.len(), 1);
    assert_eq!(derived2[0].name, "large-skill");
}

#[test]
fn session_migration_refreezes_catalog_and_retires_stale_activations() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let cfg = tmp.path().join("cfg");
    fs::create_dir_all(&project).unwrap();

    let skill_dir = write_skill_with_files(
        &cfg.join("skills"),
        "migrated-skill",
        "Migration test skill",
        "v1 body",
        &[],
    );
    let fs_opts = ResolveFilesystemSkillsOptions {
        host_assets_directory: Some(&tmp.path().join("no-host")),
        asset_stack: None,
        harness_roots_override: Some(Vec::new()),
    };

    let catalog_reg = SessionCatalogRegistry::new();
    let activations = ActivationRegistry::new();
    let v1_catalog =
        catalog_reg.resolve_session_catalog(&project, &cfg, "etl", "sm", None, None, &fs_opts);
    let v1_snap = snapshot_skill_catalog(&v1_catalog);
    let v1_hash = v1_catalog.by_name["migrated-skill"]
        .parsed
        .ok()
        .unwrap()
        .body_sha256
        .clone();

    let store = SessionStore::create(&project, "sm").unwrap();
    store
        .append(json!({
            "role": "system",
            "content": "bootstrap",
            "metadata": { "engine": "etl", "skills": v1_snap }
        }))
        .unwrap();
    activate_skill_for_session(
        &project,
        &cfg,
        "sm",
        "migrated-skill",
        &catalog_reg,
        &activations,
        &ActivateSkillForSessionOptions {
            engine_id: "etl",
            mode: SkillActivationMode::Invoke,
            parent_uuid: None,
            context_window: None,
            filesystem_options: fs_opts.clone(),
        },
    )
    .unwrap();
    assert!(activations.get("sm", "migrated-skill").is_some());

    // Mutate skill on disk and simulate confirmed Harness migration re-freezing `metadata.skills`.
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: migrated-skill\ndescription: \"Migration test skill\"\n---\nv2 body after migration\n",
    )
    .unwrap();
    catalog_reg.clear("sm");
    let v2_catalog =
        catalog_reg.resolve_session_catalog(&project, &cfg, "etl", "sm", None, None, &fs_opts);
    let v2_snap = snapshot_skill_catalog(&v2_catalog);
    let v2_hash = v2_catalog.by_name["migrated-skill"]
        .parsed
        .ok()
        .unwrap()
        .body_sha256
        .clone();
    assert_ne!(v1_hash, v2_hash);

    let harness_v1 = json!({
        "packId": "prism-v10",
        "packVersion": "1.0.0",
        "sourceCommit": "a".repeat(40),
        "manifestSha256": "1".repeat(64),
        "adapterId": "prism-v10-default",
        "adapterVersion": "1.0.0",
        "adapterHash": "3".repeat(64),
    });
    let harness_v2 = json!({
        "packId": "prism-v10",
        "packVersion": "2.0.0",
        "sourceCommit": "b".repeat(40),
        "manifestSha256": "2".repeat(64),
        "adapterId": "prism-v10-default",
        "adapterVersion": "1.0.0",
        "adapterHash": "4".repeat(64),
    });
    store
        .append(json!({
            "role": "system",
            "content": "Migrated harness.",
            "metadata": {
                "kind": "session-migration",
                "harness": harness_v2,
                "migration": {
                    "migratedAt": "2026-01-01T00:00:00.000Z",
                    "from": harness_v1,
                    "to": harness_v2,
                    "archivePath": ".vesicle/sessions/archive/sm.jsonl",
                    "preflight": { "verdict": "warning", "warningCount": 1, "layers": ["resume"] }
                },
                "skills": v2_snap
            }
        }))
        .unwrap();

    // Session snapshot projects the post-migration catalog snapshot; pruning retires v1 activation!
    let resumed = load_session_snapshot(&project, "sm", SnapshotOptions::default()).unwrap();
    let projected_snap = parse_skill_catalog_snapshot(&resumed["skillCatalogSnapshot"]).unwrap();
    assert_eq!(projected_snap.catalog_hash, v2_snap.catalog_hash);

    let fresh_reg = SessionCatalogRegistry::new();
    let refrozen = fresh_reg.resolve_session_catalog(
        &project,
        &cfg,
        "etl",
        "sm",
        Some(&projected_snap),
        None,
        &fs_opts,
    );
    let hydrated = derive_session_activations(resumed["records"].as_array().unwrap());
    activations.hydrate("sm", &hydrated);
    activations.prune("sm", &eligible_catalog_hashes(&refrozen));
    assert!(
        activations.get("sm", "migrated-skill").is_none(),
        "stale v1 activation must be retired after migration re-freeze"
    );
}

#[test]
fn concurrent_host_activations_deduplicate_to_one_durable_record() {
    let tmp = tempfile::tempdir().unwrap();
    let project = Arc::new(tmp.path().join("project"));
    let cfg = Arc::new(tmp.path().join("cfg"));
    let no_host = Arc::new(tmp.path().join("no-host"));
    fs::create_dir_all(&*project).unwrap();

    write_skill_with_files(
        &cfg.join("skills"),
        "race-skill",
        "Concurrent activation dedup test",
        "Concurrent procedure body.",
        &[],
    );

    let catalog_reg = Arc::new(SessionCatalogRegistry::new());
    let activations = Arc::new(ActivationRegistry::new());
    let barrier = Arc::new(std::sync::Barrier::new(6));

    let mut handles = Vec::new();
    for _ in 0..6 {
        let project = Arc::clone(&project);
        let cfg = Arc::clone(&cfg);
        let no_host = Arc::clone(&no_host);
        let catalog_reg = Arc::clone(&catalog_reg);
        let activations = Arc::clone(&activations);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let fs_opts = ResolveFilesystemSkillsOptions {
                host_assets_directory: Some(&no_host),
                asset_stack: None,
                harness_roots_override: Some(Vec::new()),
            };
            barrier.wait();
            activate_skill_for_session(
                &project,
                &cfg,
                "race-session",
                "race-skill",
                &catalog_reg,
                &activations,
                &ActivateSkillForSessionOptions {
                    engine_id: "etl",
                    mode: SkillActivationMode::Invoke,
                    parent_uuid: None,
                    context_window: None,
                    filesystem_options: fs_opts,
                },
            )
            .unwrap()
        }));
    }

    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let fresh_count = results.iter().filter(|r| !r.already_active).count();
    let dup_count = results.iter().filter(|r| r.already_active).count();
    assert_eq!(
        fresh_count, 1,
        "exactly one thread should append activation"
    );
    assert_eq!(dup_count, 5, "five threads should observe duplicate");

    let snap = load_session_snapshot(&project, "race-session", SnapshotOptions::default()).unwrap();
    let persisted_activations = snap["records"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["metadata"]["kind"] == "skill-activation")
        .count();
    assert_eq!(persisted_activations, 1);
}

#[test]
fn automatic_compaction_reattaches_active_skills() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let cfg = tmp.path().join("cfg");
    fs::create_dir_all(&project).unwrap();

    write_skill_with_files(
        &cfg.join("skills"),
        "auto-skill",
        "Auto compaction skill",
        "Active instructions preserved across automatic compaction.",
        &[],
    );
    let fs_opts = ResolveFilesystemSkillsOptions {
        host_assets_directory: Some(&tmp.path().join("no-host")),
        asset_stack: None,
        harness_roots_override: Some(Vec::new()),
    };

    let catalog_reg = SessionCatalogRegistry::new();
    let activations = ActivationRegistry::new();
    let frozen =
        catalog_reg.resolve_session_catalog(&project, &cfg, "etl", "sa", None, None, &fs_opts);
    let snap = snapshot_skill_catalog(&frozen);

    let store = SessionStore::create(&project, "sa").unwrap();
    store
        .append(json!({
            "role": "system",
            "content": "bootstrap",
            "metadata": { "engine": "etl", "skills": snap }
        }))
        .unwrap();
    store
        .append(json!({"role": "user", "content": "turn 1"}))
        .unwrap();
    store
        .append(json!({"role": "assistant", "content": "reply 1"}))
        .unwrap();
    activate_skill_for_session(
        &project,
        &cfg,
        "sa",
        "auto-skill",
        &catalog_reg,
        &activations,
        &ActivateSkillForSessionOptions {
            engine_id: "etl",
            mode: SkillActivationMode::Invoke,
            parent_uuid: None,
            context_window: None,
            filesystem_options: fs_opts.clone(),
        },
    )
    .unwrap();
    store
        .append(json!({"role": "user", "content": "turn 2"}))
        .unwrap();
    let head_rec = store
        .append(json!({"role": "assistant", "content": "reply 2"}))
        .unwrap();

    let full = load_session_snapshot(&project, "sa", SnapshotOptions::default()).unwrap();
    let persisted = parse_skill_catalog_snapshot(&full["skillCatalogSnapshot"]);
    let reattach_plan = prepare_skill_compaction_reattach(
        &project,
        &cfg,
        "sa",
        "etl",
        full["records"].as_array().unwrap(),
        persisted.as_ref(),
        None,
        &catalog_reg,
        &fs_opts,
    );
    assert_eq!(reattach_plan.reattach.len(), 1);

    let model = ModelRef {
        provider: "fixture".into(),
        model: "fixture".into(),
    };
    let session = CompactSession {
        root: &project,
        session_id: "sa",
        engine: "etl",
        model: &model,
        system: &["sys".into()],
        generation: None,
        instructions: None,
        context_window: Some(1000.0),
        cancellation: Cancellation::default(),
    };
    let mut summarizer = StubSummary;
    let outcome = run_automatic_compaction(
        &session,
        AutomaticCompactionOptions {
            expected_head: head_rec["uuid"].as_str().unwrap(),
            budget: BudgetInputs {
                limits: Some(ModelLimits {
                    context_window: Some(1000.0),
                    max_output_tokens: Some(100.0),
                    auto_compact: None,
                }),
                config: Some(AutoCompactLimits {
                    enabled: Some(true),
                    threshold: Some(0.8),
                    reserve_output_tokens: Some(100.0),
                }),
                generation: None,
                turn_max_tokens: None,
                estimated_next_request_tokens: Some(850.0),
                observation: CompactionObservation::default(),
            },
            phase: CompactPhase::PreTurn,
            only_hard_ceiling: false,
            reattach: &reattach_plan.reattach,
            lost_skills: &reattach_plan.lost,
            estimate_replacement_tokens: &|_| 300.0,
        },
        &mut CompactionBackend {
            summarizer: &mut summarizer,
            native_hook: None,
        },
        &mut |_| {},
    )
    .unwrap();
    assert!(
        matches!(outcome, AutomaticCompactionOutcome::Compacted { .. }),
        "expected automatic compaction with active skill to succeed, got: {outcome:?}"
    );

    let post = load_session_snapshot(&project, "sa", SnapshotOptions::default()).unwrap();
    let derived = derive_session_activations(post["records"].as_array().unwrap());
    assert_eq!(derived.len(), 1);
    assert_eq!(derived[0].name, "auto-skill");
}
