//! Deterministic input routing and slash-command execution for `TuiApp`.

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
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
    composer::{ComposerAction, ImagePasteOutcome},
    panels::{
        BottomSurfaceDispatch, BottomSurfaceKind, BranchPickerOutcome, BranchPickerState,
        DispatchContext, GatePromptOutcome, ModelPickerOutcome, ModelPickerState,
        PermissionPromptOutcome, QualityDecisionOutcome, QualityJudgeCandidate,
        QualityPickerOutcome, QualityPickerState, QualityRewriteConfirmState,
        QuestionPromptOutcome, RewindPickerOutcome, RewindPickerState, SessionPickerOutcome,
        SessionPickerState, ShellPage, SkillPickerOutcome, SkillPickerState,
        TwoStageConfirmOutcome, YoloPromptState, dispatch_bottom_surface_key, is_altgr_printable,
        is_page_switch_key, pending_decision_kind,
    },
    queue::{
        CommandSubmissionRoute, CtrlCAction, PromptEscapeAction, QueuedInput,
        route_command_submission,
    },
    side_question::{SideQuestionKeyOutcome, SideQuestionOpenOutcome},
    theme::{ThemePreference, next_auto_theme_boundary},
    turn_focus::{CandidateDirection, CandidateSwitchOutcome, FocusDirection},
    workspace::{EditorStatusTone, ShellPage as WorkspaceShellPage, WorkspaceFocusRegion},
    workspace_ops::{
        ExternalEditorKeyOutcome, ExternalEditorRequestOutcome, FileOpKeyOutcome,
        ValidationKeyOutcome, is_validation_eligible_path,
    },
};

