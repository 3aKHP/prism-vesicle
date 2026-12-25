use std::{fs, path::PathBuf};

use tempfile::tempdir;
use vesicle_harness::{EngineProfile, QualityMode};
use vesicle_permissions::PermissionMode;
use vesicle_session::{SessionStore, SnapshotOptions, load_session_snapshot};
use vesicle_stage::{
    SegmentKind, StageNormalRenderPart, StartStageSessionOptions, inspect_stage_session,
    list_stage_card_paths, normal_stage_markdown_segments, normal_stage_render_parts,
    parse_stage_message_content, split_message_comment_segments, stage_source_drift,
    start_stage_session, validate_stage_invariants, validate_stage_packet,
};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rust/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

const CHARACTER_CARD: &str = "\
---
name: Lin
archetype: Watcher
---

## World Context
Old coastal railway station in rain.
";

const SCENARIO_CARD: &str = "\
---
scenario_name: Last Train
world_state: rainy
beat_map:
  - opening
---

雨落在空站台上，灯牌在积水里晃动。

<!--
Scene Premise: Lin waits for a message that may never arrive.
-->
";

#[test]
fn freezes_module_a_b_detects_drift_and_enforces_zero_tools_and_zero_stop_gates() {
    let dir = tempdir().unwrap();
    let user_cfg = dir.path().join("user-cfg");
    fs::create_dir_all(&user_cfg).unwrap();
    fs::create_dir_all(dir.path().join("workspace")).unwrap();
    fs::create_dir_all(dir.path().join("tmp")).unwrap();
    fs::write(dir.path().join("workspace/character.md"), CHARACTER_CARD).unwrap();
    fs::write(dir.path().join("workspace/scenario.md"), SCENARIO_CARD).unwrap();
    fs::write(dir.path().join("tmp/scratch-card.md"), CHARACTER_CARD).unwrap();

    // Scratch tmp/ must be excluded from card listing and rejected at bootstrap.
    let listed = list_stage_card_paths(dir.path()).unwrap();
    assert_eq!(
        listed,
        vec![
            "workspace/character.md".to_owned(),
            "workspace/scenario.md".to_owned(),
        ]
    );

    let bundle = repo_root();
    let scratch_err = start_stage_session(&StartStageSessionOptions {
        root_dir: dir.path(),
        user_config_dir: &user_cfg,
        bundle_root: &bundle,
        character_path: "tmp/scratch-card.md",
        scenario_path: "workspace/scenario.md",
        provider: "openai-chat-compatible",
        provider_id: "fixture",
        model: "fixture-model",
        permission_mode: PermissionMode::Momentum,
        reasoning_tier: None,
        session_id: Some("stage-scratch-rejected"),
    })
    .unwrap_err();
    assert_eq!(scratch_err.code, "stage.disallowed_root");

    let escape_err = start_stage_session(&StartStageSessionOptions {
        root_dir: dir.path(),
        user_config_dir: &user_cfg,
        bundle_root: &bundle,
        character_path: "../outside.md",
        scenario_path: "workspace/scenario.md",
        provider: "openai-chat-compatible",
        provider_id: "fixture",
        model: "fixture-model",
        permission_mode: PermissionMode::Momentum,
        reasoning_tier: None,
        session_id: Some("stage-escape-rejected"),
    })
    .unwrap_err();
    assert_eq!(escape_err.code, "stage.path_escape");

    // Valid bootstrap freezes raw cards with SHA-256 and zero tools / zero stopGates.
    let started = start_stage_session(&StartStageSessionOptions {
        root_dir: dir.path(),
        user_config_dir: &user_cfg,
        bundle_root: &bundle,
        character_path: "workspace/character.md",
        scenario_path: "workspace/scenario.md",
        provider: "openai-chat-compatible",
        provider_id: "fixture",
        model: "fixture-model",
        permission_mode: PermissionMode::Momentum,
        reasoning_tier: None,
        session_id: Some("stage-frozen-1"),
    })
    .unwrap();

    assert!(started.tools.is_empty());
    assert!(started.stop_gates.is_empty());
    assert_eq!(started.quality_mode, "observe");
    assert!(started.warnings.is_empty());
    assert!(
        started
            .system_prompt
            .contains("CHARACTER CONTEXT (HOST-INJECTED, RAW)")
    );
    assert!(started.system_prompt.contains(CHARACTER_CARD));
    assert!(started.opening.contains("雨落在空站台上"));
    assert!(started.opening.contains("Scene Premise"));
    assert_eq!(started.bootstrap.context_version, "stage-context/v2");
    assert_eq!(started.bootstrap.character.sha256.len(), 64);

    let snapshot =
        load_session_snapshot(dir.path(), "stage-frozen-1", SnapshotOptions::default()).unwrap();
    assert_eq!(snapshot["engine"], "stage");
    assert!(
        snapshot["assets"]["sha256"]
            .as_str()
            .is_some_and(|s| s.len() == 64)
    );
    assert!(
        snapshot["assets"]["files"]
            .as_array()
            .is_some_and(|f| !f.is_empty())
    );
    assert_eq!(snapshot["messages"][0]["kind"], "stage-bootstrap-opening");
    assert_eq!(snapshot["messages"][0]["content"], started.opening);

    // No drift immediately after bootstrap.
    let inspected_clean = inspect_stage_session(dir.path(), "stage-frozen-1").unwrap();
    assert!(inspected_clean.drifted_sources.is_empty());
    assert!(inspected_clean.invariants_ok);

    // Modifying Module A on disk is detected as drift without altering frozen context.
    fs::write(
        dir.path().join("workspace/character.md"),
        format!("{CHARACTER_CARD}\nEdited later.\n"),
    )
    .unwrap();
    assert_eq!(
        stage_source_drift(dir.path(), &started.bootstrap),
        vec!["workspace/character.md".to_owned()]
    );
    let inspected_drifted = inspect_stage_session(dir.path(), "stage-frozen-1").unwrap();
    assert_eq!(
        inspected_drifted.drifted_sources,
        vec!["workspace/character.md".to_owned()]
    );
    assert_eq!(
        inspected_drifted.bootstrap.character.sha256,
        started.bootstrap.character.sha256
    );
}

