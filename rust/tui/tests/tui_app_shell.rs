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
    interactions::{GateRequest, GateResolution, UserQuestionAnswer},
    provider::VesicleResponse,
};
use vesicle_i18n::Locale;
use vesicle_permissions::{PermissionMode, PermissionResolution};
use vesicle_providers::CancelToken;
use vesicle_tui::{
    app::{
        DynTitleWriter, HostEvent, HostSessionSnapshot, PendingHostInteraction, TuiApp,
        TuiAppConfig, TuiHostBridge,
    },
    chat_view::SidebarArtifact,
    commands::{
        AgentsAction, EffortTarget, InitCommandArgs, QualityAction, ReasoningDisplayMode,
        TitleAction,
    },
    composer::ComposerAttachment,
    panels::{
        BottomSurfaceKind, BranchBundleStatus, BranchTreeCandidate, BranchTreeFork,
        QualityDecisionResolution, RewindDiffStats, RewindPoint, RewindRestoreOption,
        SessionSummary, ShellPage, SkillCatalogItem,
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
        for x in area.x..area.x + area.width {
            row.push_str(buf[(x, y)].symbol());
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
    sessions: Vec<SessionSummary>,
    branches: Vec<BranchTreeFork>,
    rewind_points: Vec<RewindPoint>,
    side_reply: Option<String>,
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
        _attachments: &[ComposerAttachment],
    ) -> Result<(), String> {
        self.actions.push(format!("turn:{prompt}"));
        self.snapshot.transcript.push(TranscriptItem {
            id: format!("u-{}", self.actions.len()),
            role: TranscriptRole::User,
            body: TranscriptBody::User {
                text: prompt.to_owned(),
                images: Vec::new(),
            },
        });
        self.events.push(HostEvent::TurnCompleted {
            snapshot: Box::new(self.snapshot.clone()),
            notice: None,
        });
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
    ) -> Result<(HostSessionSnapshot, String), String> {
        self.actions.push(format!("rewind:{point_uuid}:{option:?}"));
        Ok((self.snapshot.clone(), "Rewound".to_owned()))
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

    // Tab enters expanded reading on the Gate prompt (dismissing splash first).
    app.handle_event(press(KeyCode::Tab, KeyModifiers::NONE), &mut bridge);
    assert!(!app.splash.is_visible());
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
    let stage_raw = "<!-- neural -->\nthought\n<!-- /neural -->\nProse line.\n";
    bridge.snapshot.transcript.push(TranscriptItem {
        id: "stage-1".to_owned(),
        role: TranscriptRole::Assistant,
        body: TranscriptBody::Assistant {
            content: stage_raw.to_owned(),
            engine: Some("stage".to_owned()),
            model: Some("mock-model".to_owned()),
            reasoning: None,
            stage: StagePacketView::parse(stage_raw, false, false),
        },
    });

    for locale in [Locale::En, Locale::ZhCn] {
        let cfg = TuiAppConfig {
            locale,
            ..TuiAppConfig::default()
        };
        let mut app = TuiApp::new(cfg, bridge.initial_snapshot().unwrap(), None);
        for (w, h) in [(30, 12), (80, 24), (140, 40)] {
            let rendered = render_text(&mut app, w, h);
            assert!(!rendered.is_empty());
        }
    }

    // Windows KeyEventKind::Release must NEVER type, switch page, or submit.
    let mut app = TuiApp::new(
        TuiAppConfig::default(),
        bridge.initial_snapshot().unwrap(),
        None,
    );
    app.handle_event(release(KeyCode::Char('a'), KeyModifiers::NONE), &mut bridge);
    app.handle_event(
        release(KeyCode::Char('o'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    assert_eq!(app.composer.value, "");
    assert_eq!(app.page, ShellPage::Chat);

    // Windows AltGr (`CONTROL | ALT` + non-ASCII-letter like '@') MUST type cleanly into composer,
    // while `Ctrl+Alt+S` remains a shortcut and does NOT insert 's'.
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
}
