//! Full interactive `TuiApp` shell tests using a deterministic `TuiHostBridge`
//! and Ratatui `TestBackend` across `30x12`, `80x24`, and `140x40` viewports.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};
use tempfile::TempDir;
use vesicle_agent_loop::{
    interactions::{
        GateRequest, GateResolution, QuestionOptionKind, UserQuestionAnswer, UserQuestionOption,
        UserQuestionRequest,
    },
    provider::VesicleResponse,
};
use vesicle_i18n::Locale;
use vesicle_permissions::{PermissionMode, PermissionResolution};
use vesicle_providers::CancelToken;
use vesicle_tui::{
    app::{
        DynTitleWriter, HostEvent, HostSessionSnapshot, PendingHostInteraction, RewindBridgeResult,
        TuiApp, TuiAppConfig, TuiHostBridge,
    },
    chat_view::SidebarArtifact,
    clipboard::ClipboardBackend,
    commands::{
        AgentsAction, EffortTarget, InitCommandArgs, QualityAction, ReasoningDisplayMode,
        TitleAction,
    },
    composer::ComposerAttachment,
    panels::{
        BottomSurfaceKind, BranchBundleStatus, BranchTreeCandidate, BranchTreeFork,
        QualityDecisionResolution, RewindDiffStats, RewindPoint, RewindRestoreOption,
        SessionSummary, ShellPage, SkillCatalogItem, rewind_restore_options,
    },
    side_question::FrozenSideContext,
    terminal_title::{TerminalTitleConfig, TerminalTitleMode, TerminalTitleWriter},
    theme::{ThemeMode, ThemePreference},
    transcript::{StagePacketView, TranscriptBody, TranscriptItem, TranscriptRole},
    workspace::{ViewMode, WorkspaceFocusRegion},
    workspace_ops::{
        EditorLaunchError, EditorLauncher, ExternalDiskState, ExternalEditorHandoffOutcome,
        ExternalEditorHooks, ResolvedEditor, ValidationVerdict,
    },
};

fn press(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new_with_kind(
        code,
        modifiers,
        KeyEventKind::Press,
    ))
}

fn release(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new_with_kind(
        code,
        modifiers,
        KeyEventKind::Release,
    ))
}

fn type_str(app: &mut TuiApp, bridge: &mut dyn TuiHostBridge, text: &str) {
    for ch in text.chars() {
        app.handle_event(press(KeyCode::Char(ch), KeyModifiers::NONE), bridge);
    }
}

fn render_text(app: &mut TuiApp, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|frame| {
            app.render(frame.area(), frame.buffer_mut());
        })
        .expect("render frame");
    buffer_to_string(terminal.backend().buffer())
}

fn buffer_to_string(buf: &Buffer) -> String {
    let area = buf.area;
    let mut lines = Vec::with_capacity(usize::from(area.height));
    for y in area.y..area.y + area.height {
        let mut row = String::new();
        let mut x = area.x;
        while x < area.x + area.width {
            let sym = buf[(x, y)].symbol();
            row.push_str(sym);
            // Ratatui fills the trailing cell of double-width CJK glyphs with a space.
            if sym.chars().any(|c| c >= '\u{2E80}') && x + 1 < area.x + area.width {
                x += 2;
            } else {
                x += 1;
            }
        }
        lines.push(row);
    }
    lines.join("\n")
}

#[derive(Default)]
struct RecordingTitleWriter(Arc<Mutex<Vec<String>>>);

impl TerminalTitleWriter for RecordingTitleWriter {
    fn set_terminal_title(&mut self, title: &str) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(title.to_owned());
    }
}

struct MockBridge {
    snapshot: HostSessionSnapshot,
    events: Vec<HostEvent>,
    actions: Vec<String>,
    submitted_attachments: Vec<Vec<ComposerAttachment>>,
    sessions: Vec<SessionSummary>,
    branches: Vec<BranchTreeFork>,
    rewind_points: Vec<RewindPoint>,
    side_reply: Option<String>,
    auto_complete_turns: bool,
}

impl MockBridge {
    fn new(project_root: PathBuf) -> Self {
        let mut snapshot = HostSessionSnapshot {
            project_root,
            session_id: Some("sess-mock-1".to_owned()),
            session_path: ".vesicle/sessions/sess-mock-1.jsonl".to_owned(),
            engine: "etl".to_owned(),
            provider_id: "mock-provider".to_owned(),
            model_id: "mock-model".to_owned(),
            has_api_key: true,
            vision_enabled: true,
            ..HostSessionSnapshot::default()
        };
        snapshot.frozen_side_context = Some(FrozenSideContext::capture(
            "sess-mock-1",
            "etl",
            "mock-provider",
            "mock-model",
            None,
            None,
            true,
            "system",
            &[],
        ));
        Self {
            snapshot,
            events: Vec::new(),
            actions: Vec::new(),
            submitted_attachments: Vec::new(),
            sessions: vec![SessionSummary {
                session_id: "sess-prev".to_owned(),
                title: Some("Previous Outline".to_owned()),
                preview: "Outline act 1".to_owned(),
                record_count: 6,
                updated_at: "2026-01-01T00:00:00Z".to_owned(),
                pending_gate: None,
                pending_engine_switch: None,
                pending_user_question: None,
                pending_permission: None,
                pending_quality: None,
            }],
            branches: vec![BranchTreeFork {
                fork_record_uuid: "u-1".to_owned(),
                prompt_excerpt: "Draft hero".to_owned(),
                active_path: true,
                candidates: vec![
                    BranchTreeCandidate {
                        root_uuid: "a-1".to_owned(),
                        endpoint_uuid: "a-1".to_owned(),
                        excerpt: "Hero v1".to_owned(),
                        ts: "2026-01-01T00:00:01Z".to_owned(),
                        active_path: true,
                        authored_turn_count: 1,
                        bundle_status: BranchBundleStatus::Bundled,
                        tainted: false,
                        fork: None,
                    },
                    BranchTreeCandidate {
                        root_uuid: "a-2".to_owned(),
                        endpoint_uuid: "a-2".to_owned(),
                        excerpt: "Hero v2".to_owned(),
                        ts: "2026-01-01T00:00:02Z".to_owned(),
                        active_path: false,
                        authored_turn_count: 1,
                        bundle_status: BranchBundleStatus::Bundled,
                        tainted: false,
                        fork: None,
                    },
                ],
            }],
            rewind_points: vec![RewindPoint {
                uuid: "u-1".to_owned(),
                parent_uuid: None,
                content: "First prompt".to_owned(),
                timestamp: "2026-01-01T00:00:00Z".to_owned(),
                branch_head_uuid: Some("a-1".to_owned()),
                turn_diff_stats: None,
                diff_stats: None,
                checkpoint_tainted: false,
                failed_turn: false,
            }],
            side_reply: Some("Side explanation answer".to_owned()),
            auto_complete_turns: true,
        }
    }
}