#[test]
fn emits_bounded_compatibility_warnings_and_rejects_non_empty_stage_tools_or_gates() {
    let dir = tempdir().unwrap();
    let user_cfg = dir.path().join("user-cfg");
    fs::create_dir_all(&user_cfg).unwrap();
    fs::create_dir_all(dir.path().join("workspace")).unwrap();
    fs::write(dir.path().join("workspace/empty.md"), "").unwrap();
    fs::write(
        dir.path().join("workspace/unclosed.md"),
        "No frontmatter\n<!-- unclosed logic comment",
    )
    .unwrap();

    let bundle = repo_root();
    let started = start_stage_session(&StartStageSessionOptions {
        root_dir: dir.path(),
        user_config_dir: &user_cfg,
        bundle_root: &bundle,
        character_path: "workspace/empty.md",
        scenario_path: "workspace/unclosed.md",
        provider: "openai-chat-compatible",
        provider_id: "fixture",
        model: "fixture-model",
        permission_mode: PermissionMode::Momentum,
        reasoning_tier: None,
        session_id: Some("stage-warnings"),
    })
    .unwrap();
    // Bounded at most 3 warnings even when >3 compatibility notices apply.
    assert_eq!(started.warnings.len(), 3);
    assert!(started.warnings[0].contains("empty Stage input"));
    // Unclosed HTML comment stays visible in opening unchanged.
    assert!(started.opening.contains("<!-- unclosed logic comment"));

    // Stage profile invariant checker rejects any non-empty tools, stopGates, or rewrite mode.
    let bad_tools = EngineProfile {
        id: "stage".into(),
        display_name: "Stage".into(),
        protocol_version: "10.0".into(),
        system_prompt: vec!["assets/prompts/stage.md".into()],
        default_tools: vec!["read_file".into()],
        validators: vec!["runtime-packet".into()],
        stop_gates: vec![],
        state_roots: vec![],
    };
    assert_eq!(
        validate_stage_invariants(&bad_tools, QualityMode::Observe)
            .unwrap_err()
            .code,
        "stage.invalid_profile"
    );

    let bad_gates = EngineProfile {
        default_tools: vec![],
        stop_gates: vec!["phase_1".into()],
        ..bad_tools
    };
    assert_eq!(
        validate_stage_invariants(&bad_gates, QualityMode::Observe)
            .unwrap_err()
            .code,
        "stage.invalid_profile"
    );

    let good_profile = EngineProfile {
        stop_gates: vec![],
        ..bad_gates
    };
    assert_eq!(
        validate_stage_invariants(&good_profile, QualityMode::Rewrite)
            .unwrap_err()
            .code,
        "stage.invalid_quality_mode"
    );
    assert!(validate_stage_invariants(&good_profile, QualityMode::Observe).is_ok());
}

