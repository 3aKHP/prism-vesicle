//! Cohesive `TuiApp` state container composing all Wave 0–2 TUI controllers
//! behind the `TuiHostBridge` boundary.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Local};
use ratatui::layout::Rect;
use vesicle_config::ProviderRegistry;
use vesicle_i18n::{Locale, MessageKey, current_locale, t_for};
use vesicle_permissions::PermissionMode;

use crate::{
    chat_view::{
        ActivePage, ArtifactFocusState, FooterViewState, HeaderViewState, SidebarArtifact,
        SidebarViewState, SplashViewState,
    },
    clipboard::{ClipboardBackend, SystemClipboard},
    commands::{
        ArtifactCandidate, CommandCompletionController, CompletionContext, OptionItem,
        QualityAction, ReasoningDisplayMode, SessionCandidate, SkillCatalogCandidate,
        WorkspaceTargetEntry, builtin_commands, list_guarded_workspace_targets,
        permission_mode_str, reasoning_tier_str,
    },
    composer::ComposerState,
    panels::{
        BottomSurfaceState, DispatchContext, GatePromptState, MigrationPromptState,
        PermissionPromptState, QualityDecisionPromptState, QuestionPromptState, SessionPickerState,
        ShellPage, sync_reader_for_surface,
    },
    queue::{CommandScheduler, CtrlCExitGuard, InputQueue, PromptEscapeController},
    reading::ReadingController,
    side_question::SideQuestionController,
    terminal_title::{
        TerminalTitleConfig, TerminalTitleController, TerminalTitleWriter,
        resolve_terminal_title_phase,
    },
    theme::{
        ThemeMode, ThemePalette, ThemePreference, ThemeState, next_auto_theme_boundary,
        parse_env_theme,
    },
    transcript::{
        ReasoningMode, ToolCardView, ToolStage, TranscriptBody, TranscriptItem, TranscriptRole,
        TranscriptViewport, UsageSummary,
    },
    turn_focus::TurnFocusCursor,
    workspace::{
        EditorStatusTone, FileStamp, ViewMode, WorkspaceController, WorkspaceMutation,
        read_editable_file,
    },
    workspace_ops::{
        EditorLauncher, ExternalDiskState, ExternalEditorHandoffOutcome, ExternalEditorHooks,
        ExternalEditorOwner, FileIdentity, FileOpOutcome, FileOperationOwner, ResolvedEditor,
        ValidationPanelState, is_validation_eligible_path, resolve_editor_command_for_host,
    },
};

use super::bridge::{HostEvent, HostSessionSnapshot, PendingHostInteraction, TuiHostBridge};

/// Type-erased `TerminalTitleWriter` so `TuiApp` stays non-generic across both
/// real Crossterm sessions and headless `TestBackend` tests.
pub struct DynTitleWriter(Box<dyn TerminalTitleWriter + Send>);

impl DynTitleWriter {
    pub fn new<W: TerminalTitleWriter + Send + 'static>(writer: W) -> Self {
        Self(Box::new(writer))
    }
}

impl TerminalTitleWriter for DynTitleWriter {
    fn set_terminal_title(&mut self, title: &str) {
        self.0.set_terminal_title(title);
    }
}

/// Startup configuration for `TuiApp`.
#[derive(Clone, Debug)]
pub struct TuiAppConfig {
    pub cli_theme: Option<ThemeMode>,
    pub locale: Locale,
    pub is_tty: bool,
    pub truecolor: bool,
    pub reduced_motion: bool,
    pub title_config: TerminalTitleConfig,
    pub env_theme_raw: Option<String>,
    pub open_resume_picker: bool,
}

impl Default for TuiAppConfig {
    fn default() -> Self {
        Self {
            cli_theme: None,
            locale: current_locale(),
            is_tty: false,
            truecolor: true,
            reduced_motion: false,
            title_config: TerminalTitleConfig {
                mode: crate::terminal_title::TerminalTitleMode::Off,
                disabled: true,
                reduced_motion: false,
                is_tty: false,
            },
            env_theme_raw: None,
            open_resume_picker: false,
        }
    }
}

/// Pending B5 external editor request handed from `TuiApp` to the runner/test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingExternalEdit {
    pub rel_path: String,
    pub editor: ResolvedEditor,
}