impl TuiHostBridge for MockBridge {
    fn initial_snapshot(&mut self) -> Result<HostSessionSnapshot, String> {
        Ok(self.snapshot.clone())
    }

    fn poll_events(&mut self) -> Vec<HostEvent> {
        std::mem::take(&mut self.events)
    }

    fn start_turn(
        &mut self,
        prompt: &str,
        attachments: &[ComposerAttachment],
    ) -> Result<(), String> {
        self.actions.push(format!("turn:{prompt}"));
        self.submitted_attachments.push(attachments.to_vec());
        self.snapshot.transcript.push(TranscriptItem {
            id: format!("u-{}", self.actions.len()),
            role: TranscriptRole::User,
            body: TranscriptBody::User {
                text: prompt.to_owned(),
                images: Vec::new(),
            },
        });
        if self.auto_complete_turns {
            self.events.push(HostEvent::TurnCompleted {
                snapshot: Box::new(self.snapshot.clone()),
                notice: None,
            });
        }
        Ok(())
    }

    fn cancel_active_turn(&mut self) {
        self.actions.push("cancel".to_owned());
    }

    fn resolve_permission(
        &mut self,
        request_id: &str,
        _plan_hash: Option<&str>,
        _resolution: PermissionResolution,
    ) -> Result<(), String> {
        self.actions.push(format!("perm:{request_id}"));
        self.snapshot.pending_interaction = None;
        self.events.push(HostEvent::TurnCompleted {
            snapshot: Box::new(self.snapshot.clone()),
            notice: None,
        });
        Ok(())
    }

    fn resolve_gate(
        &mut self,
        tool_call_id: &str,
        resolution: GateResolution,
    ) -> Result<(), String> {
        self.actions
            .push(format!("gate:{tool_call_id}:{:?}", resolution.decision));
        self.snapshot.pending_interaction = None;
        self.events.push(HostEvent::TurnCompleted {
            snapshot: Box::new(self.snapshot.clone()),
            notice: Some("Gate approved".to_owned()),
        });
        Ok(())
    }

    fn resolve_question(
        &mut self,
        tool_call_id: &str,
        _answer: UserQuestionAnswer,
    ) -> Result<(), String> {
        self.actions.push(format!("question:{tool_call_id}"));
        self.snapshot.pending_interaction = None;
        self.events.push(HostEvent::TurnCompleted {
            snapshot: Box::new(self.snapshot.clone()),
            notice: None,
        });
        Ok(())
    }

    fn resolve_engine_switch(
        &mut self,
        tool_call_id: &str,
        _resolution: GateResolution,
        _summarize_context: bool,
    ) -> Result<(), String> {
        self.actions.push(format!("engine-switch:{tool_call_id}"));
        self.snapshot.pending_interaction = None;
        Ok(())
    }

    fn resolve_quality_decision(
        &mut self,
        resolution: QualityDecisionResolution,
    ) -> Result<(HostSessionSnapshot, String), String> {
        self.actions.push(format!("quality:{resolution:?}"));
        Ok((self.snapshot.clone(), "Quality settled".to_owned()))
    }

    fn confirm_migration(&mut self, session_id: &str) -> Result<HostSessionSnapshot, String> {
        self.actions.push(format!("migrate:{session_id}"));
        Ok(self.snapshot.clone())
    }

    fn switch_model(
        &mut self,
        provider_id: &str,
        model_id: &str,
    ) -> Result<HostSessionSnapshot, String> {
        self.actions.push(format!("model:{provider_id}/{model_id}"));
        self.snapshot.provider_id = provider_id.to_owned();
        self.snapshot.model_id = model_id.to_owned();
        Ok(self.snapshot.clone())
    }

    fn switch_engine(
        &mut self,
        engine: &str,
        _summary: bool,
        _summary_instructions: Option<&str>,
    ) -> Result<(HostSessionSnapshot, String), String> {
        self.actions.push(format!("engine:{engine}"));
        self.snapshot.engine = engine.to_owned();
        Ok((self.snapshot.clone(), format!("Switched to {engine}")))
    }

    fn set_permission_mode(
        &mut self,
        mode: PermissionMode,
        confirmed_yolo: bool,
    ) -> Result<HostSessionSnapshot, String> {
        self.actions
            .push(format!("perm-mode:{mode:?}:yolo={confirmed_yolo}"));
        self.snapshot.permission_mode = mode;
        Ok(self.snapshot.clone())
    }

    fn set_theme(
        &mut self,
        pref: Option<ThemePreference>,
        persist: bool,
        unset_project: bool,
    ) -> Result<String, String> {
        self.actions
            .push(format!("theme:{pref:?}:{persist}:{unset_project}"));
        Ok("Theme updated".to_owned())
    }

    fn set_web_search(&mut self, enabled: bool) -> Result<HostSessionSnapshot, String> {
        self.snapshot.web_search_enabled = enabled;
        Ok(self.snapshot.clone())
    }

    fn set_effort(&mut self, _target: EffortTarget) -> Result<HostSessionSnapshot, String> {
        Ok(self.snapshot.clone())
    }

    fn set_reasoning_display(&mut self, _mode: ReasoningDisplayMode) -> Result<String, String> {
        Ok("ok".to_owned())
    }

    fn list_sessions(&mut self) -> Result<Vec<SessionSummary>, String> {
        Ok(self.sessions.clone())
    }

    fn resume_session(&mut self, session_id: &str) -> Result<HostSessionSnapshot, String> {
        self.actions.push(format!("resume:{session_id}"));
        self.snapshot.session_id = Some(session_id.to_owned());
        Ok(self.snapshot.clone())
    }

    fn new_session(&mut self) -> Result<HostSessionSnapshot, String> {
        self.actions.push("new".to_owned());
        self.snapshot.session_id = None;
        self.snapshot.transcript.clear();
        Ok(self.snapshot.clone())
    }

    fn list_branch_tree(&mut self) -> Result<Vec<BranchTreeFork>, String> {
        Ok(self.branches.clone())
    }

    fn preview_branch_switch(
        &mut self,
        _target_leaf: &str,
    ) -> Result<Option<RewindDiffStats>, String> {
        Ok(None)
    }

    fn switch_branch(&mut self, target_leaf: &str) -> Result<HostSessionSnapshot, String> {
        self.actions.push(format!("branch:{target_leaf}"));
        Ok(self.snapshot.clone())
    }

