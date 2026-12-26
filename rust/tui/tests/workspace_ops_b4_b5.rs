use std::{
    collections::BTreeMap,
    fs,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{buffer::Buffer, layout::Rect};
use tempfile::TempDir;
use vesicle_i18n::Locale;
use vesicle_tui::{
    format::display_width,
    theme::DARK_PALETTE,
    workspace_ops::{
        DialogStatusInput, DirtyGateChoice, EditorLaunchError, EditorLauncher, EditorPlatform,
        EditorSource, EditorStatusInput, ExternalDiskState, ExternalEditorHandoffOutcome,
        ExternalEditorHooks, ExternalEditorKeyOutcome, ExternalEditorOwner,
        ExternalEditorRequestOutcome, FileIdentity, FileOpDialog, FileOpError, FileOpKeyOutcome,
        FileOpOutcome, FileOperationOwner, FindingsStatusInput, InputBarStatusInput,
        MAX_EXTERNAL_RELOAD_BYTES, OpsBarKind, OverwriteOp, ResolvedEditor, StatusTone,
        TreeStatusInput, ValidationKeyOutcome, ValidationPanelState, ValidationSeverity,
        ValidationVerdict, ViewerStatusInput, copy_entry, create_directory, create_file,
        dialog_status, editor_status, entry_exists, find_finding_line, findings_status,
        format_dirty_gate_bar, input_bar_status, is_validation_eligible_path, locate_finding,
        move_entry, parse_settings_editor, render_dirty_gate_bar, render_file_op_bar,
        render_validation_panel, resolve_editor_command, resolve_editor_command_with_probe,
        run_validation, split_command_line, trash_entry, trash_entry_with_timestamp, tree_status,
        validate_project_relative_path, viewer_status,
    },
};

fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Press)
}

fn release(code: KeyCode) -> KeyEvent {
    KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Release)
}

fn buffer_row_text(buf: &Buffer, row: u16) -> String {
    let width = buf.area.width;
    let mut out = String::new();
    for x in 0..width {
        out.push_str(buf[(x, row)].symbol());
    }
    out.trim_end().to_owned()
}

fn setup_project() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    fs::create_dir_all(dir.path().join("workspace/cards")).expect("mkdir workspace/cards");
    fs::write(dir.path().join("notes.txt"), "hello\n").expect("write notes.txt");
    fs::write(dir.path().join("workspace/cards/mira.md"), "# Mira\n").expect("write mira.md");
    dir
}

const VALID_CHARACTER_CARD: &str = "\
---
name: Mira
archetype: voyager
age_gender: \"30\"
inventory: compass
---
## Visual Cortex
Clear gaze and weathered coat.
## Biography
Born by the harbor.
## Cognitive Stack
Analytical under pressure.
## Instinct Protocol
Checks exits first.
## Persona Topology
### Invariant Axes
- Loyal to crew
- Refuses reckless bets
### Variant Axes
- Softens toward trust under sustained kindness
- Tightens control during storms
- Opens up around old charts
### Boundary Conditions
- Hard limit: never abandons a stranded traveler
## Narrative Engine
Drives toward the uncharted reef.
## World Context
Coastal archipelago in late autumn.
";

const VALID_SCENARIO_CARD: &str = "\
---
scenario_name: Storm Harbor
tags:
  - maritime
  - tension
world_state: \"Fog rolls over the breakwaters at dusk.\"
beat_map:
  - label: Arrival
    tension_target: 35
    variant_config: calm-watch
    pivot_condition: lantern flickers
  - label: Confrontation
    tension_target: 75
    variant_config: sharp-exchange
    pivot_condition: harbor bell rings
  - label: Recoil
    tension_target: 45
    variant_config: wary-truce
    pivot_condition: tide recedes
---
The pier lamps hiss in the salt spray as the ferry eases against the pilings.

<!--
## Scene Premise
A late ferry brings an unexpected passenger to Storm Harbor.
## Neural State
Alertness elevated, defensive posture poised to de-escalate.
## User Role
Harbor master deciding whether to open the customs gate.
-->
";

// ===========================================================================
// 1. B4 File Management
// ===========================================================================

#[test]
fn b4_path_guard_rejects_escapes_absolute_windows_unc_and_nul() {
    let dir = setup_project();
    let root = dir.path();

    for bad in [
        "",
        ".",
        "../outside.txt",
        "workspace/../../outside.txt",
        "/etc/passwd",
        "//server/share/file.md",
        r"\\server\share\file.md",
        "C:/Windows/win.ini",
        r"c:\users\test.md",
        "C:relative.md",
        "notes\0.txt",
    ] {
        assert!(
            validate_project_relative_path(root, bad).is_err(),
            "path guard should reject {bad:?}"
        );
        assert!(create_file(root, bad).is_err());
        assert!(create_directory(root, bad).is_err());
        assert!(trash_entry(root, bad).is_err());
    }
}

#[test]
fn b4_create_file_and_dir_refuse_conflicts_and_create_parents() {
    let dir = setup_project();
    let root = dir.path();

    let created = create_file(root, "a/b/c/deep.txt").expect("create nested file");
    assert_eq!(
        created,
        FileOpOutcome::CreatedFile {
            path: "a/b/c/deep.txt".into()
        }
    );
    assert_eq!(fs::read_to_string(root.join("a/b/c/deep.txt")).unwrap(), "");

    let conflict = create_file(root, "notes.txt").unwrap_err();
    assert!(matches!(conflict, FileOpError::AlreadyExists(_)));
    assert_eq!(
        fs::read_to_string(root.join("notes.txt")).unwrap(),
        "hello\n"
    );

    let created_dir = create_directory(root, "novels/vol1").expect("create nested dir");
    assert_eq!(
        created_dir,
        FileOpOutcome::CreatedDirectory {
            path: "novels/vol1".into()
        }
    );
    assert!(root.join("novels/vol1").is_dir());

    let dir_conflict = create_directory(root, "workspace").unwrap_err();
    assert!(matches!(dir_conflict, FileOpError::AlreadyExists(_)));
}