/// Complete interactive TUI application state machine.
pub struct TuiApp {
    pub config: TuiAppConfig,
    pub project_root: PathBuf,
    pub theme: ThemeState,
    pub next_auto_theme_at: Option<DateTime<Local>>,
    pub title_controller: TerminalTitleController<DynTitleWriter>,
    pub splash: SplashViewState,
    pub page: ShellPage,
    pub bottom_surface: BottomSurfaceState,
    pub reader: ReadingController,
    pub header: HeaderViewState,
    pub sidebar: SidebarViewState,
    pub footer: FooterViewState,
    pub transcript: Vec<TranscriptItem>,
    pub viewport: TranscriptViewport,
    pub streaming_reasoning: String,
    pub streaming_assistant: String,
    pub artifact_focus: ArtifactFocusState,
    pub turn_focus: TurnFocusCursor,
    pub composer: ComposerState,
    pub composer_history: Vec<String>,
    pub history_cursor: Option<usize>,
    pub history_draft_backup: String,
    pub completion: CommandCompletionController,
    pub queue: InputQueue,
    pub scheduler: CommandScheduler,
    pub prompt_escape: PromptEscapeController,
    pub ctrl_c_exit: CtrlCExitGuard,
    pub side_question: SideQuestionController,
    pub workspace: WorkspaceController,
    pub file_ops: FileOperationOwner,
    pub validation: ValidationPanelState,
    pub external_editor: ExternalEditorOwner,
    pub clipboard: Box<dyn ClipboardBackend + Send>,
    pub provider_registry: Option<Arc<ProviderRegistry>>,
    pub session_id: Option<String>,
    pub session_title: Option<String>,
    pub vision_enabled: bool,
    pub quality_mode: String,
    pub busy: bool,
    pub should_quit: bool,
    pub last_area: Rect,
    pub now_ms: u64,

    // Pending interaction routing metadata
    pub(crate) pending_gate_tool_call_id: Option<String>,
    pub(crate) pending_engine_switch_tool_call_id: Option<String>,
    pub(crate) pending_question_tool_call_id: Option<String>,
    pub(crate) pending_migration_session_id: Option<String>,
    pub(crate) pending_yolo_target: Option<PermissionMode>,
    pub(crate) pending_quality_rewrite: Option<QualityAction>,
    pub(crate) pending_external_edit: Option<PendingExternalEdit>,
    pub(crate) cached_sessions: Vec<SessionCandidate>,
    pub(crate) cached_skills: Vec<SkillCatalogCandidate>,
    pub(crate) next_local_item_id: u64,
    pub(crate) last_turn_usage: Option<UsageSummary>,
    pub(crate) editor_was_dirty: bool,
    pub(crate) last_open_workspace_path: Option<String>,
    pub(crate) last_editor_stamp: Option<FileStamp>,
}

impl TuiApp {
    /// Construct a `TuiApp` from `TuiAppConfig` and an initial `HostSessionSnapshot`.
    pub fn new(
        config: TuiAppConfig,
        snapshot: HostSessionSnapshot,
        title_writer: Option<DynTitleWriter>,
    ) -> Self {
        let env_theme = parse_env_theme(config.env_theme_raw.as_deref()).value;
        let theme = ThemeState::new(
            config.cli_theme,
            snapshot.theme_project_preference,
            env_theme,
        );
        let title_controller = TerminalTitleController::new(title_writer, config.title_config);
        let splash = SplashViewState::from_capabilities(
            config.is_tty,
            config.truecolor,
            config.reduced_motion,
        );
        let root = snapshot.project_root.clone();

        let mut app = Self {
            config: config.clone(),
            project_root: root.clone(),
            theme,
            next_auto_theme_at: None,
            title_controller,
            splash,
            page: ShellPage::Chat,
            bottom_surface: BottomSurfaceState::default(),
            reader: ReadingController::new(),
            header: HeaderViewState::default(),
            sidebar: SidebarViewState::default(),
            footer: FooterViewState {
                locale: config.locale,
                ..FooterViewState::default()
            },
            transcript: Vec::new(),
            viewport: TranscriptViewport::new(),
            streaming_reasoning: String::new(),
            streaming_assistant: String::new(),
            artifact_focus: ArtifactFocusState::new(),
            turn_focus: TurnFocusCursor::new(),
            composer: ComposerState::new(),
            composer_history: Vec::new(),
            history_cursor: None,
            history_draft_backup: String::new(),
            completion: CommandCompletionController::new(),
            queue: InputQueue::new(),
            scheduler: CommandScheduler::new(),
            prompt_escape: PromptEscapeController::new(),
            ctrl_c_exit: CtrlCExitGuard::new(),
            side_question: SideQuestionController::new(),
            workspace: WorkspaceController::new(&root),
            file_ops: FileOperationOwner::new(&root),
            validation: ValidationPanelState::new(),
            external_editor: ExternalEditorOwner::new(&root),
            clipboard: Box::new(SystemClipboard::default()),
            provider_registry: None,
            session_id: None,
            session_title: None,
            vision_enabled: false,
            quality_mode: "off".to_owned(),
            busy: false,
            should_quit: false,
            last_area: Rect::new(0, 0, 80, 24),
            now_ms: 0,
            pending_gate_tool_call_id: None,
            pending_engine_switch_tool_call_id: None,
            pending_question_tool_call_id: None,
            pending_migration_session_id: None,
            pending_yolo_target: None,
            pending_quality_rewrite: None,
            pending_external_edit: None,
            cached_sessions: Vec::new(),
            cached_skills: Vec::new(),
            next_local_item_id: 1,
            last_turn_usage: None,
            editor_was_dirty: false,
            last_open_workspace_path: None,
            last_editor_stamp: None,
        };

        let startup_notices = snapshot.startup_notices.clone();
        app.apply_snapshot(snapshot);
        for notice in startup_notices {
            app.push_system_notice(notice, false);
        }
        app.sync_auto_theme_schedule(Local::now());
        app.sync_terminal_title();
        app
    }