    fn list_rewind_points(&mut self) -> Result<(Vec<RewindPoint>, bool), String> {
        Ok((self.rewind_points.clone(), true))
    }

    fn rewind(
        &mut self,
        point_uuid: &str,
        option: RewindRestoreOption,
        _summary_feedback: Option<&str>,
    ) -> Result<RewindBridgeResult, String> {
        self.actions.push(format!("rewind:{point_uuid}:{option:?}"));
        Ok(RewindBridgeResult {
            snapshot: self.snapshot.clone(),
            notice: "Rewound".to_owned(),
            restored_prompt: None,
            restored_images: Vec::new(),
        })
    }

    fn regenerate_turn(&mut self, target_fork_uuid: Option<&str>) -> Result<(), String> {
        self.actions.push(format!("regen:{target_fork_uuid:?}"));
        Ok(())
    }

    fn compact_session(
        &mut self,
        _instructions: Option<&str>,
    ) -> Result<(HostSessionSnapshot, String), String> {
        Ok((self.snapshot.clone(), "Compacted".to_owned()))
    }

    fn context_status(&mut self) -> Result<String, String> {
        Ok("context ok".to_owned())
    }

    fn instructions_status(&mut self) -> Result<String, String> {
        Ok("instructions ok".to_owned())
    }

    fn init_instructions(&mut self, _args: &InitCommandArgs) -> Result<String, String> {
        Ok("init ok".to_owned())
    }

    fn list_skills(&mut self) -> Result<Vec<SkillCatalogItem>, String> {
        Ok(vec![SkillCatalogItem {
            name: "vesicle-docs".to_owned(),
            scope: "bundled".to_owned(),
            description: "Documentation".to_owned(),
            script_count: 0,
        }])
    }

    fn activate_skill(
        &mut self,
        name: &str,
        _context_only: bool,
        _task_text: Option<&str>,
    ) -> Result<(HostSessionSnapshot, String), String> {
        self.actions.push(format!("skill:{name}"));
        self.snapshot.active_skills.push(name.to_owned());
        Ok((self.snapshot.clone(), format!("Activated {name}")))
    }

    fn refresh_skills(&mut self) -> Result<(HostSessionSnapshot, String), String> {
        Ok((self.snapshot.clone(), "Refreshed".to_owned()))
    }

    fn agents_action(
        &mut self,
        _action: &AgentsAction,
    ) -> Result<(Option<HostSessionSnapshot>, String), String> {
        Ok((None, "agents ok".to_owned()))
    }

    fn drain_background_agents(&mut self) -> Result<Option<(HostSessionSnapshot, String)>, String> {
        Ok(None)
    }

    fn quality_status(&mut self) -> Result<String, String> {
        Ok("off".to_owned())
    }

    fn set_quality_mode(
        &mut self,
        _action: &QualityAction,
        _confirmed_rewrite: bool,
    ) -> Result<(HostSessionSnapshot, String), String> {
        Ok((self.snapshot.clone(), "quality ok".to_owned()))
    }

    fn stage_bootstrap(
        &mut self,
        c: &str,
        s: &str,
    ) -> Result<(HostSessionSnapshot, String), String> {
        self.actions.push(format!("stage:{c}:{s}"));
        self.snapshot.engine = "stage".to_owned();
        Ok((self.snapshot.clone(), "Stage ready".to_owned()))
    }

    fn title_action(
        &mut self,
        _action: &TitleAction,
    ) -> Result<(HostSessionSnapshot, String), String> {
        Ok((self.snapshot.clone(), "Title ok".to_owned()))
    }

    fn ask_side_question(
        &mut self,
        session_id: &str,
        exchange_id: &str,
        _frozen: FrozenSideContext,
        question: &str,
        _cancel: CancelToken,
    ) -> Result<(), String> {
        self.actions.push(format!("btw:{question}"));
        if let Some(reply) = self.side_reply.clone() {
            self.events.push(HostEvent::SideQuestionFinished {
                session_id: session_id.to_owned(),
                exchange_id: exchange_id.to_owned(),
                response: Ok(Box::new(VesicleResponse {
                    id: "btw-1".to_owned(),
                    content: reply,
                    reasoning_content: None,
                    thinking_blocks: None,
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".to_owned()),
                    usage: None,
                    provider_state: None,
                    web_search: None,
                })),
            });
        }
        Ok(())
    }

    fn list_artifacts(&mut self) -> Result<Vec<SidebarArtifact>, String> {
        Ok(self.snapshot.artifacts.clone())
    }

    fn preview_artifact(&mut self, target: &str) -> Result<String, String> {
        Ok(format!("preview:{target}"))
    }

    fn validate_artifact(&mut self, target: &str) -> Result<String, String> {
        Ok(format!("validate:{target}"))
    }

    fn ingest_clipboard_image(
        &mut self,
        bytes: &[u8],
        media_type: &str,
    ) -> Result<ComposerAttachment, String> {
        Ok(ComposerAttachment {
            id: "img-1".to_owned(),
            media_type: media_type.to_owned(),
            bytes: bytes.len(),
            source: "clipboard".to_owned(),
            filename: Some("clipboard.png".to_owned()),
            source_path: None,
        })
    }
}