#[test]
fn b4_move_copy_overwrite_directory_refusal_and_self_copy_guard() {
    let dir = setup_project();
    let root = dir.path();

    fs::write(root.join("other.txt"), "old\n").unwrap();

    // Move without overwrite refuses existing file; with overwrite replaces it and returns Moved.
    assert!(matches!(
        move_entry(root, "notes.txt", "other.txt", false),
        Err(FileOpError::AlreadyExists(_))
    ));
    let moved = move_entry(root, "notes.txt", "other.txt", true).expect("confirmed overwrite move");
    assert_eq!(
        moved,
        FileOpOutcome::Moved {
            from: "notes.txt".into(),
            to: "other.txt".into()
        }
    );
    assert!(!entry_exists(root, "notes.txt").unwrap());
    assert_eq!(
        fs::read_to_string(root.join("other.txt")).unwrap(),
        "hello\n"
    );

    // Moving onto an existing directory is ALWAYS refused even with overwrite = true.
    assert!(matches!(
        move_entry(root, "other.txt", "workspace/cards", true),
        Err(FileOpError::TargetIsDirectory(_))
    ));
    assert!(root.join("workspace/cards/mira.md").is_file());

    // Moving a directory into itself is refused.
    assert!(matches!(
        move_entry(root, "workspace/cards", "workspace/cards/nested", false),
        Err(FileOpError::CannotMoveIntoSelf { .. })
    ));

    // Recursive directory copy duplicates contents and leaves source intact.
    let copied =
        copy_entry(root, "workspace/cards", "workspace/cards-copy", false).expect("recursive copy");
    assert_eq!(
        copied,
        FileOpOutcome::Copied {
            from: "workspace/cards".into(),
            to: "workspace/cards-copy".into()
        }
    );
    assert_eq!(
        fs::read_to_string(root.join("workspace/cards/mira.md")).unwrap(),
        "# Mira\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("workspace/cards-copy/mira.md")).unwrap(),
        "# Mira\n"
    );

    // Self-copy is strictly refused.
    assert!(matches!(
        copy_entry(root, "workspace/cards", "workspace/cards/sub", false),
        Err(FileOpError::CannotCopyIntoSelf { .. })
    ));
    assert!(!root.join("workspace/cards/sub").exists());
}

#[test]
fn b4_trash_entry_collision_suffixing_empty_dir_guard_and_failure_reporting() {
    let dir = setup_project();
    let root = dir.path();

    // Non-empty directory is refused without touching its contents.
    let non_empty = trash_entry(root, "workspace/cards").unwrap_err();
    assert!(matches!(non_empty, FileOpError::DirectoryNotEmpty(_)));
    assert!(root.join("workspace/cards/mira.md").is_file());

    // Empty directory is moved into .vesicle/trash/.
    fs::create_dir(root.join("empty_dir")).unwrap();
    let trashed_dir = trash_entry_with_timestamp(root, "empty_dir", "20261226-120000").unwrap();
    assert_eq!(
        trashed_dir,
        FileOpOutcome::Trashed {
            path: "empty_dir".into(),
            trash_path: ".vesicle/trash/20261226-120000-empty_dir".into(),
        }
    );
    assert!(!root.join("empty_dir").exists());
    assert!(
        root.join(".vesicle/trash/20261226-120000-empty_dir")
            .is_dir()
    );

    // Same-timestamp collisions allocate unique -1, -2 suffixes instead of clobbering.
    fs::write(root.join("dup.txt"), "first").unwrap();
    let t1 = trash_entry_with_timestamp(root, "dup.txt", "20261226-120000").unwrap();
    assert_eq!(
        t1,
        FileOpOutcome::Trashed {
            path: "dup.txt".into(),
            trash_path: ".vesicle/trash/20261226-120000-dup.txt".into(),
        }
    );

    fs::write(root.join("dup.txt"), "second").unwrap();
    let t2 = trash_entry_with_timestamp(root, "dup.txt", "20261226-120000").unwrap();
    assert_eq!(
        t2,
        FileOpOutcome::Trashed {
            path: "dup.txt".into(),
            trash_path: ".vesicle/trash/20261226-120000-dup.txt-1".into(),
        }
    );
    assert_eq!(
        fs::read_to_string(root.join(".vesicle/trash/20261226-120000-dup.txt")).unwrap(),
        "first"
    );
    assert_eq!(
        fs::read_to_string(root.join(".vesicle/trash/20261226-120000-dup.txt-1")).unwrap(),
        "second"
    );

    // Trash failure when .vesicle/trash is obstructed by a regular file surfaces an actionable error.
    let blocked = TempDir::new().unwrap();
    fs::create_dir_all(blocked.path().join(".vesicle")).unwrap();
    fs::write(blocked.path().join(".vesicle/trash"), "not-a-dir").unwrap();
    fs::write(blocked.path().join("keep.txt"), "important").unwrap();
    let err = trash_entry(blocked.path(), "keep.txt").unwrap_err();
    assert!(matches!(err, FileOpError::Io { .. }));
    assert!(blocked.path().join("keep.txt").is_file());
}

#[cfg(unix)]
#[test]
fn b4_rejects_symlinks_on_target_mutation_and_recursive_copy() {
    use std::os::unix::fs::symlink;

    let dir = setup_project();
    let root = dir.path();
    let outside = TempDir::new().unwrap();
    fs::write(outside.path().join("secret.txt"), "outside").unwrap();

    symlink(outside.path(), root.join("link_dir")).unwrap();
    symlink(outside.path().join("secret.txt"), root.join("link_file")).unwrap();
    symlink(
        outside.path().join("secret.txt"),
        root.join("workspace/cards/escape_link"),
    )
    .unwrap();

    assert!(matches!(
        create_file(root, "link_dir/pwn.txt"),
        Err(FileOpError::SymlinkRejected(_))
    ));
    // Symlinked-ancestor probe leak guard (S1): entry_exists, exec_move, exec_copy must reject
    // symlinked ancestors directly without probing outside root or raising OpsOverwrite.
    assert!(matches!(
        entry_exists(root, "link_dir/secret.txt"),
        Err(FileOpError::SymlinkRejected(_))
    ));
    let mut owner = FileOperationOwner::new(root);
    assert!(matches!(
        owner.exec_move("notes.txt", "link_dir/secret.txt", false),
        FileOpKeyOutcome::Error(_)
    ));
    assert!(owner.dialog().is_none());
    assert!(matches!(
        owner.exec_copy("notes.txt", "link_dir/secret.txt", false),
        FileOpKeyOutcome::Error(_)
    ));
    assert!(owner.dialog().is_none());

    assert!(matches!(
        trash_entry(root, "link_file"),
        Err(FileOpError::SymlinkRejected(_))
    ));
    assert!(matches!(
        copy_entry(root, "workspace/cards", "workspace/copied", false),
        Err(FileOpError::SymlinkRejected(_))
    ));
    // Pre-flight rejection guarantees no partial copied directory was created.
    assert!(!root.join("workspace/copied").exists());
}