use super::{bridge::TuiHostBridge, state::TuiApp};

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

        // Splash never blocks input: dismiss immediately on any key press.
        if self.splash.is_visible() {
            self.splash.dismiss_on_input();
        }

        // 1. Ctrl+C: copy active selection or trigger 3000ms double-press exit guard.
        if is_ctrl_only(key, 'c') && !is_altgr_printable(key) {
            let selection = if self.viewport.selection().is_some() {
                let palette = self.palette();
                let focused_ids: Vec<&str> = self.turn_focus.focused_message_ids();
                let lines = crate::transcript::build_transcript_lines(
                    &self.transcript,
                    crate::transcript::TranscriptRenderOptions {
                        width: usize::from(self.last_area.width.saturating_sub(4).max(20)),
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

        // 2. Ctrl+O ALWAYS outranks every bottom-surface modal, active reading,
        //    /btw overlay, and Workspace B4/B5 dialogs.
        if is_page_switch_key(key) {
            self.toggle_shell_page();
            return;
        }

        // 3. Ephemeral `/btw` overlay captures navigation while open.
        if self.side_question.is_open() {
            match self.side_question.handle_key(key) {
                SideQuestionKeyOutcome::CopyAnswer(answer) => {
                    let _ = copy_text_with_backend(self.clipboard.as_ref(), &answer);
                }
                SideQuestionKeyOutcome::Closed
                | SideQuestionKeyOutcome::Cleared
                | SideQuestionKeyOutcome::Consumed => {}
                SideQuestionKeyOutcome::Ignored => {}
            }
            return;
        }

        // 4. Workspace-owned overlays & keybinds when on Workspace and no
        //    non-suppressed BottomSurface modal (Yolo/Migration/Picker) is active.
        let active_surface_kind = self.bottom_surface.resolve_for_page(self.page).kind();
        if self.page == ShellPage::Workspace
            && active_surface_kind == BottomSurfaceKind::Composer
            && !self.reader.is_active()
            && self.handle_workspace_key(key)
        {
            return;
        }

        // 5. BottomSurface + ReadingController unified dispatch.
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
            BottomSurfaceDispatch::Ignored | BottomSurfaceDispatch::ReadingHandled => return,
            BottomSurfaceDispatch::PageSwitched(next) => {
                self.workspace.set_active_page(to_workspace_page(next));
                self.header.page = match next {
                    ShellPage::Chat => ActivePage::Chat,
                    ShellPage::Workspace => ActivePage::Workspace,
                };
                return;
            }
            BottomSurfaceDispatch::ComposerEnterBlocked => {
                if let Some(kind) = pending_decision_kind(&self.bottom_surface) {
                    let msg = t_for(
                        self.config.locale,
                        MessageKey::TuiComposerPendingNotice,
                        &[("kind", kind.label(self.config.locale).into())],
                    );
                    self.workspace.set_status(msg, EditorStatusTone::Warning);
                }
                return;
            }
            BottomSurfaceDispatch::Yolo(outcome) => {
                self.handle_yolo_outcome(outcome, bridge);
                return;
            }
            BottomSurfaceDispatch::Migration(outcome) => {
                self.handle_migration_outcome(outcome, bridge);
                return;
            }
            BottomSurfaceDispatch::Permission(outcome) => {
                self.handle_permission_outcome(outcome, bridge);
                return;
            }
            BottomSurfaceDispatch::Quality(outcome) => {
                self.handle_quality_decision_outcome(outcome, bridge);
                return;
            }
            BottomSurfaceDispatch::Question(outcome) => {
                self.handle_question_outcome(outcome, bridge);
                return;
            }
            BottomSurfaceDispatch::Gate(outcome) => {
                self.handle_gate_outcome(outcome, bridge);
                return;
            }
            BottomSurfaceDispatch::Rewind(outcome) => {
                self.handle_rewind_outcome(outcome, bridge);
                return;
            }
            BottomSurfaceDispatch::Branch(outcome) => {
                self.handle_branch_outcome(outcome, bridge);
                return;
            }
            BottomSurfaceDispatch::Session(outcome) => {
                self.handle_session_outcome(outcome, bridge);
                return;
            }
            BottomSurfaceDispatch::Skill(outcome) => {
                self.handle_skill_outcome(outcome, bridge);
                return;
            }
            BottomSurfaceDispatch::QualityRewrite(outcome) => {
                self.handle_quality_rewrite_outcome(outcome, bridge);
                return;
            }
            BottomSurfaceDispatch::QualityPicker(outcome) => {
                self.handle_quality_picker_outcome(outcome, bridge);
                return;
            }
            BottomSurfaceDispatch::Model(outcome) => {
                self.handle_model_outcome(outcome, bridge);
                return;
            }
            BottomSurfaceDispatch::PassToComposer => {}
        }

        // 6. Chat-page global shortcuts (when Composer owns the bottom).
        if self.page == ShellPage::Chat && self.handle_chat_shortcut(key, bridge) {
            return;
        }

        // 7. Slash command / argument completion menu when popup is open.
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

        // 8. Prompt-level Escape (interrupt busy / double-Esc clear / double-Esc /rewind).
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

        // 9. Composer editing & submission (normalizing Windows AltGr keys).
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
                                let text = recalled.display_text().to_owned();
                                let len = text.len();
                                self.composer.set_value(text, len);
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
        if no_b3_bar && is_ctrl_only(key, 'x') && !is_altgr_printable(key) {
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
                if is_validation_eligible_path(&rel_path) {
                    let content = self
                        .workspace
                        .buffers
                        .active_buffer()
                        .filter(|b| b.path() == rel_path)
                        .map(|b| b.content().to_owned())
                        .or_else(|| {
                            std::fs::read_to_string(self.project_root.join(&rel_path)).ok()
                        });
                    if let Some(text) = content {
                        let stamp = crate::workspace_ops::FileIdentity::from_path(
                            &self.project_root.join(&rel_path),
                        );
                        self.validation.validate_and_store(&rel_path, &text, stamp);
                    }
                }
                self.validation.open_panel();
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

        // 7. Delegate to B3 `WorkspaceController::handle_key`, tracking save/dirty/open.
        let is_save_key = is_ctrl_only(key, 's') && !is_altgr_printable(key);
        let was_dirty = self
            .workspace
            .buffers
            .active_buffer()
            .is_some_and(|b| b.is_dirty());
        let consumed = self.workspace.handle_key(key);
        if consumed {
            let now_dirty = self
                .workspace
                .buffers
                .active_buffer()
                .is_some_and(|b| b.is_dirty());
            let saved_just_now = is_save_key && was_dirty && !now_dirty;
            self.sync_workspace_validation(saved_just_now);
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
            if self.artifact_focus.enter(
                self.footer.sidebar_visible,
                self.busy,
                &self.sidebar.artifacts,
                self.sidebar.selected_artifact_path.as_deref(),
            ) {
                return true;
            }
            return false;
        }

        // Ctrl+B opens branch candidate tree picker.
        if is_ctrl_only(key, 'b') && !is_altgr_printable(key) {
            self.open_branch_picker(bridge);
            return true;
        }

        // Ctrl+R regenerates focused or latest completed turn.
        if is_ctrl_only(key, 'r') && !is_altgr_printable(key) {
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

        // Alt+Left / Alt+Right: candidate switch guidance.
        if key.modifiers.contains(KeyModifiers::ALT)
            && !key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Left | KeyCode::Right)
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
        }

        if self.side_question.is_open() || self.reader.is_active() {
            return;
        }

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

        // Active modal note composers accept paste; other modals ignore paste.
        match self.bottom_surface.resolve_for_page(self.page).kind() {
            BottomSurfaceKind::Permission => {
                if let Some(perm) = self.bottom_surface.permission.as_mut()
                    && perm.focused == crate::panels::GateFocusTarget::Reject
                {
                    perm.feedback.paste_text(text);
                }
            }
            BottomSurfaceKind::Gate => {
                if let Some(gate) = self.bottom_surface.gate.as_mut() {
                    gate.feedback.paste_text(text);
                }
            }
            BottomSurfaceKind::Question => {
                if let Some(q) = self.bottom_surface.question.as_mut() {
                    q.freeform.paste_text(text);
                }
            }
            BottomSurfaceKind::Rewind => {
                if let Some(r) = self.bottom_surface.rewind.as_mut()
                    && r.target.is_some()
                {
                    r.summary_feedback.paste_text(text);
                }
            }
            BottomSurfaceKind::Composer => {
                self.composer.paste_text(text);
                self.refresh_completion();
            }
            _ => {}
        }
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
        attachments: Vec<crate::composer::ComposerAttachment>,
        bridge: &mut dyn TuiHostBridge,
    ) {
        if input.starts_with('/') {
            match route_command_submission(input, self.busy, builtin_commands(), &mut self.queue) {
                CommandSubmissionRoute::ExecuteNow { raw } => {
                    self.execute_slash_command(&raw, bridge);
                }
                CommandSubmissionRoute::Enqueued { queue_len, .. } => {
                    self.footer.queued_count = queue_len;
                    self.push_system_notice(
                        format!("Queued command ({queue_len}): {input}"),
                        false,
                    );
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
            let imgs: Vec<serde_json::Value> = attachments
                .iter()
                .map(|a| serde_json::json!({ "id": a.id, "mediaType": a.media_type }))
                .collect();
            self.queue.enqueue_message(input, imgs);
            self.footer.queued_count = self.queue.len();
            return;
        }

        if !input.is_empty() && self.composer_history.last().map(String::as_str) != Some(input) {
            self.composer_history.push(input.to_owned());
        }

        self.start_user_turn(input, &attachments, bridge);
    }

    fn start_user_turn(
        &mut self,
        prompt: &str,
        attachments: &[crate::composer::ComposerAttachment],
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
        // Drain any synchronously emitted events immediately (supports deterministic tests).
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
        let can_drain = !self.busy
            && !self.bottom_surface.has_pending_decision()
            && self.bottom_surface.resolve_for_page(self.page).kind()
                == BottomSurfaceKind::Composer;
        if let Some(next) = self
            .scheduler
            .take_next_idle_if_ready(&mut self.queue, can_drain)
        {
            self.footer.queued_count = self.queue.len();
            match next {
                QueuedInput::Message(msg) => {
                    self.start_user_turn(&msg.value, &[], bridge);
                }
                QueuedInput::Command(cmd) => {
                    self.execute_slash_command(&cmd.raw, bridge);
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
                    self.bottom_surface.model = Some(ModelPickerState::new());
                    self.sync_reader();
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
                    self.push_system_notice(
                        format!("Reasoning effort: {}", self.sidebar.thinking_tier),
                        false,
                    );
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
                    self.push_system_notice(
                        format!("Reasoning display: {}", self.sidebar.reasoning_mode.label()),
                        false,
                    );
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
                    self.push_system_notice(
                        "Stage sessions require `/stage <character-card-path> <scenario-card-path>`.",
                        true,
                    );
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
                    Err(err) => self.push_system_notice(format!("Workspace error: {err}"), true),
                }
            }
            HostCommandAction::Artifact { target } => match target {
                None => match bridge.list_artifacts() {
                    Ok(list) => {
                        self.sidebar.artifacts = list.clone();
                        if list.is_empty() {
                            self.push_system_notice("No artifacts found.", false);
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
                    SideQuestionOpenOutcome::NotStarted(msg) => {
                        self.push_system_notice(msg, false);
                    }
                    SideQuestionOpenOutcome::UsageHint(msg) => {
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
                    self.push_system_notice(
                        format!("Permission mode: {}", self.header.permission_mode),
                        false,
                    );
                }
                PermissionsAction::Set(PermissionMode::Yolo) => {
                    // Two-stage red confirmation required before activating YOLO.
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
                self.sync_terminal_title();
            }
            TwoStageConfirmOutcome::Cancelled => {
                self.bottom_surface.yolo = None;
                self.pending_yolo_target = None;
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
                self.bottom_surface.migration_review = None;
                if let Some(sid) = self.pending_migration_session_id.take() {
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
                        Err(err) => self.push_system_notice(err, true),
                    }
                }
                self.sync_terminal_title();
            }
            TwoStageConfirmOutcome::Cancelled => {
                self.bottom_surface.migration_review = None;
                self.pending_migration_session_id = None;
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
            self.sync_terminal_title();
            if let Err(err) = bridge.resolve_permission(&req_id, plan_hash.as_deref(), resolution) {
                self.busy = false;
                self.push_system_notice(err, true);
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
            self.sync_terminal_title();
            let res = if state.engine_switch_pending {
                let call_id = self
                    .pending_engine_switch_tool_call_id
                    .take()
                    .unwrap_or_default();
                bridge.resolve_engine_switch(&call_id, resolution, summarize_context)
            } else {
                let call_id = self.pending_gate_tool_call_id.take().unwrap_or_default();
                bridge.resolve_gate(&call_id, resolution)
            };
            if let Err(err) = res {
                self.busy = false;
                self.push_system_notice(err, true);
                self.sync_terminal_title();
            } else {
                for event in bridge.poll_events() {
                    self.handle_host_event(event, bridge);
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
                self.bottom_surface.question = None;
                let call_id = self
                    .pending_question_tool_call_id
                    .take()
                    .unwrap_or_default();
                self.busy = true;
                self.sync_terminal_title();
                if let Err(err) = bridge.resolve_question(&call_id, answer) {
                    self.busy = false;
                    self.push_system_notice(err, true);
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
                self.bottom_surface.quality = None;
                match bridge.resolve_quality_decision(resolution) {
                    Ok((snap, notice)) => {
                        self.apply_snapshot(snap);
                        self.push_system_notice(notice, false);
                    }
                    Err(err) => self.push_system_notice(err, true),
                }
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
            }
            RewindPickerOutcome::Execute {
                point,
                option,
                summary_feedback,
            } => {
                self.bottom_surface.rewind = None;
                match bridge.rewind(&point.uuid, option, summary_feedback.as_deref()) {
                    Ok((snap, notice)) => {
                        self.apply_snapshot(snap);
                        self.push_system_notice(notice, false);
                    }
                    Err(err) => self.push_system_notice(err, true),
                }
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
            }
            BranchPickerOutcome::ConfirmRegenerate { fork_record_uuid } => {
                self.bottom_surface.branch = None;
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
            }
            SessionPickerOutcome::Selected(summary) => {
                self.bottom_surface.session = None;
                self.commit_resume_session(&summary.session_id, bridge);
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
            }
            TwoStageConfirmOutcome::Cancelled => {
                self.bottom_surface.quality_rewrite_confirm = None;
                self.pending_quality_rewrite = None;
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
            }
            ModelPickerOutcome::Selected {
                provider_id,
                model_id,
            } => {
                self.bottom_surface.model = None;
                self.commit_model_switch(&provider_id, &model_id, bridge);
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
                let has_migration = snap.pending_interaction.is_some();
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
                self.push_system_notice(
                    format!("Theme set to {} (session).", pref.as_str()),
                    false,
                );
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
                    crate::composer::ComposerAttachment {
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