#[test]
fn ctrl_o_outranks_pending_gate_and_expanded_reading_and_enforces_workspace_enter_guard() {
    let dir = TempDir::new().unwrap();
    let mut bridge = MockBridge::new(dir.path().to_path_buf());
    bridge.snapshot.pending_interaction = Some(PendingHostInteraction::Gate {
        gate: GateRequest {
            gate: "outline_approval".to_owned(),
            summary: "Line 1\nLine 2\nLine 3\nLine 4\nLine 5\nLine 6\nLine 7\nLine 8".to_owned(),
            options: None,
        },
        tool_call_id: "call-gate-1".to_owned(),
    });

    let config = TuiAppConfig {
        is_tty: true,
        truecolor: true,
        reduced_motion: false,
        ..TuiAppConfig::default()
    };
    let mut app = TuiApp::new(config, bridge.initial_snapshot().unwrap(), None);
    assert!(app.splash.is_visible());

    // Render initial splash at 80x24 without panicking.
    let splash_frame = render_text(&mut app, 80, 24);
    assert!(splash_frame.contains("PRISM VESICLE"));

    // First keypress dismisses splash cleanly WITHOUT leaking into the active Gate modal.
    app.handle_event(press(KeyCode::Tab, KeyModifiers::NONE), &mut bridge);
    assert!(!app.splash.is_visible());
    assert!(!app.reader.is_active());

    // Next Tab enters expanded reading on the Gate prompt.
    app.handle_event(press(KeyCode::Tab, KeyModifiers::NONE), &mut bridge);
    assert!(app.reader.is_active());
    assert_eq!(
        app.bottom_surface.resolve_for_page(app.page).kind(),
        BottomSurfaceKind::Gate
    );

    // Ctrl+O MUST outrank active reading AND active Gate modal to switch to Workspace!
    app.handle_event(
        press(KeyCode::Char('o'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    assert_eq!(app.page, ShellPage::Workspace);
    let ws_frame = render_text(&mut app, 80, 24);
    assert!(
        ws_frame.contains("Ctrl+O"),
        "expected 1-line pending decision strip on Workspace, got:\n{ws_frame}"
    );

    // Move focus to Workspace composer, type draft, press Shift+Enter (inert) and Enter (blocked).
    app.workspace
        .set_focus_region(WorkspaceFocusRegion::Composer);
    type_str(&mut app, &mut bridge, "draft message");
    assert_eq!(app.composer.value, "draft message");

    app.handle_event(press(KeyCode::Enter, KeyModifiers::SHIFT), &mut bridge);
    assert_eq!(app.composer.value, "draft message");

    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);
    assert_eq!(app.composer.value, "draft message");
    assert!(
        bridge.actions.is_empty(),
        "Enter on Workspace while gate pending must not submit turn"
    );

    // Ctrl+O back to Chat restores full Gate decision panel (with preserved reading state).
    app.handle_event(
        press(KeyCode::Char('o'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    assert_eq!(app.page, ShellPage::Chat);
    assert_eq!(
        app.bottom_surface.resolve_for_page(app.page).kind(),
        BottomSurfaceKind::Gate
    );
    // First Enter exits preserved reading mode without submitting; second Enter approves the Gate.
    assert!(app.reader.is_active());
    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);
    assert!(!app.reader.is_active());
    assert!(bridge.actions.is_empty());
    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);
    assert!(
        bridge
            .actions
            .iter()
            .any(|a| a.starts_with("gate:call-gate-1:")),
        "expected gate resolution submitted, actions: {:?}",
        bridge.actions
    );
}

#[test]
fn slash_commands_yolo_two_stage_btw_overlay_and_double_esc_rewind() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("workspace")).unwrap();
    fs::write(dir.path().join("workspace/note.md"), "# Note\n").unwrap();

    let mut bridge = MockBridge::new(dir.path().to_path_buf());
    let mut app = TuiApp::new(
        TuiAppConfig::default(),
        bridge.initial_snapshot().unwrap(),
        None,
    );

    // /help, /theme dark, /model mock-provider mock-model-2, /engine runtime
    for cmd in [
        "/help",
        "/theme dark",
        "/model mock-provider mock-model-2",
        "/engine runtime",
    ] {
        app.execute_slash_command(cmd, &mut bridge);
    }
    assert_eq!(app.theme.resolve_now(), ThemeMode::Dark);
    assert_eq!(app.header.model_id, "mock-model-2");
    assert_eq!(app.header.engine_id, "runtime");

    // /permissions yolo opens red two-stage confirm; stage 1 -> stage 2 -> confirmed.
    app.execute_slash_command("/permissions yolo", &mut bridge);
    assert_eq!(
        app.bottom_surface.resolve_for_page(app.page).kind(),
        BottomSurfaceKind::Yolo
    );
    assert!(!bridge.actions.iter().any(|a| a.contains("Yolo")));
    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);
    assert_eq!(
        app.bottom_surface.resolve_for_page(app.page).kind(),
        BottomSurfaceKind::Yolo,
        "stage 1 Enter must advance to stage 2 without activating YOLO"
    );
    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);
    assert!(
        bridge
            .actions
            .iter()
            .any(|a| a == "perm-mode:Yolo:yolo=true"),
        "stage 2 Enter must activate YOLO after confirmation"
    );

    // /btw opens overlay, renders answer without mutating transcript, and Esc closes cleanly.
    let transcript_before = app.transcript.len();
    app.execute_slash_command("/btw what does ETL mean?", &mut bridge);
    assert!(app.side_question.is_open());
    let btw_frame = render_text(&mut app, 100, 30);
    assert!(btw_frame.contains("Side explanation answer"));
    assert_eq!(app.transcript.len(), transcript_before);
    app.handle_event(press(KeyCode::Esc, KeyModifiers::NONE), &mut bridge);
    assert!(!app.side_question.is_open());

    // Double-Esc on empty composer opens /rewind picker.
    app.composer.clear();
    app.now_ms = 1_000;
    app.handle_event(press(KeyCode::Esc, KeyModifiers::NONE), &mut bridge);
    assert!(app.bottom_surface.rewind.is_none());
    app.now_ms = 1_200;
    app.handle_event(press(KeyCode::Esc, KeyModifiers::NONE), &mut bridge);
    assert!(app.bottom_surface.rewind.is_some());
    app.handle_event(press(KeyCode::Esc, KeyModifiers::NONE), &mut bridge);
    assert!(app.bottom_surface.rewind.is_none());

    // Ctrl+B opens /branch picker; Esc closes.
    app.handle_event(
        press(KeyCode::Char('b'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    assert!(app.bottom_surface.branch.is_some());
    app.handle_event(press(KeyCode::Esc, KeyModifiers::NONE), &mut bridge);
    assert!(app.bottom_surface.branch.is_none());

    // /resume opens session picker; Enter selects session.
    app.execute_slash_command("/resume", &mut bridge);
    assert!(app.bottom_surface.session.is_some());
    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);
    assert!(bridge.actions.iter().any(|a| a == "resume:sess-prev"));

    // /workspace workspace/note.md jumps to Workspace and opens file.
    app.execute_slash_command("/workspace workspace/note.md", &mut bridge);
    assert_eq!(app.page, ShellPage::Workspace);
    assert_eq!(
        app.workspace.open_file().map(|f| f.path()),
        Some("workspace/note.md")
    );
}

struct MockLauncher {
    replacement: String,
    launched: Vec<PathBuf>,
}

impl EditorLauncher for MockLauncher {
    fn launch(
        &mut self,
        _editor: &ResolvedEditor,
        abs_path: &Path,
    ) -> Result<i32, EditorLaunchError> {
        self.launched.push(abs_path.to_path_buf());
        fs::write(abs_path, &self.replacement).unwrap();
        Ok(0)
    }
}

#[derive(Default)]
struct RecordingHooks {
    events: Vec<String>,
}

impl ExternalEditorHooks for RecordingHooks {
    fn suspend_renderer(&mut self) {
        self.events.push("suspend".to_owned());
    }
    fn resume_renderer(&mut self) {
        self.events.push("resume".to_owned());
    }
    fn reproject_terminal_title(&mut self) {
        self.events.push("title".to_owned());
    }
    fn reload_and_revalidate(&mut self, rel_path: &str, state: ExternalDiskState) {
        self.events.push(format!(
            "reload:{rel_path}:modified={}",
            matches!(state, ExternalDiskState::Modified { .. })
        ));
    }
}

#[test]
fn workspace_b3_b4_b5_full_wiring_edit_save_validate_jump_rename_and_external_editor() {
    let dir = TempDir::new().unwrap();
    let card_path = dir.path().join("workspace/hero.md");
    fs::create_dir_all(card_path.parent().unwrap()).unwrap();
    // Module A character card missing mandatory sections so character-card validator emits findings.
    let broken_card = "\
---
name: Hero
archetype: voyager
age_gender: \"28\"
inventory: lantern
---
## Visual Cortex
Clear gaze.
## Biography
Born by the sea.
";
    fs::write(&card_path, broken_card).unwrap();

    let mut bridge = MockBridge::new(dir.path().to_path_buf());
    let titles = Arc::new(Mutex::new(Vec::new()));
    let cfg = TuiAppConfig {
        title_config: TerminalTitleConfig {
            mode: TerminalTitleMode::On,
            disabled: false,
            reduced_motion: true,
            is_tty: true,
        },
        ..TuiAppConfig::default()
    };
    let mut app = TuiApp::new(
        cfg,
        bridge.initial_snapshot().unwrap(),
        Some(DynTitleWriter::new(RecordingTitleWriter(Arc::clone(
            &titles,
        )))),
    );

    // Open card via /workspace -> auto-validates on open.
    app.execute_slash_command("/workspace workspace/hero.md", &mut bridge);
    assert_eq!(app.page, ShellPage::Workspace);
    let snap = app
        .validation
        .snapshot_for("workspace/hero.md")
        .expect("character card auto-validated on open");
    assert!(matches!(snap.verdict, ValidationVerdict::Issues { .. }));

    // Toggle to Source mode (Markdown opens in Preview), move to body and type edit -> dirty -> snapshot becomes stale!
    app.workspace.toggle_view_mode();
    assert_eq!(app.workspace.view_mode(), ViewMode::Source);
    app.workspace
        .buffers
        .active_buffer_mut()
        .unwrap()
        .goto_line(9);
    app.handle_event(press(KeyCode::Char('!'), KeyModifiers::NONE), &mut bridge);
    assert!(app.workspace.buffers.active_buffer().unwrap().is_dirty());
    assert!(
        app.validation
            .snapshot_for("workspace/hero.md")
            .unwrap()
            .stale,
        "editing must mark validation snapshot stale"
    );

    // Ctrl+S saves buffer and automatically re-validates (clears stale).
    app.handle_event(
        press(KeyCode::Char('s'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    assert!(!app.workspace.buffers.active_buffer().unwrap().is_dirty());
    assert!(
        !app.validation
            .snapshot_for("workspace/hero.md")
            .unwrap()
            .stale,
        "saving must re-validate and clear stale state"
    );

    // Alt+V opens validation findings panel; Enter jumps editor to anchor line and closes panel.
    app.handle_event(press(KeyCode::Char('v'), KeyModifiers::ALT), &mut bridge);
    assert!(app.validation.is_open());
    let _ = render_text(&mut app, 100, 30);
    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);
    assert!(!app.validation.is_open());

    // B4 rename/move via FileOperationOwner -> rekeys open buffer AND validation snapshot!
    let outcome = vesicle_tui::workspace_ops::move_entry(
        dir.path(),
        "workspace/hero.md",
        "workspace/hero_renamed.md",
        false,
    )
    .unwrap();
    app.apply_workspace_file_op(&outcome);
    assert_eq!(
        app.workspace.open_file().map(|f| f.path()),
        Some("workspace/hero_renamed.md")
    );
    assert_eq!(
        app.workspace.buffers.active_path(),
        Some("workspace/hero_renamed.md")
    );
    assert!(
        app.validation
            .snapshot_for("workspace/hero_renamed.md")
            .is_some()
    );
    assert!(app.validation.snapshot_for("workspace/hero.md").is_none());

    // B5 Ctrl+X queues external editor handoff -> run_external_editor suspends, launches, resumes, reprojects title, reloads & revalidates!
    app.handle_event(
        press(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    let pending = app
        .take_pending_external_edit()
        .expect("Ctrl+X on clean file queues external editor");
    assert_eq!(pending.rel_path, "workspace/hero_renamed.md");

    let mut launcher = MockLauncher {
        replacement: "---\ntype: character_card\nname: Hero Updated\n---\n\n## Core Identity\nUpdated via external editor\n".to_owned(),
        launched: Vec::new(),
    };
    let mut hooks = RecordingHooks::default();
    let titles_before_edit = titles.lock().unwrap().len();
    let res = app.run_external_editor(pending, &mut launcher, &mut hooks);
    assert!(matches!(
        res,
        ExternalEditorHandoffOutcome::Completed { exit_code: 0, .. }
    ));
    assert_eq!(
        hooks.events,
        vec![
            "suspend",
            "resume",
            "title",
            "reload:workspace/hero_renamed.md:modified=true"
        ]
    );
    assert!(
        titles.lock().unwrap().len() > titles_before_edit,
        "TerminalTitleController must re-emit title after external editor exit"
    );
    assert!(
        app.workspace
            .buffers
            .active_buffer()
            .unwrap()
            .content()
            .contains("Hero Updated")
    );
}

#[test]
fn bilingual_rendering_tiny_viewports_and_windows_release_altgr_hygiene() {
    let dir = TempDir::new().unwrap();
    let mut bridge = MockBridge::new(dir.path().to_path_buf());
    bridge.snapshot.engine = "stage".to_owned();
    let stage_raw = "<!-- [!Neural Chain] thought -->\nProse line.\n";
    let parsed_stage = StagePacketView::parse(stage_raw, false, false)
        .expect("stage packet with [!Neural Chain] must parse");
    assert!(!parsed_stage.show_details);
    bridge.snapshot.transcript.push(TranscriptItem {
        id: "stage-1".to_owned(),
        role: TranscriptRole::Assistant,
        body: TranscriptBody::Assistant {
            content: stage_raw.to_owned(),
            engine: Some("stage".to_owned()),
            model: Some("mock-model".to_owned()),
            reasoning: None,
            stage: Some(parsed_stage),
        },
    });
    bridge.snapshot.pending_interaction = Some(PendingHostInteraction::Gate {
        gate: GateRequest {
            gate: "outline_approval".to_owned(),
            summary: "Confirm scene?".to_owned(),
            options: None,
        },
        tool_call_id: "call-tiny-gate".to_owned(),
    });

    for locale in [Locale::En, Locale::ZhCn] {
        let cfg = TuiAppConfig {
            locale,
            ..TuiAppConfig::default()
        };
        let mut app = TuiApp::new(cfg, bridge.initial_snapshot().unwrap(), None);
        // Dismiss splash so main frame + messages panel + modal render directly.
        app.splash.dismiss_on_input();
        for (w, h) in [(20, 10), (30, 12), (80, 24), (140, 40)] {
            let rendered = render_text(&mut app, w, h);
            assert!(!rendered.is_empty());
            if locale == Locale::ZhCn && w >= 80 {
                assert!(
                    rendered.contains("消息"),
                    "expected localized Chinese messages header in zh-CN frame:\n{rendered}"
                );
            }
        }
        // Also verify 20x10 viewport on Workspace with 1-line pending decision strip does not panic.
        app.handle_event(
            press(KeyCode::Char('o'), KeyModifiers::CONTROL),
            &mut bridge,
        );
        assert_eq!(app.page, ShellPage::Workspace);
        let tiny_ws = render_text(&mut app, 20, 10);
        assert!(!tiny_ws.is_empty());
    }

    // Windows KeyEventKind::Release must NEVER type, switch page, or submit.
    bridge.snapshot.pending_interaction = None;
    let mut app = TuiApp::new(
        TuiAppConfig::default(),
        bridge.initial_snapshot().unwrap(),
        None,
    );
    app.splash.dismiss_on_input();
    app.handle_event(release(KeyCode::Char('a'), KeyModifiers::NONE), &mut bridge);
    app.handle_event(
        release(KeyCode::Char('o'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    assert_eq!(app.composer.value, "");
    assert_eq!(app.page, ShellPage::Chat);

    // Windows AltGr (`CONTROL | ALT` + non-ASCII-letter like '@') MUST type cleanly into composer,
    // while `Ctrl+Alt+S` remains a Stage shortcut that toggles `StagePacketView.show_details`.
    app.handle_event(
        press(
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ),
        &mut bridge,
    );
    assert_eq!(app.composer.value, "@");

    app.handle_event(
        press(
            KeyCode::Char('s'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ),
        &mut bridge,
    );
    assert_eq!(
        app.composer.value, "@",
        "Ctrl+Alt+S must remain a Stage shortcut, not insert 's'"
    );
    match &app.transcript[0].body {
        TranscriptBody::Assistant {
            stage: Some(packet),
            ..
        } => {
            assert!(
                packet.show_details,
                "Ctrl+Alt+S must toggle StagePacketView.show_details to true"
            );
        }
        other => panic!("expected Stage assistant transcript item, got {other:?}"),
    }
}

#[test]
fn fifo_queued_command_releases_scheduler_and_preserves_queued_attachments() {
    let dir = TempDir::new().unwrap();
    let mut bridge = MockBridge::new(dir.path().to_path_buf());
    bridge.auto_complete_turns = false;

    let mut app = TuiApp::new(
        TuiAppConfig::default(),
        bridge.initial_snapshot().unwrap(),
        None,
    );
    app.splash.dismiss_on_input();

    // Start an active turn so subsequent inputs enter the FIFO queue.
    type_str(&mut app, &mut bridge, "first turn");
    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);
    assert!(app.busy);
    assert_eq!(bridge.actions, vec!["turn:first turn"]);

    // Queue a QUEUED slash command (`/engine runtime`) followed by a user message WITH an attachment.
    type_str(&mut app, &mut bridge, "/engine runtime");
    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);

    let attachment = ComposerAttachment {
        id: "img-queued-1".to_owned(),
        media_type: "image/png".to_owned(),
        bytes: 42,
        source: "clipboard".to_owned(),
        filename: Some("clip.png".to_owned()),
        source_path: None,
    };
    type_str(&mut app, &mut bridge, "second with image ");
    app.composer.insert_image(attachment.clone());
    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);
    assert_eq!(app.queue.len(), 2);

    // Queue a third message with an attachment, then recall it with Up arrow to verify attachment recall.
    let recall_att = ComposerAttachment {
        id: "img-recall-2".to_owned(),
        media_type: "image/webp".to_owned(),
        bytes: 99,
        source: "clipboard".to_owned(),
        filename: Some("recall.webp".to_owned()),
        source_path: None,
    };
    type_str(&mut app, &mut bridge, "recalled draft ");
    app.composer.insert_image(recall_att.clone());
    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);
    assert_eq!(app.queue.len(), 3);

    app.handle_event(press(KeyCode::Up, KeyModifiers::NONE), &mut bridge);
    assert!(app.composer.value.contains("recalled draft"));
    assert_eq!(app.composer.attachments, vec![recall_att]);
    app.composer.clear();
    assert_eq!(app.queue.len(), 2);

    // Complete first turn -> scheduler runs `/engine runtime` (non-async), MUST call scheduler.release(),
    // and immediately drain the following queued user message WITH its preserved attachment!
    app.handle_host_event(
        HostEvent::TurnCompleted {
            snapshot: Box::new(bridge.snapshot.clone()),
            notice: None,
        },
        &mut bridge,
    );

    assert!(
        bridge.actions.iter().any(|a| a == "engine:runtime"),
        "queued /engine runtime command should execute, actions: {:?}",
        bridge.actions
    );
    assert!(
        bridge
            .actions
            .iter()
            .any(|a| a.starts_with("turn:second with image")),
        "queued user message after command must not stall, actions: {:?}",
        bridge.actions
    );
    assert_eq!(
        bridge.submitted_attachments.last().cloned(),
        Some(vec![attachment]),
        "queued attachment must survive FIFO enqueue -> dequeue -> start_turn"
    );
}

#[test]
fn escape_head_takeover_fails_closed_when_durable_rebuild_snapshot_is_none() {
    let dir = TempDir::new().unwrap();
    let mut bridge = MockBridge::new(dir.path().to_path_buf());
    bridge.auto_complete_turns = false;

    let mut app = TuiApp::new(
        TuiAppConfig::default(),
        bridge.initial_snapshot().unwrap(),
        None,
    );
    app.splash.dismiss_on_input();

    // Start active turn and queue a follow-up prompt.
    type_str(&mut app, &mut bridge, "slow turn");
    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);
    type_str(&mut app, &mut bridge, "queued follow-up");
    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);
    assert_eq!(app.queue.len(), 1);

    // Press Esc while busy -> requests cancel + armed escape takeover.
    app.handle_event(press(KeyCode::Esc, KeyModifiers::NONE), &mut bridge);
    assert!(bridge.actions.iter().any(|a| a == "cancel"));

    // Host reports cancelled turn WITHOUT a durable rebuilt snapshot (`snapshot: None`).
    app.handle_host_event(
        HostEvent::TurnFailed {
            message: "rebuild failed".to_owned(),
            cancelled: true,
            snapshot: None,
        },
        &mut bridge,
    );

    // Takeover MUST fail closed: queued follow-up must NOT be auto-submitted!
    assert!(
        !bridge.actions.iter().any(|a| a == "turn:queued follow-up"),
        "failed durable rebuild must not auto-submit queued item, actions: {:?}",
        bridge.actions
    );
    assert_eq!(app.queue.len(), 1);
}

#[test]
fn paste_isolation_across_modals_over_workspace_gate_question_and_rewind() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("workspace")).unwrap();
    fs::write(dir.path().join("workspace/doc.md"), "original\n").unwrap();

    let mut bridge = MockBridge::new(dir.path().to_path_buf());
    let mut app = TuiApp::new(
        TuiAppConfig::default(),
        bridge.initial_snapshot().unwrap(),
        None,
    );
    app.splash.dismiss_on_input();

    // Open file in Workspace Source mode and mount a non-Composer modal (Branch picker) over Workspace.
    app.execute_slash_command("/workspace workspace/doc.md", &mut bridge);
    app.workspace.toggle_view_mode();
    assert_eq!(app.workspace.view_mode(), ViewMode::Source);
    app.handle_event(
        press(KeyCode::Char('b'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    assert_eq!(
        app.bottom_surface.resolve_for_page(app.page).kind(),
        BottomSurfaceKind::Branch
    );

    // Pasting while Branch picker is mounted MUST NOT mutate the Workspace editor buffer.
    app.handle_event(Event::Paste("INJECTED".to_owned()), &mut bridge);
    assert_eq!(
        app.workspace.buffers.active_buffer().unwrap().content(),
        "original\n"
    );
    app.handle_event(press(KeyCode::Esc, KeyModifiers::NONE), &mut bridge);

    // Switch to Chat with Gate pending (Confirm focused): paste MUST auto-arm note and insert text.
    app.handle_event(
        press(KeyCode::Char('o'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    app.handle_host_event(
        HostEvent::PendingInteraction {
            interaction: PendingHostInteraction::Gate {
                gate: GateRequest {
                    gate: "review".to_owned(),
                    summary: "Approve?".to_owned(),
                    options: None,
                },
                tool_call_id: "g-paste".to_owned(),
            },
            snapshot: Box::new(bridge.snapshot.clone()),
        },
        &mut bridge,
    );
    app.handle_event(Event::Paste("looks good".to_owned()), &mut bridge);
    let gate_state = app.bottom_surface.gate.as_ref().unwrap();
    assert!(gate_state.feedback_mode.is_some());
    assert_eq!(gate_state.feedback.value, "looks good");
    app.bottom_surface.gate = None;

    // Question modal with preset choice selected (composer NOT active): paste MUST be refused.
    app.handle_host_event(
        HostEvent::PendingInteraction {
            interaction: PendingHostInteraction::Question {
                question: UserQuestionRequest {
                    header: "Tone".to_owned(),
                    question: "Pick tone".to_owned(),
                    options: vec![
                        UserQuestionOption {
                            label: "Grim".to_owned(),
                            description: "Dark atmosphere".to_owned(),
                            kind: QuestionOptionKind::Model,
                        },
                        UserQuestionOption {
                            label: "Custom".to_owned(),
                            description: "Type your own".to_owned(),
                            kind: QuestionOptionKind::Freeform,
                        },
                    ],
                },
                tool_call_id: "q-paste".to_owned(),
            },
            snapshot: Box::new(bridge.snapshot.clone()),
        },
        &mut bridge,
    );
    assert!(
        !app.bottom_surface
            .question
            .as_ref()
            .unwrap()
            .composer_is_active()
    );
    app.handle_event(Event::Paste("custom text".to_owned()), &mut bridge);
    assert_eq!(
        app.bottom_surface.question.as_ref().unwrap().freeform.value,
        ""
    );
    app.bottom_surface.question = None;

    // Rewind modal on step 2 with non-Summarize option selected: paste MUST NOT enter summary input.
    app.execute_slash_command("/rewind", &mut bridge);
    app.handle_event(press(KeyCode::Up, KeyModifiers::NONE), &mut bridge); // move off "Current" onto point 0
    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge); // move to action step
    let rewind_state = app.bottom_surface.rewind.as_ref().unwrap();
    let opts = rewind_restore_options(rewind_state.target.as_ref().unwrap());
    let active_restore = opts.get(rewind_state.restore_selected).copied();
    assert_ne!(active_restore, Some(RewindRestoreOption::Summarize));
    app.handle_event(Event::Paste("extra instructions".to_owned()), &mut bridge);
    assert_eq!(
        app.bottom_surface
            .rewind
            .as_ref()
            .unwrap()
            .summary_feedback
            .value,
        ""
    );
}

#[test]
fn workspace_editor_focus_does_not_leak_keys_ctrl_b_cross_page_and_model_without_registry() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("workspace")).unwrap();
    fs::write(dir.path().join("workspace/readme.md"), "# Title\n").unwrap();

    let mut bridge = MockBridge::new(dir.path().to_path_buf());
    bridge.auto_complete_turns = false;
    let mut app = TuiApp::new(
        TuiAppConfig::default(),
        bridge.initial_snapshot().unwrap(),
        None,
    );
    app.splash.dismiss_on_input();

    // `/model` with `provider_registry: None` MUST show localized notice and NOT mount ModelPickerState.
    assert!(app.provider_registry.is_none());
    app.execute_slash_command("/model", &mut bridge);
    assert!(app.bottom_surface.model.is_none());
    assert_eq!(
        app.bottom_surface.resolve_for_page(app.page).kind(),
        BottomSurfaceKind::Composer
    );

    // Open file in Workspace Preview mode (focus is Editor, NOT Composer).
    app.execute_slash_command("/workspace workspace/readme.md", &mut bridge);
    assert_eq!(app.page, ShellPage::Workspace);
    assert_ne!(app.workspace.focus_region(), WorkspaceFocusRegion::Composer);

    // Pressing keys unhandled by Preview viewer MUST NOT leak into unfocused composer.
    app.handle_event(press(KeyCode::Char('z'), KeyModifiers::NONE), &mut bridge);
    assert_eq!(
        app.composer.value, "",
        "unhandled Workspace key must not leak into unfocused composer"
    );

    // Ctrl+B opens branch picker from Workspace when idle, and is refused when busy.
    app.handle_event(
        press(KeyCode::Char('b'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    assert!(app.bottom_surface.branch.is_some());
    app.handle_event(press(KeyCode::Esc, KeyModifiers::NONE), &mut bridge);
    assert!(app.bottom_surface.branch.is_none());

    app.busy = true;
    app.handle_event(
        press(KeyCode::Char('b'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    assert!(
        app.bottom_surface.branch.is_none(),
        "Ctrl+B must refuse to open branch picker while busy"
    );
}

#[test]
fn workspace_trash_closes_buffer_and_tmp_validation_never_bleeds_previous_findings() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("workspace")).unwrap();
    fs::create_dir_all(dir.path().join("tmp")).unwrap();
    fs::write(
        dir.path().join("workspace/hero.md"),
        "---\nname: Hero\n---\n## Biography\nShort.\n",
    )
    .unwrap();
    fs::write(dir.path().join("tmp/scratch.md"), "scratch notes\n").unwrap();

    let mut bridge = MockBridge::new(dir.path().to_path_buf());
    let mut app = TuiApp::new(
        TuiAppConfig::default(),
        bridge.initial_snapshot().unwrap(),
        None,
    );
    app.splash.dismiss_on_input();

    // Open & validate workspace/hero.md -> produces Issues snapshot.
    app.execute_slash_command("/workspace workspace/hero.md", &mut bridge);
    assert!(
        app.validation
            .snapshot_for("workspace/hero.md")
            .is_some_and(|s| matches!(s.verdict, ValidationVerdict::Issues { .. }))
    );

    // Open tmp/scratch.md and press Alt+V -> MUST record NoMatch for tmp/scratch.md, never bleed hero.md findings!
    app.execute_slash_command("/workspace tmp/scratch.md", &mut bridge);
    app.handle_event(press(KeyCode::Char('v'), KeyModifiers::ALT), &mut bridge);
    let snap = app
        .validation
        .snapshot_for("tmp/scratch.md")
        .expect("tmp/scratch.md should bind a NoMatch validation snapshot");
    assert!(
        matches!(snap.verdict, ValidationVerdict::NoMatch),
        "expected NoMatch on tmp/ file, got {:?}",
        snap.verdict
    );
    assert!(app.validation.snapshot_for("workspace/hero.md").is_none());
    app.validation.close_panel();

    // Re-open workspace/hero.md and trash it via FileOpOutcome::Trashed -> closes open buffer & clears validation!
    app.execute_slash_command("/workspace workspace/hero.md", &mut bridge);
    assert_eq!(
        app.workspace.open_file().map(|f| f.path()),
        Some("workspace/hero.md")
    );
    let trashed = vesicle_tui::workspace_ops::trash_entry(dir.path(), "workspace/hero.md").unwrap();
    app.apply_workspace_file_op(&trashed);
    assert!(
        app.workspace.open_file().is_none(),
        "trashing the open file must close it"
    );
    assert!(
        app.validation.snapshot_for("workspace/hero.md").is_none(),
        "trashing the validated file must invalidate its validation snapshot"
    );
}

struct MockClipboard {
    copied: Arc<Mutex<Vec<String>>>,
}

impl ClipboardBackend for MockClipboard {
    fn write_osc52(&self, text: &str) -> bool {
        self.copied
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(text.to_owned());
        true
    }

    fn copy_platform_text(&self, text: &str) -> bool {
        self.copied
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(text.to_owned());
        true
    }

    fn read_platform_image(&self) -> Option<Vec<u8>> {
        None
    }
}

#[test]
fn ctrl_c_copies_selection_or_enforces_3000ms_double_press_exit_and_splash_consumes_paste() {
    let dir = TempDir::new().unwrap();
    let mut bridge = MockBridge::new(dir.path().to_path_buf());
    bridge.snapshot.transcript.push(TranscriptItem {
        id: "u-1".to_owned(),
        role: TranscriptRole::User,
        body: TranscriptBody::User {
            text: "Copyable transcript line".to_owned(),
            images: Vec::new(),
        },
    });

    let copied = Arc::new(Mutex::new(Vec::new()));
    let mut app = TuiApp::new(
        TuiAppConfig {
            is_tty: true,
            ..TuiAppConfig::default()
        },
        bridge.initial_snapshot().unwrap(),
        None,
    );
    app.set_clipboard(Box::new(MockClipboard {
        copied: Arc::clone(&copied),
    }));

    // Paste while splash is visible dismisses splash cleanly without leaking text into composer.
    assert!(app.splash.is_visible());
    app.handle_event(Event::Paste("leaked paste".to_owned()), &mut bridge);
    assert!(!app.splash.is_visible());
    assert_eq!(app.composer.value, "");

    // Render once so layout metrics exist, select text in transcript, and press Ctrl+C -> copies without exiting!
    let _ = render_text(&mut app, 80, 24);
    app.viewport.set_selection((0, 0), (0, 24));
    app.now_ms = 1_000;
    app.handle_event(
        press(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    assert!(!app.should_quit());
    assert!(
        !copied.lock().unwrap().is_empty(),
        "Ctrl+C with active selection must copy text to clipboard"
    );

    // Without selection: first Ctrl+C arms exit guard; Ctrl+C after >3000ms re-arms; second within 3000ms quits!
    app.now_ms = 5_000;
    app.handle_event(
        press(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    assert!(!app.should_quit());

    app.now_ms = 8_500; // >3000ms later -> re-arms, does NOT quit
    app.handle_event(
        press(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    assert!(!app.should_quit());

    app.now_ms = 9_500; // within 3000ms -> quits!
    app.handle_event(
        press(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    assert!(app.should_quit());
}

#[test]
fn startup_open_resume_picker_opens_session_picker_from_config() {
    let dir = TempDir::new().unwrap();
    let mut bridge = MockBridge::new(dir.path().to_path_buf());

    // Default config keeps the session picker closed on startup.
    let mut default_app = TuiApp::new(
        TuiAppConfig::default(),
        bridge.initial_snapshot().unwrap(),
        None,
    );
    default_app.apply_startup_actions(&mut bridge);
    assert!(default_app.bottom_surface.session.is_none());

    // `-r` / `--resume` sets `open_resume_picker: true` -> opens session picker on startup.
    let cfg = TuiAppConfig {
        open_resume_picker: true,
        ..TuiAppConfig::default()
    };
    let mut resume_app = TuiApp::new(cfg, bridge.initial_snapshot().unwrap(), None);
    resume_app.apply_startup_actions(&mut bridge);
    assert!(
        resume_app.bottom_surface.session.is_some(),
        "open_resume_picker must open the session picker on startup"
    );
    resume_app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);
    assert!(
        bridge.actions.iter().any(|a| a == "resume:sess-prev"),
        "Enter on startup session picker must resume the selected session"
    );
}
