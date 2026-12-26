//! Deterministic input routing and slash-command execution for `TuiApp`.

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use serde_json::Value;
use vesicle_config::ExperimentalQualityMode;
use vesicle_i18n::{MessageKey, t_for};
use vesicle_permissions::PermissionMode;

use crate::{
    chat_view::{ActivePage, ArtifactFocusKeyResult},
    clipboard::copy_text_with_backend,
    commands::{
        CompletionKeyOutcome, EffortAction, EngineAction, HELP_TEXT, HostCommandAction,
        ModelAction, PermissionsAction, QualityAction, ReasoningAction, ResumeAction, SkillAction,
        ThemeAction, WebSearchAction, builtin_commands, parse_host_command_action,
        permission_mode_str, reasoning_tier_str, render_engine_list,
    },
    composer::{ComposerAction, ComposerAttachment, ImagePasteOutcome},
    layout::{LayoutInput, LayoutMetrics},
    panels::{
        BottomSurfaceDispatch, BottomSurfaceKind, BranchPickerOutcome, BranchPickerState,
        DispatchContext, GatePromptOutcome, ModelPickerOutcome, ModelPickerState,
        PermissionPromptOutcome, QualityDecisionOutcome, QualityJudgeCandidate,
        QualityPickerOutcome, QualityPickerState, QualityRewriteConfirmState,
        QuestionPromptOutcome, RewindPickerOutcome, RewindPickerState, RewindRestoreOption,
        SessionPickerOutcome, SessionPickerState, ShellPage, SkillPickerOutcome, SkillPickerState,
        TwoStageConfirmOutcome, YoloPromptState, dispatch_bottom_surface_key, is_altgr_printable,
        is_page_switch_key, pending_decision_kind, rewind_restore_options,
    },
    queue::{
        CommandSubmissionRoute, CtrlCAction, PromptEscapeAction, QueuedInput,
        route_command_submission,
    },
    side_question::{SideQuestionKeyOutcome, SideQuestionOpenOutcome},
    theme::{ThemePreference, next_auto_theme_boundary},
    turn_focus::{CandidateDirection, CandidateSwitchOutcome, FocusDirection},
    workspace::{
        EditorStatusTone, ShellPage as WorkspaceShellPage, WorkspaceFocusRegion, read_editable_file,
    },
    workspace_ops::{
        ExternalEditorKeyOutcome, ExternalEditorRequestOutcome, FileIdentity, FileOpKeyOutcome,
        ValidationKeyOutcome, is_validation_eligible_path,
    },
};

use super::{bridge::TuiHostBridge, state::TuiApp};

const MAX_COMPOSER_HISTORY: usize = 50;

fn to_workspace_page(page: ShellPage) -> WorkspaceShellPage {
    match page {
        ShellPage::Chat => WorkspaceShellPage::Chat,
        ShellPage::Workspace => WorkspaceShellPage::Workspace,
    }
}

fn is_ctrl_only(key: KeyEvent, ch: char) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
        && matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&ch))
}

fn normalize_altgr(mut key: KeyEvent) -> KeyEvent {
    if is_altgr_printable(key) {
        key.modifiers
            .remove(KeyModifiers::CONTROL | KeyModifiers::ALT);
    }
    key
}

fn encode_queued_attachments(attachments: &[ComposerAttachment]) -> Vec<Value> {
    attachments
        .iter()
        .map(|a| {
            serde_json::json!({
                "id": a.id,
                "mediaType": a.media_type,
                "bytes": a.bytes,
                "source": a.source,
                "filename": a.filename,
                "sourcePath": a.source_path,
            })
        })
        .collect()
}

fn decode_queued_attachments(values: &[Value]) -> Vec<ComposerAttachment> {
    values
        .iter()
        .filter_map(|v| {
            Some(ComposerAttachment {
                id: v["id"].as_str()?.to_owned(),
                media_type: v["mediaType"].as_str()?.to_owned(),
                bytes: v["bytes"].as_u64().unwrap_or(0) as usize,
                source: v["source"].as_str().unwrap_or("clipboard").to_owned(),
                filename: v["filename"].as_str().map(str::to_owned),
                source_path: v["sourcePath"].as_str().map(str::to_owned),
            })
        })
        .collect()
}

impl TuiApp {
    /// Process a single terminal `Event` deterministically.
    pub fn handle_event(&mut self, event: Event, bridge: &mut dyn TuiHostBridge) {
        match event {
            Event::Key(key) => self.handle_key_event(key, bridge),
            Event::Paste(text) => self.handle_paste_event(&text),
            Event::Mouse(mouse) => self.handle_mouse_event(mouse),
            Event::Resize(cols, rows) => {
                self.last_area = Rect::new(0, 0, cols, rows);
                let palette = self.palette();
                self.reader
                    .relayout(cols, rows.saturating_sub(2).max(3), palette);
                self.sync_reader();
            }
            _ => {}
        }
    }

    fn handle_key_event(&mut self, key: KeyEvent, bridge: &mut dyn TuiHostBridge) {
        // Windows hygiene: unconditionally ignore key release events.
        if matches!(key.kind, KeyEventKind::Release) {
            return;
        }

        // 1. Ctrl+C always works even while splash is visible: copy selection or 3s exit guard.
        if is_ctrl_only(key, 'c') {
            let selection = if self.viewport.selection().is_some() {
                let palette = self.palette();
                let metrics = LayoutMetrics::resolve(LayoutInput::new(
                    self.last_area.width.max(20),
                    self.last_area.height.max(6),
                ));
                let stream_width = if self.page == ShellPage::Chat && metrics.show_sidebar {
                    usize::from(metrics.main_width).saturating_sub(4).max(16)
                } else {
                    usize::from(self.last_area.width).saturating_sub(4).max(16)
                };
                let focused_ids: Vec<&str> = self.turn_focus.focused_message_ids();
                let lines = crate::transcript::build_transcript_lines(
                    &self.transcript,
                    crate::transcript::TranscriptRenderOptions {
                        width: stream_width,
                        reasoning_mode: self.sidebar.reasoning_mode,
                        active_engine: Some(&self.header.engine_id),
                        focused_message_ids: &focused_ids,
                        streaming_reasoning: &self.streaming_reasoning,
                        streaming_assistant: &self.streaming_assistant,
                        palette,
                    },
                );
                self.viewport
                    .selected_text(&lines)
                    .filter(|s| !s.is_empty())
            } else {
                None
            };
            match self.ctrl_c_exit.press(selection.is_some(), self.now_ms) {
                CtrlCAction::CopySelection => {
                    if let Some(text) = selection {
                        let _ = copy_text_with_backend(self.clipboard.as_ref(), &text);
                        self.viewport.clear_selection();
                    }
                }
                CtrlCAction::ArmExit => {
                    let msg = t_for(self.config.locale, MessageKey::TuiCtrlCExitHint, &[]);
                    self.push_system_notice(msg, false);
                }
                CtrlCAction::Exit => {
                    bridge.cancel_active_turn();
                    self.side_question.abort_side();
                    self.should_quit = true;
                }
            }
            return;
        }
        self.ctrl_c_exit.reset();

        // 2. Startup splash dismisses cleanly on the first keypress without leaking input
        //    into an underlying modal or composer.
        if self.splash.is_visible() {
            self.splash.dismiss_on_input();
            return;
        }

        // 3. Ctrl+O ALWAYS outranks every bottom-surface modal, active reading,
        //    /btw overlay, and Workspace B4/B5 dialogs.
        if is_page_switch_key(key) {
            self.toggle_shell_page();
            return;
        }

        // 4. Ephemeral `/btw` overlay captures navigation while open.
        if self.side_question.is_open() {
            if let SideQuestionKeyOutcome::CopyAnswer(answer) = self.side_question.handle_key(key) {
                let _ = copy_text_with_backend(self.clipboard.as_ref(), &answer);
            }
            return;
        }

        // 5. Active non-composer BottomSurface modals & ReadingController take precedence
        //    over Workspace & global shortcuts (except Ctrl+O above).
        let surface_kind_before = self.bottom_surface.resolve_for_page(self.page).kind();
        let modal_or_reading_active =
            surface_kind_before != BottomSurfaceKind::Composer || self.reader.is_active();

        if modal_or_reading_active {
            let _ = self.dispatch_bottom_surface(key, bridge);
            return;
        }

        // 6. Cross-page global shortcuts (after bottom-surface modals, before Workspace):
        //    - Ctrl+B opens /branch picker (refused when busy)
        //    - Alt+Left / Alt+Right candidate switch guidance
        if is_ctrl_only(key, 'b') {
            self.open_branch_picker(bridge);
            return;
        }
        if key.modifiers.contains(KeyModifiers::ALT)
            && !key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Left | KeyCode::Right)
            && !self.artifact_focus.is_active()
        {
            let dir = if key.code == KeyCode::Left {
                CandidateDirection::Previous
            } else {
                CandidateDirection::Next
            };
            if let CandidateSwitchOutcome::RejectedGuidance {
                message,
                duplicate_of_previous,
            } = self.turn_focus.handle_candidate_switch(dir, false)
                && !duplicate_of_previous
            {
                self.push_system_notice(message, false);
            }
            return;
        }