#[test]
fn b4_same_entry_rename_preserves_data_and_copy_rejects_same_entry() {
    let dir = setup_project();
    let root = dir.path();

    #[cfg(unix)]
    let alias = {
        fs::hard_link(root.join("notes.txt"), root.join("notes_alias.txt")).unwrap();
        "notes_alias.txt"
    };
    #[cfg(windows)]
    let alias = "NOTES.txt";

    // Copying onto the same underlying entry is refused (prevents self-truncation).
    assert!(matches!(
        copy_entry(root, "notes.txt", alias, true),
        Err(FileOpError::SameSourceAndTarget(_))
    ));
    assert_eq!(
        fs::read_to_string(root.join("notes.txt")).unwrap(),
        "hello\n"
    );

    // Moving onto the same underlying entry (hard link on Unix, case-only rename on Windows)
    // skips OpsOverwrite in FileOperationOwner and preserves file contents without remove_file loss.
    let mut owner = FileOperationOwner::new(root);
    let outcome = owner.exec_move("notes.txt", alias, false);
    assert_eq!(
        outcome,
        FileOpKeyOutcome::Committed(FileOpOutcome::Moved {
            from: "notes.txt".into(),
            to: alias.into(),
        })
    );
    assert!(owner.dialog().is_none());
    assert_eq!(fs::read_to_string(root.join(alias)).unwrap(), "hello\n");
}

#[test]
fn b4_owner_state_machine_confirms_windows_release_safety_and_render() {
    let dir = setup_project();
    let root = dir.path();
    fs::write(root.join("workspace/cards/target.md"), "existing").unwrap();

    let mut owner = FileOperationOwner::new(root);

    // Windows KeyEventKind::Release MUST be ignored on shortcuts and modals.
    assert_eq!(
        owner.handle_tree_shortcut(
            release(KeyCode::Char('a')),
            Some("workspace/cards/mira.md"),
            false
        ),
        FileOpKeyOutcome::Ignored
    );
    assert!(!owner.is_modal_active());

    // Open move ops bar via F2 (TS parity alongside 'm'), cancel, then open via 'm'.
    assert_eq!(
        owner.handle_tree_shortcut(press(KeyCode::F(2)), Some("workspace/cards/mira.md"), false),
        FileOpKeyOutcome::Consumed
    );
    assert_eq!(owner.ops_bar().unwrap().kind, OpsBarKind::Move);
    assert_eq!(
        owner.handle_key(press(KeyCode::Esc)),
        FileOpKeyOutcome::Cancelled
    );

    assert_eq!(
        owner.handle_tree_shortcut(
            press(KeyCode::Char('m')),
            Some("workspace/cards/mira.md"),
            false
        ),
        FileOpKeyOutcome::Consumed
    );
    assert_eq!(owner.ops_bar().unwrap().kind, OpsBarKind::Move);
    assert_eq!(owner.ops_bar().unwrap().draft, "workspace/cards/");

    for ch in "target.md".chars() {
        assert_eq!(
            owner.handle_key(release(KeyCode::Char(ch))),
            FileOpKeyOutcome::Ignored
        );
        assert_eq!(
            owner.handle_key(press(KeyCode::Char(ch))),
            FileOpKeyOutcome::Consumed
        );
    }

    // Render active ops bar at 80 cols and verify width bound + cursor visibility.
    let mut bar_buf = Buffer::empty(Rect::new(0, 0, 80, 1));
    render_file_op_bar(Rect::new(0, 0, 80, 1), &mut bar_buf, &owner, &DARK_PALETTE);
    let rendered_bar = buffer_row_text(&bar_buf, 0);
    assert!(display_width(&rendered_bar) <= 80);
    assert!(rendered_bar.contains('▌'));

    let raised = owner.handle_key(press(KeyCode::Enter));
    assert_eq!(
        raised,
        FileOpKeyOutcome::DialogRaised(FileOpDialog::OpsOverwrite {
            op: OverwriteOp::Move,
            source: "workspace/cards/mira.md".into(),
            target: "workspace/cards/target.md".into(),
        })
    );

    // Unrecognized key keeps OpsOverwrite modal open (TS controller.ts parity);
    // Release 'o' is ignored; Press 'o' commits Moved outcome for B3 buffer rekey.
    assert_eq!(
        owner.handle_key(press(KeyCode::Char('x'))),
        FileOpKeyOutcome::Consumed
    );
    assert!(owner.dialog().is_some());
    assert_eq!(
        owner.handle_key(release(KeyCode::Char('o'))),
        FileOpKeyOutcome::Ignored
    );
    assert!(owner.dialog().is_some());

    let committed = owner.handle_key(press(KeyCode::Char('o')));
    assert_eq!(
        committed,
        FileOpKeyOutcome::Committed(FileOpOutcome::Moved {
            from: "workspace/cards/mira.md".into(),
            to: "workspace/cards/target.md".into(),
        })
    );
    assert_eq!(
        fs::read_to_string(root.join("workspace/cards/target.md")).unwrap(),
        "# Mira\n"
    );

    // Delete confirm via 'd' then Esc cancels safely without deleting.
    assert!(matches!(
        owner.handle_tree_shortcut(press(KeyCode::Char('d')), Some("notes.txt"), false),
        FileOpKeyOutcome::DialogRaised(FileOpDialog::DeleteConfirm { .. })
    ));
    assert_eq!(
        owner.handle_key(press(KeyCode::Esc)),
        FileOpKeyOutcome::Cancelled
    );
    assert!(root.join("notes.txt").is_file());
}

#[test]
fn b4_ops_bar_accepts_windows_altgr_and_filters_control_chars() {
    let dir = setup_project();
    let mut owner = FileOperationOwner::new(dir.path());
    owner.open_ops_bar(OpsBarKind::CreateFile, "", "");

    // Windows AltGr arrives as CONTROL | ALT with a printable character.
    let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
    for ch in ['@', '~', '€'] {
        assert_eq!(
            owner.handle_key(KeyEvent::new_with_kind(
                KeyCode::Char(ch),
                altgr,
                KeyEventKind::Press
            )),
            FileOpKeyOutcome::Consumed
        );
    }
    // Control characters and single-modifier Ctrl/Alt combos are rejected.
    for (ch, mods) in [
        ('\0', KeyModifiers::NONE),
        ('\u{0001}', altgr),
        ('\n', KeyModifiers::NONE),
        ('c', KeyModifiers::CONTROL),
        ('x', KeyModifiers::ALT),
    ] {
        assert_eq!(
            owner.handle_key(KeyEvent::new_with_kind(
                KeyCode::Char(ch),
                mods,
                KeyEventKind::Press
            )),
            FileOpKeyOutcome::Consumed
        );
    }
    assert_eq!(owner.ops_bar().unwrap().draft, "@~€");
}

