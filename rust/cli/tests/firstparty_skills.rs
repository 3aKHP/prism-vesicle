//! End-to-end verification for all 4 bundled first-party Host Skills
//! (`vesicle-docs`, `novel-outline-v3`, `skillify`, `update-config`) running
//! exclusively through the Rust runtime and `vesicle-rust-dev` self-invocation
//! with zero TypeScript / Bun fallback.

use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use serde_json::{Value, json};
use vesicle_harness::{AssetStack, load_selection};
use vesicle_permissions::{
    PermissionClass, PermissionMode, PermissionPolicyDecision, evaluate_permission_policy,
    permission_class_for_tool,
};
use vesicle_skills::{
    ActivationRegistry, ENV_HOST_CONFIG_DIR, ENV_SELF_ENTRYPOINT, ENV_SELF_EXECUTABLE,
    MAX_DESCRIPTION_CHARS, MAX_RESOURCES_PER_SKILL, MAX_SKILL_FILE_BYTES, MAX_SKILL_LINES,
    MAX_TEXT_REFERENCE_BYTES, ResolveFilesystemSkillsOptions, SessionCatalogRegistry,
    SessionSkillMount, SkillResourceKind, SkillScope, SkillToolEvent, SkillToolRuntimeOptions,
    default_self_invocation_env, execute_activate_skill, execute_read_skill_resource,
    execute_run_skill_script, read_active_index, rust_self_invocation_env, snapshot_skill_catalog,
};
use vesicle_tools::execute_with_skills;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("resolve repository root")
        .to_path_buf()
}

fn host_assets_dir() -> PathBuf {
    repo_root().join("host-assets")
}

fn vesicle_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_vesicle-rust-dev"))
}

fn bundled_fs_options(host_dir: &Path) -> ResolveFilesystemSkillsOptions<'_> {
    ResolveFilesystemSkillsOptions {
        host_assets_directory: Some(host_dir),
        asset_stack: None,
        harness_roots_override: Some(Vec::new()),
    }
}

/// Build a child base environment that excludes `bun`, `node`, and any `vesicle`
/// from `PATH` while planting hostile decoy overrides to verify that
/// `run_skill_script` strips them and enforces Host-owned Rust self-invocation.
fn isolated_base_env_without_bun(sandbox: &Path) -> Vec<(OsString, OsString)> {
    #[cfg(unix)]
    let filtered_path = {
        use std::os::unix::fs::symlink;
        let minimal_bin = sandbox.join("minimal-bin");
        fs::create_dir_all(&minimal_bin).expect("create minimal-bin");
        let sh_link = minimal_bin.join("sh");
        if !sh_link.exists() {
            symlink("/bin/sh", &sh_link).expect("symlink /bin/sh");
        }
        minimal_bin.into_os_string()
    };

    #[cfg(windows)]
    let filtered_path = {
        let _ = sandbox;
        let current = env::var_os("PATH").unwrap_or_default();
        let kept: Vec<PathBuf> = env::split_paths(&current)
            .filter(|dir| {
                !dir.join("bun.exe").is_file()
                    && !dir.join("vesicle.exe").is_file()
                    && !dir.join("vesicle.cmd").is_file()
            })
            .collect();
        env::join_paths(kept).expect("join filtered Windows PATH")
    };

    let mut vars = vec![
        (OsString::from("PATH"), filtered_path),
        (
            OsString::from(ENV_SELF_EXECUTABLE),
            OsString::from("/nonexistent/hostile-bun"),
        ),
        (
            OsString::from(ENV_SELF_ENTRYPOINT),
            OsString::from("/nonexistent/src/cli/main.ts"),
        ),
        (
            OsString::from(ENV_HOST_CONFIG_DIR),
            OsString::from("/nonexistent/hostile-config"),
        ),
        (
            OsString::from("VESICLE_CONFIG_DIR"),
            OsString::from("/nonexistent/override-config"),
        ),
        (
            OsString::from("VESICLE_PROVIDERS_FILE"),
            OsString::from("/nonexistent/override-providers/providers.yaml"),
        ),
        (
            OsString::from("APPDATA"),
            sandbox.join("decoy-appdata").into_os_string(),
        ),
        (
            OsString::from("XDG_CONFIG_HOME"),
            sandbox.join("decoy-xdg").into_os_string(),
        ),
        (
            OsString::from("OPENAI_API_KEY"),
            OsString::from("sk-host-secret-must-not-leak"),
        ),
    ];

    for passthrough in ["PATHEXT", "SystemRoot", "WINDIR", "COMSPEC", "TEMP", "TMP"] {
        if let Some(value) = env::var_os(passthrough) {
            vars.push((OsString::from(passthrough), value));
        }
    }
    vars
}

fn extract_wrapper_stdout(content: &str) -> String {
    let (_, after_stdout) = content
        .split_once("stdout:\n")
        .unwrap_or_else(|| panic!("expected stdout section in tool result:\n{content}"));
    let stdout = after_stdout
        .split_once("\n\nstderr:")
        .map_or(after_stdout, |(out, _)| out);
    stdout.trim().to_owned()
}

fn parse_wrapper_json(content: &str) -> Value {
    let stdout = extract_wrapper_stdout(content);
    serde_json::from_str(&stdout).unwrap_or_else(|err| {
        panic!("wrapper stdout was not valid JSON ({err}):\n{stdout}\nfull:\n{content}")
    })
}