        // 7. Workspace-owned overlays & keybinds when on Workspace.
        //    When Workspace focus is Tree/Editor (not Composer), NEVER leak unhandled keys
        //    down into the unfocused shared composer!
        if self.page == ShellPage::Workspace {
            let consumed = self.handle_workspace_key(key);
            if consumed || self.workspace.focus_region() != WorkspaceFocusRegion::Composer {
                return;
            }
        }

        // 8. BottomSurface Composer Enter guard (blocks plain Enter on Workspace while pending).
        if !self.dispatch_bottom_surface(key, bridge) {
            return;
        }

        // 9. Chat-page global shortcuts (when Composer owns the bottom).
        if self.page == ShellPage::Chat && self.handle_chat_shortcut(key, bridge) {
            return;
        }

        // 10. Slash command / argument completion menu when popup is open.
        if self.completion.is_popup_open() {
            let draft_snapshot = self.composer.value.clone();
            match self.completion.handle_key(&draft_snapshot, key) {
                CompletionKeyOutcome::Handled => return,
                CompletionKeyOutcome::ApplyDraft(draft) => {
                    let len = draft.len();
                    self.composer.set_value(draft, len);
                    self.refresh_completion();
                    return;
                }
                CompletionKeyOutcome::SubmitCommand(cmd) => {
                    self.composer.clear();
                    self.refresh_completion();
                    self.submit_slash_or_prompt(&cmd, Vec::new(), bridge);
                    return;
                }
                CompletionKeyOutcome::ClearComposer => {
                    self.composer.clear();
                    self.refresh_completion();
                    return;
                }
                CompletionKeyOutcome::Ignored => {}
            }
        }