// ===========================================================================
// 2. B4 In-Page Artifact Validation
// ===========================================================================

#[test]
fn b4_validation_real_module_a_and_b_cards_anchor_jumps_and_tmp_exclusion() {
    // Valid Module A character card passes cleanly.
    let valid_a = run_validation("workspace/cards/mira.md", VALID_CHARACTER_CARD);
    assert_eq!(valid_a.path, "workspace/cards/mira.md");
    assert_eq!(valid_a.verdict, ValidationVerdict::Passed);
    assert!(valid_a.findings.is_empty());
    assert_eq!(valid_a.summary_for(Locale::En), "✓ passed");
    assert_eq!(valid_a.summary_for(Locale::ZhCn), "✓ 校验通过");
    assert_eq!(valid_a.status_tone(), Some(StatusTone::Success));

    // Broken Module A card: disallowed YAML field + missing mandatory section + zh-f1 warning.
    let broken_a = VALID_CHARACTER_CARD
        .replace(
            "archetype: voyager\n",
            "archetype: voyager\nextra_bad: oops\n",
        )
        .replace(
            "## Narrative Engine\nDrives toward the uncharted reef.\n",
            "",
        )
        .replace("Born by the harbor.", "她不是水手而是领航员。");
    let snap_a = run_validation("workspace/cards/broken.md", &broken_a);
    assert!(matches!(
        snap_a.verdict,
        ValidationVerdict::Issues { errors, warnings } if errors >= 2 && warnings == 1
    ));
    assert_eq!(snap_a.status_tone(), Some(StatusTone::Error));

    // Disallowed field "extra_bad" resolves to exact 1-indexed line (anchored=true).
    let extra_finding = snap_a
        .findings
        .iter()
        .find(|f| f.text.contains("extra_bad"))
        .expect("extra_bad finding");
    assert_eq!(extra_finding.severity, ValidationSeverity::Error);
    assert!(extra_finding.anchored);
    assert_eq!(extra_finding.line, Some(4)); // line 1: ---, 2: name, 3: archetype, 4: extra_bad
    assert_eq!(find_finding_line(&broken_a, extra_finding), Some(4));

    // Missing section "## Narrative Engine" falls back to closing frontmatter "---" (anchored=false).
    let missing_finding = snap_a
        .findings
        .iter()
        .find(|f| f.text.contains("Narrative Engine"))
        .expect("missing section finding");
    assert!(!missing_finding.anchored);
    assert_eq!(missing_finding.line, Some(7)); // closing "---" of frontmatter

    // Valid Module B scenario card passes cleanly.
    let valid_b = run_validation("workspace/scenarios/harbor.md", VALID_SCENARIO_CARD);
    assert_eq!(valid_b.verdict, ValidationVerdict::Passed);

    // Broken Module B card: empty "## Scene Premise" in HTML comment + strictly monotonic tensions.
    let broken_b = VALID_SCENARIO_CARD
        .replace(
            "## Scene Premise\nA late ferry brings an unexpected passenger to Storm Harbor.\n",
            "## Scene Premise\n\n",
        )
        .replace("tension_target: 45", "tension_target: 95");
    let snap_b = run_validation("workspace/scenarios/harbor-broken.md", &broken_b);
    assert!(matches!(
        snap_b.verdict,
        ValidationVerdict::Issues {
            errors: 1,
            warnings: 1
        }
    ));
    let premise_finding = snap_b
        .findings
        .iter()
        .find(|f| f.text.contains("Scene Premise"))
        .expect("Scene Premise finding");
    assert!(premise_finding.anchored);
    let expected_premise_line = broken_b
        .lines()
        .position(|line| line.trim() == "## Scene Premise")
        .unwrap()
        + 1;
    assert_eq!(premise_finding.line, Some(expected_premise_line));
    assert_eq!(
        find_finding_line(&broken_b, premise_finding),
        Some(expected_premise_line)
    );

    // tmp/ scratch root is strictly excluded from artifact validation per STATUS.md.
    assert!(!is_validation_eligible_path("tmp/draft.md"));
    assert!(!is_validation_eligible_path("tmp/nested/card.md"));
    assert!(is_validation_eligible_path("workspace/cards/mira.md"));
    let tmp_snap = run_validation("tmp/draft.md", &broken_a);
    assert_eq!(tmp_snap.verdict, ValidationVerdict::NoMatch);
    assert!(tmp_snap.findings.is_empty());

    // Plain prose yields NoMatch.
    let prose = run_validation("workspace/notes.md", "Just a plain text note.");
    assert_eq!(prose.verdict, ValidationVerdict::NoMatch);
    assert_eq!(prose.summary_for(Locale::En), "no validator matched");
    assert_eq!(prose.summary_for(Locale::ZhCn), "无匹配校验器");

    // Anchor fallback on content without frontmatter lands on line 1.
    let no_fm = locate_finding(
        "plain prose\n",
        "Module A: missing mandatory section ## Visual Cortex.",
    );
    assert_eq!(no_fm.line, Some(1));
    assert!(!no_fm.anchored);
}