fn platform_wrapper(skill_prefix: &str) -> String {
    if cfg!(windows) {
        format!("scripts/{skill_prefix}.ps1")
    } else {
        format!("scripts/{skill_prefix}.sh")
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("create target dir");
    for entry in fs::read_dir(src).expect("read source dir") {
        let entry = entry.expect("dir entry");
        let target = dst.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_dir_recursive(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("copy file");
        }
    }
}

#[test]
fn firstparty_bundled_vesicle_docs_discovery_mount_and_read_only_boundary() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let config = tmp.path().join("config");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&config).unwrap();

    let host_dir = host_assets_dir();
    let fs_opts = bundled_fs_options(&host_dir);
    let catalog_reg = SessionCatalogRegistry::new();
    let activations = Arc::new(ActivationRegistry::new());

    // Discover and freeze all 4 bundled first-party Host Skills on a non-Stage Engine.
    let catalog = catalog_reg.resolve_session_catalog(
        &project,
        &config,
        "etl",
        "sess-docs",
        None,
        None,
        &fs_opts,
    );
    for expected in [
        "vesicle-docs",
        "novel-outline-v3",
        "skillify",
        "update-config",
    ] {
        let skill = catalog
            .by_name
            .get(expected)
            .unwrap_or_else(|| panic!("missing bundled first-party skill: {expected}"));
        assert_eq!(skill.scope, SkillScope::Host);
        let parsed = skill.parsed.ok().expect("valid bundled skill");
        assert!(parsed.diagnostics.is_empty(), "{expected} has diagnostics");
        assert!(parsed.metadata.description.chars().count() <= MAX_DESCRIPTION_CHARS);
        assert!(parsed.lines <= MAX_SKILL_LINES);
        assert!(parsed.bytes <= MAX_SKILL_FILE_BYTES);
        assert!(parsed.resources.len() <= MAX_RESOURCES_PER_SKILL);
    }

    // Stage remains Skill-less even with bundled first-party Skills present.
    let stage_catalog = catalog_reg.resolve_session_catalog(
        &project,
        &config,
        "stage",
        "sess-stage",
        None,
        None,
        &fs_opts,
    );
    assert!(stage_catalog.catalog.entries.is_empty());

    // Verify vesicle-docs stays script-free and bounded.
    let docs_parsed = catalog.by_name["vesicle-docs"].parsed.ok().unwrap();
    assert!(
        docs_parsed
            .resources
            .iter()
            .all(|r| r.kind != SkillResourceKind::Script)
    );
    assert!(
        docs_parsed
            .resources
            .iter()
            .all(|r| r.bytes <= MAX_TEXT_REFERENCE_BYTES as u64)
    );

    let snapshot = snapshot_skill_catalog(&catalog);
    assert_eq!(snapshot.entries.len(), 4);

    // Activate via model-visible tool.
    let tool_opts = SkillToolRuntimeOptions::new(&catalog, &activations, "sess-docs");
    let activated = execute_activate_skill("c1", r#"{"name":"vesicle-docs"}"#, &tool_opts);
    assert!(activated.ok, "activate failed: {}", activated.content);
    assert!(activated.content.contains("Vesicle Documentation"));
    assert!(matches!(
        activated.skill_event,
        Some(SkillToolEvent::SkillActivation {
            ref name,
            scope: SkillScope::Host,
            already_active: false,
            ..
        }) if name == "vesicle-docs"
    ));

    // Read references via provenance-faithful read_skill_resource.
    let index_read = execute_read_skill_resource(
        "c2",
        r#"{"skill":"vesicle-docs","path":"references/index.md","startLine":1,"endLine":20}"#,
        &tool_opts,
    );
    assert!(index_read.ok, "read index failed: {}", index_read.content);
    assert!(index_read.content.contains("Generated index"));
    assert!(matches!(
        index_read.skill_event,
        Some(SkillToolEvent::SkillResourceRead {
            ref name,
            ref path,
            truncated: false,
            ..
        }) if name == "vesicle-docs" && path == "references/index.md"
    ));

    // Read & search via vesicle-tools read-only skills/ mount.
    let bundle = repo_root();
    let selection = load_selection(&project, &config, &bundle).unwrap();
    let assets = AssetStack::new(&selection, &project, &config, &bundle);
    let mount = SessionSkillMount::new(catalog.clone(), Arc::clone(&activations), "sess-docs");

    let list_res = execute_with_skills(
        &project,
        &assets,
        Some(&mount),
        "list_directory",
        r#"{"path":"skills/vesicle-docs/references","detail":"names"}"#,
        None,
    );
    assert!(list_res.ok, "list_directory failed: {}", list_res.result);
    let list_json: Value = serde_json::from_str(&list_res.result).unwrap();
    let listed: Vec<&str> = list_json["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(listed.contains(&"skills/vesicle-docs/references/index.md"));
    assert!(listed.contains(&"skills/vesicle-docs/references/dev-skills.md"));

    let grep_res = execute_with_skills(
        &project,
        &assets,
        Some(&mount),
        "grep_files",
        r#"{"path":"skills/vesicle-docs","pattern":"vesicle.skill-draft/v1","outputMode":"files_with_matches"}"#,
        None,
    );
    assert!(grep_res.ok, "grep_files failed: {}", grep_res.result);
    let grep_json: Value = serde_json::from_str(&grep_res.result).unwrap();
    let matched_files: Vec<&str> = grep_json["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(matched_files.contains(&"skills/vesicle-docs/references/dev-skills.md"));

    let direct_read = execute_with_skills(
        &project,
        &assets,
        Some(&mount),
        "read_file",
        r#"{"path":"skills/vesicle-docs/references/dev-skills.md","startLine":1,"endLine":10}"#,
        None,
    );
    assert!(direct_read.ok, "read_file failed: {}", direct_read.result);
    assert!(direct_read.result.contains("# Skills Runtime"));

    // Every mutation tool must reject writes to the read-only skills/vesicle-docs/ mount.
    for (tool, args) in [
        (
            "write_file",
            r#"{"path":"skills/vesicle-docs/references/index.md","content":"tampered"}"#,
        ),
        (
            "append_file",
            r#"{"path":"skills/vesicle-docs/references/index.md","content":"\ntampered"}"#,
        ),
        (
            "delete_file",
            r#"{"path":"skills/vesicle-docs/references/index.md"}"#,
        ),
    ] {
        let rejected = execute_with_skills(&project, &assets, Some(&mount), tool, args, None);
        assert!(
            !rejected.ok,
            "{tool} unexpectedly succeeded on read-only skills/vesicle-docs mount"
        );
        assert!(
            rejected.result.contains("read-only mount"),
            "{tool} unexpected error: {}",
            rejected.result
        );
    }

    // Verify CLI list/inspect discovers all 4 bundled host skills cleanly.
    let cli_list = Command::new(vesicle_bin())
        .args(["skills", "list"])
        .current_dir(&project)
        .env_remove("VESICLE_PROVIDERS_FILE")
        .env("VESICLE_CONFIG_DIR", &config)
        .env("VESICLE_HOST_ASSETS_DIR", &host_dir)
        .output()
        .expect("run vesicle-rust-dev skills list");
    assert!(cli_list.status.success());
    let list_out = String::from_utf8_lossy(&cli_list.stdout);
    assert!(list_out.contains("vesicle-docs  [host]"));
    assert!(list_out.contains("Summary: 4 valid, 0 invalid, 0 shadowed"));
}

#[test]
fn firstparty_bundled_novel_outline_v3_discovery_resources_and_mount() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let config = tmp.path().join("config");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&config).unwrap();

    let host_dir = host_assets_dir();
    let fs_opts = bundled_fs_options(&host_dir);
    let catalog_reg = SessionCatalogRegistry::new();
    let activations = Arc::new(ActivationRegistry::new());
    let catalog = catalog_reg.resolve_session_catalog(
        &project,
        &config,
        "etl",
        "sess-outline",
        None,
        None,
        &fs_opts,
    );

    let skill = &catalog.by_name["novel-outline-v3"];
    let parsed = skill.parsed.ok().expect("valid novel-outline-v3");
    assert!(
        parsed
            .resources
            .iter()
            .all(|r| r.kind == SkillResourceKind::Reference)
    );
    let mut ref_paths: Vec<&str> = parsed.resources.iter().map(|r| r.path.as_str()).collect();
    ref_paths.sort_unstable();
    assert_eq!(
        ref_paths,
        vec![
            "references/ledgers.md",
            "references/templates.md",
            "references/tension_model.md",
        ]
    );

    let tool_opts = SkillToolRuntimeOptions::new(&catalog, &activations, "sess-outline");
    let activated = execute_activate_skill("o1", r#"{"name":"novel-outline-v3"}"#, &tool_opts);
    assert!(activated.ok, "activate failed: {}", activated.content);
    assert!(
        activated
            .content
            .contains("卷纲（计划层）→ 章纲（执行层）→ 场景（写作单元）")
    );

    // Read all 3 bundled references through read_skill_resource.
    for rel in ref_paths {
        let res = execute_read_skill_resource(
            "o2",
            &json!({"skill": "novel-outline-v3", "path": rel}).to_string(),
            &tool_opts,
        );
        assert!(res.ok, "failed reading {rel}: {}", res.content);
        assert!(res.content.contains(&format!("path=\"{rel}\"")));
    }

    // Read and search through vesicle-tools read-only skills/ mount and confirm write rejection.
    let bundle = repo_root();
    let selection = load_selection(&project, &config, &bundle).unwrap();
    let assets = AssetStack::new(&selection, &project, &config, &bundle);
    let mount = SessionSkillMount::new(catalog.clone(), Arc::clone(&activations), "sess-outline");

    let read_templates = execute_with_skills(
        &project,
        &assets,
        Some(&mount),
        "read_file",
        r#"{"path":"skills/novel-outline-v3/references/templates.md"}"#,
        None,
    );
    assert!(read_templates.ok);
    assert!(!read_templates.result.trim().is_empty());

    let grep_tension = execute_with_skills(
        &project,
        &assets,
        Some(&mount),
        "grep_files",
        r#"{"path":"skills/novel-outline-v3","pattern":"张力","outputMode":"files_with_matches"}"#,
        None,
    );
    assert!(grep_tension.ok);
    let grep_json: Value = serde_json::from_str(&grep_tension.result).unwrap();
    let files: Vec<&str> = grep_json["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(files.contains(&"skills/novel-outline-v3/references/tension_model.md"));

    let write_rejected = execute_with_skills(
        &project,
        &assets,
        Some(&mount),
        "write_file",
        r#"{"path":"skills/novel-outline-v3/references/templates.md","content":"overwrite"}"#,
        None,
    );
    assert!(!write_rejected.ok);
    assert!(write_rejected.result.contains("read-only mount"));

    // CLI validate passes cleanly on the bundled novel-outline-v3 directory.
    let validate = Command::new(vesicle_bin())
        .args([
            "skills",
            "validate",
            host_dir
                .join("skills")
                .join("novel-outline-v3")
                .to_str()
                .expect("utf-8 skill path"),
        ])
        .current_dir(&project)
        .env_remove("VESICLE_PROVIDERS_FILE")
        .env("VESICLE_CONFIG_DIR", &config)
        .output()
        .expect("run vesicle-rust-dev skills validate");
    assert!(validate.status.success());
    assert!(String::from_utf8_lossy(&validate.stdout).contains("OK"));
}

#[tokio::test]
async fn firstparty_skillify_end_to_end_via_rust_host_zero_ts_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let config = tmp.path().join("config");
    let sandbox = tmp.path().join("sandbox");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&config).unwrap();
    fs::create_dir_all(&sandbox).unwrap();

    // Verify default Rust host self-invocation env leaves VESICLE_SELF_ENTRYPOINT unset.
    let default_env = default_self_invocation_env();
    assert!(default_env.iter().any(|(k, _)| k == ENV_SELF_EXECUTABLE));
    assert!(!default_env.iter().any(|(k, _)| k == ENV_SELF_ENTRYPOINT));

    // Verify skill_exec permission boundary (MANUAL/INERTIA ask; MOMENTUM/YOLO auto-allow).
    let class = permission_class_for_tool("run_skill_script");
    assert_eq!(class, PermissionClass::SkillExec);
    assert_eq!(
        evaluate_permission_policy(PermissionMode::Manual, class),
        PermissionPolicyDecision::Ask
    );
    assert_eq!(
        evaluate_permission_policy(PermissionMode::Inertia, class),
        PermissionPolicyDecision::Ask
    );
    assert_eq!(
        evaluate_permission_policy(PermissionMode::Momentum, class),
        PermissionPolicyDecision::Allow
    );
    assert_eq!(
        evaluate_permission_policy(PermissionMode::Yolo, class),
        PermissionPolicyDecision::Allow
    );

    let host_dir = host_assets_dir();
    let fs_opts = bundled_fs_options(&host_dir);
    let catalog_reg = SessionCatalogRegistry::new();
    let activations = ActivationRegistry::new();
    let catalog = catalog_reg.resolve_session_catalog(
        &project,
        &config,
        "etl",
        "sess-skillify",
        None,
        None,
        &fs_opts,
    );

    let mut opts = SkillToolRuntimeOptions::new(&catalog, &activations, "sess-skillify");
    opts.self_invocation_env = rust_self_invocation_env(&vesicle_bin(), Some(&config));
    opts.base_env = Some(isolated_base_env_without_bun(&sandbox));

    // Activate skillify and verify wrapper script source is readable.
    let act = execute_activate_skill("s1", r#"{"name":"skillify"}"#, &opts);
    assert!(act.ok, "activate skillify failed: {}", act.content);
    let wrapper = platform_wrapper("publish_skill");
    let read_wrapper = execute_read_skill_resource(
        "s2",
        &json!({"skill": "skillify", "path": wrapper}).to_string(),
        &opts,
    );
    assert!(read_wrapper.ok);
    assert!(read_wrapper.content.contains("VESICLE_SELF_EXECUTABLE"));

    // Author a valid Unicode draft under tmp/skillify/workflow-alpha/.
    let draft_root = project.join("tmp").join("skillify").join("workflow-alpha");
    fs::create_dir_all(draft_root.join("references")).unwrap();
    fs::create_dir_all(draft_root.join("scripts")).unwrap();
    let draft_skill_md = "---\nname: workflow-alpha\ndescription: \"可复用的章节审校工作流\"\n---\n\n# workflow-alpha\n\n步骤一：校验草稿。\n";
    let draft_ref = "术语表：张力闭合与角色弧线。\n";
    fs::write(draft_root.join("SKILL.md"), draft_skill_md).unwrap();
    fs::write(draft_root.join("references").join("guide.md"), draft_ref).unwrap();
    fs::write(
        draft_root.join("scripts").join("check.sh"),
        "#!/bin/sh\necho ok\n",
    )
    .unwrap();

    // 1. Validate valid draft through wrapper -> vesicle-rust-dev (ZERO bun on PATH!).
    let validated = execute_run_skill_script(
        &project,
        "s3",
        &json!({
            "skill": "skillify",
            "path": wrapper,
            "args": ["validate", "tmp/skillify/workflow-alpha"]
        })
        .to_string(),
        &opts,
    )
    .await;
    assert!(validated.ok, "validate failed:\n{}", validated.content);
    let bin_str = vesicle_bin().to_string_lossy().into_owned();
    let process_event_json = serde_json::to_string(&validated.process_event).unwrap();
    let skill_event_json = serde_json::to_string(&validated.skill_event).unwrap();
    assert!(
        !process_event_json.contains(&bin_str),
        "process_event must not leak executable path: {process_event_json}"
    );
    assert!(
        !skill_event_json.contains(&bin_str),
        "skill_event must not leak executable path: {skill_event_json}"
    );
    let val_json = parse_wrapper_json(&validated.content);
    assert_eq!(val_json["schema"], "vesicle.skill-draft/v1");
    assert_eq!(val_json["operation"], "validate");
    assert_eq!(val_json["ok"], true);
    assert_eq!(val_json["name"], "workflow-alpha");
    assert_eq!(val_json["source"], "tmp/skillify/workflow-alpha");
    assert_eq!(val_json["fileCount"], 3);
    assert_eq!(val_json["draftRetained"], true);
    assert_eq!(val_json["currentSessionCatalogChanged"], false);
    assert_eq!(val_json["catalogRefresh"], "new-session-required");
    let bundle_hash = val_json["bundleSha256"].as_str().unwrap();
    assert_eq!(bundle_hash.len(), 64);
    assert!(val_json["version"].as_str().unwrap().starts_with("sha-"));

    // 2. Invalid draft (frontmatter name mismatch) returns structured bundle-invalid JSON.
    let bad_draft = project.join("tmp").join("skillify").join("bad-draft");
    fs::create_dir_all(&bad_draft).unwrap();
    fs::write(
        bad_draft.join("SKILL.md"),
        "---\nname: Wrong Name\ndescription: \"invalid\"\n---\nbody\n",
    )
    .unwrap();
    let bad_res = execute_run_skill_script(
        &project,
        "s4",
        &json!({
            "skill": "skillify",
            "path": wrapper,
            "args": ["validate", "tmp/skillify/bad-draft"]
        })
        .to_string(),
        &opts,
    )
    .await;
    assert!(!bad_res.ok);
    let bad_json = parse_wrapper_json(&bad_res.content);
    assert_eq!(bad_json["ok"], false);
    assert!(
        bad_json["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "bundle-invalid")
    );

    // 3. Reject wrong draft root and wrong arity.
    let wrong_root = execute_run_skill_script(
        &project,
        "s5",
        &json!({
            "skill": "skillify",
            "path": wrapper,
            "args": ["validate", "workspace/workflow-alpha"]
        })
        .to_string(),
        &opts,
    )
    .await;
    assert!(!wrong_root.ok);
    assert!(
        parse_wrapper_json(&wrong_root.content)["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "invalid-draft-path")
    );

    let wrong_arity = execute_run_skill_script(
        &project,
        "s6",
        &json!({
            "skill": "skillify",
            "path": wrapper,
            "args": ["validate"]
        })
        .to_string(),
        &opts,
    )
    .await;
    assert!(!wrong_arity.ok);
    assert!(wrong_arity.content.contains("Exit code: 2"));

    // 4. Publish create-only to project (.agents/skills/workflow-alpha).
    let pub_proj = execute_run_skill_script(
        &project,
        "s7",
        &json!({
            "skill": "skillify",
            "path": wrapper,
            "args": ["publish", "tmp/skillify/workflow-alpha", "project"]
        })
        .to_string(),
        &opts,
    )
    .await;
    assert!(pub_proj.ok, "publish project failed:\n{}", pub_proj.content);
    let pub_proj_json = parse_wrapper_json(&pub_proj.content);
    assert_eq!(pub_proj_json["ok"], true);
    assert_eq!(pub_proj_json["operation"], "publish");
    assert_eq!(pub_proj_json["target"], "project");
    assert_eq!(
        pub_proj_json["destination"],
        ".agents/skills/workflow-alpha"
    );
    assert_eq!(pub_proj_json["bundleSha256"], bundle_hash);
    assert_eq!(pub_proj_json["draftRetained"], true);

    let published_root = project
        .join(".agents")
        .join("skills")
        .join("workflow-alpha");
    assert_eq!(
        fs::read_to_string(published_root.join("SKILL.md")).unwrap(),
        draft_skill_md
    );
    assert_eq!(
        fs::read_to_string(published_root.join("references").join("guide.md")).unwrap(),
        draft_ref
    );
    assert!(draft_root.join("SKILL.md").is_file());
    assert!(
        fs::read_dir(project.join(".agents").join("skills"))
            .unwrap()
            .filter_map(Result::ok)
            .all(|e| !e.file_name().to_string_lossy().starts_with(".staging-"))
    );

    // 5. Publishing to project a second time fails closed with target-exists (create-only).
    let proj_collision = execute_run_skill_script(
        &project,
        "s8",
        &json!({
            "skill": "skillify",
            "path": wrapper,
            "args": ["publish", "tmp/skillify/workflow-alpha", "project"]
        })
        .to_string(),
        &opts,
    )
    .await;
    assert!(!proj_collision.ok);
    assert!(
        parse_wrapper_json(&proj_collision.content)["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "target-exists")
    );

    // 6. Publish create-only to installed Skill Store inside isolated VESICLE_HOST_CONFIG_DIR.
    let pub_inst = execute_run_skill_script(
        &project,
        "s9",
        &json!({
            "skill": "skillify",
            "path": wrapper,
            "args": ["publish", "tmp/skillify/workflow-alpha", "installed"]
        })
        .to_string(),
        &opts,
    )
    .await;
    assert!(
        pub_inst.ok,
        "publish installed failed:\n{}",
        pub_inst.content
    );
    let pub_inst_json = parse_wrapper_json(&pub_inst.content);
    assert_eq!(pub_inst_json["ok"], true);
    assert_eq!(pub_inst_json["target"], "installed");
    assert!(
        pub_inst_json["destination"]
            .as_str()
            .unwrap()
            .starts_with("installed:workflow-alpha@sha-")
    );
    let active_index = read_active_index(&config).expect("read isolated store index");
    assert!(
        active_index
            .entries
            .iter()
            .any(|entry| entry.name == "workflow-alpha" && entry.enabled)
    );

    // 7. Second installed publication rejects collision even with identical content.
    let inst_collision = execute_run_skill_script(
        &project,
        "s10",
        &json!({
            "skill": "skillify",
            "path": wrapper,
            "args": ["publish", "tmp/skillify/workflow-alpha", "installed"]
        })
        .to_string(),
        &opts,
    )
    .await;
    assert!(!inst_collision.ok);
    assert!(
        parse_wrapper_json(&inst_collision.content)["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "target-exists")
    );

    // 8. Pre-execution SHA-256 drift gate: mutating a copied wrapper fails closed before spawn.
    let copied_host = tmp.path().join("copied-host-assets");
    let copied_skillify = copied_host.join("skills").join("skillify");
    copy_dir_recursive(&host_dir.join("skills").join("skillify"), &copied_skillify);
    let drift_opts = bundled_fs_options(&copied_host);
    let drift_reg = SessionCatalogRegistry::new();
    let drift_act = ActivationRegistry::new();
    let drift_catalog = drift_reg.resolve_session_catalog(
        &project,
        &config,
        "etl",
        "sess-drift",
        None,
        None,
        &drift_opts,
    );
    let mut drift_tool_opts =
        SkillToolRuntimeOptions::new(&drift_catalog, &drift_act, "sess-drift");
    drift_tool_opts.self_invocation_env = rust_self_invocation_env(&vesicle_bin(), Some(&config));
    drift_tool_opts.base_env = Some(isolated_base_env_without_bun(&sandbox));
    assert!(execute_activate_skill("d1", r#"{"name":"skillify"}"#, &drift_tool_opts).ok);

    let wrapper_path = wrapper
        .split('/')
        .fold(copied_skillify, |acc, seg| acc.join(seg));
    let mut tampered = fs::read_to_string(&wrapper_path).unwrap();
    tampered.push_str("\n# tampered after freeze\n");
    fs::write(&wrapper_path, tampered).unwrap();

    let drifted = execute_run_skill_script(
        &project,
        "d2",
        &json!({
            "skill": "skillify",
            "path": wrapper,
            "args": ["validate", "tmp/skillify/workflow-alpha"]
        })
        .to_string(),
        &drift_tool_opts,
    )
    .await;
    assert!(!drifted.ok);
    assert!(drifted.content.contains("changed after catalog discovery"));
    assert!(drifted.process_event.is_none());
}

#[tokio::test]
async fn firstparty_update_config_end_to_end_via_rust_host_zero_ts_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let config = tmp.path().join("config");
    let sandbox = tmp.path().join("sandbox");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&config).unwrap();
    fs::create_dir_all(&sandbox).unwrap();

    // Seed providers.yaml and .env with secrets, comments, bare secret line, and credentialed proxy.
    fs::write(
        config.join("providers.yaml"),
        [
            "default:",
            "  provider: deepseek",
            "  model: deepseek-chat",
            "",
            "providers:",
            "  deepseek:",
            "    protocol: openai-chat-compatible",
            "    baseUrl: https://api.deepseek.com/v1",
            "    apiKeyEnv: DEEPSEEK_API_KEY",
            "    defaultModel: deepseek-chat",
            "    models:",
            "      - deepseek-chat",
            "      - deepseek-reasoner",
            "",
        ]
        .join("\n"),
    )
    .unwrap();
    fs::write(
        config.join(".env"),
        [
            "DEEPSEEK_API_KEY=sk-top-secret-value-999",
            "# OLD_API_KEY=sk-comment-secret-888",
            "# Plain comment without assignment",
            "sk-bare-unparseable-secret-777",
            "EMPTY_SLOT=\"\"",
            "VESICLE_PROVIDER_PROXY=http://alice:secretpass@proxy.example.com:8080",
            "",
        ]
        .join("\n"),
    )
    .unwrap();

    let host_dir = host_assets_dir();
    let fs_opts = bundled_fs_options(&host_dir);
    let catalog_reg = SessionCatalogRegistry::new();
    let activations = ActivationRegistry::new();
    let catalog = catalog_reg
        .resolve_session_catalog(&project, &config, "etl", "sess-cfg", None, None, &fs_opts);

    let mut opts = SkillToolRuntimeOptions::new(&catalog, &activations, "sess-cfg");
    opts.self_invocation_env = rust_self_invocation_env(&vesicle_bin(), Some(&config));
    opts.base_env = Some(isolated_base_env_without_bun(&sandbox));

    let act = execute_activate_skill("u0", r#"{"name":"update-config"}"#, &opts);
    assert!(act.ok, "activate update-config failed: {}", act.content);
    let wrapper = platform_wrapper("update_config");

    let run_cfg = |call_id: &'static str, args: Vec<String>| {
        let project = &project;
        let opts = &opts;
        let wrapper = &wrapper;
        async move {
            execute_run_skill_script(
                project,
                call_id,
                &json!({
                    "skill": "update-config",
                    "path": wrapper,
                    "args": args
                })
                .to_string(),
                opts,
            )
            .await
        }
    };

    // 1. `path` resolves isolated VESICLE_HOST_CONFIG_DIR (not decoy VESICLE_CONFIG_DIR).
    let path_res = run_cfg("u1", vec!["path".into()]).await;
    assert!(path_res.ok, "path failed:\n{}", path_res.content);
    assert_eq!(
        PathBuf::from(extract_wrapper_stdout(&path_res.content)),
        config
    );

    // 2. `show env` redacts all secrets, credentialed proxy, commented assignments, and bare lines.
    let show_env = run_cfg("u2", vec!["show".into(), "env".into()]).await;
    assert!(show_env.ok, "show env failed:\n{}", show_env.content);
    let env_view = extract_wrapper_stdout(&show_env.content);
    assert!(env_view.contains("DEEPSEEK_API_KEY=<set>"));
    assert!(env_view.contains("EMPTY_SLOT=<empty>"));
    assert!(env_view.contains("<comment>"));
    assert!(env_view.contains("# Plain comment without assignment"));
    assert!(env_view.contains("<unparseable-line>"));
    assert!(
        env_view.contains("VESICLE_PROVIDER_PROXY=http://<credentials>@proxy.example.com:8080")
    );
    for forbidden in [
        "sk-top-secret-value-999",
        "sk-comment-secret-888",
        "sk-bare-unparseable-secret-777",
        "alice:secretpass",
        "sk-host-secret-must-not-leak",
    ] {
        assert!(
            !show_env.content.contains(forbidden),
            "secret leaked in show env: {forbidden}"
        );
    }

    // 3. `.env` non-secret slot safety: refuse mutating malformed .env, then clean bare line
    // and test creating empty slot, refusing overwrite of existing secret, proxy guard, and removal.
    let reject_malformed =
        run_cfg("u3a", vec!["env-set-empty".into(), "NEW_SLOT_KEY".into()]).await;
    assert!(!reject_malformed.ok);
    assert!(
        reject_malformed
            .content
            .contains("config.invalid_env_assignment")
    );

    let cleaned_env: String = fs::read_to_string(config.join(".env"))
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with("sk-bare-unparseable-secret"))
        .map(|line| format!("{line}\n"))
        .collect();
    fs::write(config.join(".env"), cleaned_env).unwrap();

    let set_empty = run_cfg("u3", vec!["env-set-empty".into(), "NEW_SLOT_KEY".into()]).await;
    assert!(set_empty.ok, "env-set-empty failed:\n{}", set_empty.content);
    assert_eq!(parse_wrapper_json(&set_empty.content)["ok"], true);
    let env_text = fs::read_to_string(config.join(".env")).unwrap();
    assert!(env_text.contains("NEW_SLOT_KEY=\"\""));
    assert!(env_text.contains("DEEPSEEK_API_KEY=sk-top-secret-value-999"));

    let refuse_overwrite = run_cfg(
        "u4",
        vec!["env-set-empty".into(), "DEEPSEEK_API_KEY".into()],
    )
    .await;
    assert!(!refuse_overwrite.ok);
    assert!(
        fs::read_to_string(config.join(".env"))
            .unwrap()
            .contains("DEEPSEEK_API_KEY=sk-top-secret-value-999")
    );

    let bad_proxy = run_cfg(
        "u5",
        vec![
            "env-set-proxy".into(),
            "http://user:pass@proxy.example.com:8080".into(),
        ],
    )
    .await;
    assert!(!bad_proxy.ok);

    let ok_proxy = run_cfg(
        "u6",
        vec![
            "env-set-proxy".into(),
            "http://clean-proxy.example.com:8080".into(),
        ],
    )
    .await;
    assert!(ok_proxy.ok, "env-set-proxy failed:\n{}", ok_proxy.content);
    assert!(
        fs::read_to_string(config.join(".env"))
            .unwrap()
            .contains("VESICLE_PROVIDER_PROXY=http://clean-proxy.example.com:8080")
    );

    let rm_slot = run_cfg("u7", vec!["env-remove".into(), "NEW_SLOT_KEY".into()]).await;
    assert!(rm_slot.ok, "env-remove failed:\n{}", rm_slot.content);
    assert!(
        !fs::read_to_string(config.join(".env"))
            .unwrap()
            .contains("NEW_SLOT_KEY")
    );

    // 4. Permissions (YOLO rejected; INERTIA + shellExec accepted).
    let reject_yolo = run_cfg(
        "u8",
        vec![
            "set".into(),
            "permissions".into(),
            "defaultMode".into(),
            "YOLO".into(),
        ],
    )
    .await;
    assert!(!reject_yolo.ok);

    let set_mode = run_cfg(
        "u9",
        vec![
            "set".into(),
            "permissions".into(),
            "defaultMode".into(),
            "INERTIA".into(),
        ],
    )
    .await;
    assert!(set_mode.ok, "set defaultMode failed:\n{}", set_mode.content);
    assert_eq!(parse_wrapper_json(&set_mode.content)["ok"], true);

    let set_shell = run_cfg(
        "u10",
        vec![
            "set".into(),
            "permissions".into(),
            "shellExec".into(),
            "true".into(),
        ],
    )
    .await;
    assert!(set_shell.ok, "set shellExec failed:\n{}", set_shell.content);
    let perms_yaml = fs::read_to_string(config.join("permissions.yaml")).unwrap();
    assert!(perms_yaml.contains("defaultMode: INERTIA"));
    assert!(perms_yaml.contains("shellExec: true"));

    // 5. Project preferences set/unset lifecycle (removing last key deletes preferences.yaml).
    let set_theme = run_cfg(
        "u11",
        vec![
            "set".into(),
            "preferences".into(),
            "theme".into(),
            "dark".into(),
        ],
    )
    .await;
    assert!(set_theme.ok, "set theme failed:\n{}", set_theme.content);
    let prefs_file = project.join(".vesicle").join("preferences.yaml");
    assert!(
        fs::read_to_string(&prefs_file)
            .unwrap()
            .contains("theme: dark")
    );
    let unset_theme = run_cfg(
        "u12",
        vec!["unset".into(), "preferences".into(), "theme".into()],
    )
    .await;
    assert!(unset_theme.ok);
    assert_eq!(parse_wrapper_json(&unset_theme.content)["removed"], true);
    assert!(!prefs_file.exists());

    // 6. Settings + Quality validation guard.
    let set_editor = run_cfg(
        "u13",
        vec![
            "set".into(),
            "settings".into(),
            "editor".into(),
            "code".into(),
            "--wait".into(),
        ],
    )
    .await;
    assert!(set_editor.ok, "set editor failed:\n{}", set_editor.content);
    assert!(
        fs::read_to_string(config.join("settings.yaml"))
            .unwrap()
            .contains("editor: code --wait")
    );
    let unset_editor = run_cfg(
        "u14",
        vec!["unset".into(), "settings".into(), "editor".into()],
    )
    .await;
    assert!(unset_editor.ok);
    assert_eq!(parse_wrapper_json(&unset_editor.content)["removed"], true);

    let reject_quality = run_cfg(
        "u15",
        vec![
            "set".into(),
            "quality".into(),
            "mode".into(),
            "observe".into(),
        ],
    )
    .await;
    assert!(!reject_quality.ok);
    let set_quality_off = run_cfg(
        "u16",
        vec!["set".into(), "quality".into(), "mode".into(), "off".into()],
    )
    .await;
    assert!(set_quality_off.ok);

    // 7. Provider & model lifecycle (add-provider -> add-model -> set field -> remove-model -> remove-provider).
    let add_provider_json = json!({
        "id": "custom-gw",
        "protocol": "openai-chat-compatible",
        "baseUrl": "https://api.custom.example/v1",
        "apiKeyEnv": "CUSTOM_GW_API_KEY",
        "models": [{"id": "gw-1"}],
        "defaultModel": "gw-1"
    })
    .to_string();
    let add_prov = run_cfg(
        "u17",
        vec!["add-provider".into(), "--json".into(), add_provider_json],
    )
    .await;
    assert!(add_prov.ok, "add-provider failed:\n{}", add_prov.content);
    assert_eq!(
        parse_wrapper_json(&add_prov.content)["providerId"],
        "custom-gw"
    );
    assert!(
        fs::read_to_string(config.join(".env"))
            .unwrap()
            .contains("CUSTOM_GW_API_KEY=\"\"")
    );

    let add_model_json = json!({
        "id": "gw-2",
        "capabilities": { "streaming": true, "tools": true, "vision": true },
        "limits": { "contextWindow": 128000 }
    })
    .to_string();
    let add_mod = run_cfg(
        "u18",
        vec![
            "add-model".into(),
            "custom-gw".into(),
            "--json".into(),
            add_model_json,
        ],
    )
    .await;
    assert!(add_mod.ok, "add-model failed:\n{}", add_mod.content);
    assert_eq!(parse_wrapper_json(&add_mod.content)["modelId"], "gw-2");

    let set_ua = run_cfg(
        "u19",
        vec![
            "set".into(),
            "providers".into(),
            "providers.custom-gw.userAgent".into(),
            "Prism-Vesicle-Rust".into(),
        ],
    )
    .await;
    assert!(set_ua.ok, "set userAgent failed:\n{}", set_ua.content);

    // Switch default provider to custom-gw, verify remove-provider refuses active default,
    // then switch default back to deepseek before removing model & provider.
    let set_default = run_cfg(
        "u19b",
        vec![
            "set".into(),
            "providers".into(),
            "default.provider".into(),
            "custom-gw".into(),
        ],
    )
    .await;
    assert!(
        set_default.ok,
        "set default.provider failed:\n{}",
        set_default.content
    );
    let refuse_rm_default =
        run_cfg("u19c", vec!["remove-provider".into(), "custom-gw".into()]).await;
    assert!(!refuse_rm_default.ok);

    let restore_default = run_cfg(
        "u19d",
        vec![
            "set".into(),
            "providers".into(),
            "default.provider".into(),
            "deepseek".into(),
        ],
    )
    .await;
    assert!(restore_default.ok);

    let rm_mod = run_cfg(
        "u20",
        vec!["remove-model".into(), "custom-gw".into(), "gw-2".into()],
    )
    .await;
    assert!(rm_mod.ok, "remove-model failed:\n{}", rm_mod.content);

    let rm_prov = run_cfg("u21", vec!["remove-provider".into(), "custom-gw".into()]).await;
    assert!(rm_prov.ok, "remove-provider failed:\n{}", rm_prov.content);

    // 8. MCP lifecycle (secret rejection, bearer slot creation, remove-mcp deletes last-server mcp.yaml).
    let reject_mcp_secret = run_cfg(
        "u22",
        vec![
            "add-mcp".into(),
            "--json".into(),
            json!({
                "name": "Bad Cluster",
                "url": "https://mcp.example.com/mcp",
                "auth": "bearer",
                "secret": "sk-forbidden"
            })
            .to_string(),
        ],
    )
    .await;
    assert!(!reject_mcp_secret.ok);

    let add_mcp = run_cfg(
        "u23",
        vec![
            "add-mcp".into(),
            "--json".into(),
            json!({
                "name": "Research Cluster",
                "url": "https://mcp.example.com/mcp",
                "auth": "bearer",
                "enabledEngines": ["etl", "evaluate"]
            })
            .to_string(),
        ],
    )
    .await;
    assert!(add_mcp.ok, "add-mcp failed:\n{}", add_mcp.content);
    let mcp_json = parse_wrapper_json(&add_mcp.content);
    assert_eq!(mcp_json["serverId"], "research-cluster");
    assert_eq!(
        mcp_json["createdEnvKeys"],
        json!(["MCP_RESEARCH_CLUSTER_TOKEN"])
    );
    assert!(
        fs::read_to_string(config.join("mcp.yaml"))
            .unwrap()
            .contains("Authorization: \"Bearer ${MCP_RESEARCH_CLUSTER_TOKEN}\"")
    );

    // 9. Validate all 7 config files through wrapper -> vesicle-rust-dev config validate.
    let validated = run_cfg("u24", vec!["validate".into()]).await;
    assert!(validated.ok, "validate failed:\n{}", validated.content);
    let val_json = parse_wrapper_json(&validated.content);
    assert_eq!(val_json["ok"], true);
    assert_eq!(
        PathBuf::from(val_json["configDir"].as_str().unwrap()),
        config
    );
    assert_eq!(val_json["results"].as_array().unwrap().len(), 7);

    // Remove last MCP server -> deletes mcp.yaml while retaining .env slot.
    let rm_mcp = run_cfg("u25", vec!["remove-mcp".into(), "research-cluster".into()]).await;
    assert!(rm_mcp.ok, "remove-mcp failed:\n{}", rm_mcp.content);
    assert_eq!(parse_wrapper_json(&rm_mcp.content)["removedFile"], true);
    assert!(!config.join("mcp.yaml").exists());
    assert!(
        fs::read_to_string(config.join(".env"))
            .unwrap()
            .contains("MCP_RESEARCH_CLUSTER_TOKEN=\"\"")
    );

    // 10. Direct invocation of wrappers without VESICLE_SELF_EXECUTABLE must fail closed with JSON (never guess PATH).
    #[cfg(unix)]
    {
        for (script, args) in [
            (
                host_dir
                    .join("skills")
                    .join("update-config")
                    .join("scripts")
                    .join("update_config.sh"),
                vec!["path"],
            ),
            (
                host_dir
                    .join("skills")
                    .join("skillify")
                    .join("scripts")
                    .join("publish_skill.sh"),
                vec!["validate", "tmp/skillify/bad\"name"],
            ),
        ] {
            let out = Command::new("/bin/sh")
                .arg(&script)
                .args(&args)
                .current_dir(&project)
                .env_remove(ENV_SELF_EXECUTABLE)
                .env_remove(ENV_SELF_ENTRYPOINT)
                .output()
                .expect("run wrapper without self-invocation");
            assert_eq!(out.status.code(), Some(1));
            let parsed: Value = serde_json::from_slice(&out.stdout)
                .expect("unconfigured wrapper must emit valid JSON");
            assert_eq!(parsed["ok"], false);
        }
    }

    #[cfg(windows)]
    {
        let pwsh_on_path = env::var_os("PATH").and_then(|paths| {
            env::split_paths(&paths)
                .map(|dir| dir.join("pwsh.exe"))
                .find(|candidate| candidate.is_file())
        });
        let ps_exe = pwsh_on_path
            .or_else(|| {
                [
                    PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe"),
                    PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
                ]
                .into_iter()
                .find(|p| p.is_file())
            })
            .unwrap_or_else(|| PathBuf::from("powershell.exe"));

        for (script, args) in [
            (
                host_dir
                    .join("skills")
                    .join("update-config")
                    .join("scripts")
                    .join("update_config.ps1"),
                vec!["path"],
            ),
            (
                host_dir
                    .join("skills")
                    .join("skillify")
                    .join("scripts")
                    .join("publish_skill.ps1"),
                vec!["validate", "tmp/skillify/bad-name"],
            ),
        ] {
            let out = Command::new(&ps_exe)
                .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-File"])
                .arg(&script)
                .args(&args)
                .current_dir(&project)
                .env_remove(ENV_SELF_EXECUTABLE)
                .env_remove(ENV_SELF_ENTRYPOINT)
                .output()
                .expect("run ps1 wrapper without self-invocation");
            assert_eq!(out.status.code(), Some(1));
            let body = out
                .stdout
                .strip_prefix(&[0xef, 0xbb, 0xbf])
                .unwrap_or(&out.stdout);
            let parsed: Value = serde_json::from_slice(body)
                .expect("unconfigured ps1 wrapper must emit valid JSON");
            assert_eq!(parsed["ok"], false);
        }
    }
}
