//! `BottomSurface` ownership resolution, `Ctrl+O` page-switch priority,
//! Workspace one-line pending-decision strip, and modal/reader dispatch.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use vesicle_config::ProviderRegistry;
use vesicle_i18n::{Locale, MessageKey, t_for};

use crate::{
    format::truncate_line,
    reading::{ReadingController, ReadingProjectionOptions, project_reading_document},
    theme::ThemePalette,
};

use super::{
    decision_prompts::{
        GatePromptOutcome, GatePromptState, MigrationPromptState, PermissionPromptOutcome,
        PermissionPromptState, PromptZone, QualityDecisionOutcome, QualityDecisionPromptState,
        QualityRewriteConfirmState, QuestionPromptOutcome, QuestionPromptState,
        TwoStageConfirmOutcome, YoloPromptState, render_gate_prompt, render_migration_prompt,
        render_permission_prompt, render_quality_decision_prompt, render_quality_rewrite_prompt,
        render_question_prompt, render_yolo_prompt,
    },
    pickers::{
        BranchPickerOutcome, BranchPickerState, ModelPickerOutcome, ModelPickerState,
        QualityPickerOutcome, QualityPickerState, RewindPickerOutcome, RewindPickerState,
        SessionPickerOutcome, SessionPickerState, SkillPickerOutcome, SkillPickerState,
        render_branch_picker, render_model_picker, render_quality_picker, render_rewind_picker,
        render_session_picker, render_skill_picker,
    },
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ShellPage {
    #[default]
    Chat,
    Workspace,
}

impl ShellPage {
    pub const fn toggle(self) -> Self {
        match self {
            Self::Chat => Self::Workspace,
            Self::Workspace => Self::Chat,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BottomSurfaceKind {
    Yolo,
    SessionMigration,
    Permission,
    Quality,
    Question,
    Gate,
    Rewind,
    Branch,
    Session,
    SkillPicker,
    QualityRewriteConfirm,
    QualityPicker,
    Model,
    Composer,
}

impl BottomSurfaceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Yolo => "yolo",
            Self::SessionMigration => "session-migration",
            Self::Permission => "permission",
            Self::Quality => "quality",
            Self::Question => "question",
            Self::Gate => "gate",
            Self::Rewind => "rewind",
            Self::Branch => "branch",
            Self::Session => "session",
            Self::SkillPicker => "skill-picker",
            Self::QualityRewriteConfirm => "quality-rewrite-confirm",
            Self::QualityPicker => "quality-picker",
            Self::Model => "model",
            Self::Composer => "composer",
        }
    }

    pub const fn is_decision_panel(self) -> bool {
        matches!(
            self,
            Self::Permission | Self::Quality | Self::Question | Self::Gate
        )
    }

    pub const fn is_picker(self) -> bool {
        matches!(
            self,
            Self::Rewind
                | Self::Branch
                | Self::Session
                | Self::SkillPicker
                | Self::QualityPicker
                | Self::Model
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingDecisionKind {
    Permission,
    Quality,
    Question,
    Gate,
}

impl PendingDecisionKind {
    pub const fn label(self, locale: Locale) -> &'static str {
        match (self, locale) {
            (Self::Permission, Locale::En) => "Permission",
            (Self::Quality, Locale::En) => "Quality",
            (Self::Question, Locale::En) => "Question",
            (Self::Gate, Locale::En) => "Stop gate",
            (Self::Permission, Locale::ZhCn) => "权限",
            (Self::Quality, Locale::ZhCn) => "质量",
            (Self::Question, Locale::ZhCn) => "提问",
            (Self::Gate, Locale::ZhCn) => "阶段门控",
        }
    }
}

#[derive(Debug)]
pub enum BottomSurfaceMode<'a> {
    Yolo(&'a YoloPromptState),
    SessionMigration(&'a MigrationPromptState),
    Permission(&'a PermissionPromptState),
    Quality(&'a QualityDecisionPromptState),
    Question(&'a QuestionPromptState),
    Gate(&'a GatePromptState),
    Rewind(&'a RewindPickerState),
    Branch(&'a BranchPickerState),
    Session(&'a SessionPickerState),
    SkillPicker(&'a SkillPickerState),
    QualityRewriteConfirm(&'a QualityRewriteConfirmState),
    QualityPicker(&'a QualityPickerState),
    Model(&'a ModelPickerState),
    Composer,
}

impl BottomSurfaceMode<'_> {
    pub const fn kind(&self) -> BottomSurfaceKind {
        match self {
            Self::Yolo(_) => BottomSurfaceKind::Yolo,
            Self::SessionMigration(_) => BottomSurfaceKind::SessionMigration,
            Self::Permission(_) => BottomSurfaceKind::Permission,
            Self::Quality(_) => BottomSurfaceKind::Quality,
            Self::Question(_) => BottomSurfaceKind::Question,
            Self::Gate(_) => BottomSurfaceKind::Gate,
            Self::Rewind(_) => BottomSurfaceKind::Rewind,
            Self::Branch(_) => BottomSurfaceKind::Branch,
            Self::Session(_) => BottomSurfaceKind::Session,
            Self::SkillPicker(_) => BottomSurfaceKind::SkillPicker,
            Self::QualityRewriteConfirm(_) => BottomSurfaceKind::QualityRewriteConfirm,
            Self::QualityPicker(_) => BottomSurfaceKind::QualityPicker,
            Self::Model(_) => BottomSurfaceKind::Model,
            Self::Composer => BottomSurfaceKind::Composer,
        }
    }
}

/// Complete state of every possible bottom-surface modal or picker.
///
/// Prefer [`BottomSurfaceState::resolve_for_page`] whenever a [`ShellPage`] is
/// known: it derives decision-panel suppression directly from
/// `page == ShellPage::Workspace` (kept in sync with
/// `suppress_decision_panels` during dispatch). [`resolve_bottom_surface_mode`]
/// reads `suppress_decision_panels` for standalone snapshots without a page.
#[derive(Clone, Debug, Default)]
pub struct BottomSurfaceState {
    pub yolo: Option<YoloPromptState>,
    pub migration_review: Option<MigrationPromptState>,
    pub permission: Option<PermissionPromptState>,
    pub quality: Option<QualityDecisionPromptState>,
    pub question: Option<QuestionPromptState>,
    pub gate: Option<GatePromptState>,
    pub rewind: Option<RewindPickerState>,
    pub branch: Option<BranchPickerState>,
    pub session: Option<SessionPickerState>,
    pub skill_picker: Option<SkillPickerState>,
    pub quality_rewrite_confirm: Option<QualityRewriteConfirmState>,
    pub quality_picker: Option<QualityPickerState>,
    pub model: Option<ModelPickerState>,
    pub suppress_decision_panels: bool,
}

impl BottomSurfaceState {
    pub fn has_pending_decision(&self) -> bool {
        self.permission.is_some()
            || self.quality.is_some()
            || self.question.is_some()
            || self.gate.is_some()
    }

    pub fn resolve_for_page(&self, page: ShellPage) -> BottomSurfaceMode<'_> {
        resolve_bottom_surface_mode_with_suppression(self, page == ShellPage::Workspace)
    }
}

/// Resolve the active `BottomSurfaceMode` in exact TS priority order:
/// `yolo` > `session-migration` > (if `!suppress_decision_panels`:
/// `permission` > `quality` > `question` > `gate`) > `rewind` > `branch` >
/// `session` > `skill-picker` > `quality-rewrite-confirm` > `quality-picker`
/// > `model` > `composer`.
pub fn resolve_bottom_surface_mode(state: &BottomSurfaceState) -> BottomSurfaceMode<'_> {
    resolve_bottom_surface_mode_with_suppression(state, state.suppress_decision_panels)
}

fn resolve_bottom_surface_mode_with_suppression(
    state: &BottomSurfaceState,
    suppress_decisions: bool,
) -> BottomSurfaceMode<'_> {
    if let Some(yolo) = &state.yolo {
        return BottomSurfaceMode::Yolo(yolo);
    }
    if let Some(migration) = &state.migration_review {
        return BottomSurfaceMode::SessionMigration(migration);
    }
    if !suppress_decisions {
        if let Some(permission) = &state.permission {
            return BottomSurfaceMode::Permission(permission);
        }
        if let Some(quality) = &state.quality {
            return BottomSurfaceMode::Quality(quality);
        }
        if let Some(question) = &state.question {
            return BottomSurfaceMode::Question(question);
        }
        if let Some(gate) = &state.gate {
            return BottomSurfaceMode::Gate(gate);
        }
    }
    if let Some(rewind) = &state.rewind {
        return BottomSurfaceMode::Rewind(rewind);
    }
    if let Some(branch) = &state.branch {
        return BottomSurfaceMode::Branch(branch);
    }
    if let Some(session) = &state.session {
        return BottomSurfaceMode::Session(session);
    }
    if let Some(skill) = &state.skill_picker {
        return BottomSurfaceMode::SkillPicker(skill);
    }
    if let Some(rewrite) = &state.quality_rewrite_confirm {
        return BottomSurfaceMode::QualityRewriteConfirm(rewrite);
    }
    if let Some(quality_picker) = &state.quality_picker {
        return BottomSurfaceMode::QualityPicker(quality_picker);
    }
    if let Some(model) = &state.model {
        return BottomSurfaceMode::Model(model);
    }
    BottomSurfaceMode::Composer
}

/// Every non-composer surface currently mounted in `state` (including decision
/// panels temporarily suppressed on `Workspace`, so their reading anchors stay
/// alive until they actually close).
pub fn live_reading_kinds(state: &BottomSurfaceState) -> Vec<BottomSurfaceKind> {
    let mut kinds = Vec::new();
    if state.yolo.is_some() {
        kinds.push(BottomSurfaceKind::Yolo);
    }
    if state.migration_review.is_some() {
        kinds.push(BottomSurfaceKind::SessionMigration);
    }
    if state.permission.is_some() {
        kinds.push(BottomSurfaceKind::Permission);
    }
    if state.quality.is_some() {
        kinds.push(BottomSurfaceKind::Quality);
    }
    if state.question.is_some() {
        kinds.push(BottomSurfaceKind::Question);
    }
    if state.gate.is_some() {
        kinds.push(BottomSurfaceKind::Gate);
    }
    if state.rewind.is_some() {
        kinds.push(BottomSurfaceKind::Rewind);
    }
    if state.branch.is_some() {
        kinds.push(BottomSurfaceKind::Branch);
    }
    if state.session.is_some() {
        kinds.push(BottomSurfaceKind::Session);
    }
    if state.skill_picker.is_some() {
        kinds.push(BottomSurfaceKind::SkillPicker);
    }
    if state.quality_rewrite_confirm.is_some() {
        kinds.push(BottomSurfaceKind::QualityRewriteConfirm);
    }
    if state.quality_picker.is_some() {
        kinds.push(BottomSurfaceKind::QualityPicker);
    }
    if state.model.is_some() {
        kinds.push(BottomSurfaceKind::Model);
    }
    kinds
}

/// Top-of-stack mid-turn decision kind under unsuppressed priority resolution.
/// Returns `None` when a higher-priority confirm (`yolo`, `session-migration`)
/// covers the pending decision or no mid-turn decision is pending.
pub fn pending_decision_kind(state: &BottomSurfaceState) -> Option<PendingDecisionKind> {
    match resolve_bottom_surface_mode_with_suppression(state, false).kind() {
        BottomSurfaceKind::Permission => Some(PendingDecisionKind::Permission),
        BottomSurfaceKind::Quality => Some(PendingDecisionKind::Quality),
        BottomSurfaceKind::Question => Some(PendingDecisionKind::Question),
        BottomSurfaceKind::Gate => Some(PendingDecisionKind::Gate),
        _ => None,
    }
}

/// One-line pending-decision strip rendered above the composer on `Workspace`
/// (paid from the body budget, never `bottom_height`).
pub fn pending_decision_strip(
    state: &BottomSurfaceState,
    page: ShellPage,
    width: usize,
    locale: Locale,
) -> Option<String> {
    if page != ShellPage::Workspace {
        return None;
    }
    let kind = pending_decision_kind(state)?;
    let localized = t_for(
        locale,
        MessageKey::TuiPendingDecisionStrip,
        &[("kind", kind.label(locale).into())],
    );
    Some(truncate_line(&format!("◆ {localized}"), width))
}

/// True when the Workspace composer must refuse plain Enter (neither sending
/// nor queueing, keeping the draft intact) because a mid-turn decision is
/// pending on Chat.
pub fn composer_enter_blocked_by_pending_decision(
    state: &BottomSurfaceState,
    page: ShellPage,
) -> bool {
    page == ShellPage::Workspace
        && pending_decision_kind(state).is_some()
        && state.resolve_for_page(page).kind() == BottomSurfaceKind::Composer
}

/// Render the one-line Workspace pending-decision strip into `area`.
pub fn render_pending_decision_strip(
    area: Rect,
    buf: &mut Buffer,
    state: &BottomSurfaceState,
    page: ShellPage,
    palette: &ThemePalette,
    locale: Locale,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let Some(text) = pending_decision_strip(state, page, usize::from(area.width), locale) else {
        return;
    };
    Paragraph::new(Line::from(Span::styled(
        text,
        Style::default()
            .fg(palette.gate_accent)
            .add_modifier(Modifier::BOLD),
    )))
    .style(Style::default().bg(palette.bg))
    .render(area, buf);
}

/// True for `Ctrl+O` (ignoring Windows `KeyEventKind::Release`).
/// `Ctrl+O` outranks every bottom-surface modal AND active reading.
pub fn is_page_switch_key(key: KeyEvent) -> bool {
    if matches!(key.kind, KeyEventKind::Release) {
        return false;
    }
    key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
        && matches!(key.code, KeyCode::Char('o' | 'O'))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BottomSurfaceDispatch {
    Ignored,
    PageSwitched(ShellPage),
    ReadingHandled,
    /// Workspace composer must refuse plain Enter while a decision is pending.
    ComposerEnterBlocked,
    PassToComposer,
    Yolo(TwoStageConfirmOutcome),
    Migration(TwoStageConfirmOutcome),
    Permission(PermissionPromptOutcome),
    Quality(QualityDecisionOutcome),
    Question(QuestionPromptOutcome),
    Gate(GatePromptOutcome),
    Rewind(RewindPickerOutcome),
    Branch(BranchPickerOutcome),
    Session(SessionPickerOutcome),
    Skill(SkillPickerOutcome),
    QualityRewrite(TwoStageConfirmOutcome),
    QualityPicker(QualityPickerOutcome),
    Model(ModelPickerOutcome),
}

pub struct DispatchContext<'a> {
    pub width: u16,
    pub bottom_height: u16,
    pub reading_height: u16,
    pub registry: Option<&'a ProviderRegistry>,
    pub palette: &'a ThemePalette,
}

/// Unified key dispatcher honoring strict precedence:
/// 1. Windows `KeyEventKind::Release` ignored.
/// 2. `Ctrl+O` page switch ALWAYS outranks active reading AND every modal.
/// 3. Shared `ReadingController` (`Tab`/`Shift+Tab` enter/exit, scroll while active).
/// 4. Active bottom-surface modal (or composer Enter guard when pending on Workspace).
pub fn dispatch_bottom_surface_key(
    key: KeyEvent,
    page: &mut ShellPage,
    state: &mut BottomSurfaceState,
    reader: &mut ReadingController,
    ctx: &DispatchContext<'_>,
) -> BottomSurfaceDispatch {
    if matches!(key.kind, KeyEventKind::Release) {
        return BottomSurfaceDispatch::Ignored;
    }

    // 1. Ctrl+O ALWAYS outranks reading and every bottom-surface modal.
    if is_page_switch_key(key) {
        *page = page.toggle();
        state.suppress_decision_panels = *page == ShellPage::Workspace;
        sync_reader_for_surface(state, *page, reader, ctx);
        return BottomSurfaceDispatch::PageSwitched(*page);
    }

    state.suppress_decision_panels = *page == ShellPage::Workspace;
    sync_reader_for_surface(state, *page, reader, ctx);

    // 2. Shared ReadingController owns Tab/Shift+Tab and all keys while active.
    if reader.handle_key(key) {
        return BottomSurfaceDispatch::ReadingHandled;
    }

    // 3. Active bottom-surface panel or Workspace pending-decision Enter guard.
    let kind = state.resolve_for_page(*page).kind();
    let cols = Some(usize::from(ctx.width.saturating_sub(8).max(8)));
    let dispatch = match kind {
        BottomSurfaceKind::Yolo => {
            let outcome = state
                .yolo
                .as_mut()
                .map_or(TwoStageConfirmOutcome::Ignored, |s| s.handle_key(key));
            BottomSurfaceDispatch::Yolo(outcome)
        }
        BottomSurfaceKind::SessionMigration => {
            let outcome = state
                .migration_review
                .as_mut()
                .map_or(TwoStageConfirmOutcome::Ignored, |s| s.handle_key(key));
            BottomSurfaceDispatch::Migration(outcome)
        }
        BottomSurfaceKind::Permission => {
            let outcome = state
                .permission
                .as_mut()
                .map_or(PermissionPromptOutcome::Ignored, |s| {
                    s.handle_key(key, cols)
                });
            BottomSurfaceDispatch::Permission(outcome)
        }
        BottomSurfaceKind::Quality => {
            let outcome = state
                .quality
                .as_mut()
                .map_or(QualityDecisionOutcome::Ignored, |s| s.handle_key(key));
            BottomSurfaceDispatch::Quality(outcome)
        }
        BottomSurfaceKind::Question => {
            let outcome = state
                .question
                .as_mut()
                .map_or(QuestionPromptOutcome::Ignored, |s| s.handle_key(key, cols));
            BottomSurfaceDispatch::Question(outcome)
        }
        BottomSurfaceKind::Gate => {
            let outcome = state
                .gate
                .as_mut()
                .map_or(GatePromptOutcome::Ignored, |s| s.handle_key(key, cols));
            BottomSurfaceDispatch::Gate(outcome)
        }
        BottomSurfaceKind::Rewind => {
            let outcome = state
                .rewind
                .as_mut()
                .map_or(RewindPickerOutcome::Ignored, |s| s.handle_key(key, cols));
            BottomSurfaceDispatch::Rewind(outcome)
        }
        BottomSurfaceKind::Branch => {
            let outcome = state
                .branch
                .as_mut()
                .map_or(BranchPickerOutcome::Ignored, |s| s.handle_key(key));
            BottomSurfaceDispatch::Branch(outcome)
        }
        BottomSurfaceKind::Session => {
            let outcome = state
                .session
                .as_mut()
                .map_or(SessionPickerOutcome::Ignored, |s| s.handle_key(key));
            BottomSurfaceDispatch::Session(outcome)
        }
        BottomSurfaceKind::SkillPicker => {
            let outcome = state
                .skill_picker
                .as_mut()
                .map_or(SkillPickerOutcome::Ignored, |s| s.handle_key(key));
            BottomSurfaceDispatch::Skill(outcome)
        }
        BottomSurfaceKind::QualityRewriteConfirm => {
            let outcome = state
                .quality_rewrite_confirm
                .as_mut()
                .map_or(TwoStageConfirmOutcome::Ignored, |s| s.handle_key(key));
            BottomSurfaceDispatch::QualityRewrite(outcome)
        }
        BottomSurfaceKind::QualityPicker => {
            let outcome = state
                .quality_picker
                .as_mut()
                .map_or(QualityPickerOutcome::Ignored, |s| {
                    s.handle_key(key, ctx.registry)
                });
            BottomSurfaceDispatch::QualityPicker(outcome)
        }
        BottomSurfaceKind::Model => {
            let outcome = match (state.model.as_mut(), ctx.registry) {
                (Some(model), Some(reg)) => model.handle_key(key, reg),
                _ => ModelPickerOutcome::Ignored,
            };
            BottomSurfaceDispatch::Model(outcome)
        }
        BottomSurfaceKind::Composer => {
            if composer_enter_blocked_by_pending_decision(state, *page)
                && matches!(key.code, KeyCode::Enter)
                && !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT)
            {
                BottomSurfaceDispatch::ComposerEnterBlocked
            } else {
                BottomSurfaceDispatch::PassToComposer
            }
        }
    };

    // Re-sync after modal mutation so `reader` reflects selection, stage, or
    // focus transitions immediately instead of lagging by one frame.
    sync_reader_for_surface(state, *page, reader, ctx);
    dispatch
}

/// Synchronize `ReadingController` with the current `BottomSurfaceState` and
/// active `ShellPage`. Preserves state for temporarily covered/suppressed live
/// owners and prunes closed kinds.
pub fn sync_reader_for_surface(
    state: &BottomSurfaceState,
    page: ShellPage,
    reader: &mut ReadingController,
    ctx: &DispatchContext<'_>,
) {
    let mode = state.resolve_for_page(page);
    // Reserve 1 row for the shared `"Tab read details"` hint when projecting
    // compact visibility, matching `src/tui/app.tsx` (`bottomHeight - 1`).
    let compact_panel_height = ctx.bottom_height.saturating_sub(1).max(1);
    let doc = project_reading_document(
        &mode,
        &ReadingProjectionOptions {
            width: ctx.width,
            height: compact_panel_height,
            registry: ctx.registry,
        },
    );
    let live = live_reading_kinds(state);
    reader.sync(doc, &live, ctx.width, ctx.reading_height, ctx.palette);
}

pub struct BottomSurfaceRenderContext<'a> {
    pub page: ShellPage,
    pub zone: PromptZone,
    pub reading_available: bool,
    pub registry: Option<&'a ProviderRegistry>,
    pub palette: &'a ThemePalette,
}

/// Render the active non-composer bottom surface into `area`.
/// Returns `true` when a modal/picker panel was rendered, or `false` when
/// `BottomSurfaceKind::Composer` owns the area.
pub fn render_bottom_surface(
    area: Rect,
    buf: &mut Buffer,
    state: &BottomSurfaceState,
    ctx: &BottomSurfaceRenderContext<'_>,
) -> bool {
    let mode = state.resolve_for_page(ctx.page);
    if matches!(mode, BottomSurfaceMode::Composer) {
        return false;
    }
    if area.width == 0 || area.height == 0 {
        return true;
    }

    let reserve_hint = ctx.reading_available && area.height > 3;
    let panel_area = if reserve_hint {
        Rect::new(area.x, area.y, area.width, area.height - 1)
    } else {
        area
    };

    match mode {
        BottomSurfaceMode::Yolo(s) => render_yolo_prompt(panel_area, buf, s, ctx.palette),
        BottomSurfaceMode::SessionMigration(s) => {
            render_migration_prompt(panel_area, buf, s, ctx.palette)
        }
        BottomSurfaceMode::Permission(s) => {
            render_permission_prompt(panel_area, buf, s, ctx.zone, ctx.palette)
        }
        BottomSurfaceMode::Quality(s) => {
            render_quality_decision_prompt(panel_area, buf, s, ctx.palette)
        }
        BottomSurfaceMode::Question(s) => {
            render_question_prompt(panel_area, buf, s, ctx.zone, ctx.palette)
        }
        BottomSurfaceMode::Gate(s) => render_gate_prompt(panel_area, buf, s, ctx.zone, ctx.palette),
        BottomSurfaceMode::Rewind(s) => render_rewind_picker(panel_area, buf, s, ctx.palette),
        BottomSurfaceMode::Branch(s) => render_branch_picker(panel_area, buf, s, ctx.palette),
        BottomSurfaceMode::Session(s) => render_session_picker(panel_area, buf, s, ctx.palette),
        BottomSurfaceMode::SkillPicker(s) => render_skill_picker(panel_area, buf, s, ctx.palette),
        BottomSurfaceMode::QualityRewriteConfirm(s) => {
            render_quality_rewrite_prompt(panel_area, buf, s, ctx.palette)
        }
        BottomSurfaceMode::QualityPicker(s) => {
            render_quality_picker(panel_area, buf, s, ctx.registry, ctx.palette)
        }
        BottomSurfaceMode::Model(s) => {
            render_model_picker(panel_area, buf, s, ctx.registry, ctx.palette)
        }
        BottomSurfaceMode::Composer => return false,
    }

    if reserve_hint {
        let hint_area = Rect::new(
            area.x.saturating_add(1),
            area.y.saturating_add(area.height - 1),
            area.width.saturating_sub(1),
            1,
        );
        let hint_text = if ctx.zone == PromptZone::Body {
            "Tab/Enter/Esc back"
        } else {
            "Tab read details"
        };
        Paragraph::new(Line::from(Span::styled(
            truncate_line(hint_text, usize::from(hint_area.width)),
            Style::default().fg(ctx.palette.gate_accent),
        )))
        .style(Style::default().bg(ctx.palette.bg))
        .render(hint_area, buf);
    }

    true
}