#[test]
fn b4_validation_path_ownership_dirty_stale_undo_rekey_and_panel_navigation() {
    let dir = setup_project();
    let card_path = dir.path().join("workspace/cards/mira.md");
    let broken_card =
        VALID_CHARACTER_CARD.replace("archetype: voyager\n", "archetype: voyager\nbad_key: 1\n");
    fs::write(&card_path, &broken_card).unwrap();

    let mut panel = ValidationPanelState::new();
    let stamp = FileIdentity::from_path(&card_path);
    panel.validate_and_store("workspace/cards/mira.md", &broken_card, stamp);

    // Path ownership: unrelated tree selection NEVER wears mira.md's verdict!
    assert!(panel.snapshot_for("workspace/cards/mira.md").is_some());
    assert!(panel.snapshot_for("workspace/cards/other.md").is_none());
    assert_eq!(
        panel.summary_for("workspace/cards/other.md", Locale::En),
        ""
    );

    // Action-free verdict check across both locales.
    for locale in [Locale::En, Locale::ZhCn] {
        let summary = panel.summary_for("workspace/cards/mira.md", locale);
        assert!(!summary.is_empty());
        for forbidden in ["v ", "view", "Enter", "jump", "validate"] {
            assert!(
                !summary.contains(forbidden),
                "verdict must be action-free, got: {summary}"
            );
        }
    }

    // Dirty transition -> neutral validation stale; undo-back-to-clean restores original verdict!
    panel.mark_dirty("workspace/cards/mira.md");
    let stale_snap = panel.snapshot_for("workspace/cards/mira.md").unwrap();
    assert!(stale_snap.stale);
    assert_eq!(stale_snap.summary_for(Locale::En), "validation stale");
    assert_eq!(stale_snap.summary_for(Locale::ZhCn), "校验已过期");
    assert_eq!(stale_snap.status_tone(), None); // neutral: no old error colour!
    assert!(!panel.can_jump(Some("workspace/cards/mira.md"), true));

    // N1: rendering a stale findings panel shows neutral "validation stale", never stale line numbers.
    panel.open_panel();
    let mut stale_buf = Buffer::empty(Rect::new(0, 0, 80, 6));
    render_validation_panel(
        Rect::new(0, 0, 80, 6),
        &mut stale_buf,
        &panel,
        false,
        &DARK_PALETTE,
        Locale::En,
    );
    let stale_body = buffer_row_text(&stale_buf, 1);
    assert!(stale_body.contains("validation stale"));
    assert!(!stale_body.contains("[L4]"));
    panel.close_panel();

    panel.mark_clean("workspace/cards/mira.md");
    let restored = panel.snapshot_for("workspace/cards/mira.md").unwrap();
    assert!(!restored.stale);
    assert_eq!(restored.status_tone(), Some(StatusTone::Error));

    // Disk identity tracks external rewrites.
    assert!(panel.is_current_for_disk(dir.path(), "workspace/cards/mira.md"));
    fs::write(&card_path, "rewritten with different length").unwrap();
    assert!(!panel.is_current_for_disk(dir.path(), "workspace/cards/mira.md"));

    // Cross-file jump and read-only jump are refused; matching editable open file jumps to 1-indexed line.
    panel.open_panel();
    assert!(!panel.can_jump(Some("workspace/cards/other.md"), true));
    assert!(!panel.can_jump(Some("workspace/cards/mira.md"), false));
    assert!(panel.can_jump(Some("workspace/cards/mira.md"), true));

    // Windows Release event is ignored while panel is open.
    assert_eq!(
        panel.handle_key(
            release(KeyCode::Enter),
            Some("workspace/cards/mira.md"),
            true
        ),
        ValidationKeyOutcome::Ignored
    );
    assert!(panel.is_open());

    // Render panel at 80 cols cleanly.
    let mut buf = Buffer::empty(Rect::new(0, 0, 80, 10));
    render_validation_panel(
        Rect::new(0, 0, 80, 10),
        &mut buf,
        &panel,
        true,
        &DARK_PALETTE,
        Locale::En,
    );
    let footer = buffer_row_text(&buf, 8);
    assert!(footer.contains("Enter jump"));

    // Press Enter jumps to exact 1-indexed line and closes panel.
    assert_eq!(
        panel.handle_key(press(KeyCode::Enter), Some("workspace/cards/mira.md"), true),
        ValidationKeyOutcome::JumpTo {
            path: "workspace/cards/mira.md".into(),
            line: 4,
        }
    );
    assert!(!panel.is_open());

    // Rekey on Moved preserves verdict; Trashed clears it.
    panel.apply_file_op(&FileOpOutcome::Moved {
        from: "workspace/cards/mira.md".into(),
        to: "workspace/cards/mira-v2.md".into(),
    });
    assert!(panel.snapshot_for("workspace/cards/mira.md").is_none());
    assert!(panel.snapshot_for("workspace/cards/mira-v2.md").is_some());

    panel.apply_file_op(&FileOpOutcome::Trashed {
        path: "workspace/cards/mira-v2.md".into(),
        trash_path: ".vesicle/trash/20261226-120000-mira-v2.md".into(),
    });
    assert!(panel.snapshot_for("workspace/cards/mira-v2.md").is_none());

    // B5: overwriting a path via Moved or Copied clears the overwritten path's stale snapshot.
    panel.validate_and_store("workspace/cards/victim.md", &broken_card, None);
    panel.apply_file_op(&FileOpOutcome::Moved {
        from: "workspace/cards/other.md".into(),
        to: "workspace/cards/victim.md".into(),
    });
    assert!(panel.snapshot_for("workspace/cards/victim.md").is_none());

    panel.validate_and_store("workspace/cards/victim.md", &broken_card, None);
    panel.apply_file_op(&FileOpOutcome::Copied {
        from: "workspace/cards/source.md".into(),
        to: "workspace/cards/victim.md".into(),
    });
    assert!(panel.snapshot_for("workspace/cards/victim.md").is_none());
}

// ===========================================================================
// 3. Width-Priority Status Bar (80 & 40 cols + CJK)
// ===========================================================================