    /// Execute bridge-backed startup actions requested by `TuiAppConfig`
    /// (such as `-r`/`--resume` opening the session picker immediately).
    pub fn apply_startup_actions(&mut self, bridge: &mut dyn TuiHostBridge) {
        if self.config.open_resume_picker {
            self.open_resume_picker(bridge);
        }
    }

    /// Populate and open the `/resume` session picker from the host bridge.
    pub fn open_resume_picker(&mut self, bridge: &mut dyn TuiHostBridge) {
        match bridge.list_sessions() {
            Ok(sessions) => {
                self.cached_sessions = sessions
                    .iter()
                    .map(|s| SessionCandidate {
                        session_id: s.session_id.clone(),
                        preview: s.title.clone().unwrap_or_else(|| s.preview.clone()),
                    })
                    .collect();
                self.bottom_surface.session = Some(SessionPickerState::new(sessions));
                self.sync_reader();
            }
            Err(err) => self.push_system_notice(err, true),
        }
    }

    /// Replace the clipboard backend (used in deterministic tests).
    pub fn set_clipboard(&mut self, clipboard: Box<dyn ClipboardBackend + Send>) {
        self.clipboard = clipboard;
    }

    pub fn palette(&self) -> &'static ThemePalette {
        ThemePalette::for_mode(self.theme.resolve_now())
    }

    pub fn locale(&self) -> Locale {
        self.config.locale
    }

    pub fn set_locale(&mut self, locale: Locale) {
        self.config.locale = locale;
        self.footer.locale = locale;
        vesicle_i18n::set_locale(locale);
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    pub fn take_pending_external_edit(&mut self) -> Option<PendingExternalEdit> {
        self.pending_external_edit.take()
    }

    pub fn has_pending_external_edit(&self) -> bool {
        self.pending_external_edit.is_some()
    }

    /// Project a fresh `HostSessionSnapshot` into all TUI sub-states.
    pub fn apply_snapshot(&mut self, snapshot: HostSessionSnapshot) {
        if snapshot.project_root != self.project_root {
            self.project_root = snapshot.project_root.clone();
            self.workspace = WorkspaceController::new(&self.project_root);
            self.file_ops = FileOperationOwner::new(&self.project_root);
            self.external_editor = ExternalEditorOwner::new(&self.project_root);
            self.validation.clear();
        }

        let session_changed = self.session_id != snapshot.session_id;
        self.session_id = snapshot.session_id.clone();
        self.session_title = snapshot.title.clone();
        self.vision_enabled = snapshot.vision_enabled;
        self.quality_mode = snapshot.quality_mode.clone();
        self.provider_registry = snapshot.provider_registry.clone();
        self.theme.project = snapshot.theme_project_preference;

        self.header = HeaderViewState {
            engine_id: snapshot.engine.clone(),
            provider_id: snapshot.provider_id.clone(),
            model_id: snapshot.model_id.clone(),
            permission_mode: permission_mode_str(snapshot.permission_mode).to_owned(),
            dangerously_skip_permissions: snapshot.dangerously_skip_permissions,
            web_search_enabled: snapshot.web_search_enabled,
            context_used_tokens: snapshot.session_usage.map_or(0, |u| u.context_input_tokens),
            context_window_tokens: snapshot.context_window_tokens,
            page: match self.page {
                ShellPage::Chat => ActivePage::Chat,
                ShellPage::Workspace => ActivePage::Workspace,
            },
            workspace_root: self
                .project_root
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_owned),
            active_agents: snapshot
                .agents
                .iter()
                .filter(|a| {
                    matches!(
                        a.status,
                        crate::transcript::AgentCardStatus::Queued
                            | crate::transcript::AgentCardStatus::Running
                    )
                })
                .count(),
            running_processes: snapshot.processes.iter().filter(|p| p.running).count(),
        };

        self.sidebar = SidebarViewState {
            status: if self.busy {
                t_for(self.config.locale, MessageKey::TuiStatusWorking, &[])
            } else if self.bottom_surface.has_pending_decision() {
                t_for(self.config.locale, MessageKey::TuiStatusInputRequired, &[])
            } else {
                t_for(self.config.locale, MessageKey::TuiStatusIdle, &[])
            },
            session_path: snapshot.session_path.clone(),
            session_id: snapshot.session_id.clone(),
            thinking_tier: snapshot
                .effort_tier
                .map_or_else(|| "auto".to_owned(), |t| reasoning_tier_str(t).to_owned()),
            reasoning_mode: snapshot.reasoning_mode,
            active_skills: snapshot.active_skills.clone(),
            agents: snapshot.agents.clone(),
            processes: snapshot.processes.clone(),
            mcp: snapshot.mcp.clone(),
            artifacts: snapshot.artifacts.clone(),
            selected_artifact_path: self.sidebar.selected_artifact_path.clone(),
            session_usage: snapshot.session_usage,
            context_window_tokens: snapshot.context_window_tokens,
        };

        self.footer = FooterViewState {
            provider_id: snapshot.provider_id.clone(),
            model_id: snapshot.model_id.clone(),
            has_api_key: snapshot.has_api_key,
            turn_usage: self.last_turn_usage,
            session_usage: snapshot.session_usage,
            context_window_tokens: snapshot.context_window_tokens,
            busy: self.busy,
            queued_count: self.queue.len(),
            sidebar_visible: self.footer.sidebar_visible,
            artifact_count: snapshot.artifacts.len(),
            locale: self.config.locale,
        };

        // Always project authoritative transcript & turn focus so rewind-to-empty
        // clears stale messages and turn anchors even within the same session_id.
        self.transcript = snapshot.transcript;

        if !snapshot.session_records.is_empty() {
            let _ = self
                .turn_focus
                .refresh_from_records(&snapshot.session_records);
        } else {
            self.turn_focus.clear();
        }

        if let Some(frozen) = snapshot.frozen_side_context {
            self.side_question.capture_snapshot(frozen);
        } else if let Some(ref sid) = self.session_id {
            self.side_question.mark_session_ready(sid.clone());
        }

        if session_changed {
            self.side_question.close();
            self.scheduler.on_session_switch(&mut self.queue);
            self.completion.invalidate_dynamic_cache();
        }

        if let Some(interaction) = snapshot.pending_interaction {
            self.mount_pending_interaction(interaction);
        } else {
            self.clear_pending_decision_modals();
        }

        self.sync_reader();
        self.sync_terminal_title();
    }

    /// Apply one asynchronous or streamed `HostEvent`.
    pub fn handle_host_event(&mut self, event: HostEvent, bridge: &mut dyn TuiHostBridge) {
        match event {
            HostEvent::AssistantDelta(delta) => {
                self.streaming_assistant.push_str(&delta);
            }
            HostEvent::ReasoningDelta(delta) => {
                self.streaming_reasoning.push_str(&delta);
            }
            HostEvent::ToolCallStart {
                name,
                call_id,
                target,
            } => {
                self.transcript.push(TranscriptItem {
                    id: format!("tool-call-{call_id}"),
                    role: TranscriptRole::Tool,
                    body: TranscriptBody::Tool(ToolCardView {
                        stage: ToolStage::Call,
                        name,
                        target,
                        ok: true,
                        hunk_header: None,
                        diff_lines: Vec::new(),
                        outcome: None,
                        error_summary: None,
                        images: Vec::new(),
                    }),
                });
            }
            HostEvent::ToolCallEnd {
                name,
                call_id,
                ok,
                summary,
            } => {
                self.transcript.push(TranscriptItem {
                    id: format!("tool-result-{call_id}"),
                    role: TranscriptRole::Tool,
                    body: TranscriptBody::Tool(ToolCardView {
                        stage: ToolStage::Result,
                        name,
                        target: summary.clone(),
                        ok,
                        hunk_header: None,
                        diff_lines: Vec::new(),
                        outcome: None,
                        error_summary: (!ok).then_some(summary),
                        images: Vec::new(),
                    }),
                });
            }
            HostEvent::UsageUpdated {
                turn,
                session,
                context_window,
            } => {
                self.last_turn_usage = turn;
                self.footer.turn_usage = turn;
                if let Some(sess) = session {
                    self.footer.session_usage = Some(sess);
                    self.sidebar.session_usage = Some(sess);
                    self.header.context_used_tokens = sess.context_input_tokens;
                }
                if context_window > 0 {
                    self.footer.context_window_tokens = context_window;
                    self.sidebar.context_window_tokens = context_window;
                    self.header.context_window_tokens = context_window;
                }
            }
            HostEvent::PendingInteraction {
                snapshot,
                interaction,
            } => {
                self.busy = false;
                self.streaming_assistant.clear();
                self.streaming_reasoning.clear();
                self.apply_snapshot(*snapshot);
                self.mount_pending_interaction(interaction);
                self.sync_reader();
                self.sync_terminal_title();
            }
            HostEvent::TurnCompleted { snapshot, notice } => {
                self.busy = false;
                self.streaming_assistant.clear();
                self.streaming_reasoning.clear();
                self.clear_pending_decision_modals();
                self.apply_snapshot(*snapshot);
                if let Some(text) = notice {
                    self.push_system_notice(text, false);
                }
                self.scheduler.release();
                self.drain_next_queued_input_if_ready(bridge);
            }
            HostEvent::TurnFailed {
                message,
                cancelled,
                snapshot,
            } => {
                self.busy = false;
                self.streaming_assistant.clear();
                self.streaming_reasoning.clear();
                let rebuild_succeeded = snapshot.is_some();
                if let Some(snap) = snapshot {
                    self.apply_snapshot(*snap);
                }
                self.push_system_notice(message, !cancelled);
                if cancelled {
                    let _ = self.scheduler.handle_interruption(
                        self.session_id.as_deref(),
                        rebuild_succeeded,
                        &self.queue,
                    );
                    self.drain_next_queued_input_if_ready(bridge);
                } else {
                    self.scheduler.release();
                }
                self.sync_terminal_title();
            }
            HostEvent::BackgroundAgentsDelivered { notice, snapshot } => {
                self.apply_snapshot(*snapshot);
                self.push_system_notice(notice, false);
            }
            HostEvent::TitleUpdated(title) => {
                self.session_title = Some(title);
                self.sync_terminal_title();
            }
            HostEvent::SideQuestionDelta {
                session_id,
                exchange_id,
                delta,
            } => {
                self.side_question
                    .append_delta(&session_id, &exchange_id, &delta);
            }
            HostEvent::SideQuestionFinished {
                session_id,
                exchange_id,
                response,
            } => match response {
                Ok(resp) => {
                    let _ =
                        self.side_question
                            .finish_with_response(&session_id, &exchange_id, &resp);
                }
                Err(err) => {
                    self.side_question
                        .fail_exchange(&session_id, &exchange_id, err);
                }
            },
            HostEvent::SystemNotice { text, is_error } => {
                self.push_system_notice(text, is_error);
            }
        }
    }

    /// Periodic tick (typically 800ms in live runner, or deterministic in tests):
    /// advances splash / terminal-title spinner, checks `auto` theme clock
    /// boundaries, polls async Host events, and drains idle background SubAgents.
    pub fn tick(&mut self, delta_ms: u64, bridge: &mut dyn TuiHostBridge) {
        self.now_ms = self.now_ms.saturating_add(delta_ms);
        self.splash.tick(delta_ms);
        self.title_controller.tick_animation();

        // Check `auto` theme 07:00/19:00 boundary crossing.
        let now = Local::now();
        self.refresh_auto_theme_if_needed(now);

        // Drain async Host events.
        for event in bridge.poll_events() {
            self.handle_host_event(event, bridge);
        }

        // Drain completed background SubAgents when idle and no modal is open.
        if !self.busy
            && self.session_id.is_some()
            && !self.bottom_surface.has_pending_decision()
            && let Ok(Some((snapshot, notice))) = bridge.drain_background_agents()
        {
            self.apply_snapshot(snapshot);
            self.push_system_notice(notice, false);
        }

        // Release queued inputs when idle.
        self.drain_next_queued_input_if_ready(bridge);
    }

    /// Check if an `auto` theme boundary has been crossed and reschedule.
    pub fn refresh_auto_theme_if_needed(&mut self, now: DateTime<Local>) -> bool {
        let (pref, _) = self.theme.effective();
        if pref != ThemePreference::Auto {
            self.next_auto_theme_at = None;
            return false;
        }
        match self.next_auto_theme_at {
            Some(boundary) if now >= boundary => {
                self.next_auto_theme_at = Some(next_auto_theme_boundary(now));
                true
            }
            None => {
                self.next_auto_theme_at = Some(next_auto_theme_boundary(now));
                false
            }
            Some(_) => false,
        }
    }

    pub(crate) fn sync_auto_theme_schedule(&mut self, now: DateTime<Local>) {
        let (pref, _) = self.theme.effective();
        self.next_auto_theme_at =
            (pref == ThemePreference::Auto).then(|| next_auto_theme_boundary(now));
    }

    pub(crate) fn mount_pending_interaction(&mut self, interaction: PendingHostInteraction) {
        self.clear_pending_decision_modals();
        match interaction {
            PendingHostInteraction::Permission(req) => {
                self.bottom_surface.permission = Some(PermissionPromptState::new(*req));
            }
            PendingHostInteraction::Gate { gate, tool_call_id } => {
                self.pending_gate_tool_call_id = Some(tool_call_id);
                self.bottom_surface.gate = Some(GatePromptState::new(gate));
            }
            PendingHostInteraction::EngineSwitch {
                request,
                tool_call_id,
            } => {
                self.pending_engine_switch_tool_call_id = Some(tool_call_id);
                self.bottom_surface.gate = Some(GatePromptState::for_engine_switch(
                    &self.header.engine_id,
                    &request,
                ));
            }
            PendingHostInteraction::Question {
                question,
                tool_call_id,
            } => {
                self.pending_question_tool_call_id = Some(tool_call_id);
                self.bottom_surface.question = Some(QuestionPromptState::new(question));
            }
            PendingHostInteraction::Quality(req) => {
                self.bottom_surface.quality = Some(QualityDecisionPromptState::new(req));
            }
            PendingHostInteraction::Migration { session_id, report } => {
                self.pending_migration_session_id = Some(session_id);
                self.bottom_surface.migration_review = Some(MigrationPromptState::new(report));
            }
        }
        self.bottom_surface.suppress_decision_panels = self.page == ShellPage::Workspace;
        self.sync_terminal_title();
    }

    pub(crate) fn clear_pending_decision_modals(&mut self) {
        self.bottom_surface.permission = None;
        self.bottom_surface.gate = None;
        self.bottom_surface.question = None;
        self.bottom_surface.quality = None;
        self.pending_gate_tool_call_id = None;
        self.pending_engine_switch_tool_call_id = None;
        self.pending_question_tool_call_id = None;
    }

    pub fn push_system_notice(&mut self, text: impl Into<String>, is_error: bool) {
        let id = format!("notice-{}", self.next_local_item_id);
        self.next_local_item_id = self.next_local_item_id.saturating_add(1);
        self.transcript.push(TranscriptItem {
            id,
            role: TranscriptRole::System,
            body: TranscriptBody::System {
                text: text.into(),
                is_error,
                is_compact_summary: false,
            },
        });
        self.turn_focus.reset_guidance_dedupe();
    }

    pub(crate) fn sync_reader(&mut self) {
        let palette = self.palette();
        let bottom_height = self.last_area.height.clamp(3, 14);
        let reading_height = self.last_area.height.saturating_sub(2).max(3);
        let ctx = DispatchContext {
            width: self.last_area.width.max(20),
            bottom_height,
            reading_height,
            registry: self.provider_registry.as_deref(),
            palette,
        };
        sync_reader_for_surface(&self.bottom_surface, self.page, &mut self.reader, &ctx);
    }

    pub(crate) fn sync_terminal_title(&mut self) {
        let project_basename = self
            .project_root
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_owned);
        self.title_controller.set_session(
            &self.header.engine_id,
            self.session_title.as_deref(),
            project_basename.as_deref(),
        );
        let input_required = self.bottom_surface.has_pending_decision()
            || self.bottom_surface.yolo.is_some()
            || self.bottom_surface.migration_review.is_some();
        let phase = resolve_terminal_title_phase(input_required, self.busy, false);
        self.title_controller.set_phase(phase);

        self.sidebar.status = if self.busy {
            t_for(self.config.locale, MessageKey::TuiStatusWorking, &[])
        } else if input_required {
            t_for(self.config.locale, MessageKey::TuiStatusInputRequired, &[])
        } else {
            t_for(self.config.locale, MessageKey::TuiStatusIdle, &[])
        };
        self.footer.busy = self.busy;
        self.footer.queued_count = self.queue.len();
    }

    /// Update command & argument completion popups for the current composer draft.
    pub(crate) fn refresh_completion(&mut self) {
        let ctx = AppCompletionContext {
            root_dir: &self.project_root,
            engine: &self.header.engine_id,
            provider: &self.header.provider_id,
            registry: self.provider_registry.as_deref(),
            artifacts: &self.sidebar.artifacts,
            sessions: &self.cached_sessions,
            skills: &self.cached_skills,
            agents: &self.sidebar.agents,
        };
        self.completion
            .update_draft_sync(&self.composer.value, builtin_commands(), &ctx);
    }

    /// Synchronize `ValidationPanelState` with Workspace open/edit/save/reload state.
    pub(crate) fn sync_workspace_validation(&mut self, saved_just_now: bool) {
        let current_path = self.workspace.open_file().map(|f| f.path().to_owned());
        let path_changed = current_path != self.last_open_workspace_path;
        self.last_open_workspace_path = current_path.clone();

        let Some(rel_path) = current_path else {
            self.editor_was_dirty = false;
            self.last_editor_stamp = None;
            return;
        };

        let active_buf = self
            .workspace
            .buffers
            .active_buffer()
            .filter(|b| b.path() == rel_path);
        let is_dirty = active_buf.is_some_and(|b| b.is_dirty());
        let current_stamp = active_buf.map(|b| b.stamp());
        let stamp_changed = !path_changed
            && current_stamp.is_some()
            && self.last_editor_stamp.is_some()
            && current_stamp != self.last_editor_stamp;
        self.last_editor_stamp = current_stamp;

        if path_changed || saved_just_now || stamp_changed {
            if is_validation_eligible_path(&rel_path) {
                let content = active_buf.map(|b| b.content().to_owned()).or_else(|| {
                    read_editable_file(&self.project_root, &rel_path).map(|(text, _)| text)
                });
                if let Some(text) = content {
                    let stamp = FileIdentity::from_path(&self.project_root.join(&rel_path));
                    self.validation.validate_and_store(&rel_path, &text, stamp);
                }
            }
            self.editor_was_dirty = is_dirty;
            return;
        }

        if is_dirty && !self.editor_was_dirty {
            self.validation.mark_dirty(&rel_path);
        } else if !is_dirty && self.editor_was_dirty {
            self.validation.mark_clean(&rel_path);
        }
        self.editor_was_dirty = is_dirty;
    }

    /// Apply a committed B4 `FileOpOutcome` across `TreeOwner`, `BufferPool`,
    /// `WorkspaceController`, and `ValidationPanelState`.
    pub fn apply_workspace_file_op(&mut self, outcome: &FileOpOutcome) {
        let mutation = match outcome {
            FileOpOutcome::CreatedFile { path } => WorkspaceMutation::Created {
                path: path.clone(),
                entry_type: crate::workspace::WorkspaceEntryKind::File,
            },
            FileOpOutcome::CreatedDirectory { path } => WorkspaceMutation::Created {
                path: path.clone(),
                entry_type: crate::workspace::WorkspaceEntryKind::Directory,
            },
            FileOpOutcome::Moved { from, to } => WorkspaceMutation::Moved {
                source: from.clone(),
                target: to.clone(),
            },
            FileOpOutcome::Copied { from, to } => WorkspaceMutation::Copied {
                source: from.clone(),
                target: to.clone(),
            },
            FileOpOutcome::Trashed { path, .. } => {
                WorkspaceMutation::Deleted { path: path.clone() }
            }
        };
        let _ = self.workspace.apply_mutation(&mutation);
        self.validation.apply_file_op(outcome);
        self.last_open_workspace_path = self.workspace.open_file().map(|f| f.path().to_owned());
        self.editor_was_dirty = self
            .workspace
            .buffers
            .active_buffer()
            .is_some_and(|b| b.is_dirty());
        self.last_editor_stamp = self.workspace.buffers.active_buffer().map(|b| b.stamp());
        if let Some(notice) = self.file_ops.last_status() {
            let tone = match notice.tone {
                crate::workspace_ops::StatusTone::Error => EditorStatusTone::Error,
                crate::workspace_ops::StatusTone::Warn => EditorStatusTone::Warning,
                crate::workspace_ops::StatusTone::Success => EditorStatusTone::Success,
                crate::workspace_ops::StatusTone::Info => EditorStatusTone::Info,
            };
            self.workspace.set_status(notice.text.clone(), tone);
        }
    }

    /// Execute a queued B5 external editor handoff using `launcher` and `hooks`.
    /// Both `runner.rs` and `TestBackend` integration tests call this exact method.
    pub fn run_external_editor(
        &mut self,
        request: PendingExternalEdit,
        launcher: &mut dyn EditorLauncher,
        hooks: &mut dyn ExternalEditorHooks,
    ) -> ExternalEditorHandoffOutcome {
        struct AppExternalHooks<'a> {
            inner: &'a mut dyn ExternalEditorHooks,
            title: &'a mut TerminalTitleController<DynTitleWriter>,
            workspace: &'a mut WorkspaceController,
            validation: &'a mut ValidationPanelState,
            project_root: &'a Path,
        }

        impl ExternalEditorHooks for AppExternalHooks<'_> {
            fn suspend_renderer(&mut self) {
                self.inner.suspend_renderer();
            }

            fn resume_renderer(&mut self) {
                self.inner.resume_renderer();
            }

            fn reproject_terminal_title(&mut self) {
                self.title.reproject();
                self.inner.reproject_terminal_title();
            }

            fn reload_and_revalidate(&mut self, rel_path: &str, disk_state: ExternalDiskState) {
                let _ = self.workspace.reconcile_external_change(rel_path);
                match &disk_state {
                    ExternalDiskState::Modified { content, identity } => {
                        if is_validation_eligible_path(rel_path) {
                            self.validation
                                .validate_and_store(rel_path, content, Some(*identity));
                        }
                    }
                    ExternalDiskState::Deleted => {
                        if self.validation.snapshot_for(rel_path).is_some() {
                            self.validation.clear();
                        }
                    }
                    ExternalDiskState::Unchanged => {
                        if is_validation_eligible_path(rel_path)
                            && let Some((text, _)) = read_editable_file(self.project_root, rel_path)
                        {
                            let stamp = FileIdentity::from_path(&self.project_root.join(rel_path));
                            self.validation.validate_and_store(rel_path, &text, stamp);
                        }
                    }
                    ExternalDiskState::Unreadable { .. } => {}
                }
                self.inner.reload_and_revalidate(rel_path, disk_state);
            }
        }

        let mut composite = AppExternalHooks {
            inner: hooks,
            title: &mut self.title_controller,
            workspace: &mut self.workspace,
            validation: &mut self.validation,
            project_root: &self.project_root,
        };
        let outcome = self.external_editor.execute_handoff(
            &request.rel_path,
            &request.editor,
            launcher,
            &mut composite,
        );
        self.last_open_workspace_path = self.workspace.open_file().map(|f| f.path().to_owned());
        self.editor_was_dirty = self
            .workspace
            .buffers
            .active_buffer()
            .is_some_and(|b| b.is_dirty());
        self.last_editor_stamp = self.workspace.buffers.active_buffer().map(|b| b.stamp());
        if let Some(notice) = self.external_editor.last_status() {
            let tone = match notice.tone {
                crate::workspace_ops::StatusTone::Error => EditorStatusTone::Error,
                crate::workspace_ops::StatusTone::Warn => EditorStatusTone::Warning,
                crate::workspace_ops::StatusTone::Success => EditorStatusTone::Success,
                crate::workspace_ops::StatusTone::Info => EditorStatusTone::Info,
            };
            self.workspace.set_status(notice.text.clone(), tone);
        }
        outcome
    }

    pub(crate) fn queue_external_editor_for(&mut self, rel_path: &str) {
        let editor = match resolve_editor_command_for_host() {
            Ok(ed) => ed,
            Err(err) => {
                self.workspace.set_status(err, EditorStatusTone::Error);
                return;
            }
        };
        self.pending_external_edit = Some(PendingExternalEdit {
            rel_path: rel_path.to_owned(),
            editor,
        });
    }

    pub(crate) fn jump_workspace_to_line(&mut self, path: &str, line: usize) {
        if self.workspace.open_file().map(|f| f.path()) != Some(path) {
            self.workspace.open_path(path);
        }
        if self.workspace.view_mode() == ViewMode::Preview {
            self.workspace.toggle_view_mode();
        }
        if let Some(buf) = self.workspace.buffers.active_buffer_mut() {
            buf.goto_line(line);
        }
        self.workspace
            .set_focus_region(crate::workspace::WorkspaceFocusRegion::Editor);
    }

    pub(crate) fn map_reasoning_mode(mode: ReasoningDisplayMode) -> ReasoningMode {
        match mode {
            ReasoningDisplayMode::Hidden => ReasoningMode::Hidden,
            ReasoningDisplayMode::Collapsed => ReasoningMode::Collapsed,
            ReasoningDisplayMode::Expanded => ReasoningMode::Expanded,
        }
    }

    /// Clear terminal title on orderly teardown.
    pub fn teardown(&mut self) {
        self.title_controller.clear();
    }
}

