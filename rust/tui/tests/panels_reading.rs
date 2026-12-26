use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend, layout::Rect, style::Modifier};
use vesicle_agent_loop::interactions::{
    EngineSwitchRequest, GateDecision, GateOption, GateRequest, QuestionOptionKind,
    UserQuestionOption, UserQuestionRequest,
};
use vesicle_config::{ExperimentalQualityMode, ProviderModel, ProviderProfile, ProviderRegistry};
use vesicle_i18n::Locale;
use vesicle_permissions::{
    PermissionAgent, PermissionClass, PermissionMode, PermissionRequest, PermissionResolution,
    ProcessExecutionPlan,
};
use vesicle_tui::{
    layout::{LayoutInput, LayoutMetrics, compute_areas},
    panels::{
        BottomSurfaceDispatch, BottomSurfaceKind, BottomSurfaceRenderContext, BottomSurfaceState,
        BranchBundleStatus, BranchPickerOutcome, BranchPickerState, BranchTreeCandidate,
        BranchTreeFork, ConfirmFocus, ConfirmStage, DispatchContext, GateFocusTarget,
        GatePromptOutcome, GatePromptState, HarnessIdentityRef, MigrationFindingSeverity,
        MigrationPreflightFinding, MigrationPreflightReport, MigrationPromptState,
        MigrationVerdict, ModelPickerOutcome, ModelPickerState, ModelPickerStep,
        PendingDecisionKind, PermissionPromptOutcome, PermissionPromptState, PromptZone,
        QualityDecisionOutcome, QualityDecisionPromptState, QualityDecisionReason,
        QualityDecisionRequest, QualityDecisionResolution, QualityDecisionTarget,
        QualityJudgeCandidate, QualityPickerOutcome, QualityPickerState, QualityPickerStep,
        QualityRewriteConfirmState, QuestionPromptOutcome, QuestionPromptState, RewindDiffStats,
        RewindPickerOutcome, RewindPickerState, RewindPoint, RewindRestoreOption,
        SessionPendingGate, SessionPendingPermission, SessionPickerOutcome, SessionPickerState,
        SessionSummary, ShellPage, SkillCatalogItem, SkillPickerOutcome, SkillPickerState,
        TwoStageConfirmOutcome, YoloPromptState, composer_enter_blocked_by_pending_decision,
        dispatch_bottom_surface_key, is_altgr_printable, live_reading_kinds, pending_decision_kind,
        pending_decision_strip, render_bottom_surface, render_gate_prompt,
        render_pending_decision_strip, render_question_prompt, render_rewind_picker,
        resolve_bottom_surface_mode, sync_reader_for_surface,
    },
    reading::{
        ReadingBlock, ReadingController, ReadingDocument, ReadingProjectionOptions,
        build_reading_rows, expanded_reading_area, project_reading_document, reading_text,
        render_reading_view,
    },
    theme::{ThemeMode, ThemePalette},
};

fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn release(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    let mut ev = KeyEvent::new(code, modifiers);
    ev.kind = KeyEventKind::Release;
    ev
}

fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buf = terminal.backend().buffer();
    let area = buf.area;
    let mut out = String::new();
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn sample_registry() -> ProviderRegistry {
    ProviderRegistry {
        default_provider: "openai".to_owned(),
        default_model: "gpt-5".to_owned(),
        providers: vec![
            ProviderProfile {
                id: "openai".to_owned(),
                protocol: "openai-responses".to_owned(),
                base_url: "https://api.example.com/v1".to_owned(),
                api_key_env: "OPENAI_API_KEY".to_owned(),
                default_model: Some("gpt-5".to_owned()),
                models: vec![
                    ProviderModel {
                        id: "gpt-5".to_owned(),
                        ..Default::default()
                    },
                    ProviderModel {
                        id: "gpt-5-mini".to_owned(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            ProviderProfile {
                id: "anthropic".to_owned(),
                protocol: "anthropic-messages".to_owned(),
                base_url: "https://api.anthropic.example/v1".to_owned(),
                api_key_env: "ANTHROPIC_API_KEY".to_owned(),
                default_model: Some("claude-sonnet".to_owned()),
                models: vec![ProviderModel {
                    id: "claude-sonnet".to_owned(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        ],
    }
}

fn sample_permission_shell() -> PermissionRequest {
    PermissionRequest {
        id: "perm-shell-1".to_owned(),
        session_id: "sess-1".to_owned(),
        tool_call_id: "call-1".to_owned(),
        tool_name: "shell_exec".to_owned(),
        arguments: r#"{"command":"echo **not_bold** && printf '~~not_struck~~'"}"#.to_owned(),
        permission_class: PermissionClass::ArbitraryExec,
        mode: PermissionMode::Momentum,
        created_at: "2026-01-01T00:00:00Z".to_owned(),
        execution_plan: Some(ProcessExecutionPlan {
            command: "echo **not_bold** && printf '~~not_struck~~'\n# literal line 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8".to_owned(),
            cwd: ".".to_owned(),
            shell: "bash".to_owned(),
            executable_path: "/usr/bin/bash".to_owned(),
            runtime_policy_version: 2,
            timeout_ms: 120_000,
            env_policy_version: 2,
            run_in_background: false,
        }),
        plan_hash: None,
        agent: None,
        quality_state: None,
    }
}

fn sample_permission_mcp() -> PermissionRequest {
    PermissionRequest {
        id: "perm-mcp-1".to_owned(),
        session_id: "sess-1".to_owned(),
        tool_call_id: "call-2".to_owned(),
        tool_name: "mcp__docs:search".to_owned(),
        arguments: r#"{"query":"**literal** ~~tilde~~","limit":10}"#.to_owned(),
        permission_class: PermissionClass::Mutate,
        mode: PermissionMode::Manual,
        created_at: "2026-01-01T00:00:00Z".to_owned(),
        execution_plan: None,
        plan_hash: None,
        agent: None,
        quality_state: None,
    }
}

fn sample_gate(long: bool) -> GateRequest {
    let summary = if long {
        (1..=14)
            .map(|i| {
                format!(
                    "- **Blueprint item {i}**: review ~literal~ and ~~replaced~~ details for chapter {i} with enough detail to wrap."
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        "**Ready** to proceed with ~literal~ and ~~struck~~.".to_owned()
    };
    GateRequest {
        gate: "blueprint-review".to_owned(),
        summary,
        options: Some(vec![
            GateOption {
                label: "Confirm - proceed to drafting".to_owned(),
                decision: GateDecision::Confirm,
                extra: Default::default(),
            },
            GateOption {
                label: "Reject - revise outline".to_owned(),
                decision: GateDecision::Reject,
                extra: Default::default(),
            },
        ]),
    }
}

fn sample_question() -> UserQuestionRequest {
    UserQuestionRequest {
        header: "Narrative POV".to_owned(),
        question: "Which point of view should **Chapter 1** adopt?\nLine 2 context.\nLine 3 context.\nLine 4 extra detail to trigger folding.".to_owned(),
        options: vec![
            UserQuestionOption {
                label: "First person".to_owned(),
                description: "Close **interior** monologue".to_owned(),
                kind: QuestionOptionKind::Model,
            },
            UserQuestionOption {
                label: "Third limited".to_owned(),
                description: "Balanced narrative distance".to_owned(),
                kind: QuestionOptionKind::Model,
            },
            UserQuestionOption {
                label: "Answer freely".to_owned(),
                description: "Type a custom POV instruction".to_owned(),
                kind: QuestionOptionKind::Freeform,
            },
        ],
    }
}

fn sample_quality_decision(can_retry: bool) -> QualityDecisionRequest {
    QualityDecisionRequest {
        id: "qd-1".to_owned(),
        reason: QualityDecisionReason::Exhausted,
        producer: "weaver".to_owned(),
        finding_count: 3,
        targets: vec![QualityDecisionTarget {
            id: "t-1".to_owned(),
            path: Some("novels/ch01.md".to_owned()),
            finding_ids: vec!["f1".to_owned(), "f2".to_owned(), "f3".to_owned()],
        }],
        can_retry,
        blocked_reason: (!can_retry).then(|| "verified harness mismatch".to_owned()),
    }
}

fn sample_migration_report(verdict: MigrationVerdict) -> MigrationPreflightReport {
    MigrationPreflightReport {
        session_id: "sess-mig-1".to_owned(),
        engine: "weaver".to_owned(),
        from: Some(HarnessIdentityRef {
            pack_id: "prism-v9".to_owned(),
            pack_version: "1.0.0".to_owned(),
        }),
        to: Some(HarnessIdentityRef {
            pack_id: "prism-v10".to_owned(),
            pack_version: "2.0.0".to_owned(),
        }),
        findings: vec![
            MigrationPreflightFinding {
                severity: MigrationFindingSeverity::Warning,
                layer: "budget".to_owned(),
                message: "Context budget tightened slightly.".to_owned(),
            },
            MigrationPreflightFinding {
                severity: MigrationFindingSeverity::Blocking,
                layer: "invariant".to_owned(),
                message: "Orphan tool call lacks matching tool result.".to_owned(),
            },
        ],
        verdict,
    }
}

fn sample_branch_tree() -> Vec<BranchTreeFork> {
    vec![BranchTreeFork {
        fork_record_uuid: "fork-root".to_owned(),
        prompt_excerpt: "Draft opening scene".to_owned(),
        active_path: true,
        candidates: vec![
            BranchTreeCandidate {
                root_uuid: "cand-inactive".to_owned(),
                endpoint_uuid: "end-inactive".to_owned(),
                excerpt: "Rainy harbor opening".to_owned(),
                ts: "2026-01-01T10:00:00Z".to_owned(),
                active_path: false,
                authored_turn_count: 2,
                bundle_status: BranchBundleStatus::Missing,
                tainted: true,
                fork: Some(Box::new(BranchTreeFork {
                    fork_record_uuid: "fork-nested-inactive".to_owned(),
                    prompt_excerpt: "Follow-up inside inactive branch".to_owned(),
                    active_path: false,
                    candidates: vec![BranchTreeCandidate {
                        root_uuid: "cand-deep".to_owned(),
                        endpoint_uuid: "end-deep".to_owned(),
                        excerpt: "Deep inactive candidate".to_owned(),
                        ts: "2026-01-01T10:05:00Z".to_owned(),
                        active_path: false,
                        authored_turn_count: 1,
                        bundle_status: BranchBundleStatus::Bundled,
                        tainted: false,
                        fork: None,
                    }],
                })),
            },
            BranchTreeCandidate {
                root_uuid: "cand-active".to_owned(),
                endpoint_uuid: "end-active".to_owned(),
                excerpt: "Sunlit train station opening".to_owned(),
                ts: "2026-01-01T10:10:00Z".to_owned(),
                active_path: true,
                authored_turn_count: 1,
                bundle_status: BranchBundleStatus::Bundled,
                tainted: false,
                fork: None,
            },
        ],
    }]
}

fn sample_rewind_points() -> Vec<RewindPoint> {
    vec![
        RewindPoint {
            uuid: "u-1".to_owned(),
            parent_uuid: None,
            content: "Create world outline".to_owned(),
            timestamp: "2026-01-01T09:00:00Z".to_owned(),
            branch_head_uuid: Some("h-2".to_owned()),
            turn_diff_stats: None,
            diff_stats: Some(RewindDiffStats {
                files_changed: vec!["workspace/outline.md".to_owned()],
                insertions: 42,
                deletions: 3,
            }),
            checkpoint_tainted: true,
            failed_turn: false,
        },
        RewindPoint {
            uuid: "u-2".to_owned(),
            parent_uuid: Some("u-1".to_owned()),
            content: "Write chapter one".to_owned(),
            timestamp: "2026-01-01T09:10:00Z".to_owned(),
            branch_head_uuid: Some("h-2".to_owned()),
            turn_diff_stats: None,
            diff_stats: None,
            checkpoint_tainted: false,
            failed_turn: true,
        },
    ]
}

fn sample_sessions() -> Vec<SessionSummary> {
    vec![SessionSummary {
        session_id: "sess-abc1234567890".to_owned(),
        title: Some("Chapter 1 Drafting".to_owned()),
        preview: "Draft the opening train station scene".to_owned(),
        record_count: 28,
        updated_at: "2026-01-01T12:00:00Z".to_owned(),
        pending_gate: Some(SessionPendingGate {
            gate: "blueprint".to_owned(),
            summary: "Confirm blueprint".to_owned(),
        }),
        pending_engine_switch: None,
        pending_user_question: None,
        pending_permission: Some(SessionPendingPermission {
            tool: "shell_exec".to_owned(),
            command: Some("ls -la".to_owned()),
        }),
        pending_quality: None,
    }]
}

fn sample_skills() -> Vec<SkillCatalogItem> {
    vec![
        SkillCatalogItem {
            name: "vesicle-docs".to_owned(),
            scope: "bundled".to_owned(),
            description: "Inspect Prism Vesicle documentation and contracts".to_owned(),
            script_count: 0,
        },
        SkillCatalogItem {
            name: "scene-linter".to_owned(),
            scope: "project".to_owned(),
            description: "Run deterministic scene pacing checks".to_owned(),
            script_count: 2,
        },
    ]
}

fn full_state_with_all_13_modals() -> BottomSurfaceState {
    BottomSurfaceState {
        yolo: Some(YoloPromptState::new()),
        migration_review: Some(MigrationPromptState::new(sample_migration_report(
            MigrationVerdict::Warning,
        ))),
        permission: Some(PermissionPromptState::new(sample_permission_shell())),
        quality: Some(QualityDecisionPromptState::new(sample_quality_decision(
            true,
        ))),
        question: Some(QuestionPromptState::new(sample_question())),
        gate: Some(GatePromptState::new(sample_gate(true))),
        rewind: Some(RewindPickerState::new(sample_rewind_points(), true)),
        branch: Some(BranchPickerState::new(sample_branch_tree())),
        session: Some(SessionPickerState::new(sample_sessions())),
        skill_picker: Some(SkillPickerState::new(sample_skills())),
        quality_rewrite_confirm: Some(QualityRewriteConfirmState::new(QualityJudgeCandidate {
            provider_alias: "openai".to_owned(),
            model_id: "gpt-5".to_owned(),
            judge_timeout_ms: 45_000,
        })),
        quality_picker: Some(QualityPickerState::from_active_fallback(
            ExperimentalQualityMode::Off,
            "openai",
            "gpt-5",
        )),
        model: Some(ModelPickerState::new()),
        suppress_decision_panels: false,
    }
}

#[test]
fn bottom_surface_priority_order_matches_ts_oracle_on_chat_and_workspace() {
    let mut state = full_state_with_all_13_modals();
    assert_eq!(live_reading_kinds(&state).len(), 13);

    // Exact TS priority order when unsuppressed (Chat page):
    let expected_order = [
        BottomSurfaceKind::Yolo,
        BottomSurfaceKind::SessionMigration,
        BottomSurfaceKind::Permission,
        BottomSurfaceKind::Quality,
        BottomSurfaceKind::Question,
        BottomSurfaceKind::Gate,
        BottomSurfaceKind::Rewind,
        BottomSurfaceKind::Branch,
        BottomSurfaceKind::Session,
        BottomSurfaceKind::SkillPicker,
        BottomSurfaceKind::QualityRewriteConfirm,
        BottomSurfaceKind::QualityPicker,
        BottomSurfaceKind::Model,
        BottomSurfaceKind::Composer,
    ];

    for (idx, expected) in expected_order.iter().enumerate() {
        assert_eq!(
            resolve_bottom_surface_mode(&state).kind(),
            *expected,
            "priority mismatch at step {idx}"
        );
        match expected {
            BottomSurfaceKind::Yolo => state.yolo = None,
            BottomSurfaceKind::SessionMigration => state.migration_review = None,
            BottomSurfaceKind::Permission => state.permission = None,
            BottomSurfaceKind::Quality => state.quality = None,
            BottomSurfaceKind::Question => state.question = None,
            BottomSurfaceKind::Gate => state.gate = None,
            BottomSurfaceKind::Rewind => state.rewind = None,
            BottomSurfaceKind::Branch => state.branch = None,
            BottomSurfaceKind::Session => state.session = None,
            BottomSurfaceKind::SkillPicker => state.skill_picker = None,
            BottomSurfaceKind::QualityRewriteConfirm => state.quality_rewrite_confirm = None,
            BottomSurfaceKind::QualityPicker => state.quality_picker = None,
            BottomSurfaceKind::Model => state.model = None,
            BottomSurfaceKind::Composer => {}
        }
    }

    // On Workspace, the 4 mid-turn decisions collapse to the pending strip,
    // while user-opened pickers & confirms remain full-panel.
    let mut ws_state = BottomSurfaceState {
        permission: Some(PermissionPromptState::new(sample_permission_shell())),
        gate: Some(GatePromptState::new(sample_gate(false))),
        model: Some(ModelPickerState::new()),
        suppress_decision_panels: true,
        ..Default::default()
    };
    assert_eq!(
        ws_state.resolve_for_page(ShellPage::Workspace).kind(),
        BottomSurfaceKind::Model
    );
    assert_eq!(
        pending_decision_kind(&ws_state),
        Some(PendingDecisionKind::Permission)
    );

    // When YOLO covers a pending decision, pending_decision_kind returns None
    // so the strip never claims a covered decision.
    ws_state.yolo = Some(YoloPromptState::new());
    assert_eq!(
        ws_state.resolve_for_page(ShellPage::Workspace).kind(),
        BottomSurfaceKind::Yolo
    );
    assert_eq!(pending_decision_kind(&ws_state), None);
}

#[test]
fn ctrl_o_outranks_modals_and_reading_collapses_decisions_on_workspace_and_restores_reader() {
    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    let registry = sample_registry();
    let ctx = DispatchContext {
        width: 80,
        bottom_height: 11,
        reading_height: 22,
        registry: Some(&registry),
        palette,
    };

    let mut page = ShellPage::Chat;
    let mut state = BottomSurfaceState {
        gate: Some(GatePromptState::new(sample_gate(true))),
        ..Default::default()
    };
    let mut reader = ReadingController::new();

    // Enter expanded reading on Gate via Tab, then scroll down 3 lines.
    assert_eq!(
        dispatch_bottom_surface_key(
            press(KeyCode::Tab),
            &mut page,
            &mut state,
            &mut reader,
            &ctx
        ),
        BottomSurfaceDispatch::ReadingHandled
    );
    assert!(reader.is_active());
    assert!(reader.is_expanded());
    for _ in 0..3 {
        assert_eq!(
            dispatch_bottom_surface_key(
                press(KeyCode::Down),
                &mut page,
                &mut state,
                &mut reader,
                &ctx,
            ),
            BottomSurfaceDispatch::ReadingHandled
        );
    }
    assert_eq!(reader.start(), 3);

    // Ctrl+O outranks active expanded reading and the pending Gate modal.
    assert_eq!(
        dispatch_bottom_surface_key(ctrl('o'), &mut page, &mut state, &mut reader, &ctx),
        BottomSurfaceDispatch::PageSwitched(ShellPage::Workspace)
    );
    assert_eq!(page, ShellPage::Workspace);
    assert_eq!(
        state.resolve_for_page(page).kind(),
        BottomSurfaceKind::Composer
    );
    assert!(!reader.is_active());
    assert!(composer_enter_blocked_by_pending_decision(&state, page));

    // Pending strip is localized via vesicle-i18n and paid from body_height.
    let strip_en = pending_decision_strip(&state, page, 80, Locale::En).expect("en strip");
    let strip_zh = pending_decision_strip(&state, page, 80, Locale::ZhCn).expect("zh strip");
    assert!(
        strip_en.contains("◆") && strip_en.contains("Stop gate") && strip_en.contains("Ctrl+O")
    );
    assert!(strip_zh.contains("◆") && strip_zh.contains("阶段门控") && strip_zh.contains("Ctrl+O"));
    assert_eq!(
        pending_decision_strip(&state, ShellPage::Chat, 80, Locale::En),
        None
    );

    let base_layout = LayoutMetrics::resolve(LayoutInput::new(80, 24));
    let mut ws_input = LayoutInput::new(80, 24);
    ws_input.has_pending_strip = true;
    let ws_layout = LayoutMetrics::resolve(ws_input);
    assert_eq!(ws_layout.bottom_height, base_layout.bottom_height);
    assert_eq!(ws_layout.body_height, base_layout.body_height - 1);
    assert_eq!(ws_layout.pending_strip_height, 1);

    // On Workspace, plain Enter refuses send/queue while regular typing passes to composer.
    assert_eq!(
        dispatch_bottom_surface_key(
            press(KeyCode::Enter),
            &mut page,
            &mut state,
            &mut reader,
            &ctx
        ),
        BottomSurfaceDispatch::ComposerEnterBlocked
    );
    assert_eq!(
        dispatch_bottom_surface_key(
            press(KeyCode::Char('a')),
            &mut page,
            &mut state,
            &mut reader,
            &ctx,
        ),
        BottomSurfaceDispatch::PassToComposer
    );

    // Ctrl+O back to Chat restores the Gate reader at its exact scrolled row!
    assert_eq!(
        dispatch_bottom_surface_key(ctrl('o'), &mut page, &mut state, &mut reader, &ctx),
        BottomSurfaceDispatch::PageSwitched(ShellPage::Chat)
    );
    assert!(reader.is_active());
    assert!(reader.is_expanded());
    assert_eq!(reader.start(), 3);

    // User-opened picker reading follows Ctrl+O across both pages.
    state.gate = None;
    state.model = Some(ModelPickerState::new());
    sync_reader_for_surface(&state, page, &mut reader, &ctx);
    // Closing gate pruned its reader state.
    assert_eq!(reader.tracked_kind_count(), 1);
    assert_eq!(
        dispatch_bottom_surface_key(
            press(KeyCode::BackTab),
            &mut page,
            &mut state,
            &mut reader,
            &ctx,
        ),
        BottomSurfaceDispatch::ReadingHandled
    );
    assert!(reader.is_active());
    assert_eq!(
        dispatch_bottom_surface_key(ctrl('o'), &mut page, &mut state, &mut reader, &ctx),
        BottomSurfaceDispatch::PageSwitched(ShellPage::Workspace)
    );
    assert_eq!(
        state.resolve_for_page(page).kind(),
        BottomSurfaceKind::Model
    );
    assert!(reader.is_active());
}

#[test]
fn reading_markdown_vs_literal_title_once_and_return_never_submits_or_clears_notes() {
    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    let registry = sample_registry();
    let opts = ReadingProjectionOptions {
        width: 80,
        height: 10,
        registry: Some(&registry),
    };

    // Gate renders summary as Markdown (bold + strict double-tilde).
    let gate_state = GatePromptState::new(sample_gate(false));
    let gate_doc = project_reading_document(
        &vesicle_tui::panels::BottomSurfaceMode::Gate(&gate_state),
        &opts,
    )
    .expect("gate doc");
    let gate_rows = build_reading_rows(&gate_doc, 76, palette);
    let gate_rendered: Vec<String> = gate_rows.iter().map(|r| r.line.to_string()).collect();
    assert!(
        gate_rendered
            .iter()
            .any(|l| l.contains("Ready to proceed with ~literal~ and struck."))
    );
    assert!(gate_rows.iter().any(|r| {
        r.line
            .spans
            .iter()
            .any(|s| s.content == "Ready" && s.style.add_modifier.contains(Modifier::BOLD))
    }));
    assert!(gate_rows.iter().any(|r| {
        r.line
            .spans
            .iter()
            .any(|s| s.content == "struck" && s.style.add_modifier.contains(Modifier::CROSSED_OUT))
    }));

    // Permission keeps shell command and MCP JSON strictly literal.
    let perm_state = PermissionPromptState::new(sample_permission_mcp());
    let perm_doc = project_reading_document(
        &vesicle_tui::panels::BottomSurfaceMode::Permission(&perm_state),
        &opts,
    )
    .expect("perm doc");
    let perm_rows = build_reading_rows(&perm_doc, 76, palette);
    let perm_all = perm_rows
        .iter()
        .map(|r| r.line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(perm_all.contains("**literal** ~~tilde~~"));
    assert!(perm_rows.iter().all(|r| {
        r.line
            .spans
            .iter()
            .all(|s| !s.style.add_modifier.contains(Modifier::CROSSED_OUT))
    }));

    // Title appears ONCE inside scrollable rows, never duplicated in a sticky header.
    let long_gate = GatePromptState::new(sample_gate(true));
    let long_doc = project_reading_document(
        &vesicle_tui::panels::BottomSurfaceMode::Gate(&long_gate),
        &opts,
    )
    .expect("long gate doc");
    assert!(long_doc.hidden);
    let mut reader = ReadingController::new();
    reader.sync(Some(long_doc), &[BottomSurfaceKind::Gate], 80, 12, palette);
    assert!(reader.handle_key(press(KeyCode::Tab)));
    assert!(reader.is_expanded());

    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("test backend");
    terminal
        .draw(|frame| {
            render_reading_view(
                frame.area(),
                frame.buffer_mut(),
                &reader,
                palette,
                Locale::En,
            );
        })
        .expect("draw top");
    let frame_top = buffer_text(&terminal);
    assert_eq!(frame_top.matches("Stop Gate: blueprint-review").count(), 1);
    assert!(frame_top.contains("lines 1-"));

    // Scroll down past row 0 -> title scrolls off (proving no sticky duplicate header).
    assert!(reader.handle_key(press(KeyCode::Down)));
    assert!(reader.handle_key(press(KeyCode::Down)));
    terminal
        .draw(|frame| {
            render_reading_view(
                frame.area(),
                frame.buffer_mut(),
                &reader,
                palette,
                Locale::En,
            );
        })
        .expect("draw scrolled");
    let frame_scrolled = buffer_text(&terminal);
    assert_eq!(
        frame_scrolled
            .matches("Stop Gate: blueprint-review")
            .count(),
        0
    );

    // Tab / Shift+Tab / Enter / Esc ONLY exit reading without submitting or clearing notes!
    let mut page = ShellPage::Chat;
    let mut surface = BottomSurfaceState {
        gate: Some(GatePromptState::new(sample_gate(true))),
        ..Default::default()
    };
    let mut note_reader = ReadingController::new();
    let ctx = DispatchContext {
        width: 80,
        bottom_height: 10,
        reading_height: 20,
        registry: Some(&registry),
        palette,
    };
    // Type a note on Confirm first.
    assert_eq!(
        dispatch_bottom_surface_key(
            press(KeyCode::Char('k')),
            &mut page,
            &mut surface,
            &mut note_reader,
            &ctx,
        ),
        BottomSurfaceDispatch::Gate(GatePromptOutcome::Handled)
    );
    assert_eq!(
        dispatch_bottom_surface_key(
            press(KeyCode::Char('e')),
            &mut page,
            &mut surface,
            &mut note_reader,
            &ctx,
        ),
        BottomSurfaceDispatch::Gate(GatePromptOutcome::Handled)
    );
    assert_eq!(surface.gate.as_ref().unwrap().feedback.value, "ke");

    for exit_key in [
        press(KeyCode::Tab),
        press(KeyCode::BackTab),
        press(KeyCode::Enter),
        press(KeyCode::Esc),
    ] {
        assert_eq!(
            dispatch_bottom_surface_key(
                press(KeyCode::Tab),
                &mut page,
                &mut surface,
                &mut note_reader,
                &ctx,
            ),
            BottomSurfaceDispatch::ReadingHandled
        );
        assert!(note_reader.is_active());
        // Typing while reading active is swallowed and never mutates the note.
        assert_eq!(
            dispatch_bottom_surface_key(
                press(KeyCode::Char('Z')),
                &mut page,
                &mut surface,
                &mut note_reader,
                &ctx,
            ),
            BottomSurfaceDispatch::ReadingHandled
        );
        assert_eq!(
            dispatch_bottom_surface_key(exit_key, &mut page, &mut surface, &mut note_reader, &ctx,),
            BottomSurfaceDispatch::ReadingHandled
        );
        assert!(!note_reader.is_active());
        assert_eq!(surface.gate.as_ref().unwrap().feedback.value, "ke");
        assert_eq!(
            surface.gate.as_ref().unwrap().focused,
            GateFocusTarget::Confirm
        );
    }

    // Busy mutation phase refuses reading activation.
    surface.gate.as_mut().unwrap().busy = true;
    sync_reader_for_surface(&surface, page, &mut note_reader, &ctx);
    assert!(!note_reader.is_available());
    assert!(!note_reader.handle_key(press(KeyCode::Tab)));
}

#[test]
fn reading_resize_preserves_anchor_80_to_120_to_80_and_mouse_wheel_updates_anchor() {
    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    let long_para = "Paragraph one carries enough prose to wrap across several lines at eighty columns while staying compact at one hundred twenty columns so we can verify exact logical anchor round-tripping.";
    let second_para = "Paragraph two starts a distinct block with additional wrapped text so scrolling into block two and resizing preserves the exact block, line, and column offset across relayout passes.";
    let doc = ReadingDocument::new(
        BottomSurfaceKind::Gate,
        "id-resize",
        "gate",
        "Resize Anchor Test",
        vec![
            ReadingBlock::Markdown(long_para.to_owned()),
            ReadingBlock::Literal(second_para.to_owned()),
            ReadingBlock::Literal(
                (1..=20)
                    .map(|i| format!("tail line {i}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
        ],
        true,
        true,
    );

    let mut reader = ReadingController::new();
    reader.sync(Some(doc), &[BottomSurfaceKind::Gate], 80, 10, palette);
    assert!(reader.handle_key(press(KeyCode::Tab)));

    // Use mouse-wheel scroll to move down into block 2 and verify anchor updates immediately.
    assert!(reader.scroll_wheel(4));
    let start_80 = reader.start();
    let anchor_80 = reader.anchor().cloned().expect("anchor");
    assert_eq!(start_80, 4);
    assert!(anchor_80.block >= 1);

    // Resize 80 -> 120: anchor itself stays untouched and start stays on same block.
    reader.relayout(120, 10, palette);
    assert_eq!(reader.anchor(), Some(&anchor_80));
    let row_at_120 = &reader.rows()[reader.start()];
    assert_eq!(row_at_120.anchor.block, anchor_80.block);

    // Resize 120 -> 80: exact original row index is restored.
    reader.relayout(80, 10, palette);
    assert_eq!(reader.start(), start_80);
    assert_eq!(reader.anchor(), Some(&anchor_80));

    // Wheel up clamps at 0.
    assert!(reader.scroll_wheel(-50));
    assert_eq!(reader.start(), 0);
}

#[test]
fn gate_type_to_note_vs_permission_allow_swallows_typing_and_reject_renders_note() {
    let palette = ThemePalette::for_mode(ThemeMode::Dark);

    // 1. Gate: plain typing on Confirm auto-arms note; paste appends; Enter submits feedback.
    let mut gate = GatePromptState::new(sample_gate(false));
    assert!(!gate.composer_is_active());
    assert_eq!(
        gate.handle_key(press(KeyCode::Char('o')), Some(60)),
        GatePromptOutcome::Handled
    );
    assert_eq!(gate.feedback_mode, Some(GateFocusTarget::Confirm));
    assert_eq!(gate.feedback.value, "o");
    assert!(gate.handle_paste("k, proceed"));
    assert_eq!(gate.feedback.value, "ok, proceed");
    match gate.handle_key(press(KeyCode::Enter), Some(60)) {
        GatePromptOutcome::Submitted {
            resolution,
            summarize_context,
        } => {
            assert_eq!(resolution.decision, GateDecision::Confirm);
            assert_eq!(resolution.feedback.as_deref(), Some("ok, proceed"));
            assert!(!summarize_context);
        }
        other => panic!("expected Submitted, got {other:?}"),
    }

    // Engine switch ConfirmSummary option has no note and sets summarize_context = true.
    let mut eng = GatePromptState::for_engine_switch(
        "etl",
        &EngineSwitchRequest {
            target_engine: "weaver".to_owned(),
            reason: "Ready to draft".to_owned(),
            handoff_summary: "Blueprint approved".to_owned(),
            recommended_next_action: Some("Draft ch01".to_owned()),
        },
    );
    assert_eq!(
        eng.handle_key(press(KeyCode::Down), Some(60)),
        GatePromptOutcome::Handled
    );
    assert_eq!(eng.focused, GateFocusTarget::ConfirmSummary);
    assert!(!eng.composer_is_active());
    assert!(eng.handle_paste("ignored on summary"));
    assert!(eng.feedback.value.is_empty());
    match eng.handle_key(press(KeyCode::Enter), Some(60)) {
        GatePromptOutcome::Submitted {
            resolution,
            summarize_context,
        } => {
            assert_eq!(resolution.decision, GateDecision::Confirm);
            assert!(summarize_context);
        }
        other => panic!("expected Submitted, got {other:?}"),
    }

    // Esc clears feedback and moves focus to Reject.
    let _ = gate.handle_key(press(KeyCode::Esc), Some(60));
    assert_eq!(gate.focused, GateFocusTarget::Reject);
    assert!(gate.feedback.value.is_empty());
    assert!(gate.composer_is_active());

    // 2. Permission: Allow swallows typing & paste; Reject always renders & submits note.
    let mut perm = PermissionPromptState::new(sample_permission_shell());
    assert_eq!(perm.focused, GateFocusTarget::Confirm);
    assert_eq!(
        perm.handle_key(press(KeyCode::Char('x')), Some(60)),
        PermissionPromptOutcome::Handled
    );
    assert!(perm.handle_paste("should not stick"));
    assert!(perm.feedback.value.is_empty());

    // Move to Reject -> composer renders immediately in 80x14 frame.
    assert_eq!(
        perm.handle_key(press(KeyCode::Down), Some(60)),
        PermissionPromptOutcome::Handled
    );
    assert_eq!(perm.focused, GateFocusTarget::Reject);

    let mut terminal = Terminal::new(TestBackend::new(80, 14)).expect("backend");
    terminal
        .draw(|frame| {
            vesicle_tui::panels::render_permission_prompt(
                frame.area(),
                frame.buffer_mut(),
                &perm,
                PromptZone::Options,
                palette,
            );
        })
        .expect("draw permission");
    let rendered = buffer_text(&terminal);
    assert!(rendered.contains("HOST COMMAND"));
    assert!(rendered.contains("Optional feedback for the model"));

    let _ = perm.handle_key(press(KeyCode::Char('n')), Some(60));
    let _ = perm.handle_key(press(KeyCode::Char('o')), Some(60));
    match perm.handle_key(press(KeyCode::Enter), Some(60)) {
        PermissionPromptOutcome::Submitted(PermissionResolution::Reject { feedback, .. }) => {
            assert_eq!(feedback.as_deref(), Some("no"));
        }
        other => panic!("expected Reject with feedback, got {other:?}"),
    }
}

#[test]
fn question_and_quality_decision_prompts_enforce_contracts() {
    let mut q = QuestionPromptState::new(sample_question());
    assert!(!q.composer_is_active());
    // Move to Freeform option (index 2).
    assert_eq!(
        q.handle_key(press(KeyCode::Down), Some(60)),
        QuestionPromptOutcome::Handled
    );
    assert_eq!(
        q.handle_key(press(KeyCode::Down), Some(60)),
        QuestionPromptOutcome::Handled
    );
    assert!(q.composer_is_active());
    let _ = q.handle_key(press(KeyCode::Char('2')), Some(60));
    let _ = q.handle_key(press(KeyCode::Char('n')), Some(60));
    let _ = q.handle_key(press(KeyCode::Char('d')), Some(60));
    match q.handle_key(press(KeyCode::Enter), Some(60)) {
        QuestionPromptOutcome::Submitted(ans) => {
            assert_eq!(ans.selected_index, 2);
            assert_eq!(ans.freeform_text.as_deref(), Some("2nd"));
        }
        other => panic!("expected freeform submit, got {other:?}"),
    }
    // Esc clears freeform text.
    match q.handle_key(press(KeyCode::Esc), Some(60)) {
        QuestionPromptOutcome::Status(msg) => assert!(msg.contains("Narrative POV")),
        other => panic!("expected status, got {other:?}"),
    }
    assert!(q.freeform.value.is_empty());

    // Quality decision blocks retry when can_retry == false.
    let mut qd = QualityDecisionPromptState::new(sample_quality_decision(false));
    match qd.handle_key(press(KeyCode::Enter)) {
        QualityDecisionOutcome::Status(msg) => assert!(msg.contains("verified harness mismatch")),
        other => panic!("expected blocked status, got {other:?}"),
    }
    assert_eq!(
        qd.handle_key(press(KeyCode::Down)),
        QualityDecisionOutcome::Handled
    );
    assert_eq!(
        qd.handle_key(press(KeyCode::Enter)),
        QualityDecisionOutcome::Submitted(QualityDecisionResolution::Accept)
    );
    assert_eq!(
        qd.handle_key(press(KeyCode::Down)),
        QualityDecisionOutcome::Handled
    );
    assert_eq!(
        qd.handle_key(press(KeyCode::Enter)),
        QualityDecisionOutcome::Submitted(QualityDecisionResolution::Stop)
    );
}

#[test]
fn two_stage_red_confirms_enforce_stage_1_to_2_and_blocking_migration_refusal() {
    // YOLO 1 -> 2 -> Confirmed.
    let mut yolo = YoloPromptState::new();
    assert_eq!(yolo.stage, ConfirmStage::Stage1);
    assert_eq!(
        yolo.handle_key(press(KeyCode::Enter)),
        TwoStageConfirmOutcome::AdvancedToStage2
    );
    assert_eq!(yolo.stage, ConfirmStage::Stage2);
    assert_eq!(
        yolo.handle_key(press(KeyCode::Enter)),
        TwoStageConfirmOutcome::Confirmed
    );
    // Toggle to Reject cancels.
    let mut yolo_cancel = YoloPromptState::new();
    assert_eq!(
        yolo_cancel.handle_key(press(KeyCode::Down)),
        TwoStageConfirmOutcome::Handled
    );
    assert_eq!(yolo_cancel.focused, ConfirmFocus::Reject);
    assert_eq!(
        yolo_cancel.handle_key(press(KeyCode::Enter)),
        TwoStageConfirmOutcome::Cancelled
    );

    // Quality rewrite 1 -> 2 -> Confirmed, busy swallows keys.
    let mut rw = QualityRewriteConfirmState::new(QualityJudgeCandidate {
        provider_alias: "openai".to_owned(),
        model_id: "gpt-5".to_owned(),
        judge_timeout_ms: 45_000,
    });
    assert_eq!(
        rw.handle_key(press(KeyCode::Enter)),
        TwoStageConfirmOutcome::AdvancedToStage2
    );
    rw.busy = true;
    assert_eq!(
        rw.handle_key(press(KeyCode::Enter)),
        TwoStageConfirmOutcome::Handled
    );
    rw.busy = false;
    assert_eq!(
        rw.handle_key(press(KeyCode::Enter)),
        TwoStageConfirmOutcome::Confirmed
    );

    // Migration blocking report sorts blocking first and refuses confirmation.
    let mut blocked =
        MigrationPromptState::new(sample_migration_report(MigrationVerdict::Blocking));
    assert_eq!(
        blocked.ordered_findings()[0].severity,
        MigrationFindingSeverity::Blocking
    );
    assert_eq!(
        blocked.handle_key(press(KeyCode::Enter)),
        TwoStageConfirmOutcome::Cancelled
    );

    // Warning migration allows 1 -> 2 -> Confirmed.
    let mut warn_mig =
        MigrationPromptState::new(sample_migration_report(MigrationVerdict::Warning));
    assert_eq!(
        warn_mig.handle_key(press(KeyCode::Enter)),
        TwoStageConfirmOutcome::AdvancedToStage2
    );
    assert_eq!(
        warn_mig.handle_key(press(KeyCode::Enter)),
        TwoStageConfirmOutcome::Confirmed
    );
}

#[test]
fn pickers_enforce_read_only_branch_confirm_rewind_current_row_and_quality_change_judge() {
    let registry = sample_registry();

    // 1. Rewind defaults to virtual (current) row; Enter on point opens confirm; Summarize accepts typing.
    let mut rewind = RewindPickerState::new(sample_rewind_points(), true);
    assert!(rewind.is_on_current_row());
    assert_eq!(
        rewind.handle_key(press(KeyCode::Enter), Some(60)),
        RewindPickerOutcome::Closed
    );
    // Up twice -> point 0 (which has diff_stats -> Both/Conversation/Code/Summarize/Nevermind).
    let _ = rewind.handle_key(press(KeyCode::Up), Some(60));
    let _ = rewind.handle_key(press(KeyCode::Up), Some(60));
    assert_eq!(
        rewind.handle_key(press(KeyCode::Enter), Some(60)),
        RewindPickerOutcome::Handled
    );
    assert!(rewind.target.is_some());
    // Move to Summarize (index 3), type feedback, press Enter.
    for _ in 0..3 {
        let _ = rewind.handle_key(press(KeyCode::Down), Some(60));
    }
    let _ = rewind.handle_key(press(KeyCode::Char('k')), Some(60));
    let _ = rewind.handle_key(press(KeyCode::Char('e')), Some(60));
    let _ = rewind.handle_key(press(KeyCode::Char('e')), Some(60));
    let _ = rewind.handle_key(press(KeyCode::Char('p')), Some(60));
    match rewind.handle_key(press(KeyCode::Enter), Some(60)) {
        RewindPickerOutcome::Execute {
            option,
            summary_feedback,
            ..
        } => {
            assert_eq!(option, RewindRestoreOption::Summarize);
            assert_eq!(summary_feedback.as_deref(), Some("keep"));
        }
        other => panic!("expected Summarize execute, got {other:?}"),
    }

    // 2. Branch tree expands active path by default, selects deepest active candidate,
    //    unfolds inactive nested subtree, and NEVER emits ConfirmSwitch before confirm step.
    let mut branch = BranchPickerState::new(sample_branch_tree());
    assert_eq!(branch.rows().len(), 3); // fork-root, cand-inactive, cand-active
    assert_eq!(branch.selected, 2); // deepest active candidate

    // Navigate up to cand-inactive and press Right to unfold its nested inactive fork!
    let _ = branch.handle_key(press(KeyCode::Up));
    assert_eq!(branch.selected, 1);
    let _ = branch.handle_key(press(KeyCode::Right));
    assert_eq!(branch.rows().len(), 4); // reveals fork-nested-inactive
    // Move into nested fork and unfold it too.
    let _ = branch.handle_key(press(KeyCode::Down));
    let _ = branch.handle_key(press(KeyCode::Right));
    assert_eq!(branch.rows().len(), 5); // reveals cand-deep
    // Move to cand-deep, press Enter -> opens confirm (no switch yet!).
    let _ = branch.handle_key(press(KeyCode::Down));
    assert_eq!(
        branch.handle_key(press(KeyCode::Enter)),
        BranchPickerOutcome::ConfirmSwitchOpened {
            endpoint_uuid: "end-deep".to_owned(),
        }
    );
    assert!(branch.confirm.is_some());
    // Esc cancels confirm back to tree.
    assert_eq!(
        branch.handle_key(press(KeyCode::Esc)),
        BranchPickerOutcome::Handled
    );
    assert!(branch.confirm.is_none());
    // Re-open confirm and confirm switch -> emits ConfirmSwitch.
    let _ = branch.handle_key(press(KeyCode::Enter));
    assert_eq!(
        branch.handle_key(press(KeyCode::Enter)),
        BranchPickerOutcome::ConfirmSwitch {
            endpoint_uuid: "end-deep".to_owned(),
        }
    );
    // Navigate back to fork-root and press 'r' -> regenerate confirm -> confirm.
    branch.confirm = None;
    branch.selected = 0;
    assert_eq!(
        branch.handle_key(press(KeyCode::Char('r'))),
        BranchPickerOutcome::Handled
    );
    assert_eq!(
        branch.handle_key(press(KeyCode::Enter)),
        BranchPickerOutcome::ConfirmRegenerate {
            fork_record_uuid: "fork-root".to_owned(),
        }
    );

    // 3. Session picker primary title + preview + pending badge.
    let mut sessions = SessionPickerState::new(sample_sessions());
    match sessions.handle_key(press(KeyCode::Enter)) {
        SessionPickerOutcome::Selected(summary) => {
            assert_eq!(summary.title.as_deref(), Some("Chapter 1 Drafting"));
        }
        other => panic!("expected Selected, got {other:?}"),
    }

    // 4. Skill picker selects and activates catalog item matching TS OptionPicker.
    let mut skill = SkillPickerState::new(sample_skills());
    let _ = skill.handle_key(press(KeyCode::Down));
    assert_eq!(
        skill.handle_key(press(KeyCode::Enter)),
        SkillPickerOutcome::Activate("scene-linter".to_owned())
    );

    // 5. Model picker 2-stage provider -> model -> Selected, Esc steps back.
    let mut model = ModelPickerState::new();
    assert_eq!(model.step, ModelPickerStep::Provider);
    assert_eq!(
        model.handle_key(press(KeyCode::Enter), &registry),
        ModelPickerOutcome::Handled
    );
    assert_eq!(model.step, ModelPickerStep::Model);
    assert_eq!(
        model.handle_key(press(KeyCode::Esc), &registry),
        ModelPickerOutcome::Handled
    );
    assert_eq!(model.step, ModelPickerStep::Provider);
    let _ = model.handle_key(press(KeyCode::Down), &registry);
    let _ = model.handle_key(press(KeyCode::Enter), &registry);
    assert_eq!(
        model.handle_key(press(KeyCode::Enter), &registry),
        ModelPickerOutcome::Selected {
            provider_id: "anthropic".to_owned(),
            model_id: "claude-sonnet".to_owned(),
        }
    );

    // 6. Quality picker require_change_judge routes observe/rewrite to Provider step.
    let mut qp = QualityPickerState::new(
        ExperimentalQualityMode::Off,
        QualityJudgeCandidate {
            provider_alias: "stale".to_owned(),
            model_id: "missing".to_owned(),
            judge_timeout_ms: 45_000,
        },
        None,
        true,
    );
    // Select "rewrite" (index 2).
    let _ = qp.handle_key(press(KeyCode::Down), Some(&registry));
    let _ = qp.handle_key(press(KeyCode::Down), Some(&registry));
    match qp.handle_key(press(KeyCode::Enter), Some(&registry)) {
        QualityPickerOutcome::Status(msg) => assert!(msg.contains("Change Judge")),
        other => panic!("expected Change Judge redirect, got {other:?}"),
    }
    assert_eq!(qp.step, QualityPickerStep::Provider);
    // Pick openai -> gpt-5 -> clears require_change_judge and returns to Mode step.
    let _ = qp.handle_key(press(KeyCode::Enter), Some(&registry));
    assert_eq!(qp.step, QualityPickerStep::Model);
    let _ = qp.handle_key(press(KeyCode::Enter), Some(&registry));
    assert_eq!(qp.step, QualityPickerStep::Mode);
    assert!(!qp.require_change_judge);
    // Now selecting rewrite stages confirmation!
    let _ = qp.handle_key(press(KeyCode::Down), Some(&registry));
    let _ = qp.handle_key(press(KeyCode::Down), Some(&registry));
    assert_eq!(
        qp.handle_key(press(KeyCode::Enter), Some(&registry)),
        QualityPickerOutcome::StageRewrite(QualityJudgeCandidate {
            provider_alias: "openai".to_owned(),
            model_id: "gpt-5".to_owned(),
            judge_timeout_ms: 45_000,
        })
    );
}

#[test]
fn windows_key_release_events_are_ignored_everywhere() {
    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    let registry = sample_registry();
    let ctx = DispatchContext {
        width: 80,
        bottom_height: 11,
        reading_height: 20,
        registry: Some(&registry),
        palette,
    };

    let mut page = ShellPage::Chat;
    let mut state = BottomSurfaceState {
        yolo: Some(YoloPromptState::new()),
        ..Default::default()
    };
    let mut reader = ReadingController::new();

    for ev in [
        release(KeyCode::Char('o'), KeyModifiers::CONTROL),
        release(KeyCode::Tab, KeyModifiers::NONE),
        release(KeyCode::Enter, KeyModifiers::NONE),
        release(KeyCode::Esc, KeyModifiers::NONE),
    ] {
        assert_eq!(
            dispatch_bottom_surface_key(ev, &mut page, &mut state, &mut reader, &ctx),
            BottomSurfaceDispatch::Ignored
        );
    }
    assert_eq!(page, ShellPage::Chat);
    assert!(!reader.is_active());
    assert_eq!(state.yolo.as_ref().unwrap().stage, ConfirmStage::Stage1);
}

#[test]
fn all_13_surfaces_project_reading_and_render_cleanly_at_80x24() {
    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    let registry = sample_registry();
    let opts = ReadingProjectionOptions {
        width: 80,
        height: 12,
        registry: Some(&registry),
    };

    let mut child_perm = sample_permission_mcp();
    child_perm.agent = Some(PermissionAgent {
        run_id: "run-9".to_owned(),
        handle: "critic".to_owned(),
        parent_session_id: "sess-1".to_owned(),
    });

    let cases: Vec<BottomSurfaceState> = vec![
        BottomSurfaceState {
            yolo: Some(YoloPromptState::new()),
            ..Default::default()
        },
        BottomSurfaceState {
            migration_review: Some(MigrationPromptState::new(sample_migration_report(
                MigrationVerdict::Blocking,
            ))),
            ..Default::default()
        },
        BottomSurfaceState {
            permission: Some(PermissionPromptState::new(child_perm)),
            ..Default::default()
        },
        BottomSurfaceState {
            quality: Some(QualityDecisionPromptState::new(sample_quality_decision(
                true,
            ))),
            ..Default::default()
        },
        BottomSurfaceState {
            question: Some(QuestionPromptState::new(sample_question())),
            ..Default::default()
        },
        BottomSurfaceState {
            gate: Some(GatePromptState::new(sample_gate(true))),
            ..Default::default()
        },
        BottomSurfaceState {
            rewind: Some(RewindPickerState::new(sample_rewind_points(), true)),
            ..Default::default()
        },
        BottomSurfaceState {
            branch: Some(BranchPickerState::new(sample_branch_tree())),
            ..Default::default()
        },
        BottomSurfaceState {
            session: Some(SessionPickerState::new(sample_sessions())),
            ..Default::default()
        },
        BottomSurfaceState {
            skill_picker: Some(SkillPickerState::new(sample_skills())),
            ..Default::default()
        },
        BottomSurfaceState {
            quality_rewrite_confirm: Some(QualityRewriteConfirmState::new(QualityJudgeCandidate {
                provider_alias: "openai".to_owned(),
                model_id: "gpt-5".to_owned(),
                judge_timeout_ms: 45_000,
            })),
            ..Default::default()
        },
        BottomSurfaceState {
            quality_picker: Some(QualityPickerState::from_active_fallback(
                ExperimentalQualityMode::Observe,
                "openai",
                "gpt-5",
            )),
            ..Default::default()
        },
        BottomSurfaceState {
            model: Some(ModelPickerState::new()),
            ..Default::default()
        },
    ];

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("backend");
    for mut state in cases {
        // Select a real rewind point so Rewind projects a document too.
        if let Some(rewind) = state.rewind.as_mut() {
            rewind.selected = 0;
        }
        let mode = resolve_bottom_surface_mode(&state);
        let doc = project_reading_document(&mode, &opts)
            .unwrap_or_else(|| panic!("expected reading doc for {:?}", mode.kind()));
        assert!(!doc.blocks.is_empty());

        let mut reader = ReadingController::new();
        reader.sync(Some(doc), &[mode.kind()], 80, 22, palette);

        let mut layout_in = LayoutInput::new(80, 24);
        layout_in.has_gate = mode.kind().is_decision_panel();
        layout_in.has_picker = !layout_in.has_gate;
        let metrics = LayoutMetrics::resolve(layout_in);
        let areas = compute_areas(Rect::new(0, 0, 80, 24), &metrics);

        let render_ctx = BottomSurfaceRenderContext {
            page: ShellPage::Chat,
            zone: reader.prompt_zone(),
            reading_available: reader.is_available(),
            registry: Some(&registry),
            palette,
        };
        terminal
            .draw(|frame| {
                let drawn = render_bottom_surface(
                    areas.bottom_surface,
                    frame.buffer_mut(),
                    &state,
                    &render_ctx,
                );
                assert!(drawn, "panel {:?} did not render", mode.kind());
            })
            .expect("draw panel");
        let text = buffer_text(&terminal);
        assert!(
            text.contains("Tab read details"),
            "missing shared reading hint for {:?}",
            mode.kind()
        );

        // Also test expanded reading view when hidden.
        if reader.document().is_some_and(|d| d.hidden) {
            assert!(reader.handle_key(press(KeyCode::Tab)));
            assert!(reader.is_expanded());
            let reading_area = expanded_reading_area(
                Rect::new(0, 0, 80, 24),
                metrics.header_height,
                metrics.footer_height,
            );
            terminal
                .draw(|frame| {
                    render_reading_view(
                        reading_area,
                        frame.buffer_mut(),
                        &reader,
                        palette,
                        Locale::En,
                    );
                })
                .expect("draw expanded reader");
            let expanded_text = buffer_text(&terminal);
            assert!(expanded_text.contains("Tab/Enter/Esc back"));
        }
    }

    // Composer projects None and renders pending strip cleanly on Workspace at 80x24.
    let composer_only = BottomSurfaceState::default();
    assert_eq!(
        project_reading_document(&resolve_bottom_surface_mode(&composer_only), &opts),
        None
    );

    let ws_pending = BottomSurfaceState {
        permission: Some(PermissionPromptState::new(sample_permission_shell())),
        suppress_decision_panels: true,
        ..Default::default()
    };
    let mut ws_in = LayoutInput::new(80, 24);
    ws_in.has_pending_strip = true;
    let ws_metrics = LayoutMetrics::resolve(ws_in);
    let ws_areas = compute_areas(Rect::new(0, 0, 80, 24), &ws_metrics);
    terminal
        .draw(|frame| {
            render_pending_decision_strip(
                ws_areas.pending_strip.expect("strip area"),
                frame.buffer_mut(),
                &ws_pending,
                ShellPage::Workspace,
                palette,
                Locale::En,
            );
        })
        .expect("draw pending strip");
    let strip_frame = buffer_text(&terminal);
    assert!(strip_frame.contains("◆ Pending Permission decision on Chat (Ctrl+O to answer)"));
}

#[test]
fn cjk_multibyte_editing_invalid_cursor_boundary_and_resize_anchor_preservation() {
    let palette = ThemePalette::for_mode(ThemeMode::Dark);

    // 1. Mid-UTF-8-char cursor in Gate inline feedback & Rewind summarize never panics,
    //    and long CJK input keeps the cursor glyph visible inside the 1-line window.
    let mut gate = GatePromptState::new(sample_gate(false));
    assert!(gate.handle_paste("中文长说明继续推进并且同时检查第三章与第四章人物动机的一致性问题"));
    // Deliberately point cursor into the middle of a 3-byte UTF-8 character.
    gate.feedback.cursor = 2;
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("backend");
    terminal
        .draw(|frame| {
            render_gate_prompt(
                frame.area(),
                frame.buffer_mut(),
                &gate,
                PromptZone::Options,
                palette,
            );
        })
        .expect("draw gate mid-char cursor");

    // Cursor at end of a long CJK string stays visible in the compact feedback line.
    gate.feedback.cursor = gate.feedback.value.len();
    terminal
        .draw(|frame| {
            render_gate_prompt(
                frame.area(),
                frame.buffer_mut(),
                &gate,
                PromptZone::Options,
                palette,
            );
        })
        .expect("draw gate end cursor");
    let frame = buffer_text(&terminal);
    assert!(
        frame.contains('▏'),
        "cursor glyph must stay visible on long CJK feedback: {frame}"
    );

    // Rewind summarize with mid-char cursor + relative timestamp + restore_description.
    let mut rewind = RewindPickerState::new(sample_rewind_points(), true);
    // Uppercase 'K' without SHIFT jumps to index 0; uppercase 'J' jumps to (current).
    let _ = rewind.handle_key(press(KeyCode::Char('K')), Some(60));
    assert_eq!(rewind.selected, 0);
    let _ = rewind.handle_key(press(KeyCode::Char('J')), Some(60));
    assert_eq!(rewind.selected, 2);
    let _ = rewind.handle_key(press(KeyCode::Char('K')), Some(60));
    let _ = rewind.handle_key(press(KeyCode::Enter), Some(60));
    // Move to Summarize (index 3) and set CJK feedback with mid-char cursor.
    for _ in 0..3 {
        let _ = rewind.handle_key(press(KeyCode::Down), Some(60));
    }
    rewind
        .summary_feedback
        .paste_text("保留前两章中文主线设定并总结后续内容");
    rewind.summary_feedback.cursor = 4; // mid-char byte offset
    terminal
        .draw(|frame| {
            render_rewind_picker(frame.area(), frame.buffer_mut(), &rewind, palette);
        })
        .expect("draw rewind summarize");
    let rewind_frame = buffer_text(&terminal);
    assert!(rewind_frame.contains("Messages after this point will be summarized."));
    assert!(rewind_frame.contains("ago") || rewind_frame.contains("just now"));

    // 2. CJK multi-byte resize anchor preservation 80 -> 120 -> 80.
    let cjk_doc = ReadingDocument::new(
        BottomSurfaceKind::Gate,
        "cjk-resize",
        "gate",
        "中文阅读锚点测试",
        vec![
            ReadingBlock::Markdown(
                "第一段包含足够长的中文叙事文本，用来验证在八十列宽度下换行到多行、而在一百二十列宽度下合并后的逻辑锚点稳定性与精确回退。".to_owned(),
            ),
            ReadingBlock::Literal(
                "第二段字面内容：角色档案与章节大纲在宽度变化前后必须保持精确块与字符偏移锚定，避免阅读器跳回顶部或错位到其他段落。".to_owned(),
            ),
            ReadingBlock::Literal(
                (1..=16)
                    .map(|i| format!("尾部第 {i} 行内容"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
        ],
        true,
        true,
    );
    let mut reader = ReadingController::new();
    reader.sync(Some(cjk_doc), &[BottomSurfaceKind::Gate], 80, 8, palette);
    assert!(reader.handle_key(press(KeyCode::Tab)));
    assert!(reader.scroll_wheel(3));
    let start_80 = reader.start();
    let anchor_80 = reader.anchor().cloned().expect("cjk anchor");
    reader.relayout(120, 8, palette);
    assert_eq!(reader.anchor(), Some(&anchor_80));
    reader.relayout(80, 8, palette);
    assert_eq!(reader.start(), start_80);
    assert_eq!(reader.anchor(), Some(&anchor_80));
}

#[test]
fn windows_altgr_printable_works_while_ctrl_alt_s_remains_shortcut() {
    let altgr =
        |ch: char| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL | KeyModifiers::ALT);

    assert!(is_altgr_printable(altgr('@')));
    assert!(is_altgr_printable(altgr('\\')));
    assert!(is_altgr_printable(altgr('{')));
    assert!(!is_altgr_printable(altgr('s')));
    assert!(!is_altgr_printable(altgr('S')));

    // 1. Gate: AltGr '@' auto-arms Confirm note; Ctrl+Alt+S does NOT arm or insert.
    let mut gate = GatePromptState::new(sample_gate(false));
    assert_eq!(
        gate.handle_key(altgr('s'), Some(60)),
        GatePromptOutcome::Ignored
    );
    assert!(!gate.composer_is_active());
    assert!(gate.feedback.value.is_empty());

    assert_eq!(
        gate.handle_key(altgr('@'), Some(60)),
        GatePromptOutcome::Handled
    );
    assert_eq!(
        gate.handle_key(altgr('{'), Some(60)),
        GatePromptOutcome::Handled
    );
    assert_eq!(gate.feedback_mode, Some(GateFocusTarget::Confirm));
    assert_eq!(gate.feedback.value, "@{");

    // 2. Permission: Allow swallows AltGr '@'; Reject inserts AltGr '\\' and '@'.
    let mut perm = PermissionPromptState::new(sample_permission_shell());
    assert_eq!(
        perm.handle_key(altgr('@'), Some(60)),
        PermissionPromptOutcome::Handled
    );
    assert!(perm.feedback.value.is_empty());
    let _ = perm.handle_key(press(KeyCode::Down), Some(60));
    assert_eq!(perm.focused, GateFocusTarget::Reject);
    assert_eq!(
        perm.handle_key(altgr('\\'), Some(60)),
        PermissionPromptOutcome::Handled
    );
    assert_eq!(
        perm.handle_key(altgr('@'), Some(60)),
        PermissionPromptOutcome::Handled
    );
    assert_eq!(perm.feedback.value, "\\@");
    // Ctrl+Alt+S is ignored rather than typed.
    assert_eq!(
        perm.handle_key(altgr('s'), Some(60)),
        PermissionPromptOutcome::Ignored
    );
    assert_eq!(perm.feedback.value, "\\@");

    // 3. Question freeform: AltGr '@' inserts; Ctrl+Alt+S ignored.
    let mut q = QuestionPromptState::new(sample_question());
    let _ = q.handle_key(press(KeyCode::Down), Some(60));
    let _ = q.handle_key(press(KeyCode::Down), Some(60));
    assert_eq!(
        q.handle_key(altgr('@'), Some(60)),
        QuestionPromptOutcome::Handled
    );
    assert_eq!(
        q.handle_key(altgr('s'), Some(60)),
        QuestionPromptOutcome::Ignored
    );
    assert_eq!(q.freeform.value, "@");
}

#[test]
fn reading_obscured_temporary_cover_and_unterminated_csi_boundaries() {
    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    let registry = sample_registry();
    let ctx = DispatchContext {
        width: 80,
        bottom_height: 11,
        reading_height: 20,
        registry: Some(&registry),
        palette,
    };

    // Unterminated CSI sequence must NOT swallow across `\n`.
    assert_eq!(reading_text("\x1b[31mred\x1b[0m"), "red");
    assert_eq!(reading_text("\x1b[123\nnext line"), "\nnext line");

    let mut page = ShellPage::Chat;
    let mut state = BottomSurfaceState {
        gate: Some(GatePromptState::new(sample_gate(true))),
        ..Default::default()
    };
    let mut reader = ReadingController::new();

    // Enter reading and scroll to line 4.
    assert_eq!(
        dispatch_bottom_surface_key(
            press(KeyCode::Tab),
            &mut page,
            &mut state,
            &mut reader,
            &ctx
        ),
        BottomSurfaceDispatch::ReadingHandled
    );
    assert!(reader.scroll_wheel(4));
    assert_eq!(reader.start(), 4);

    // Obscuring (e.g. BTW overlay) hides reader and blocks Tab/scroll without losing anchor.
    reader.set_obscured(true);
    assert!(!reader.is_available());
    assert!(!reader.is_active());
    assert!(!reader.is_expanded());
    assert!(!reader.scroll_wheel(2));
    assert!(!reader.handle_key(press(KeyCode::Tab)));

    reader.set_obscured(false);
    assert!(reader.is_active());
    assert!(reader.is_expanded());
    assert_eq!(reader.start(), 4);

    // Temporary cover by a higher-priority live modal (YOLO) preserves underlying Gate reader.
    state.yolo = Some(YoloPromptState::new());
    sync_reader_for_surface(&state, page, &mut reader, &ctx);
    assert_eq!(reader.document().unwrap().kind, BottomSurfaceKind::Yolo);
    assert!(!reader.is_active());

    // Closing YOLO restores Gate reader at its exact scrolled row!
    state.yolo = None;
    sync_reader_for_surface(&state, page, &mut reader, &ctx);
    assert_eq!(reader.document().unwrap().kind, BottomSurfaceKind::Gate);
    assert!(reader.is_active());
    assert!(reader.is_expanded());
    assert_eq!(reader.start(), 4);
}

#[test]
fn question_folding_parity_hint_height_post_mutation_sync_quality_strip_and_shift_enter() {
    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    let registry = sample_registry();

    // 1. QuestionPrompt 4-line question at min_panel_height folds in renderer AND sets doc.hidden = true.
    let q_state = QuestionPromptState::new(sample_question());
    let min_h = q_state.min_panel_height();
    let doc = project_reading_document(
        &vesicle_tui::panels::BottomSurfaceMode::Question(&q_state),
        &ReadingProjectionOptions {
            width: 80,
            height: min_h,
            registry: Some(&registry),
        },
    )
    .expect("question doc");
    assert!(
        doc.hidden,
        "4-line question folded at min_panel_height={min_h} must set doc.hidden=true"
    );

    let mut terminal = Terminal::new(TestBackend::new(80, min_h)).expect("backend");
    terminal
        .draw(|frame| {
            render_question_prompt(
                frame.area(),
                frame.buffer_mut(),
                &q_state,
                PromptZone::Options,
                palette,
            );
        })
        .expect("draw question at min height");
    let q_frame = buffer_text(&terminal);
    assert!(
        q_frame.contains("Tab to read"),
        "4-line question must render folded indicator at min_panel_height={min_h}: {q_frame}"
    );

    // 2. Post-mutation reader sync & bottom_height - 1 hint reservation:
    //    Moving selection in ModelPicker immediately updates reader.document() on the same dispatch!
    let mut page = ShellPage::Chat;
    let mut state = BottomSurfaceState {
        model: Some(ModelPickerState::new()),
        ..Default::default()
    };
    let mut reader = ReadingController::new();
    let ctx = DispatchContext {
        width: 80,
        bottom_height: 8,
        reading_height: 20,
        registry: Some(&registry),
        palette,
    };
    sync_reader_for_surface(&state, page, &mut reader, &ctx);
    assert_eq!(reader.document().unwrap().key, "Provider:openai");

    assert_eq!(
        dispatch_bottom_surface_key(
            press(KeyCode::Down),
            &mut page,
            &mut state,
            &mut reader,
            &ctx,
        ),
        BottomSurfaceDispatch::Model(ModelPickerOutcome::Handled)
    );
    assert_eq!(
        reader.document().unwrap().key,
        "Provider:anthropic",
        "reader must sync immediately after modal mutation (never 1 frame stale)"
    );

    // 3. Quality pending strip English text does not duplicate "decision",
    //    and Shift+Enter passes through on Workspace while plain Enter is blocked.
    let mut ws_state = BottomSurfaceState {
        quality: Some(QualityDecisionPromptState::new(sample_quality_decision(
            true,
        ))),
        suppress_decision_panels: true,
        ..Default::default()
    };
    let strip = pending_decision_strip(&ws_state, ShellPage::Workspace, 80, Locale::En)
        .expect("quality strip");
    assert_eq!(
        strip,
        "◆ Pending Quality decision on Chat (Ctrl+O to answer)"
    );
    let mut ws_page = ShellPage::Workspace;
    let mut ws_reader = ReadingController::new();
    assert_eq!(
        dispatch_bottom_surface_key(
            press(KeyCode::Enter),
            &mut ws_page,
            &mut ws_state,
            &mut ws_reader,
            &ctx,
        ),
        BottomSurfaceDispatch::ComposerEnterBlocked
    );
    assert_eq!(
        dispatch_bottom_surface_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
            &mut ws_page,
            &mut ws_state,
            &mut ws_reader,
            &ctx,
        ),
        BottomSurfaceDispatch::PassToComposer
    );
}

#[test]
fn degenerate_and_tiny_rects_never_panic_across_all_panels_and_reader() {
    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    let registry = sample_registry();
    let all_states: Vec<BottomSurfaceState> = vec![
        BottomSurfaceState {
            yolo: Some(YoloPromptState::new()),
            ..Default::default()
        },
        BottomSurfaceState {
            migration_review: Some(MigrationPromptState::new(sample_migration_report(
                MigrationVerdict::Warning,
            ))),
            ..Default::default()
        },
        BottomSurfaceState {
            permission: Some(PermissionPromptState::new(sample_permission_shell())),
            ..Default::default()
        },
        BottomSurfaceState {
            quality: Some(QualityDecisionPromptState::new(sample_quality_decision(
                true,
            ))),
            ..Default::default()
        },
        BottomSurfaceState {
            question: Some(QuestionPromptState::new(sample_question())),
            ..Default::default()
        },
        BottomSurfaceState {
            gate: Some(GatePromptState::new(sample_gate(true))),
            ..Default::default()
        },
        BottomSurfaceState {
            rewind: Some(RewindPickerState::new(sample_rewind_points(), true)),
            ..Default::default()
        },
        BottomSurfaceState {
            branch: Some(BranchPickerState::new(sample_branch_tree())),
            ..Default::default()
        },
        BottomSurfaceState {
            session: Some(SessionPickerState::new(sample_sessions())),
            ..Default::default()
        },
        BottomSurfaceState {
            skill_picker: Some(SkillPickerState::new(sample_skills())),
            ..Default::default()
        },
        BottomSurfaceState {
            quality_rewrite_confirm: Some(QualityRewriteConfirmState::new(QualityJudgeCandidate {
                provider_alias: "openai".to_owned(),
                model_id: "gpt-5".to_owned(),
                judge_timeout_ms: 45_000,
            })),
            ..Default::default()
        },
        BottomSurfaceState {
            quality_picker: Some(QualityPickerState::from_active_fallback(
                ExperimentalQualityMode::Observe,
                "openai",
                "gpt-5",
            )),
            ..Default::default()
        },
        BottomSurfaceState {
            model: Some(ModelPickerState::new()),
            ..Default::default()
        },
    ];

    let mut reader = ReadingController::new();
    let doc = project_reading_document(
        &resolve_bottom_surface_mode(&all_states[5]),
        &ReadingProjectionOptions {
            width: 80,
            height: 10,
            registry: Some(&registry),
        },
    )
    .expect("gate doc");
    reader.sync(Some(doc), &[BottomSurfaceKind::Gate], 80, 10, palette);
    assert!(reader.handle_key(press(KeyCode::Tab)));

    for (w, h) in [(0u16, 0u16), (1, 1), (4, 3)] {
        let mut terminal = Terminal::new(TestBackend::new(w.max(1), h.max(1))).expect("backend");
        let rect = Rect::new(0, 0, w, h);
        terminal
            .draw(|frame| {
                for state in &all_states {
                    let render_ctx = BottomSurfaceRenderContext {
                        page: ShellPage::Chat,
                        zone: PromptZone::Options,
                        reading_available: true,
                        registry: Some(&registry),
                        palette,
                    };
                    let _ = render_bottom_surface(rect, frame.buffer_mut(), state, &render_ctx);
                }
                render_reading_view(rect, frame.buffer_mut(), &reader, palette, Locale::En);
                render_pending_decision_strip(
                    rect,
                    frame.buffer_mut(),
                    &all_states[2],
                    ShellPage::Workspace,
                    palette,
                    Locale::En,
                );
            })
            .expect("draw tiny rect");
    }
}