#[test]
fn b4_status_bar_enforces_width_priority_at_80_and_40_cols_with_cjk_paths() {
    let long_cjk = "novels/第三卷/非常长而且包含中文路径的角色设定卡片.md";

    // Viewer at 80 cols: CJK path compresses before medium m/v actions drop.
    let viewer_80 = viewer_status(&ViewerStatusInput {
        budget: 80,
        target: long_cjk,
        mode: "preview",
        flags: "RO · truncated",
        validation: "✗ 7 · ⚠ 3",
        toggle_hint: "m source",
        can_view_findings: true,
        validation_panel_open: false,
        note: None,
    });
    assert!(
        display_width(&viewer_80) <= 80,
        "width exceeded 80: {viewer_80}"
    );
    assert!(viewer_80.contains("✗ 7 · ⚠ 3"));
    assert!(viewer_80.contains("m source"));
    assert!(viewer_80.contains("v findings"));
    assert!(viewer_80.contains("Esc"));

    // When validation panel is already open, never tell user to open it again!
    let viewer_open = viewer_status(&ViewerStatusInput {
        budget: 80,
        target: "workspace/cards/mira.md",
        mode: "preview",
        flags: "",
        validation: "✗ 2",
        toggle_hint: "m edit",
        can_view_findings: true,
        validation_panel_open: true,
        note: None,
    });
    assert!(!viewer_open.contains("v findings"));

    // Viewer at 40 cols with CJK path: never exceeds 40 cols and preserves verdict.
    let viewer_40 = viewer_status(&ViewerStatusInput {
        budget: 40,
        target: "工作区/卡片/超长角色卡名称测试.md",
        mode: "preview",
        flags: "",
        validation: "⚠ 1",
        toggle_hint: "",
        can_view_findings: false,
        validation_panel_open: false,
        note: None,
    });
    assert!(
        display_width(&viewer_40) <= 40,
        "width exceeded 40: {viewer_40}"
    );
    assert!(viewer_40.contains("⚠ 1"));
    assert!(viewer_40.contains("..."));

    // Editor at 80 and 40 cols: dirty marker, disk marker, Ctrl+S, Esc, and stale verdict survive.
    for budget in [80usize, 40] {
        let ed = editor_status(&EditorStatusInput {
            budget,
            target: long_cjk,
            dirty_mark: "●",
            disk_mark: "†disk",
            cursor: "Ln 12:5",
            validation: "validation stale",
            note: None,
        });
        assert!(
            display_width(&ed) <= budget,
            "editor status width {} exceeded {budget}: {ed}",
            display_width(&ed)
        );
        if budget == 80 {
            assert!(ed.contains("validation stale"));
            assert!(ed.contains("●"));
            assert!(ed.contains("†disk"));
            assert!(ed.contains("Ctrl+S save"));
            assert!(ed.contains("Esc"));
        }
    }

    // Tree status omits v validate on directories and when panel is open.
    let tree_dir = tree_status(&TreeStatusInput {
        budget: 80,
        selected_is_file: false,
        validation_panel_open: false,
        validation: "",
        note: None,
    });
    assert!(display_width(&tree_dir) <= 80);
    assert!(!tree_dir.contains("v validate"));

    let tree_panel_open = tree_status(&TreeStatusInput {
        budget: 80,
        selected_is_file: true,
        validation_panel_open: true,
        validation: "✗ 2",
        note: None,
    });
    assert!(!tree_panel_open.contains("v validate"));

    // Findings, input bar, and dialog status adhere strictly to budget.
    assert!(
        findings_status(&FindingsStatusInput {
            budget: 80,
            can_jump: true
        })
        .contains("Enter jump")
    );
    assert!(
        !findings_status(&FindingsStatusInput {
            budget: 80,
            can_jump: false
        })
        .contains("Enter jump")
    );

    let input_40 = input_bar_status(&InputBarStatusInput {
        budget: 40,
        label: "move 角色卡.md →:",
        draft: "workspace/很长很长的目录/新角色卡名称.md▌",
        choices: "Enter confirm · Esc cancel",
    });
    assert!(display_width(&input_40) <= 40);
    assert!(input_40.contains('▌'));

    let dialog_40 = dialog_status(&DialogStatusInput {
        budget: 40,
        lead: "delete 工作区/很长的中文路径/角色卡.md?",
        choices: "y delete · Esc cancel",
    });
    assert!(display_width(&dialog_40) <= 40);
    assert!(dialog_40.contains("y delete"));
}

// ===========================================================================
// 4. B5 External Editor Handoff
// ===========================================================================

