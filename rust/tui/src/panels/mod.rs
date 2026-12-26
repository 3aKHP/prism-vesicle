//! Bottom-surface decision prompts, two-stage confirmations, pickers,
//! Workspace pending-decision strip, and modal/page-switch ownership.

pub mod bottom_surface;
pub mod decision_prompts;
pub mod pickers;

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Widget},
};

use crate::{
    commands::OptionItem,
    format::{display_width, pad_display_end, truncate_line},
    theme::ThemePalette,
};

pub use bottom_surface::{
    BottomSurfaceDispatch, BottomSurfaceKind, BottomSurfaceMode, BottomSurfaceRenderContext,
    BottomSurfaceState, DispatchContext, PendingDecisionKind, ShellPage,
    composer_enter_blocked_by_pending_decision, dispatch_bottom_surface_key, is_page_switch_key,
    live_reading_kinds, pending_decision_kind, pending_decision_strip, render_bottom_surface,
    render_pending_decision_strip, resolve_bottom_surface_mode, sync_reader_for_surface,
};
pub use decision_prompts::{
    ConfirmFocus, ConfirmStage, GATE_OPTIONS_ZONE_HINT, GateFocusTarget, GatePromptOutcome,
    GatePromptState, HOST_AUTHORITY_WARNING, HarnessIdentityRef, MIGRATION_STAGE_1_DESCRIPTION,
    MIGRATION_STAGE_2_DESCRIPTION, MigrationFindingSeverity, MigrationPreflightFinding,
    MigrationPreflightReport, MigrationPromptState, MigrationVerdict, PERMISSION_OPTIONS_ZONE_HINT,
    PERMISSION_PANEL_HEIGHT, PROMPT_BODY_ZONE_HINT, PermissionPromptKind, PermissionPromptOutcome,
    PermissionPromptState, PromptZone, QUALITY_REWRITE_STAGE_1_DESCRIPTION,
    QUALITY_REWRITE_STAGE_2_DESCRIPTION, QUESTION_TEXT_LINE_BUDGET, QualityDecisionOutcome,
    QualityDecisionPromptState, QualityDecisionReason, QualityDecisionRequest,
    QualityDecisionResolution, QualityDecisionTarget, QualityJudgeCandidate,
    QualityRewriteConfirmState, QuestionLayoutBudget, QuestionPromptOutcome, QuestionPromptState,
    SKILL_SCRIPT_AUTHORITY_WARNING, TwoStageConfirmOutcome, YOLO_STAGE_1_DESCRIPTION,
    YOLO_STAGE_2_DESCRIPTION, YoloPromptState, engine_switch_gate_request, gate_composer_is_active,
    gate_summary_line_budget, is_altgr_printable, permission_mode_label, process_shell_display,
    prompt_body_line, quality_decision_items, quality_decision_title, question_layout_budget,
    render_gate_prompt, render_gate_summary_text, render_migration_prompt,
    render_permission_prompt, render_quality_decision_prompt, render_quality_rewrite_prompt,
    render_question_prompt, render_yolo_prompt, sanitize_gate_label, wrap_gate_summary,
};
pub use pickers::{
    BranchBundleStatus, BranchConfirmKind, BranchConfirmOption, BranchPickerConfirm,
    BranchPickerOutcome, BranchPickerState, BranchRow, BranchTreeCandidate, BranchTreeFork,
    ModelPickerOutcome, ModelPickerState, ModelPickerStep, QualityPickerOutcome,
    QualityPickerState, QualityPickerStep, RewindDiffStats, RewindPickerOutcome, RewindPickerState,
    RewindPoint, RewindRestoreOption, SessionPendingEngineSwitch, SessionPendingGate,
    SessionPendingPermission, SessionPendingQuality, SessionPendingQuestion, SessionPickerOutcome,
    SessionPickerState, SessionSummary, SkillCatalogItem, SkillPickerOutcome, SkillPickerState,
    active_path_expansion_keys, branch_confirm_options, flatten_branch_rows, render_branch_picker,
    render_model_picker, render_quality_picker, render_rewind_picker, render_session_picker,
    render_skill_picker, rewind_point_line, rewind_restore_options, session_picker_line,
};

const OPTION_LABEL_COLUMN: usize = 22;

pub(crate) fn format_option_picker_row(
    item: &OptionItem,
    is_selected: bool,
    content_width: usize,
    palette: &ThemePalette,
) -> Line<'static> {
    let label = truncate_line(&item.label, OPTION_LABEL_COLUMN);
    let padded = pad_display_end(&label, OPTION_LABEL_COLUMN);
    let detail_budget = content_width.saturating_sub(OPTION_LABEL_COLUMN + 1).max(8);
    let detail = item
        .detail
        .as_deref()
        .map(|d| truncate_line(d, detail_budget))
        .unwrap_or_default();

    let marker_style = Style::default()
        .fg(palette.brand)
        .add_modifier(if is_selected {
            Modifier::BOLD
        } else {
            Modifier::empty()
        });
    let label_style = Style::default()
        .fg(if is_selected {
            palette.text_primary
        } else {
            palette.text_secondary
        })
        .add_modifier(if is_selected {
            Modifier::BOLD
        } else {
            Modifier::empty()
        });
    let detail_style = Style::default().fg(if is_selected {
        palette.text_secondary
    } else {
        palette.text_dim
    });

    Line::from(vec![
        Span::styled(if is_selected { ">" } else { " " }, marker_style),
        Span::styled(padded, label_style),
        Span::styled(detail, detail_style),
    ])
}

/// Shared Ratatui bordered option-picker renderer matching `OptionPicker.tsx`.
pub fn render_option_picker_rows(
    area: Rect,
    buf: &mut Buffer,
    title: &str,
    items: &[OptionItem],
    selected: usize,
    hint: Option<&str>,
    palette: &ThemePalette,
) {
    if area.width < 4 || area.height < 3 {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.panel_border))
        .style(Style::default().bg(palette.bg));
    let inner = block.inner(area);
    block.render(area, buf);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let content_width = usize::from(inner.width).saturating_sub(2).max(8);
    let hint_width = hint.map(|h| display_width(h) + 2).unwrap_or(0);
    let title_budget = content_width.saturating_sub(hint_width).max(8);

    let mut header_spans = vec![Span::styled(
        truncate_line(title, title_budget),
        Style::default()
            .fg(palette.brand)
            .add_modifier(Modifier::BOLD),
    )];
    if let Some(hint_text) = hint {
        header_spans.push(Span::styled(
            format!("  {hint_text}"),
            Style::default().fg(palette.text_dim),
        ));
    }
    let mut lines = vec![Line::from(header_spans)];

    let max_rows = usize::from(inner.height).saturating_sub(1).max(1);
    let safe_selected = if items.is_empty() {
        0
    } else {
        selected.min(items.len() - 1)
    };
    let start = pickers::visible_window_start(items.len(), safe_selected, max_rows);
    for (offset, item) in items.iter().skip(start).take(max_rows).enumerate() {
        let idx = start + offset;
        lines.push(format_option_picker_row(
            item,
            idx == safe_selected,
            content_width,
            palette,
        ));
    }

    decision_prompts::render_padded_lines(inner, buf, lines, palette);
}