struct AppCompletionContext<'a> {
    root_dir: &'a Path,
    engine: &'a str,
    provider: &'a str,
    registry: Option<&'a ProviderRegistry>,
    artifacts: &'a [SidebarArtifact],
    sessions: &'a [SessionCandidate],
    skills: &'a [SkillCatalogCandidate],
    agents: &'a [crate::transcript::AgentCardView],
}

impl CompletionContext for AppCompletionContext<'_> {
    fn root_dir(&self) -> &Path {
        self.root_dir
    }

    fn active_engine(&self) -> &str {
        self.engine
    }

    fn provider_registry(&self) -> Option<&ProviderRegistry> {
        self.registry
    }

    fn active_provider(&self) -> &str {
        self.provider
    }

    fn artifacts(&self) -> Vec<ArtifactCandidate> {
        self.artifacts
            .iter()
            .map(|a| ArtifactCandidate {
                path: a.path.clone(),
                updated_at: String::new(),
            })
            .collect()
    }

    fn workspace_targets(&self) -> Vec<WorkspaceTargetEntry> {
        list_guarded_workspace_targets(self.root_dir, false)
    }

    fn sessions(&self) -> Vec<SessionCandidate> {
        self.sessions.to_vec()
    }

    fn agent_options(&self) -> Vec<OptionItem> {
        self.agents
            .iter()
            .map(|a| {
                OptionItem::new(
                    a.handle.clone(),
                    a.handle.clone(),
                    Some(a.status.label().to_owned()),
                )
            })
            .collect()
    }

    fn skill_catalog_entries(&self) -> Vec<SkillCatalogCandidate> {
        self.skills.to_vec()
    }
}