#[test]
fn b5_editor_resolution_precedence_and_quoted_argv_tokenization() {
    // Quoted paths with spaces + flags parse cleanly without invoking a shell.
    assert_eq!(
        split_command_line(r#""C:\Program Files\VS Code\code.exe" --wait --reuse-window"#),
        vec![
            r"C:\Program Files\VS Code\code.exe",
            "--wait",
            "--reuse-window"
        ]
    );
    assert_eq!(
        split_command_line(r"C:\Tools\vim\vim.exe -u NONE"),
        vec![r"C:\Tools\vim\vim.exe", "-u", "NONE"]
    );
    assert_eq!(
        split_command_line("'my editor' --flag value"),
        vec!["my editor", "--flag", "value"]
    );
    // Shell metacharacters stay literal arguments (no /bin/sh -c evaluation).
    assert_eq!(
        split_command_line("vim ;rm -rf /"),
        vec!["vim", ";rm", "-rf", "/"]
    );

    let env_map = |pairs: &[(&str, &str)]| {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |key: &str| map.get(key).cloned()
    };

    // 1. $VESICLE_EDITOR wins over everything.
    let r1 = resolve_editor_command(
        &env_map(&[
            ("VESICLE_EDITOR", "hx --grammar"),
            ("VISUAL", "emacs"),
            ("EDITOR", "nano"),
        ]),
        Some("code --wait"),
        EditorPlatform::Unix,
    );
    assert_eq!(r1.command, "hx");
    assert_eq!(r1.args, vec!["--grammar"]);
    assert_eq!(r1.source, EditorSource::VesicleEditor);

    // 2. Blank $VESICLE_EDITOR falls through to settings.yaml.
    let r2 = resolve_editor_command(
        &env_map(&[
            ("VESICLE_EDITOR", "   "),
            ("VISUAL", "emacs"),
            ("EDITOR", "nano"),
        ]),
        Some(r#""C:\Program Files\VS Code\code.exe" --wait"#),
        EditorPlatform::Windows,
    );
    assert_eq!(r2.command, r"C:\Program Files\VS Code\code.exe");
    assert_eq!(r2.args, vec!["--wait"]);
    assert_eq!(r2.source, EditorSource::Settings);

    // 3. $VISUAL beats $EDITOR.
    let r3 = resolve_editor_command(
        &env_map(&[("VISUAL", "nvim -u NONE"), ("EDITOR", "nano")]),
        None,
        EditorPlatform::Unix,
    );
    assert_eq!(r3.command, "nvim");
    assert_eq!(r3.args, vec!["-u", "NONE"]);
    assert_eq!(r3.source, EditorSource::Visual);

    // 4. $EDITOR used when higher tiers absent.
    let r4 = resolve_editor_command(
        &env_map(&[("EDITOR", "nano -B")]),
        None,
        EditorPlatform::Unix,
    );
    assert_eq!(r4.command, "nano");
    assert_eq!(r4.args, vec!["-B"]);
    assert_eq!(r4.source, EditorSource::Editor);

    // 5. Platform fallbacks: Windows -> notepad.exe; Unix -> vi, or nano when vi absent.
    let win_fb = resolve_editor_command(&env_map(&[]), None, EditorPlatform::Windows);
    assert_eq!(win_fb.command, "notepad.exe");
    assert_eq!(win_fb.source, EditorSource::Fallback);

    let unix_vi =
        resolve_editor_command_with_probe(&env_map(&[]), None, EditorPlatform::Unix, |cmd| {
            cmd == "vi"
        });
    assert_eq!(unix_vi.command, "vi");

    let unix_nano =
        resolve_editor_command_with_probe(&env_map(&[]), None, EditorPlatform::Unix, |cmd| {
            cmd == "nano"
        });
    assert_eq!(unix_nano.command, "nano");

    // Settings YAML parser integration: valid vs malformed.
    assert_eq!(
        parse_settings_editor(Some("version: 1\neditor: \"code --wait\"\n")).unwrap(),
        Some("code --wait".into())
    );
    assert!(parse_settings_editor(Some("version: 99\neditor: vim\n")).is_err());
}

struct RecordingHooks {
    events: Vec<String>,
    last_reload: Option<(String, ExternalDiskState)>,
}

impl RecordingHooks {
    fn new() -> Self {
        Self {
            events: Vec::new(),
            last_reload: None,
        }
    }
}

impl ExternalEditorHooks for RecordingHooks {
    fn suspend_renderer(&mut self) {
        self.events.push("suspend".into());
    }

    fn resume_renderer(&mut self) {
        self.events.push("resume".into());
    }

    fn reproject_terminal_title(&mut self) {
        self.events.push("reproject_title".into());
    }

    fn reload_and_revalidate(&mut self, rel_path: &str, disk_state: ExternalDiskState) {
        self.events.push(format!("reload:{rel_path}"));
        self.last_reload = Some((rel_path.to_owned(), disk_state));
    }
}

struct ClosureLauncher<F>(F);

impl<F> EditorLauncher for ClosureLauncher<F>
where
    F: FnMut(&ResolvedEditor, &Path) -> Result<i32, EditorLaunchError>,
{
    fn launch(
        &mut self,
        editor: &ResolvedEditor,
        abs_path: &Path,
    ) -> Result<i32, EditorLaunchError> {
        (self.0)(editor, abs_path)
    }
}

#[test]
fn b5_dirty_gate_target_rejection_and_full_handoff_lifecycle() {
    let dir = setup_project();
    let root = dir.path();
    let mut owner = ExternalEditorOwner::new(root);

    // Rejects directory, missing file, and escaping path.
    assert!(matches!(
        owner.request_handoff("workspace/cards", false),
        ExternalEditorRequestOutcome::Rejected { .. }
    ));
    assert!(matches!(
        owner.request_handoff("workspace/missing.md", false),
        ExternalEditorRequestOutcome::Rejected { .. }
    ));
    assert!(matches!(
        owner.request_handoff("../outside.txt", false),
        ExternalEditorRequestOutcome::Rejected { .. }
    ));

    // Dirty gate refuses immediate launch and prompts Save & open / Open disk / Cancel.
    let prompt = match owner.request_handoff("workspace/cards/mira.md", true) {
        ExternalEditorRequestOutcome::PromptDirtyGate(p) => p,
        other => panic!("expected dirty gate prompt, got {other:?}"),
    };
    assert_eq!(prompt.selected, DirtyGateChoice::SaveAndOpen);

    // Dirty gate renders within 80 columns and ignores KeyEventKind::Release.
    let formatted = format_dirty_gate_bar(&prompt, 80);
    assert!(display_width(&formatted) <= 80);
    let mut gate_buf = Buffer::empty(Rect::new(0, 0, 80, 1));
    render_dirty_gate_bar(
        Rect::new(0, 0, 80, 1),
        &mut gate_buf,
        &prompt,
        &DARK_PALETTE,
    );
    assert!(buffer_row_text(&gate_buf, 0).contains("Save & open"));

    assert_eq!(
        owner.handle_dirty_gate_key(release(KeyCode::Enter)),
        ExternalEditorKeyOutcome::Ignored
    );
    assert!(owner.dirty_gate().is_some());

    // Tab moves to OpenDiskVersion; Enter returns OpenDiskVersion and clears gate.
    assert_eq!(
        owner.handle_dirty_gate_key(press(KeyCode::Tab)),
        ExternalEditorKeyOutcome::Consumed
    );
    assert_eq!(
        owner.dirty_gate().unwrap().selected,
        DirtyGateChoice::OpenDiskVersion
    );
    assert_eq!(
        owner.handle_dirty_gate_key(press(KeyCode::Enter)),
        ExternalEditorKeyOutcome::OpenDiskVersion {
            rel_path: "workspace/cards/mira.md".into()
        }
    );
    assert!(owner.dirty_gate().is_none());

    // Quick-key 's' selects SaveAndOpen; Esc cancels.
    assert!(matches!(
        owner.request_handoff("workspace/cards/mira.md", true),
        ExternalEditorRequestOutcome::PromptDirtyGate(_)
    ));
    assert_eq!(
        owner.handle_dirty_gate_key(press(KeyCode::Char('s'))),
        ExternalEditorKeyOutcome::SaveAndOpen {
            rel_path: "workspace/cards/mira.md".into()
        }
    );
    assert!(matches!(
        owner.request_handoff("workspace/cards/mira.md", true),
        ExternalEditorRequestOutcome::PromptDirtyGate(_)
    ));
    assert_eq!(
        owner.handle_dirty_gate_key(press(KeyCode::Esc)),
        ExternalEditorKeyOutcome::Cancelled
    );

    // Full lifecycle: suspend -> launch (modifies card on disk) -> resume -> reproject_title -> reload_and_revalidate.
    let editor = ResolvedEditor {
        command: "mock-editor".into(),
        args: vec!["--wait".into()],
        source: EditorSource::VesicleEditor,
    };
    let mut hooks = RecordingHooks::new();
    let mut launched_paths: Vec<PathBuf> = Vec::new();
    let mut launcher = ClosureLauncher(|ed: &ResolvedEditor, abs_path: &Path| {
        assert_eq!(ed.command, "mock-editor");
        assert_eq!(ed.args, vec!["--wait"]);
        launched_paths.push(abs_path.to_path_buf());
        fs::write(abs_path, VALID_CHARACTER_CARD).unwrap();
        Ok(0)
    });

    let outcome = owner.execute_handoff(
        "workspace/cards/mira.md",
        &editor,
        &mut launcher,
        &mut hooks,
    );
    assert_eq!(
        hooks.events,
        vec![
            "suspend",
            "resume",
            "reproject_title",
            "reload:workspace/cards/mira.md"
        ]
    );
    assert_eq!(launched_paths.len(), 1);
    match outcome {
        ExternalEditorHandoffOutcome::Completed {
            rel_path,
            exit_code,
            disk_state: ExternalDiskState::Modified { content, .. },
        } => {
            assert_eq!(rel_path, "workspace/cards/mira.md");
            assert_eq!(exit_code, 0);
            let revalidated = run_validation(&rel_path, &content);
            assert_eq!(revalidated.verdict, ValidationVerdict::Passed);
        }
        other => panic!("expected Completed(Modified), got {other:?}"),
    }

    // Non-zero exit code still resumes, reprojects title, reconciles, and reports Warn tone.
    let mut hooks_nonzero = RecordingHooks::new();
    let mut nonzero_launcher = ClosureLauncher(|_: &ResolvedEditor, _: &Path| Ok(7));
    let nz = owner.execute_handoff(
        "workspace/cards/mira.md",
        &editor,
        &mut nonzero_launcher,
        &mut hooks_nonzero,
    );
    assert!(matches!(
        nz,
        ExternalEditorHandoffOutcome::Completed {
            exit_code: 7,
            disk_state: ExternalDiskState::Unchanged,
            ..
        }
    ));
    assert_eq!(owner.last_status().unwrap().tone, StatusTone::Warn);
    assert!(owner.last_status().unwrap().text.contains("code 7"));
    assert_eq!(hooks_nonzero.events.len(), 4);

    // Missing editor binary: resume + reproject_title ALWAYS run; reload_and_revalidate is skipped.
    let mut hooks_missing = RecordingHooks::new();
    let mut missing_launcher = ClosureLauncher(|ed: &ResolvedEditor, _: &Path| {
        Err(EditorLaunchError::BinaryNotFound {
            command: ed.command.clone(),
            detail: "No such file or directory".into(),
        })
    });
    let failed = owner.execute_handoff(
        "workspace/cards/mira.md",
        &editor,
        &mut missing_launcher,
        &mut hooks_missing,
    );
    assert!(matches!(
        failed,
        ExternalEditorHandoffOutcome::LaunchFailed {
            error: EditorLaunchError::BinaryNotFound { .. },
            ..
        }
    ));
    assert_eq!(
        hooks_missing.events,
        vec!["suspend", "resume", "reproject_title"]
    );
    assert!(hooks_missing.last_reload.is_none());
    assert_eq!(owner.last_status().unwrap().tone, StatusTone::Error);

    // External deletion while editor was open classifies as Deleted.
    let mut hooks_deleted = RecordingHooks::new();
    let mut delete_launcher = ClosureLauncher(|_: &ResolvedEditor, abs_path: &Path| {
        fs::remove_file(abs_path).unwrap();
        Ok(0)
    });
    let deleted = owner.execute_handoff(
        "workspace/cards/mira.md",
        &editor,
        &mut delete_launcher,
        &mut hooks_deleted,
    );
    assert!(matches!(
        deleted,
        ExternalEditorHandoffOutcome::Completed {
            disk_state: ExternalDiskState::Deleted,
            ..
        }
    ));
    assert_eq!(owner.last_status().unwrap().tone, StatusTone::Warn);

    // External replacement by directory classifies as Unreadable.
    fs::write(root.join("workspace/cards/swap.md"), "before").unwrap();
    let mut hooks_replaced = RecordingHooks::new();
    let mut replace_launcher = ClosureLauncher(|_: &ResolvedEditor, abs_path: &Path| {
        fs::remove_file(abs_path).unwrap();
        fs::create_dir(abs_path).unwrap();
        Ok(0)
    });
    let replaced = owner.execute_handoff(
        "workspace/cards/swap.md",
        &editor,
        &mut replace_launcher,
        &mut hooks_replaced,
    );
    assert!(matches!(
        replaced,
        ExternalEditorHandoffOutcome::Completed {
            disk_state: ExternalDiskState::Unreadable { .. },
            ..
        }
    ));
    assert_eq!(owner.last_status().unwrap().tone, StatusTone::Error);

    // S3 + N2: oversized post-edit file (> 512 KiB) returns Unreadable without unbounded read,
    // and non-zero exit code preserves the unreadable/removal notice rather than masking it.
    fs::write(root.join("workspace/cards/big.md"), "small").unwrap();
    let mut hooks_big = RecordingHooks::new();
    let mut big_launcher = ClosureLauncher(|_: &ResolvedEditor, abs_path: &Path| {
        let oversized = vec![b'a'; (MAX_EXTERNAL_RELOAD_BYTES + 1) as usize];
        fs::write(abs_path, oversized).unwrap();
        Ok(2)
    });
    let big_outcome = owner.execute_handoff(
        "workspace/cards/big.md",
        &editor,
        &mut big_launcher,
        &mut hooks_big,
    );
    assert!(matches!(
        big_outcome,
        ExternalEditorHandoffOutcome::Completed {
            exit_code: 2,
            disk_state: ExternalDiskState::Unreadable { .. },
            ..
        }
    ));
    let big_status = owner.last_status().unwrap();
    assert_eq!(big_status.tone, StatusTone::Error);
    assert!(big_status.text.contains("code 2"));
    assert!(big_status.text.contains("reload limit"));
}

#[test]
fn b5_handoff_resumes_and_reprojects_title_even_if_launcher_panics() {
    let dir = setup_project();
    let mut owner = ExternalEditorOwner::new(dir.path());
    let editor = ResolvedEditor {
        command: "panic-editor".into(),
        args: Vec::new(),
        source: EditorSource::VesicleEditor,
    };
    let mut hooks = RecordingHooks::new();
    let mut panic_launcher = ClosureLauncher(
        |_: &ResolvedEditor, _: &Path| -> Result<i32, EditorLaunchError> {
            panic!("simulated launcher panic");
        },
    );

    let result = catch_unwind(AssertUnwindSafe(|| {
        owner.execute_handoff(
            "workspace/cards/mira.md",
            &editor,
            &mut panic_launcher,
            &mut hooks,
        )
    }));
    assert!(result.is_err());
    assert_eq!(hooks.events, vec!["suspend", "resume", "reproject_title"]);
    assert!(hooks.last_reload.is_none());
}

#[cfg(unix)]
#[test]
fn b5_rejects_symlink_target_before_launch() {
    use std::os::unix::fs::symlink;

    let dir = setup_project();
    let root = dir.path();
    symlink(root.join("notes.txt"), root.join("notes_link.txt")).unwrap();

    let mut owner = ExternalEditorOwner::new(root);
    assert!(matches!(
        owner.request_handoff("notes_link.txt", false),
        ExternalEditorRequestOutcome::Rejected { .. }
    ));
}