#[test]
fn stage_three_part_packet_renders_prose_first_and_preserves_code_and_unclosed_comments() {
    let packet = "\
<!--
[!Neural Chain]
Perception: Rain slicks the platform tiles.
Instinct: Keep distance from the platform edge.
State: Damp coat, steady breath.
Strategy: Wait quietly for the signal light.
-->

【Status】
[Space-Time] Platform 3, 23:10
[Physical] Damp coat
[Psychology] Guarded
[Beat] Waiting
[Impression] Quiet resolve

她把伞收起来，站台灯在积水里拉出一道细长的光。";

    let validation = validate_stage_packet(packet);
    assert!(validation.ok, "errors: {:?}", validation.errors);

    let parsed = parse_stage_message_content(packet, "m1", false);
    assert!(parsed.has_neural_chain);
    let hud = parsed.hud.as_ref().expect("parsed 6-row HUD");
    assert_eq!(hud.summary, "Status: Waiting | Guarded");

    // Normal player view shows ONLY the prose; Neural Chain and HUD are concealed,
    // while anchor preserves segment identity for source-view toggle.
    let visible = normal_stage_markdown_segments(&parsed);
    assert_eq!(visible.len(), 1);
    assert_eq!(
        visible[0].raw,
        "她把伞收起来，站台灯在积水里拉出一道细长的光。"
    );

    let parts = normal_stage_render_parts(&parsed);
    assert!(matches!(parts[0], StageNormalRenderPart::Anchor { .. }));
    assert!(matches!(parts[1], StageNormalRenderPart::Markdown { .. }));

    // Comments inside fenced code / inline code and unclosed comments stay literal markdown.
    let literal = "```html\n<!-- inside fence -->\n```\nInline `<!-- inline -->` and <!-- unclosed";
    let segments = split_message_comment_segments(literal, "m2");
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0].kind, SegmentKind::Markdown);
    assert_eq!(segments[0].raw, literal);
}

#[test]
fn inspect_stage_session_fails_closed_on_missing_effective_model_tools_and_rejects_symlinks() {
    let dir = tempdir().unwrap();
    let user_cfg = dir.path().join("user-cfg");
    fs::create_dir_all(&user_cfg).unwrap();
    fs::create_dir_all(dir.path().join("workspace")).unwrap();

    // Missing `effectiveModelTools` in persisted Stage profile must report `invariants_ok == false`.
    let session = SessionStore::create(dir.path(), "stage-missing-effective").unwrap();
    session
        .append(serde_json::json!({
            "role": "system",
            "content": "sys",
            "metadata": {
                "engine": "stage",
                "profile": {
                    "tools": [],
                    "stopGates": [],
                },
                "stageBootstrap": {
                    "schema": "prism-stage-bootstrap/v1",
                    "contextVersion": "stage-context/v2",
                    "character": { "path": "workspace/character.md", "sha256": "a".repeat(64) },
                    "scenario": { "path": "workspace/scenario.md", "sha256": "b".repeat(64) },
                    "renderedCharacterContext": "char",
                    "renderedOpening": "open",
                }
            }
        }))
        .unwrap();
    let inspected = inspect_stage_session(dir.path(), "stage-missing-effective").unwrap();
    assert!(!inspected.invariants_ok);

    #[cfg(unix)]
    {
        let outside = dir.path().join("secret.md");
        fs::write(&outside, CHARACTER_CARD).unwrap();
        std::os::unix::fs::symlink(&outside, dir.path().join("workspace/symlink_char.md")).unwrap();
        fs::write(dir.path().join("workspace/real_scen.md"), SCENARIO_CARD).unwrap();

        let bundle = repo_root();
        let err = start_stage_session(&StartStageSessionOptions {
            root_dir: dir.path(),
            user_config_dir: &user_cfg,
            bundle_root: &bundle,
            character_path: "workspace/symlink_char.md",
            scenario_path: "workspace/real_scen.md",
            provider: "openai-chat-compatible",
            provider_id: "fixture",
            model: "fixture-model",
            permission_mode: PermissionMode::Momentum,
            reasoning_tier: None,
            session_id: Some("stage-symlink-rejected"),
        })
        .unwrap_err();
        assert_eq!(err.code, "stage.symlink_rejected");

        // Replacing a previously frozen regular file with a symlink reports drift!
        fs::write(dir.path().join("workspace/real_char.md"), CHARACTER_CARD).unwrap();
        let started = start_stage_session(&StartStageSessionOptions {
            root_dir: dir.path(),
            user_config_dir: &user_cfg,
            bundle_root: &bundle,
            character_path: "workspace/real_char.md",
            scenario_path: "workspace/real_scen.md",
            provider: "openai-chat-compatible",
            provider_id: "fixture",
            model: "fixture-model",
            permission_mode: PermissionMode::Momentum,
            reasoning_tier: None,
            session_id: Some("stage-symlink-drift"),
        })
        .unwrap();
        fs::remove_file(dir.path().join("workspace/real_char.md")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.path().join("workspace/real_char.md")).unwrap();
        assert_eq!(
            stage_source_drift(dir.path(), &started.bootstrap),
            vec!["workspace/real_char.md".to_owned()]
        );
    }
}