        // 11. Prompt-level Escape (interrupt busy / double-Esc clear / double-Esc /rewind).
        if matches!(key.code, KeyCode::Esc)
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            match self.prompt_escape.press(
                self.busy,
                !self.composer.is_empty(),
                self.session_id.is_some(),
                self.now_ms,
            ) {
                PromptEscapeAction::Interrupt => {
                    self.scheduler.mark_interrupt_requested(&self.queue);
                    bridge.cancel_active_turn();
                }
                PromptEscapeAction::ArmClear => {
                    let msg = t_for(self.config.locale, MessageKey::TuiEscClearHint, &[]);
                    self.push_system_notice(msg, false);
                }
                PromptEscapeAction::Clear => {
                    self.composer.clear();
                    self.refresh_completion();
                }
                PromptEscapeAction::ArmRewind => {
                    let msg = t_for(self.config.locale, MessageKey::TuiEscRewindHint, &[]);
                    self.push_system_notice(msg, false);
                }
                PromptEscapeAction::Rewind => {
                    self.open_rewind_picker(bridge);
                }
                PromptEscapeAction::Noop => {}
            }
            return;
        }

        // 12. Composer editing & submission (normalizing Windows AltGr keys).
        let cols = usize::from(self.last_area.width.saturating_sub(4).max(16));
        let outcome = self.composer.apply_key(normalize_altgr(key), Some(cols));
        if outcome.handled {
            self.prompt_escape.reset();
            if let Some(action) = outcome.action {
                match action {
                    ComposerAction::Submit {
                        value, attachments, ..
                    } => {
                        let trimmed = value.trim().to_owned();
                        if !trimmed.is_empty() || !attachments.is_empty() {
                            self.composer.clear();
                            self.history_cursor = None;
                            self.refresh_completion();
                            self.submit_slash_or_prompt(&trimmed, attachments, bridge);
                        }
                    }
                    ComposerAction::HistoryUp => {
                        if self.busy && self.composer.is_empty() {
                            if let Some(recalled) = self.queue.recall_last() {
                                self.restore_recalled_input(recalled);
                                self.footer.queued_count = self.queue.len();
                            }
                        } else {
                            self.navigate_history_up();
                        }
                    }
                    ComposerAction::HistoryDown => {
                        self.navigate_history_down();
                    }
                    ComposerAction::PasteImageRequested => {
                        self.handle_clipboard_image_paste(bridge);
                    }
                }
            } else {
                self.refresh_completion();
            }
        }
    }

    /// Dispatch a key through `dispatch_bottom_surface_key`.
    /// Returns `true` ONLY when `BottomSurfaceDispatch::PassToComposer` allows
    /// continuing to composer handling.
    fn dispatch_bottom_surface(&mut self, key: KeyEvent, bridge: &mut dyn TuiHostBridge) -> bool {
        let palette = self.palette();
        let dispatch_ctx = DispatchContext {
            width: self.last_area.width.max(20),
            bottom_height: self.last_area.height.clamp(3, 14),
            reading_height: self.last_area.height.saturating_sub(2).max(3),
            registry: self.provider_registry.as_deref(),
            palette,
        };
        let dispatch = dispatch_bottom_surface_key(
            key,
            &mut self.page,
            &mut self.bottom_surface,
            &mut self.reader,
            &dispatch_ctx,
        );

        match dispatch {
            BottomSurfaceDispatch::Ignored | BottomSurfaceDispatch::ReadingHandled => false,
            BottomSurfaceDispatch::PageSwitched(_) => false,
            BottomSurfaceDispatch::ComposerEnterBlocked => {
                if let Some(kind) = pending_decision_kind(&self.bottom_surface) {
                    let msg = t_for(
                        self.config.locale,
                        MessageKey::TuiComposerPendingNotice,
                        &[("kind", kind.label(self.config.locale).into())],
                    );
                    self.workspace.set_status(msg, EditorStatusTone::Warning);
                }
                false
            }
            BottomSurfaceDispatch::Yolo(outcome) => {
                self.handle_yolo_outcome(outcome, bridge);
                false
            }
            BottomSurfaceDispatch::Migration(outcome) => {
                self.handle_migration_outcome(outcome, bridge);
                false
            }
            BottomSurfaceDispatch::Permission(outcome) => {
                self.handle_permission_outcome(outcome, bridge);
                false
            }
            BottomSurfaceDispatch::Quality(outcome) => {
                self.handle_quality_decision_outcome(outcome, bridge);
                false
            }
            BottomSurfaceDispatch::Question(outcome) => {
                self.handle_question_outcome(outcome, bridge);
                false
            }
            BottomSurfaceDispatch::Gate(outcome) => {
                self.handle_gate_outcome(outcome, bridge);
                false
            }
            BottomSurfaceDispatch::Rewind(outcome) => {
                self.handle_rewind_outcome(outcome, bridge);
                false
            }
            BottomSurfaceDispatch::Branch(outcome) => {
                self.handle_branch_outcome(outcome, bridge);
                false
            }
            BottomSurfaceDispatch::Session(outcome) => {
                self.handle_session_outcome(outcome, bridge);
                false
            }
            BottomSurfaceDispatch::Skill(outcome) => {
                self.handle_skill_outcome(outcome, bridge);
                false
            }
            BottomSurfaceDispatch::QualityRewrite(outcome) => {
                self.handle_quality_rewrite_outcome(outcome, bridge);
                false
            }
            BottomSurfaceDispatch::QualityPicker(outcome) => {
                self.handle_quality_picker_outcome(outcome, bridge);
                false
            }
            BottomSurfaceDispatch::Model(outcome) => {
                self.handle_model_outcome(outcome, bridge);
                false
            }
            BottomSurfaceDispatch::PassToComposer => true,
        }
    }

    fn toggle_shell_page(&mut self) {
        self.page = self.page.toggle();
        self.bottom_surface.suppress_decision_panels = self.page == ShellPage::Workspace;
        self.workspace.set_active_page(to_workspace_page(self.page));
        self.header.page = match self.page {
            ShellPage::Chat => ActivePage::Chat,
            ShellPage::Workspace => ActivePage::Workspace,
        };
        if self.page == ShellPage::Workspace {
            self.sync_workspace_validation(false);
        }
        self.sync_reader();
    }

    fn handle_workspace_key(&mut self, key: KeyEvent) -> bool {
        // 1. B5 external-editor dirty gate has highest Workspace priority.
        if self.external_editor.dirty_gate().is_some() {
            match self.external_editor.handle_dirty_gate_key(key) {
                ExternalEditorKeyOutcome::SaveAndOpen { rel_path } => {
                    if self.workspace.save_active() {
                        self.sync_workspace_validation(true);
                        self.queue_external_editor_for(&rel_path);
                    }
                }
                ExternalEditorKeyOutcome::OpenDiskVersion { rel_path } => {
                    self.queue_external_editor_for(&rel_path);
                }
                ExternalEditorKeyOutcome::Cancelled | ExternalEditorKeyOutcome::Consumed => {}
                ExternalEditorKeyOutcome::Ignored => return false,
            }
            return true;
        }

        // 2. B4 `v` validation findings panel when open.
        if self.validation.is_open() {
            let open_path = self.workspace.open_file().map(|f| f.path().to_owned());
            let can_edit = self.workspace.can_edit_open_file();
            match self
                .validation
                .handle_key(key, open_path.as_deref(), can_edit)
            {
                ValidationKeyOutcome::JumpTo { path, line } => {
                    self.jump_workspace_to_line(&path, line);
                }
                ValidationKeyOutcome::Closed | ValidationKeyOutcome::Consumed => {}
                ValidationKeyOutcome::Ignored => return false,
            }
            return true;
        }

        // 3. B4 file-operation ops bar or confirmation dialog.
        if self.file_ops.is_modal_active() {
            match self.file_ops.handle_key(key) {
                FileOpKeyOutcome::Committed(outcome) => {
                    self.apply_workspace_file_op(&outcome);
                }
                FileOpKeyOutcome::Error(msg) => {
                    self.workspace.set_status(msg, EditorStatusTone::Error);
                }
                FileOpKeyOutcome::Cancelled
                | FileOpKeyOutcome::Consumed
                | FileOpKeyOutcome::DialogRaised(_) => {}
                FileOpKeyOutcome::Ignored => return false,
            }
            return true;
        }

        let no_b3_bar = !self.workspace.tree.quick_open.active
            && self.workspace.dialog().is_none()
            && !self.workspace.buffers.find.active
            && !self.workspace.buffers.goto.active
            && !self.workspace.buffers.save_as.active;

        // 4. B5 `Ctrl+X` external editor handoff when a regular file is open or selected.
        if no_b3_bar && is_ctrl_only(key, 'x') {
            let target = self
                .workspace
                .open_file()
                .map(|f| f.path().to_owned())
                .or_else(|| {
                    self.workspace
                        .tree
                        .selected_row()
                        .filter(|r| r.node.kind == crate::workspace::WorkspaceEntryKind::File)
                        .map(|r| r.node.rel_path.clone())
                });
            if let Some(rel_path) = target {
                let is_dirty = self
                    .workspace
                    .buffers
                    .active_buffer()
                    .is_some_and(|b| b.path() == rel_path && b.is_dirty());
                match self.external_editor.request_handoff(&rel_path, is_dirty) {
                    ExternalEditorRequestOutcome::ReadyToLaunch { rel_path, .. } => {
                        self.queue_external_editor_for(&rel_path);
                    }
                    ExternalEditorRequestOutcome::PromptDirtyGate(_) => {}
                    ExternalEditorRequestOutcome::Rejected { reason } => {
                        self.workspace.set_status(reason, EditorStatusTone::Error);
                    }
                }
                return true;
            }
        }

        // 5. B4 `v` (in Tree/Viewer) or `Alt+V` toggles/runs validation findings panel.
        //    Always binds the snapshot to `rel_path` (recording `NoMatch` for ineligible paths
        //    like `tmp/`) so another file's stale findings never bleed across targets.
        let trigger_validate = no_b3_bar
            && ((key.modifiers.contains(KeyModifiers::ALT)
                && !key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('v' | 'V')))
                || (!key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && matches!(key.code, KeyCode::Char('v'))
                    && self.workspace.focus_region() != WorkspaceFocusRegion::Composer
                    && !self.workspace.is_editing()));
        if trigger_validate {
            let target = self
                .workspace
                .open_file()
                .map(|f| f.path().to_owned())
                .or_else(|| {
                    self.workspace
                        .tree
                        .selected_row()
                        .filter(|r| r.node.kind == crate::workspace::WorkspaceEntryKind::File)
                        .map(|r| r.node.rel_path.clone())
                });
            if let Some(rel_path) = target {
                let content = self
                    .workspace
                    .buffers
                    .active_buffer()
                    .filter(|b| b.path() == rel_path)
                    .map(|b| b.content().to_owned())
                    .or_else(|| {
                        read_editable_file(&self.project_root, &rel_path).map(|(text, _)| text)
                    });
                let stamp = FileIdentity::from_path(&self.project_root.join(&rel_path));
                if let Some(text) = content {
                    self.validation.validate_and_store(&rel_path, &text, stamp);
                    self.validation.open_panel();
                } else if !is_validation_eligible_path(&rel_path) {
                    self.validation.validate_and_store(&rel_path, "", stamp);
                    self.validation.open_panel();
                } else {
                    self.validation.clear();
                }
                return true;
            }
        }

        // 6. B4 tree file-operation shortcuts (`a`/`A`/`m`/`c`/`d`) when Tree focused.
        if no_b3_bar && self.workspace.focus_region() == WorkspaceFocusRegion::Tree {
            let selected = self
                .workspace
                .tree
                .selected_row()
                .map(|r| (r.node.rel_path.clone(), r.node.kind));
            let selected_path = selected.as_ref().map(|(p, _)| p.as_str());
            let selected_is_dir = selected
                .as_ref()
                .is_some_and(|(_, k)| *k == crate::workspace::WorkspaceEntryKind::Directory);
            match self
                .file_ops
                .handle_tree_shortcut(key, selected_path, selected_is_dir)
            {
                FileOpKeyOutcome::Consumed | FileOpKeyOutcome::DialogRaised(_) => return true,
                FileOpKeyOutcome::Error(msg) => {
                    self.workspace.set_status(msg, EditorStatusTone::Error);
                    return true;
                }
                FileOpKeyOutcome::Ignored
                | FileOpKeyOutcome::Cancelled
                | FileOpKeyOutcome::Committed(_) => {}
            }
        }

        // 7. Delegate to B3 `WorkspaceController::handle_key`, detecting save/reload via
        //    buffer `file_stamp()` changes (catching Ctrl+S, \x13, OverwriteConfirm, ReloadConfirm, SaveAs).
        let stamp_before = self.workspace.buffers.active_buffer().map(|b| b.stamp());
        let path_before = self.workspace.open_file().map(|f| f.path().to_owned());
        let consumed = self.workspace.handle_key(key);
        if consumed {
            let stamp_after = self.workspace.buffers.active_buffer().map(|b| b.stamp());
            let path_after = self.workspace.open_file().map(|f| f.path().to_owned());
            let saved_or_reloaded = path_before == path_after
                && stamp_before.is_some()
                && stamp_after.is_some()
                && stamp_before != stamp_after;
            self.sync_workspace_validation(saved_or_reloaded);
        }
        consumed
    }

    fn handle_chat_shortcut(&mut self, key: KeyEvent, bridge: &mut dyn TuiHostBridge) -> bool {
        // Active Alt+A artifact focus intercepts navigation/Enter/Esc.
        if self.artifact_focus.is_active() {
            match self.artifact_focus.handle_key(key, &self.sidebar.artifacts) {
                ArtifactFocusKeyResult::OpenPreview { path, .. } => {
                    self.sidebar.selected_artifact_path = Some(path.clone());
                    let _ = self.workspace.open_artifact_target(&path);
                    self.page = ShellPage::Workspace;
                    self.header.page = ActivePage::Workspace;
                    self.bottom_surface.suppress_decision_panels = true;
                    self.sync_workspace_validation(false);
                    self.sync_reader();
                }
                ArtifactFocusKeyResult::Moved(path) => {
                    self.sidebar.selected_artifact_path = Some(path);
                }
                ArtifactFocusKeyResult::Exited | ArtifactFocusKeyResult::Consumed => {}
                ArtifactFocusKeyResult::NotActive => {}
            }
            return true;
        }

        // Alt+A enters artifact focus when sidebar visible, idle, and artifacts present.
        if key.modifiers.contains(KeyModifiers::ALT)
            && !key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('a' | 'A'))
        {
            return self.artifact_focus.enter(
                self.footer.sidebar_visible,
                self.busy,
                &self.sidebar.artifacts,
                self.sidebar.selected_artifact_path.as_deref(),
            );
        }

        // Ctrl+R regenerates focused or latest completed turn.
        if is_ctrl_only(key, 'r') {
            if !self.busy {
                let target = self.turn_focus.regenerate_target().map(str::to_owned);
                self.start_regenerate(target.as_deref(), bridge);
            }
            return true;
        }

        // Ctrl+Alt+S toggles Stage raw/prose view on the focused or latest Stage turn.
        if key
            .modifiers
            .contains(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Char('s' | 'S'))
        {
            let eligible: Vec<String> = self
                .transcript
                .iter()
                .filter(|item| {
                    matches!(
                        item.body,
                        crate::transcript::TranscriptBody::Assistant { stage: Some(_), .. }
                    )
                })
                .map(|item| item.id.clone())
                .collect();
            let fallback = eligible.last().map(String::as_str);
            if let Some(target_id) = self
                .turn_focus
                .stage_toggle_target(&eligible, fallback)
                .map(str::to_owned)
                && let Some(item) = self.transcript.iter_mut().find(|i| i.id == target_id)
            {
                let _ = item.toggle_stage_details();
            }
            return true;
        }

        // Alt+Up / Alt+Down: transcript-wide turn focus cursor.
        if key.modifiers.contains(KeyModifiers::ALT)
            && !key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Up | KeyCode::Down)
        {
            let dir = if key.code == KeyCode::Up {
                FocusDirection::Up
            } else {
                FocusDirection::Down
            };
            let _ = self.turn_focus.step(dir);
            return true;
        }

        // PageUp / PageDown scroll transcript viewport.
        if !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
        {
            let step = usize::from(self.last_area.height.saturating_sub(6).max(4));
            if key.code == KeyCode::PageUp {
                self.viewport.scroll_up(step);
            } else {
                self.viewport.scroll_down(step);
            }
            return true;
        }

        false
    }

    fn handle_paste_event(&mut self, text: &str) {
        if self.splash.is_visible() {
            self.splash.dismiss_on_input();
            return;
        }

        if self.side_question.is_open() || self.reader.is_active() {
            return;
        }

        // 1. Check active BottomSurface modal FIRST (before Workspace) so modals like
        //    Yolo/Migration/Permission/Gate/Question/Rewind own paste without ever leaking
        //    into Workspace buffers!
        let surface_kind = self.bottom_surface.resolve_for_page(self.page).kind();
        if surface_kind != BottomSurfaceKind::Composer {
            match surface_kind {
                BottomSurfaceKind::Permission => {
                    if let Some(perm) = self.bottom_surface.permission.as_mut() {
                        let _ = perm.handle_paste(text);
                    }
                }
                BottomSurfaceKind::Gate => {
                    if let Some(gate) = self.bottom_surface.gate.as_mut() {
                        let _ = gate.handle_paste(text);
                    }
                }
                BottomSurfaceKind::Question => {
                    if let Some(q) = self.bottom_surface.question.as_mut() {
                        let _ = q.handle_paste(text);
                    }
                }
                BottomSurfaceKind::Rewind => {
                    if let Some(r) = self.bottom_surface.rewind.as_mut()
                        && !r.busy
                        && let Some(target) = r.target.as_ref()
                    {
                        let opts = rewind_restore_options(target);
                        if opts.get(r.restore_selected) == Some(&RewindRestoreOption::Summarize) {
                            r.summary_feedback.paste_text(text);
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        // 2. When Composer owns the bottom and we are on Workspace, route to Workspace
        //    (ops bar / editor / blocked on tree & viewer).
        if self.page == ShellPage::Workspace {
            if self.file_ops.ops_bar().is_some() {
                let single: String = text
                    .chars()
                    .filter(|&c| !matches!(c, '\r' | '\n') && !c.is_control())
                    .collect();
                self.file_ops.ops_bar_append(&single);
                return;
            }
            if self.file_ops.dialog().is_some()
                || self.validation.is_open()
                || self.external_editor.dirty_gate().is_some()
            {
                return;
            }
            if self.workspace.handle_paste(text) {
                self.sync_workspace_validation(false);
                return;
            }
        }

        // 3. Shared prompt composer paste.
        self.composer.paste_text(text);
        self.refresh_completion();
    }

    fn handle_mouse_event(&mut self, mouse: MouseEvent) {
        let delta: i32 = match mouse.kind {
            MouseEventKind::ScrollUp => -3,
            MouseEventKind::ScrollDown => 3,
            _ => return,
        };
        if self.reader.is_active() {
            let _ = self.reader.scroll_wheel(delta);
            return;
        }
        if self.side_question.is_open() {
            let code = if delta < 0 {
                KeyCode::Up
            } else {
                KeyCode::Down
            };
            let _ = self
                .side_question
                .handle_key(KeyEvent::new(code, KeyModifiers::NONE));
            return;
        }
        if self.page == ShellPage::Chat {
            if delta < 0 {
                self.viewport.scroll_up(3);
            } else {
                self.viewport.scroll_down(3);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Submission & Slash Command Execution
    // -----------------------------------------------------------------------

    fn submit_slash_or_prompt(
        &mut self,
        input: &str,
        attachments: Vec<ComposerAttachment>,
        bridge: &mut dyn TuiHostBridge,
    ) {
        if input.starts_with('/') {
            match route_command_submission(input, self.busy, builtin_commands(), &mut self.queue) {
                CommandSubmissionRoute::ExecuteNow { raw } => {
                    self.execute_slash_command(&raw, bridge);
                }
                CommandSubmissionRoute::Enqueued { queue_len, .. } => {
                    self.footer.queued_count = queue_len;
                    let msg = t_for(
                        self.config.locale,
                        MessageKey::TuiCommandQueued,
                        &[("count", queue_len.into()), ("command", input.into())],
                    );
                    self.push_system_notice(msg, false);
                }
                CommandSubmissionRoute::Rejected { reason } => {
                    let len = input.len();
                    self.composer.set_value(input, len);
                    self.push_system_notice(reason, true);
                }
            }
            return;
        }

        if self.busy {
            let imgs = encode_queued_attachments(&attachments);
            self.queue.enqueue_message(input, imgs);
            self.footer.queued_count = self.queue.len();
            return;
        }

        if !input.is_empty() && self.composer_history.last().map(String::as_str) != Some(input) {
            self.composer_history.push(input.to_owned());
            if self.composer_history.len() > MAX_COMPOSER_HISTORY {
                let excess = self.composer_history.len() - MAX_COMPOSER_HISTORY;
                self.composer_history.drain(0..excess);
            }
        }

        self.start_user_turn(input, &attachments, bridge);
    }

    fn restore_recalled_input(&mut self, recalled: QueuedInput) {
        match recalled {
            QueuedInput::Command(cmd) => {
                let len = cmd.raw.len();
                self.composer.set_value(cmd.raw, len);
            }
            QueuedInput::Message(msg) => {
                let attachments = decode_queued_attachments(&msg.images);
                if attachments.is_empty() {
                    let len = msg.value.len();
                    self.composer.set_value(msg.value, len);
                } else {
                    self.composer.clear();
                    let stripped = strip_image_placeholders(&msg.value);
                    if !stripped.is_empty() {
                        self.composer.paste_text(&stripped);
                        if !stripped.ends_with(' ') {
                            self.composer.paste_text(" ");
                        }
                    }
                    for att in attachments {
                        let _ = self.composer.insert_image(att);
                        self.composer.paste_text(" ");
                    }
                }
            }
        }
        self.refresh_completion();
    }

    fn start_user_turn(
        &mut self,
        prompt: &str,
        attachments: &[ComposerAttachment],
        bridge: &mut dyn TuiHostBridge,
    ) {
        self.scheduler.prepare_turn();
        self.busy = true;
        self.streaming_assistant.clear();
        self.streaming_reasoning.clear();
        self.sync_terminal_title();

        if let Err(err) = bridge.start_turn(prompt, attachments) {
            self.busy = false;
            self.push_system_notice(err, true);
            self.scheduler.release();
            self.sync_terminal_title();
            return;
        }
        for event in bridge.poll_events() {
            self.handle_host_event(event, bridge);
        }
    }

    fn start_regenerate(&mut self, target_fork_uuid: Option<&str>, bridge: &mut dyn TuiHostBridge) {
        self.scheduler.prepare_turn();
        self.busy = true;
        self.streaming_assistant.clear();
        self.streaming_reasoning.clear();
        self.sync_terminal_title();

        if let Err(err) = bridge.regenerate_turn(target_fork_uuid) {
            self.busy = false;
            self.push_system_notice(err, true);
            self.scheduler.release();
            self.sync_terminal_title();
            return;
        }
        for event in bridge.poll_events() {
            self.handle_host_event(event, bridge);
        }
    }

    pub(crate) fn drain_next_queued_input_if_ready(&mut self, bridge: &mut dyn TuiHostBridge) {
        loop {
            let can_drain = !self.busy
                && !self.bottom_surface.has_pending_decision()
                && self.bottom_surface.resolve_for_page(self.page).kind()
                    == BottomSurfaceKind::Composer;
            let Some(next) = self
                .scheduler
                .take_next_idle_if_ready(&mut self.queue, can_drain)
            else {
                break;
            };
            self.footer.queued_count = self.queue.len();
            match next {
                QueuedInput::Message(msg) => {
                    let attachments = decode_queued_attachments(&msg.images);
                    self.start_user_turn(&msg.value, &attachments, bridge);
                    break;
                }
                QueuedInput::Command(cmd) => {
                    self.execute_slash_command(&cmd.raw, bridge);
                    // Synchronous local/host slash commands do not start an async turn,
                    // so re-release the scheduler and continue draining subsequent items!
                    if !self.busy {
                        self.scheduler.release();
                    } else {
                        break;
                    }
                }
            }
        }
    }

    /// Execute a parsed slash command through `TuiHostBridge` and local UI controllers.
    pub fn execute_slash_command(&mut self, raw: &str, bridge: &mut dyn TuiHostBridge) {
        let action = parse_host_command_action(raw, builtin_commands());
        match action {
            HostCommandAction::ShowHelp => {
                self.push_system_notice(HELP_TEXT, false);
            }
            HostCommandAction::ShowContext => match bridge.context_status() {
                Ok(text) => self.push_system_notice(text, false),
                Err(err) => self.push_system_notice(err, true),
            },
            HostCommandAction::ShowInstructions => match bridge.instructions_status() {
                Ok(text) => self.push_system_notice(text, false),
                Err(err) => self.push_system_notice(err, true),
            },
            HostCommandAction::Model(model_action) => match model_action {
                ModelAction::OpenPicker => {
                    if self.provider_registry.is_none() {
                        let msg = t_for(
                            self.config.locale,
                            MessageKey::TuiNoProvidersConfigured,
                            &[],
                        );
                        self.push_system_notice(msg, true);
                    } else {
                        self.bottom_surface.model = Some(ModelPickerState::new());
                        self.sync_reader();
                    }
                }
                ModelAction::SelectSingle(token) => {
                    let resolved = self.provider_registry.as_ref().and_then(|reg| {
                        if let Some(profile) = reg.providers.iter().find(|p| p.id == token) {
                            profile
                                .models
                                .first()
                                .map(|m| (token.clone(), m.id.clone()))
                        } else {
                            Some((self.header.provider_id.clone(), token.clone()))
                        }
                    });
                    let (provider, model) =
                        resolved.unwrap_or_else(|| (self.header.provider_id.clone(), token));
                    self.commit_model_switch(&provider, &model, bridge);
                }
                ModelAction::SelectExplicit { provider, model } => {
                    self.commit_model_switch(&provider, &model, bridge);
                }
            },
            HostCommandAction::Effort(effort_action) => match effort_action {
                EffortAction::Status => {
                    let msg = t_for(
                        self.config.locale,
                        MessageKey::TuiEffortStatus,
                        &[("tier", self.sidebar.thinking_tier.as_str().into())],
                    );
                    self.push_system_notice(msg, false);
                }
                EffortAction::ResetAuto => {
                    match bridge.set_effort(crate::commands::EffortTarget::Auto) {
                        Ok(snap) => {
                            self.apply_snapshot(snap);
                            let msg = t_for(
                                self.config.locale,
                                MessageKey::TuiEffortSet,
                                &[("tier", "auto".into())],
                            );
                            self.push_system_notice(msg, false);
                        }
                        Err(err) => self.push_system_notice(err, true),
                    }
                }
                EffortAction::Set(tier) => {
                    match bridge.set_effort(crate::commands::EffortTarget::Tier(tier)) {
                        Ok(snap) => {
                            self.apply_snapshot(snap);
                            let msg = t_for(
                                self.config.locale,
                                MessageKey::TuiEffortSet,
                                &[("tier", reasoning_tier_str(tier).into())],
                            );
                            self.push_system_notice(msg, false);
                        }
                        Err(err) => self.push_system_notice(err, true),
                    }
                }
            },
            HostCommandAction::Reasoning(r_action) => match r_action {
                ReasoningAction::Status => {
                    let msg = t_for(
                        self.config.locale,
                        MessageKey::TuiReasoningStatus,
                        &[("mode", self.sidebar.reasoning_mode.label().into())],
                    );
                    self.push_system_notice(msg, false);
                }
                ReasoningAction::Set(mode) => match bridge.set_reasoning_display(mode) {
                    Ok(_) => {
                        self.sidebar.reasoning_mode = Self::map_reasoning_mode(mode);
                        let msg = t_for(
                            self.config.locale,
                            MessageKey::TuiReasoningSet,
                            &[("mode", self.sidebar.reasoning_mode.label().into())],
                        );
                        self.push_system_notice(msg, false);
                    }
                    Err(err) => self.push_system_notice(err, true),
                },
            },
            HostCommandAction::Engine(engine_action) => match engine_action {
                EngineAction::List => {
                    self.push_system_notice(render_engine_list(&self.header.engine_id), false);
                }
                EngineAction::StageRequiresCommand => {
                    let msg = t_for(self.config.locale, MessageKey::TuiStageRequiresCommand, &[]);
                    self.push_system_notice(msg, true);
                }
                EngineAction::Switch {
                    engine,
                    summary,
                    summary_instructions,
                } => match bridge.switch_engine(engine, summary, summary_instructions.as_deref()) {
                    Ok((snap, notice)) => {
                        self.apply_snapshot(snap);
                        self.push_system_notice(notice, false);
                    }
                    Err(err) => self.push_system_notice(err, true),
                },
            },
            HostCommandAction::Title(title_action) => match bridge.title_action(&title_action) {
                Ok((snap, notice)) => {
                    self.apply_snapshot(snap);
                    self.push_system_notice(notice, false);
                }
                Err(err) => self.push_system_notice(err, true),
            },
            HostCommandAction::Compact { instructions } => {
                match bridge.compact_session(instructions.as_deref()) {
                    Ok((snap, notice)) => {
                        self.apply_snapshot(snap);
                        self.push_system_notice(notice, false);
                    }
                    Err(err) => self.push_system_notice(err, true),
                }
            }
            HostCommandAction::Init(args) => match bridge.init_instructions(&args) {
                Ok(notice) => self.push_system_notice(notice, false),
                Err(err) => self.push_system_notice(err, true),
            },
            HostCommandAction::OpenRewindPicker => {
                self.open_rewind_picker(bridge);
            }
            HostCommandAction::OpenBranchPicker => {
                self.open_branch_picker(bridge);
            }
            HostCommandAction::NewSession => match bridge.new_session() {
                Ok(snap) => {
                    let engine = snap.engine.clone();
                    self.apply_snapshot(snap);
                    let msg = t_for(
                        self.config.locale,
                        MessageKey::TuiSessionStarted,
                        &[("engine", engine.into())],
                    );
                    self.push_system_notice(msg, false);
                }
                Err(err) => self.push_system_notice(err, true),
            },
            HostCommandAction::Resume(resume_action) => match resume_action {
                ResumeAction::OpenPicker => match bridge.list_sessions() {
                    Ok(sessions) => {
                        self.cached_sessions = sessions
                            .iter()
                            .map(|s| crate::commands::SessionCandidate {
                                session_id: s.session_id.clone(),
                                preview: s.title.clone().unwrap_or_else(|| s.preview.clone()),
                            })
                            .collect();
                        self.bottom_surface.session = Some(SessionPickerState::new(sessions));
                        self.sync_reader();
                    }
                    Err(err) => self.push_system_notice(err, true),
                },
                ResumeAction::Target(id) => self.commit_resume_session(&id, bridge),
            },
            HostCommandAction::Quality(q_action) => match q_action {
                QualityAction::OpenPicker => {
                    let current = match self.quality_mode.as_str() {
                        "observe" => ExperimentalQualityMode::Observe,
                        "rewrite" => ExperimentalQualityMode::Rewrite,
                        _ => ExperimentalQualityMode::Off,
                    };
                    let candidate = QualityJudgeCandidate {
                        provider_alias: self.header.provider_id.clone(),
                        model_id: self.header.model_id.clone(),
                        judge_timeout_ms: vesicle_config::DEFAULT_EXPERIMENTAL_QUALITY_TIMEOUT_MS,
                    };
                    self.bottom_surface.quality_picker =
                        Some(QualityPickerState::new(current, candidate, None, false));
                    self.sync_reader();
                }
                QualityAction::Status => match bridge.quality_status() {
                    Ok(text) => self.push_system_notice(text, false),
                    Err(err) => self.push_system_notice(err, true),
                },
                QualityAction::RewriteBare | QualityAction::RewriteExplicit { .. } => {
                    let candidate = match &q_action {
                        QualityAction::RewriteExplicit {
                            provider,
                            model,
                            timeout_ms,
                        } => QualityJudgeCandidate {
                            provider_alias: provider.clone(),
                            model_id: model.clone(),
                            judge_timeout_ms: *timeout_ms,
                        },
                        _ => QualityJudgeCandidate {
                            provider_alias: self.header.provider_id.clone(),
                            model_id: self.header.model_id.clone(),
                            judge_timeout_ms:
                                vesicle_config::DEFAULT_EXPERIMENTAL_QUALITY_TIMEOUT_MS,
                        },
                    };
                    self.pending_quality_rewrite = Some(q_action);
                    self.bottom_surface.quality_rewrite_confirm =
                        Some(QualityRewriteConfirmState::new(candidate));
                    self.sync_reader();
                }
                other => match bridge.set_quality_mode(&other, false) {
                    Ok((snap, notice)) => {
                        self.apply_snapshot(snap);
                        self.push_system_notice(notice, false);
                    }
                    Err(err) => self.push_system_notice(err, true),
                },
            },
            HostCommandAction::Skill(skill_action) => match skill_action {
                SkillAction::OpenPicker => match bridge.list_skills() {
                    Ok(items) => {
                        self.cached_skills = items
                            .iter()
                            .map(|s| crate::commands::SkillCatalogCandidate {
                                name: s.name.clone(),
                                description: s.description.clone(),
                                scope: s.scope.clone(),
                            })
                            .collect();
                        self.bottom_surface.skill_picker = Some(SkillPickerState::new(items));
                        self.sync_reader();
                    }
                    Err(err) => self.push_system_notice(err, true),
                },
                SkillAction::Refresh => match bridge.refresh_skills() {
                    Ok((snap, notice)) => {
                        self.apply_snapshot(snap);
                        self.push_system_notice(notice, false);
                    }
                    Err(err) => self.push_system_notice(err, true),
                },
                SkillAction::Activate {
                    name,
                    context_only,
                    task_text,
                } => match bridge.activate_skill(&name, context_only, task_text.as_deref()) {
                    Ok((snap, notice)) => {
                        self.apply_snapshot(snap);
                        self.push_system_notice(notice, false);
                        if !context_only
                            && let Some(task) = task_text.filter(|t| !t.trim().is_empty())
                        {
                            self.start_user_turn(&task, &[], bridge);
                        }
                    }
                    Err(err) => self.push_system_notice(err, true),
                },
            },
            HostCommandAction::Workspace { target } => {
                match self.workspace.open_workspace_target(target.as_deref()) {
                    Ok(_) => {
                        self.page = ShellPage::Workspace;
                        self.header.page = ActivePage::Workspace;
                        self.bottom_surface.suppress_decision_panels = true;
                        self.sync_workspace_validation(false);
                        self.sync_reader();
                    }
                    Err(err) => {
                        let msg = t_for(
                            self.config.locale,
                            MessageKey::TuiWorkspaceError,
                            &[("detail", err.to_string().into())],
                        );
                        self.push_system_notice(msg, true);
                    }
                }
            }
            HostCommandAction::Artifact { target } => match target {
                None => match bridge.list_artifacts() {
                    Ok(list) => {
                        self.sidebar.artifacts = list.clone();
                        if list.is_empty() {
                            let msg =
                                t_for(self.config.locale, MessageKey::TuiNoArtifactsFound, &[]);
                            self.push_system_notice(msg, false);
                        } else {
                            let summary = list
                                .iter()
                                .enumerate()
                                .map(|(i, a)| format!("{}. {}", i + 1, a.path))
                                .collect::<Vec<_>>()
                                .join("\n");
                            self.push_system_notice(summary, false);
                        }
                    }
                    Err(err) => self.push_system_notice(err, true),
                },
                Some(path_or_idx) => {
                    let resolved = path_or_idx
                        .parse::<usize>()
                        .ok()
                        .and_then(|idx| idx.checked_sub(1))
                        .and_then(|idx| self.sidebar.artifacts.get(idx))
                        .map(|a| a.path.clone())
                        .unwrap_or(path_or_idx);
                    match self.workspace.open_artifact_target(&resolved) {
                        Ok(true) => {
                            self.page = ShellPage::Workspace;
                            self.header.page = ActivePage::Workspace;
                            self.bottom_surface.suppress_decision_panels = true;
                            self.sync_workspace_validation(false);
                            self.sync_reader();
                        }
                        _ => match bridge.preview_artifact(&resolved) {
                            Ok(text) => self.push_system_notice(text, false),
                            Err(err) => self.push_system_notice(err, true),
                        },
                    }
                }
            },
            HostCommandAction::Validate { target } => match bridge.validate_artifact(&target) {
                Ok(text) => self.push_system_notice(text, false),
                Err(err) => self.push_system_notice(err, true),
            },
            HostCommandAction::Theme(theme_action) => {
                self.handle_theme_action(theme_action, bridge);
            }
            HostCommandAction::WebSearch(ws_action) => match ws_action {
                WebSearchAction::Status => {
                    let state = if self.header.web_search_enabled {
                        "on"
                    } else {
                        "off"
                    };
                    let msg = t_for(
                        self.config.locale,
                        MessageKey::TuiWebSearchToggled,
                        &[("state", state.into())],
                    );
                    self.push_system_notice(msg, false);
                }
                WebSearchAction::Set(enabled) => match bridge.set_web_search(enabled) {
                    Ok(snap) => {
                        self.apply_snapshot(snap);
                        let state = if enabled { "on" } else { "off" };
                        let msg = t_for(
                            self.config.locale,
                            MessageKey::TuiWebSearchToggled,
                            &[("state", state.into())],
                        );
                        self.push_system_notice(msg, false);
                    }
                    Err(err) => self.push_system_notice(err, true),
                },
            },
            HostCommandAction::Stage {
                character_path,
                scenario_path,
            } => match bridge.stage_bootstrap(&character_path, &scenario_path) {
                Ok((snap, notice)) => {
                    self.apply_snapshot(snap);
                    self.push_system_notice(notice, false);
                }
                Err(err) => self.push_system_notice(err, true),
            },
            HostCommandAction::SideQuestion { question } => {
                match self
                    .side_question
                    .open(self.session_id.as_deref(), &question)
                {
                    SideQuestionOpenOutcome::NotStarted(msg)
                    | SideQuestionOpenOutcome::UsageHint(msg) => {
                        self.push_system_notice(msg, false);
                    }
                    SideQuestionOpenOutcome::ReopenedLatest { .. } => {}
                    SideQuestionOpenOutcome::StartRequest {
                        exchange_id,
                        cancel_token,
                        snapshot,
                        question,
                    } => {
                        let Some(sid) = self.session_id.clone() else {
                            return;
                        };
                        let frozen = snapshot.map(|b| *b).unwrap_or_else(|| {
                            crate::side_question::FrozenSideContext::capture(
                                &sid,
                                &self.header.engine_id,
                                &self.header.provider_id,
                                &self.header.model_id,
                                None,
                                None,
                                self.vision_enabled,
                                "",
                                &[],
                            )
                        });
                        if let Err(err) = bridge.ask_side_question(
                            &sid,
                            &exchange_id,
                            frozen,
                            &question,
                            cancel_token,
                        ) {
                            self.side_question.fail_exchange(&sid, &exchange_id, err);
                        } else {
                            for event in bridge.poll_events() {
                                self.handle_host_event(event, bridge);
                            }
                        }
                    }
                }
            }
            HostCommandAction::Agents(agent_action) => match bridge.agents_action(&agent_action) {
                Ok((maybe_snap, notice)) => {
                    if let Some(snap) = maybe_snap {
                        self.apply_snapshot(snap);
                    }
                    self.push_system_notice(notice, false);
                }
                Err(err) => self.push_system_notice(err, true),
            },
            HostCommandAction::Permissions(perm_action) => match perm_action {
                PermissionsAction::Status => {
                    let msg = t_for(
                        self.config.locale,
                        MessageKey::TuiPermissionStatus,
                        &[("mode", self.header.permission_mode.as_str().into())],
                    );
                    self.push_system_notice(msg, false);
                }
                PermissionsAction::Set(PermissionMode::Yolo) => {
                    self.pending_yolo_target = Some(PermissionMode::Yolo);
                    self.bottom_surface.yolo = Some(YoloPromptState::new());
                    self.sync_reader();
                    self.sync_terminal_title();
                }
                PermissionsAction::Set(mode) => match bridge.set_permission_mode(mode, false) {
                    Ok(snap) => {
                        self.apply_snapshot(snap);
                        let msg = t_for(
                            self.config.locale,
                            MessageKey::TuiPermissionModeSet,
                            &[("mode", permission_mode_str(mode).into())],
                        );
                        self.push_system_notice(msg, false);
                    }
                    Err(err) => self.push_system_notice(err, true),
                },
            },
            HostCommandAction::UsageError { message, .. } => {
                self.push_system_notice(message, true);
            }
            HostCommandAction::UnknownCommand { name, .. } => {
                self.push_system_notice(HostCommandAction::unknown_command_notice(&name), true);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Modal & Picker Outcome Handlers
    // -----------------------------------------------------------------------

    fn handle_yolo_outcome(
        &mut self,
        outcome: TwoStageConfirmOutcome,
        bridge: &mut dyn TuiHostBridge,
    ) {
        match outcome {
            TwoStageConfirmOutcome::Confirmed => {
                self.bottom_surface.yolo = None;
                let mode = self
                    .pending_yolo_target
                    .take()
                    .unwrap_or(PermissionMode::Yolo);
                match bridge.set_permission_mode(mode, true) {
                    Ok(snap) => {
                        self.apply_snapshot(snap);
                        let msg = t_for(
                            self.config.locale,
                            MessageKey::TuiPermissionModeSet,
                            &[("mode", permission_mode_str(mode).into())],
                        );
                        self.push_system_notice(msg, false);
                    }
                    Err(err) => self.push_system_notice(err, true),
                }
                self.sync_reader();
                self.sync_terminal_title();
            }
            TwoStageConfirmOutcome::Cancelled => {
                self.bottom_surface.yolo = None;
                self.pending_yolo_target = None;
                self.sync_reader();
                self.sync_terminal_title();
            }
            _ => {}
        }
    }

    fn handle_migration_outcome(
        &mut self,
        outcome: TwoStageConfirmOutcome,
        bridge: &mut dyn TuiHostBridge,
    ) {
        match outcome {
            TwoStageConfirmOutcome::Confirmed => {
                let state = self.bottom_surface.migration_review.take();
                let sid = self.pending_migration_session_id.take();
                if let Some(sid) = sid {
                    match bridge.confirm_migration(&sid) {
                        Ok(snap) => {
                            self.apply_snapshot(snap);
                            let msg = t_for(
                                self.config.locale,
                                MessageKey::TuiMigrationComplete,
                                &[("session_id", sid.into())],
                            );
                            self.push_system_notice(msg, false);
                        }
                        Err(err) => {
                            self.bottom_surface.migration_review = state;
                            self.pending_migration_session_id = Some(sid);
                            self.push_system_notice(err, true);
                        }
                    }
                }
                self.sync_reader();
                self.sync_terminal_title();
            }
            TwoStageConfirmOutcome::Cancelled => {
                self.bottom_surface.migration_review = None;
                self.pending_migration_session_id = None;
                self.sync_reader();
                self.sync_terminal_title();
            }
            _ => {}
        }
    }

    fn handle_permission_outcome(
        &mut self,
        outcome: PermissionPromptOutcome,
        bridge: &mut dyn TuiHostBridge,
    ) {
        if let PermissionPromptOutcome::Submitted(resolution) = outcome
            && let Some(state) = self.bottom_surface.permission.take()
        {
            let req_id = state.request.id.clone();
            let plan_hash = state.request.plan_hash.clone();
            self.busy = true;
            self.sync_reader();
            self.sync_terminal_title();
            if let Err(err) = bridge.resolve_permission(&req_id, plan_hash.as_deref(), resolution) {
                self.busy = false;
                self.bottom_surface.permission = Some(state);
                self.push_system_notice(err, true);
                self.sync_reader();
                self.sync_terminal_title();
            } else {
                for event in bridge.poll_events() {
                    self.handle_host_event(event, bridge);
                }
            }
        }
    }

    fn handle_gate_outcome(&mut self, outcome: GatePromptOutcome, bridge: &mut dyn TuiHostBridge) {
        if let GatePromptOutcome::Submitted {
            resolution,
            summarize_context,
        } = outcome
            && let Some(state) = self.bottom_surface.gate.take()
        {
            self.busy = true;
            self.sync_reader();
            self.sync_terminal_title();
            if state.engine_switch_pending {
                let call_id = self
                    .pending_engine_switch_tool_call_id
                    .take()
                    .unwrap_or_default();
                if let Err(err) =
                    bridge.resolve_engine_switch(&call_id, resolution, summarize_context)
                {
                    self.busy = false;
                    self.bottom_surface.gate = Some(state);
                    self.pending_engine_switch_tool_call_id = Some(call_id);
                    self.push_system_notice(err, true);
                    self.sync_reader();
                    self.sync_terminal_title();
                } else {
                    for event in bridge.poll_events() {
                        self.handle_host_event(event, bridge);
                    }
                }
            } else {
                let call_id = self.pending_gate_tool_call_id.take().unwrap_or_default();
                if let Err(err) = bridge.resolve_gate(&call_id, resolution) {
                    self.busy = false;
                    self.bottom_surface.gate = Some(state);
                    self.pending_gate_tool_call_id = Some(call_id);
                    self.push_system_notice(err, true);
                    self.sync_reader();
                    self.sync_terminal_title();
                } else {
                    for event in bridge.poll_events() {
                        self.handle_host_event(event, bridge);
                    }
                }
            }
        }
    }

    fn handle_question_outcome(
        &mut self,
        outcome: QuestionPromptOutcome,
        bridge: &mut dyn TuiHostBridge,
    ) {
        match outcome {
            QuestionPromptOutcome::Status(msg) => self.push_system_notice(msg, false),
            QuestionPromptOutcome::Submitted(answer) => {
                let state = self.bottom_surface.question.take();
                let call_id = self
                    .pending_question_tool_call_id
                    .take()
                    .unwrap_or_default();
                self.busy = true;
                self.sync_reader();
                self.sync_terminal_title();
                if let Err(err) = bridge.resolve_question(&call_id, answer) {
                    self.busy = false;
                    self.bottom_surface.question = state;
                    self.pending_question_tool_call_id = Some(call_id);
                    self.push_system_notice(err, true);
                    self.sync_reader();
                    self.sync_terminal_title();
                } else {
                    for event in bridge.poll_events() {
                        self.handle_host_event(event, bridge);
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_quality_decision_outcome(
        &mut self,
        outcome: QualityDecisionOutcome,
        bridge: &mut dyn TuiHostBridge,
    ) {
        match outcome {
            QualityDecisionOutcome::Status(msg) => self.push_system_notice(msg, false),
            QualityDecisionOutcome::Submitted(resolution) => {
                let state = self.bottom_surface.quality.take();
                match bridge.resolve_quality_decision(resolution) {
                    Ok((snap, notice)) => {
                        self.apply_snapshot(snap);
                        self.push_system_notice(notice, false);
                    }
                    Err(err) => {
                        self.bottom_surface.quality = state;
                        self.push_system_notice(err, true);
                    }
                }
                self.sync_reader();
                self.sync_terminal_title();
            }
            _ => {}
        }
    }

    fn handle_rewind_outcome(
        &mut self,
        outcome: RewindPickerOutcome,
        bridge: &mut dyn TuiHostBridge,
    ) {
        match outcome {
            RewindPickerOutcome::Closed => {
                self.bottom_surface.rewind = None;
                self.sync_reader();
            }
            RewindPickerOutcome::Execute {
                point,
                option,
                summary_feedback,
            } => {
                self.bottom_surface.rewind = None;
                match bridge.rewind(&point.uuid, option, summary_feedback.as_deref()) {
                    Ok(result) => {
                        self.apply_snapshot(result.snapshot);
                        if !result.notice.is_empty() {
                            self.push_system_notice(result.notice, false);
                        }
                        if let Some(prompt) = result.restored_prompt {
                            if result.restored_images.is_empty() {
                                let len = prompt.len();
                                self.composer.set_value(prompt, len);
                            } else {
                                self.composer.clear();
                                let clean = strip_image_placeholders(&prompt);
                                if !clean.is_empty() {
                                    self.composer.paste_text(&clean);
                                    if !clean.ends_with(' ') {
                                        self.composer.paste_text(" ");
                                    }
                                }
                                for att in result.restored_images {
                                    let _ = self.composer.insert_image(att);
                                    self.composer.paste_text(" ");
                                }
                            }
                            self.refresh_completion();
                        }
                    }
                    Err(err) => self.push_system_notice(err, true),
                }
                self.sync_reader();
            }
            _ => {}
        }
    }

    fn handle_branch_outcome(
        &mut self,
        outcome: BranchPickerOutcome,
        bridge: &mut dyn TuiHostBridge,
    ) {
        match outcome {
            BranchPickerOutcome::Closed => {
                self.bottom_surface.branch = None;
                self.sync_reader();
            }
            BranchPickerOutcome::ConfirmSwitchOpened { endpoint_uuid } => {
                if let Ok(stats) = bridge.preview_branch_switch(&endpoint_uuid)
                    && let Some(branch) = self.bottom_surface.branch.as_mut()
                    && let Some(confirm) = branch.confirm.as_mut()
                {
                    confirm.diff_stats = stats;
                }
            }
            BranchPickerOutcome::ConfirmSwitch { endpoint_uuid } => {
                self.bottom_surface.branch = None;
                match bridge.switch_branch(&endpoint_uuid) {
                    Ok(snap) => {
                        self.apply_snapshot(snap);
                        let msg = t_for(
                            self.config.locale,
                            MessageKey::TuiBranchSwitched,
                            &[("leaf", endpoint_uuid.into())],
                        );
                        self.push_system_notice(msg, false);
                    }
                    Err(err) => self.push_system_notice(err, true),
                }
                self.sync_reader();
            }
            BranchPickerOutcome::ConfirmRegenerate { fork_record_uuid } => {
                self.bottom_surface.branch = None;
                self.sync_reader();
                self.start_regenerate(Some(&fork_record_uuid), bridge);
            }
            _ => {}
        }
    }

    fn handle_session_outcome(
        &mut self,
        outcome: SessionPickerOutcome,
        bridge: &mut dyn TuiHostBridge,
    ) {
        match outcome {
            SessionPickerOutcome::Closed => {
                self.bottom_surface.session = None;
                self.sync_reader();
            }
            SessionPickerOutcome::Selected(summary) => {
                self.bottom_surface.session = None;
                self.commit_resume_session(&summary.session_id, bridge);
                self.sync_reader();
            }
            _ => {}
        }
    }

    fn handle_skill_outcome(
        &mut self,
        outcome: SkillPickerOutcome,
        bridge: &mut dyn TuiHostBridge,
    ) {
        match outcome {
            SkillPickerOutcome::Closed => {
                self.bottom_surface.skill_picker = None;
                self.sync_reader();
            }
            SkillPickerOutcome::Activate(name) => {
                self.bottom_surface.skill_picker = None;
                match bridge.activate_skill(&name, true, None) {
                    Ok((snap, notice)) => {
                        self.apply_snapshot(snap);
                        self.push_system_notice(notice, false);
                    }
                    Err(err) => self.push_system_notice(err, true),
                }
                self.sync_reader();
            }
            _ => {}
        }
    }

    fn handle_quality_rewrite_outcome(
        &mut self,
        outcome: TwoStageConfirmOutcome,
        bridge: &mut dyn TuiHostBridge,
    ) {
        match outcome {
            TwoStageConfirmOutcome::Confirmed => {
                self.bottom_surface.quality_rewrite_confirm = None;
                if let Some(action) = self.pending_quality_rewrite.take() {
                    match bridge.set_quality_mode(&action, true) {
                        Ok((snap, notice)) => {
                            self.apply_snapshot(snap);
                            self.push_system_notice(notice, false);
                        }
                        Err(err) => self.push_system_notice(err, true),
                    }
                }
                self.sync_reader();
            }
            TwoStageConfirmOutcome::Cancelled => {
                self.bottom_surface.quality_rewrite_confirm = None;
                self.pending_quality_rewrite = None;
                self.sync_reader();
            }
            _ => {}
        }
    }

    fn handle_quality_picker_outcome(
        &mut self,
        outcome: QualityPickerOutcome,
        bridge: &mut dyn TuiHostBridge,
    ) {
        match outcome {
            QualityPickerOutcome::Closed(msg) => {
                self.bottom_surface.quality_picker = None;
                if !msg.is_empty() {
                    self.push_system_notice(msg, false);
                }
                self.sync_reader();
            }
            QualityPickerOutcome::Status(msg) => {
                self.push_system_notice(msg, false);
            }
            QualityPickerOutcome::CommitOff(_) => {
                self.bottom_surface.quality_picker = None;
                match bridge.set_quality_mode(&QualityAction::Off, false) {
                    Ok((snap, notice)) => {
                        self.apply_snapshot(snap);
                        self.push_system_notice(notice, false);
                    }
                    Err(err) => self.push_system_notice(err, true),
                }
                self.sync_reader();
            }
            QualityPickerOutcome::CommitObserve(cand) => {
                self.bottom_surface.quality_picker = None;
                let act = QualityAction::ObserveExplicit {
                    provider: cand.provider_alias,
                    model: cand.model_id,
                    timeout_ms: cand.judge_timeout_ms,
                };
                match bridge.set_quality_mode(&act, false) {
                    Ok((snap, notice)) => {
                        self.apply_snapshot(snap);
                        self.push_system_notice(notice, false);
                    }
                    Err(err) => self.push_system_notice(err, true),
                }
                self.sync_reader();
            }
            QualityPickerOutcome::StageRewrite(cand) => {
                self.bottom_surface.quality_picker = None;
                let act = QualityAction::RewriteExplicit {
                    provider: cand.provider_alias.clone(),
                    model: cand.model_id.clone(),
                    timeout_ms: cand.judge_timeout_ms,
                };
                self.pending_quality_rewrite = Some(act);
                self.bottom_surface.quality_rewrite_confirm =
                    Some(QualityRewriteConfirmState::new(cand));
                self.sync_reader();
            }
            _ => {}
        }
    }

    fn handle_model_outcome(
        &mut self,
        outcome: ModelPickerOutcome,
        bridge: &mut dyn TuiHostBridge,
    ) {
        match outcome {
            ModelPickerOutcome::Closed => {
                self.bottom_surface.model = None;
                self.sync_reader();
            }
            ModelPickerOutcome::Selected {
                provider_id,
                model_id,
            } => {
                self.bottom_surface.model = None;
                self.commit_model_switch(&provider_id, &model_id, bridge);
                self.sync_reader();
            }
            _ => {}
        }
    }

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    fn commit_model_switch(
        &mut self,
        provider_id: &str,
        model_id: &str,
        bridge: &mut dyn TuiHostBridge,
    ) {
        match bridge.switch_model(provider_id, model_id) {
            Ok(snap) => {
                self.apply_snapshot(snap);
                let msg = t_for(
                    self.config.locale,
                    MessageKey::TuiModelSwitched,
                    &[("provider", provider_id.into()), ("model", model_id.into())],
                );
                self.push_system_notice(msg, false);
            }
            Err(err) => self.push_system_notice(err, true),
        }
    }

    fn commit_resume_session(&mut self, session_id: &str, bridge: &mut dyn TuiHostBridge) {
        match bridge.resume_session(session_id) {
            Ok(snap) => {
                let has_migration = matches!(
                    snap.pending_interaction,
                    Some(super::bridge::PendingHostInteraction::Migration { .. })
                );
                self.apply_snapshot(snap);
                if !has_migration {
                    let msg = t_for(
                        self.config.locale,
                        MessageKey::TuiSessionResumed,
                        &[("session_id", session_id.into())],
                    );
                    self.push_system_notice(msg, false);
                }
            }
            Err(err) => self.push_system_notice(err, true),
        }
    }

    fn open_rewind_picker(&mut self, bridge: &mut dyn TuiHostBridge) {
        match bridge.list_rewind_points() {
            Ok((points, cp_enabled)) => {
                self.bottom_surface.rewind = Some(RewindPickerState::new(points, cp_enabled));
                self.sync_reader();
            }
            Err(err) => {
                self.bottom_surface.rewind = Some(RewindPickerState::with_error(err));
                self.sync_reader();
            }
        }
    }

    fn open_branch_picker(&mut self, bridge: &mut dyn TuiHostBridge) {
        if self.busy {
            return;
        }
        match bridge.list_branch_tree() {
            Ok(forks) => {
                self.bottom_surface.branch = Some(BranchPickerState::new(forks));
                self.sync_reader();
            }
            Err(err) => {
                self.bottom_surface.branch = Some(BranchPickerState::with_error(err));
                self.sync_reader();
            }
        }
    }

    fn handle_theme_action(&mut self, action: ThemeAction, bridge: &mut dyn TuiHostBridge) {
        match action {
            ThemeAction::Status => {
                let (pref, source) = self.theme.effective();
                let resolved = self.theme.resolve_now();
                let mut lines = vec![
                    t_for(self.config.locale, MessageKey::TuiThemeHeader, &[]),
                    t_for(
                        self.config.locale,
                        MessageKey::TuiThemePreference,
                        &[("value", pref.as_str().into())],
                    ),
                    t_for(
                        self.config.locale,
                        MessageKey::TuiThemeSource,
                        &[("value", source.as_str().into())],
                    ),
                    t_for(
                        self.config.locale,
                        MessageKey::TuiThemeResolved,
                        &[("value", resolved.as_str().into())],
                    ),
                ];
                if pref == ThemePreference::Auto {
                    let boundary = next_auto_theme_boundary(chrono::Local::now())
                        .format("%H:%M")
                        .to_string();
                    lines.push(t_for(
                        self.config.locale,
                        MessageKey::TuiThemeAutoHint,
                        &[("boundary", boundary.into())],
                    ));
                }
                self.push_system_notice(lines.join("\n"), false);
            }
            ThemeAction::Override(pref) => {
                self.theme.set_session_override(pref);
                self.sync_auto_theme_schedule(chrono::Local::now());
                let _ = bridge.set_theme(Some(pref), false, false);
                let msg = t_for(
                    self.config.locale,
                    MessageKey::TuiThemeSessionSet,
                    &[("value", pref.as_str().into())],
                );
                self.push_system_notice(msg, false);
            }
            ThemeAction::Persist(pref) => {
                self.theme.set_session_override(pref);
                self.theme.project = Some(pref);
                self.sync_auto_theme_schedule(chrono::Local::now());
                match bridge.set_theme(Some(pref), true, false) {
                    Ok(notice) => self.push_system_notice(notice, false),
                    Err(err) => self.push_system_notice(err, true),
                }
            }
            ThemeAction::UnsetProject => {
                self.theme.project = None;
                self.theme.clear_session_override();
                self.sync_auto_theme_schedule(chrono::Local::now());
                match bridge.set_theme(None, false, true) {
                    Ok(notice) => self.push_system_notice(notice, false),
                    Err(err) => self.push_system_notice(err, true),
                }
            }
        }
    }

    fn handle_clipboard_image_paste(&mut self, bridge: &mut dyn TuiHostBridge) {
        let raw_bytes = self.clipboard.read_platform_image();
        let mut ingest_error: Option<String> = None;
        let outcome = self.composer.handle_clipboard_image(
            raw_bytes.as_deref(),
            self.vision_enabled,
            self.config.locale,
            |bytes, media| match bridge.ingest_clipboard_image(bytes, media) {
                Ok(att) => att,
                Err(err) => {
                    ingest_error = Some(err);
                    ComposerAttachment {
                        id: "error".to_owned(),
                        media_type: media.to_owned(),
                        bytes: bytes.len(),
                        source: "clipboard".to_owned(),
                        filename: None,
                        source_path: None,
                    }
                }
            },
        );
        if let Some(err) = ingest_error {
            self.composer.undo();
            self.push_system_notice(err, true);
            return;
        }
        match outcome {
            ImagePasteOutcome::Attached { status, .. } => {
                self.push_system_notice(status, false);
            }
            ImagePasteOutcome::VisionUnsupported { message }
            | ImagePasteOutcome::NoImage { message }
            | ImagePasteOutcome::InvalidImage { message } => {
                self.push_system_notice(message, true);
            }
        }
    }

    fn navigate_history_up(&mut self) {
        if self.composer_history.is_empty() {
            return;
        }
        let next_idx = match self.history_cursor {
            None => {
                self.history_draft_backup = self.composer.value.clone();
                self.composer_history.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.history_cursor = Some(next_idx);
        let entry = self.composer_history[next_idx].clone();
        let len = entry.len();
        self.composer.set_value(entry, len);
    }

    fn navigate_history_down(&mut self) {
        let Some(curr) = self.history_cursor else {
            return;
        };
        if curr + 1 >= self.composer_history.len() {
            self.history_cursor = None;
            let draft = std::mem::take(&mut self.history_draft_backup);
            let len = draft.len();
            self.composer.set_value(draft, len);
        } else {
            let next_idx = curr + 1;
            self.history_cursor = Some(next_idx);
            let entry = self.composer_history[next_idx].clone();
            let len = entry.len();
            self.composer.set_value(entry, len);
        }
    }
}

fn strip_image_placeholders(text: &str) -> String {
    let mut out = text.to_owned();
    let mut cursor = 0;
    while cursor < out.len() {
        let Some(rel_start) = out[cursor..].find("[Image #") else {
            break;
        };
        let start = cursor + rel_start;
        let rest = &out[start + 8..];
        let Some(end_rel) = rest.find(']') else {
            break;
        };
        if !rest[..end_rel].is_empty() && rest[..end_rel].bytes().all(|b| b.is_ascii_digit()) {
            out.replace_range(start..start + 8 + end_rel + 1, "");
            cursor = start;
        } else {
            cursor = start + 8;
        }
    }
    out.trim().to_owned()
}
