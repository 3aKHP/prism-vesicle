//! Mid-turn decision prompts and two-stage confirmation panels.
//!
//! Covers:
//! - `PermissionPromptState` (shell/skill/MCP/child-agent metadata; Allow has no
//!   note; Reject always shows its inline note composer)
//! - `GatePromptState` (workflow stop gate & `request_engine_switch`; plain
//!   typing/paste on focused Confirm auto-arms its note; Reject keeps always-on note)
//! - `QuestionPromptState` (`ask_user_question` single-select + freeform composer,
//!   3-row wrapped question text budget)
//! - `QualityDecisionPromptState` (retry/accept/stop with findings summary)
//! - `YoloPromptState` & `QualityRewriteConfirmState` (red two-stage `1 | 2` confirms)
//! - `MigrationPromptState` (preflight summary, blocking vs warning findings,
//!   two-stage red confirm with blocking refusal)

use chrono::Utc;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Widget},
};
use vesicle_agent_loop::interactions::{
    EngineSwitchRequest, GateDecision, GateOption, GateRequest, GateResolution, QuestionOptionKind,
    UserQuestionAnswer, UserQuestionOption, UserQuestionRequest,
};
use vesicle_permissions::{
    PermissionClass, PermissionMode, PermissionRequest, PermissionResolution, ProcessExecutionPlan,
};

use crate::{
    commands::OptionItem,
    composer::{ComposerAction, ComposerState},
    format::{
        body_read_affordance, body_scroll_indicator, display_width, prompt_body_window,
        truncate_line, visible_display_lines, wrap_display_lines,
    },
    theme::ThemePalette,
};

use super::render_option_picker_rows;

/// Presentation focus for compact decision prompts; the shared reading
/// controller owns reading input when active.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PromptZone {
    #[default]
    Options,
    Body,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GateFocusTarget {
    #[default]
    Confirm,
    ConfirmSummary,
    Reject,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConfirmFocus {
    #[default]
    Confirm,
    Reject,
}

impl ConfirmFocus {
    pub const fn toggle(self) -> Self {
        match self {
            Self::Confirm => Self::Reject,
            Self::Reject => Self::Confirm,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConfirmStage {
    #[default]
    Stage1,
    Stage2,
}

impl ConfirmStage {
    pub const fn number(self) -> u8 {
        match self {
            Self::Stage1 => 1,
            Self::Stage2 => 2,
        }
    }
}

pub const GATE_OPTIONS_ZONE_HINT: &str =
    "↑/↓ navigate · type to note · Enter select · Tab read · Esc cancel";
pub const PERMISSION_OPTIONS_ZONE_HINT: &str = "↑/↓ choose · Enter confirm · Tab read · Esc reject";
pub const PROMPT_BODY_ZONE_HINT: &str = "↑/↓ scroll · Home/End top/bottom · Tab back";
pub const HOST_AUTHORITY_WARNING: &str = "This command may access project-external files and the network with your host-user authority. Its file changes are not guaranteed to rewind.";
pub const SKILL_SCRIPT_AUTHORITY_WARNING: &str = "This selected Skill script uses structured arguments but may access files and the network with your host-user authority. Its file changes are not guaranteed to rewind.";
pub const QUESTION_TEXT_LINE_BUDGET: usize = 3;
pub const PERMISSION_PANEL_HEIGHT: u16 = 14;

pub const YOLO_STAGE_1_DESCRIPTION: &str = "YOLO automatically approves every model-visible tool, including shell_exec when enabled and all MCP tools.";
pub const YOLO_STAGE_2_DESCRIPTION: &str = "Shell commands may access project-external files and the network. MCP and SubAgents may cause external side effects. Rewind cannot guarantee recovery.";

pub const QUALITY_REWRITE_STAGE_1_DESCRIPTION: &str = "Eligible narrative prose is sent to this Judge in an additional provider request, on top of the deterministic quality guard.";
pub const QUALITY_REWRITE_STAGE_2_DESCRIPTION: &str = "Judge findings may request up to two original-Engine revisions of the same target. This is experimental and not calibrated production policy.";

pub const MIGRATION_STAGE_1_DESCRIPTION: &str = "The session was recorded under a different verified Harness baseline. Review the findings before migrating.";
pub const MIGRATION_STAGE_2_DESCRIPTION: &str = "The session file will be archived and rebound to the new baseline. History keeps its original records.";

const BODY_ZONE_GUTTER: &str = "▌";
const BODY_ZONE_RAIL: &str = "▏";
const DEFAULT_CONFIRM_LABEL: &str = "Confirm - proceed to next phase";
const DEFAULT_REJECT_LABEL: &str = "Reject - discuss or request changes";
const MIN_SUMMARY_WIDTH: usize = 32;

pub fn is_up_key(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Up)
        || (key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Char('p' | 'P')))
}

pub fn is_down_key(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Down)
        || (key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Char('n' | 'N')))
}

/// Windows reports AltGr-produced characters (such as `@`, `\`, `{`, `}`, `|`,
/// `~`) with `CONTROL | ALT` modifiers. Treat non-control, non-ASCII-alphabetic
/// characters under `CONTROL | ALT` as printable text so shortcuts like
/// `Ctrl+Alt+S` remain shortcuts while AltGr typing works in prompt notes.
pub fn is_altgr_printable(key: KeyEvent) -> bool {
    if matches!(key.kind, KeyEventKind::Release) {
        return false;
    }
    key.modifiers
        .contains(KeyModifiers::CONTROL | KeyModifiers::ALT)
        && matches!(key.code, KeyCode::Char(ch) if !ch.is_control() && !ch.is_ascii_alphabetic())
}

pub fn is_plain_printable_key(key: KeyEvent) -> bool {
    if matches!(key.kind, KeyEventKind::Release) {
        return false;
    }
    if is_altgr_printable(key) {
        return true;
    }
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return false;
    }
    matches!(key.code, KeyCode::Char(ch) if !ch.is_control())
}

pub(crate) fn normalize_composer_key(mut key: KeyEvent) -> KeyEvent {
    if is_altgr_printable(key) {
        key.modifiers
            .remove(KeyModifiers::CONTROL | KeyModifiers::ALT);
    }
    key
}

pub fn is_tab_key(key: KeyEvent) -> bool {
    !key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        && matches!(key.code, KeyCode::Tab | KeyCode::BackTab)
}

pub fn prompt_body_line(
    line: &str,
    zone: PromptZone,
    fg: Color,
    palette: &ThemePalette,
) -> Line<'static> {
    let in_body = zone == PromptZone::Body;
    let rail = if in_body {
        BODY_ZONE_GUTTER
    } else {
        BODY_ZONE_RAIL
    };
    let rail_color = if in_body {
        palette.brand
    } else {
        palette.text_dim
    };
    let content = if line.is_empty() { " " } else { line };
    Line::from(vec![
        Span::styled(rail, Style::default().fg(rail_color)),
        Span::styled(content.to_owned(), Style::default().fg(fg)),
    ])
}

pub fn process_shell_display(plan: &ProcessExecutionPlan) -> String {
    if plan.shell.is_empty() {
        "shell".to_owned()
    } else {
        plan.shell.clone()
    }
}

pub fn permission_mode_label(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Manual => "MANUAL",
        PermissionMode::Inertia => "INERTIA",
        PermissionMode::Momentum => "MOMENTUM",
        PermissionMode::Yolo => "YOLO",
    }
}

// ---------------------------------------------------------------------------
// PermissionPromptState
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionPromptKind {
    HostCommand,
    SkillScript,
    Mcp,
    ChildAgent,
    Default,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionPromptOutcome {
    Ignored,
    Handled,
    Submitted(PermissionResolution),
}

#[derive(Clone, Debug, PartialEq)]
pub struct PermissionPromptState {
    pub request: PermissionRequest,
    pub focused: GateFocusTarget,
    pub feedback: ComposerState,
    pub busy: bool,
}

impl PermissionPromptState {
    pub fn new(request: PermissionRequest) -> Self {
        Self {
            request,
            focused: GateFocusTarget::Confirm,
            feedback: ComposerState::new(),
            busy: false,
        }
    }

    pub fn is_child_agent(&self) -> bool {
        self.request.agent.is_some()
    }

    pub fn kind(&self) -> PermissionPromptKind {
        if self.request.permission_class == PermissionClass::ArbitraryExec {
            PermissionPromptKind::HostCommand
        } else if self.request.permission_class == PermissionClass::SkillExec {
            PermissionPromptKind::SkillScript
        } else if self.is_child_agent() {
            PermissionPromptKind::ChildAgent
        } else if self.request.tool_name.starts_with("mcp__")
            || self.request.tool_name.contains(':')
        {
            PermissionPromptKind::Mcp
        } else {
            PermissionPromptKind::Default
        }
    }

    pub fn formatted_detail(&self) -> String {
        if let Some(plan) = &self.request.execution_plan {
            return plan.command.clone();
        }
        let raw = if self.request.arguments.is_empty() {
            "{}"
        } else {
            &self.request.arguments
        };
        serde_json::from_str::<serde_json::Value>(raw)
            .and_then(|value| serde_json::to_string_pretty(&value))
            .unwrap_or_else(|_| self.request.arguments.clone())
    }

    pub fn metadata_line(&self) -> String {
        let mut line = format!(
            "{} · mode {} · cwd .",
            self.request.tool_name,
            permission_mode_label(self.request.mode),
        );
        if let Some(agent) = &self.request.agent {
            line.push_str(&format!(" · agent {}", agent.handle));
        }
        if let Some(plan) = &self.request.execution_plan {
            if plan.run_in_background {
                line.push_str(" · background");
            }
            line.push_str(&format!(" · {}", process_shell_display(plan)));
        }
        line
    }

    pub fn authority_warning(&self) -> Option<&'static str> {
        match self.request.permission_class {
            PermissionClass::ArbitraryExec => Some(HOST_AUTHORITY_WARNING),
            PermissionClass::SkillExec => Some(SKILL_SCRIPT_AUTHORITY_WARNING),
            _ => None,
        }
    }

    pub fn is_reading_enabled(&self) -> bool {
        !self.busy || self.is_child_agent()
    }

    pub fn handle_key(&mut self, key: KeyEvent, columns: Option<usize>) -> PermissionPromptOutcome {
        if matches!(key.kind, KeyEventKind::Release) {
            return PermissionPromptOutcome::Ignored;
        }
        if self.busy && !self.is_child_agent() {
            return PermissionPromptOutcome::Ignored;
        }
        if is_tab_key(key) {
            return PermissionPromptOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Esc) {
            self.feedback.clear();
            self.focused = GateFocusTarget::Reject;
            return PermissionPromptOutcome::Handled;
        }

        if self.focused == GateFocusTarget::Reject {
            let outcome = self
                .feedback
                .apply_key(normalize_composer_key(key), columns);
            if outcome.handled {
                if let Some(action) = outcome.action {
                    match action {
                        ComposerAction::Submit { value, .. } => {
                            return PermissionPromptOutcome::Submitted(
                                self.build_resolution(&value),
                            );
                        }
                        ComposerAction::HistoryUp | ComposerAction::HistoryDown => {
                            self.focused = GateFocusTarget::Confirm;
                        }
                        ComposerAction::PasteImageRequested => {}
                    }
                }
                return PermissionPromptOutcome::Handled;
            }
            if is_up_key(key) || is_down_key(key) {
                self.focused = GateFocusTarget::Confirm;
                return PermissionPromptOutcome::Handled;
            }
            return PermissionPromptOutcome::Ignored;
        }

        // Focused on Allow once: NO note surface; plain typing is swallowed so
        // no invisible text can later ride along on Reject.
        if is_up_key(key) || is_down_key(key) {
            self.focused = GateFocusTarget::Reject;
            return PermissionPromptOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Enter) {
            return PermissionPromptOutcome::Submitted(self.build_resolution(""));
        }
        if is_plain_printable_key(key) {
            return PermissionPromptOutcome::Handled;
        }
        PermissionPromptOutcome::Ignored
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        if self.busy && !self.is_child_agent() {
            return false;
        }
        if self.focused == GateFocusTarget::Reject {
            self.feedback.paste_text(text);
        }
        // On Allow once, swallow paste without modifying feedback.
        true
    }

    fn build_resolution(&self, feedback_text: &str) -> PermissionResolution {
        let resolved_at = Utc::now().to_rfc3339();
        if self.focused == GateFocusTarget::Confirm {
            PermissionResolution::AllowOnce { resolved_at }
        } else {
            let trimmed = feedback_text.trim();
            PermissionResolution::Reject {
                feedback: (!trimmed.is_empty()).then(|| trimmed.to_owned()),
                resolved_at,
            }
        }
    }
}

pub fn render_permission_prompt(
    area: Rect,
    buf: &mut Buffer,
    state: &PermissionPromptState,
    zone: PromptZone,
    palette: &ThemePalette,
) {
    if area.width < 4 || area.height < 3 {
        return;
    }
    let kind = state.kind();
    let border_color = if kind == PermissionPromptKind::HostCommand {
        palette.error
    } else {
        palette.gate_border
    };
    let title_color = if kind == PermissionPromptKind::HostCommand {
        palette.error
    } else {
        palette.gate_accent
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .style(Style::default().bg(palette.bg));
    let inner = block.inner(area);
    block.render(area, buf);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let content_width = usize::from(inner.width).saturating_sub(2).max(8);
    let title_full = match kind {
        PermissionPromptKind::HostCommand => "Permission required · HOST COMMAND",
        PermissionPromptKind::SkillScript => "Permission required · SKILL SCRIPT",
        PermissionPromptKind::Mcp => "Permission required · MCP",
        PermissionPromptKind::ChildAgent => "Permission required · CHILD AGENT",
        PermissionPromptKind::Default => "Permission required",
    };
    let title_short = match kind {
        PermissionPromptKind::HostCommand => "Permission · HOST COMMAND",
        PermissionPromptKind::SkillScript => "Permission · SKILL SCRIPT",
        PermissionPromptKind::Mcp => "Permission · MCP",
        PermissionPromptKind::ChildAgent => "Permission · CHILD AGENT",
        PermissionPromptKind::Default => "Permission",
    };
    let title = if display_width(title_full) <= content_width {
        title_full
    } else {
        title_short
    };

    let has_interpreter = state
        .request
        .execution_plan
        .as_ref()
        .is_some_and(|plan| !plan.executable_path.is_empty());
    let reject_composer_rows: usize = if state.focused == GateFocusTarget::Reject {
        2
    } else {
        0
    };
    let fixed_rows = 5 + usize::from(has_interpreter) + reject_composer_rows;
    let flexible_budget = usize::from(inner.height).saturating_sub(fixed_rows).max(1);

    let warning_lines = match state.authority_warning() {
        Some(warning) if flexible_budget > 1 => {
            visible_display_lines(warning, content_width, flexible_budget - 1)
        }
        _ => Vec::new(),
    };
    let detail_budget = flexible_budget.saturating_sub(warning_lines.len()).max(1);
    let detail_window = prompt_body_window(
        wrap_display_lines(
            &state.formatted_detail(),
            content_width.saturating_sub(1).max(8),
        ),
        detail_budget,
        0,
    );

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(Span::styled(
        truncate_line(title, content_width),
        Style::default()
            .fg(title_color)
            .add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(Span::styled(
        truncate_line(&state.metadata_line(), content_width),
        Style::default().fg(palette.text_dim),
    )));
    if let Some(plan) = &state.request.execution_plan
        && !plan.executable_path.is_empty()
    {
        lines.push(Line::from(Span::styled(
            truncate_line(
                &format!("Interpreter: {}", plan.executable_path),
                content_width,
            ),
            Style::default().fg(palette.text_dim),
        )));
    }
    for warn_line in warning_lines {
        lines.push(Line::from(Span::styled(
            warn_line,
            Style::default().fg(title_color),
        )));
    }
    for body_line in &detail_window.lines[detail_window.start..detail_window.end] {
        lines.push(prompt_body_line(
            body_line,
            zone,
            palette.text_primary,
            palette,
        ));
    }
    if detail_window.show_indicator {
        let ind = if zone == PromptZone::Body {
            body_scroll_indicator(
                detail_window.start,
                detail_window.start + detail_window.visible,
                detail_window.lines.len(),
                content_width,
            )
        } else {
            body_read_affordance(
                detail_window
                    .lines
                    .len()
                    .saturating_sub(detail_window.visible),
                content_width,
            )
        };
        let fg = if zone == PromptZone::Body {
            palette.text_primary
        } else {
            palette.gate_accent
        };
        lines.push(prompt_body_line(&ind, zone, fg, palette));
    }

    let allow_focused = state.focused == GateFocusTarget::Confirm;
    let reject_focused = state.focused == GateFocusTarget::Reject;
    lines.push(Line::from(Span::styled(
        format!("{} Allow once", if allow_focused { "›" } else { " " }),
        Style::default()
            .fg(if allow_focused {
                palette.success
            } else {
                palette.text_dim
            })
            .add_modifier(if allow_focused {
                Modifier::BOLD
            } else {
                Modifier::empty()
            }),
    )));
    lines.push(Line::from(Span::styled(
        format!("{} Reject", if reject_focused { "›" } else { " " }),
        Style::default()
            .fg(if reject_focused {
                palette.error
            } else {
                palette.text_dim
            })
            .add_modifier(if reject_focused {
                Modifier::BOLD
            } else {
                Modifier::empty()
            }),
    )));
    if reject_focused {
        lines.push(render_inline_feedback_line(
            &state.feedback,
            "Optional feedback for the model",
            content_width,
            zone != PromptZone::Body,
            palette,
        ));
    }
    let hint = if zone == PromptZone::Body {
        PROMPT_BODY_ZONE_HINT
    } else if display_width(PERMISSION_OPTIONS_ZONE_HINT) <= content_width {
        PERMISSION_OPTIONS_ZONE_HINT
    } else {
        "Enter · Tab read · Esc reject"
    };
    lines.push(Line::from(Span::styled(
        truncate_line(hint, content_width),
        Style::default().fg(palette.text_dim),
    )));

    render_padded_lines(inner, buf, lines, palette);
}

// ---------------------------------------------------------------------------
// GatePromptState (workflow stop gate & request_engine_switch)
// ---------------------------------------------------------------------------

pub fn gate_composer_is_active(
    focused: GateFocusTarget,
    feedback_mode: Option<GateFocusTarget>,
) -> bool {
    focused == GateFocusTarget::Reject || feedback_mode.is_some()
}

pub fn gate_summary_line_budget(
    max_lines: usize,
    composer_active: bool,
    extra_option_rows: usize,
) -> usize {
    max_lines
        .saturating_sub(usize::from(composer_active))
        .saturating_sub(extra_option_rows)
        .max(1)
}

pub fn engine_switch_gate_request(
    current_engine: &str,
    request: &EngineSwitchRequest,
) -> GateRequest {
    let mut lines = vec![
        format!("Current Engine: {current_engine}"),
        format!("Target Engine: {}", request.target_engine),
        String::new(),
        format!("Reason: {}", request.reason),
        String::new(),
        format!("Handoff Summary: {}", request.handoff_summary),
    ];
    if let Some(next) = &request.recommended_next_action {
        lines.push(String::new());
        lines.push(format!("Recommended Next Action: {next}"));
    }
    GateRequest {
        gate: "engine-switch".to_owned(),
        summary: lines.join("\n"),
        options: Some(vec![
            GateOption {
                label: format!("Confirm - switch to {}", request.target_engine),
                decision: GateDecision::Confirm,
                extra: Default::default(),
            },
            GateOption {
                label: format!("Reject - stay on {current_engine} and discuss"),
                decision: GateDecision::Reject,
                extra: Default::default(),
            },
        ]),
    }
}

pub fn sanitize_gate_label(value: &str) -> String {
    let stripped = crate::reading::reading_text(value);
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn render_gate_summary_text(value: &str) -> String {
    let mut out_lines = Vec::new();
    for line in value.replace("\r\n", "\n").replace('\r', "\n").split('\n') {
        let trimmed_lead = line.trim_start_matches(' ');
        let lead_spaces = line.len() - trimmed_lead.len();
        let after_heading = if lead_spaces <= 3 {
            let hashes = trimmed_lead.bytes().take_while(|&b| b == b'#').count();
            if (1..=6).contains(&hashes) {
                let rest = &trimmed_lead[hashes..];
                if let Some(stripped) = rest.strip_prefix(' ') {
                    stripped.trim_start_matches(' ')
                } else {
                    line
                }
            } else {
                line
            }
        } else {
            line
        };
        let cleaned = strip_inline_delim(
            &strip_inline_delim(&strip_inline_delim(after_heading, "**"), "__"),
            "`",
        );
        out_lines.push(cleaned);
    }
    out_lines.join("\n")
}

fn strip_inline_delim(input: &str, delim: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(delim) {
        out.push_str(&rest[..start]);
        let after = &rest[start + delim.len()..];
        if let Some(end) = after.find(delim)
            && end > 0
        {
            out.push_str(&after[..end]);
            rest = &after[end + delim.len()..];
        } else {
            out.push_str(delim);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

pub fn wrap_gate_summary(value: &str, max_width: usize) -> Vec<String> {
    let width = max_width.max(1);
    let mut lines = Vec::new();
    for raw_line in value.replace("\r\n", "\n").replace('\r', "\n").split('\n') {
        if raw_line.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        for ch in raw_line.chars() {
            let mut next = current.clone();
            next.push(ch);
            if !current.is_empty() && display_width(&next) > width {
                lines.push(current);
                current = ch.to_string().trim_start().to_owned();
            } else {
                current = next;
            }
        }
        lines.push(current);
    }
    if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    }
}

#[derive(Clone, Debug)]
pub enum GatePromptOutcome {
    Ignored,
    Handled,
    Submitted {
        resolution: GateResolution,
        summarize_context: bool,
    },
}

impl PartialEq for GatePromptOutcome {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Ignored, Self::Ignored) | (Self::Handled, Self::Handled) => true,
            (
                Self::Submitted {
                    resolution: a,
                    summarize_context: sa,
                },
                Self::Submitted {
                    resolution: b,
                    summarize_context: sb,
                },
            ) => a.decision == b.decision && a.feedback == b.feedback && sa == sb,
            _ => false,
        }
    }
}

impl Eq for GatePromptOutcome {}

#[derive(Clone, Debug)]
pub struct GatePromptState {
    pub gate: GateRequest,
    pub engine_switch_pending: bool,
    pub focused: GateFocusTarget,
    pub feedback_mode: Option<GateFocusTarget>,
    pub feedback: ComposerState,
    pub busy: bool,
}

impl GatePromptState {
    pub fn new(gate: GateRequest) -> Self {
        Self {
            gate,
            engine_switch_pending: false,
            focused: GateFocusTarget::Confirm,
            feedback_mode: None,
            feedback: ComposerState::new(),
            busy: false,
        }
    }

    pub fn for_engine_switch(current_engine: &str, request: &EngineSwitchRequest) -> Self {
        Self {
            gate: engine_switch_gate_request(current_engine, request),
            engine_switch_pending: true,
            focused: GateFocusTarget::Confirm,
            feedback_mode: None,
            feedback: ComposerState::new(),
            busy: false,
        }
    }

    pub fn focus_order(&self) -> &'static [GateFocusTarget] {
        if self.engine_switch_pending {
            &[
                GateFocusTarget::Confirm,
                GateFocusTarget::ConfirmSummary,
                GateFocusTarget::Reject,
            ]
        } else {
            &[GateFocusTarget::Confirm, GateFocusTarget::Reject]
        }
    }

    pub fn composer_is_active(&self) -> bool {
        gate_composer_is_active(self.focused, self.feedback_mode)
    }

    pub fn handle_key(&mut self, key: KeyEvent, columns: Option<usize>) -> GatePromptOutcome {
        if matches!(key.kind, KeyEventKind::Release) {
            return GatePromptOutcome::Ignored;
        }
        if self.busy {
            return GatePromptOutcome::Ignored;
        }
        if is_tab_key(key) {
            return GatePromptOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Esc) {
            self.feedback_mode = None;
            self.feedback.clear();
            self.focused = GateFocusTarget::Reject;
            return GatePromptOutcome::Handled;
        }

        let composer_active = self.composer_is_active();
        let type_to_note = !composer_active
            && self.focused == GateFocusTarget::Confirm
            && is_plain_printable_key(key);

        if composer_active || type_to_note {
            if type_to_note {
                self.feedback_mode = Some(GateFocusTarget::Confirm);
            }
            let outcome = self
                .feedback
                .apply_key(normalize_composer_key(key), columns);
            if outcome.handled {
                if let Some(action) = outcome.action {
                    match action {
                        ComposerAction::Submit { value, .. } => {
                            return GatePromptOutcome::Submitted {
                                resolution: self.build_resolution(&value),
                                summarize_context: self.focused == GateFocusTarget::ConfirmSummary,
                            };
                        }
                        ComposerAction::HistoryUp => self.move_focus(-1),
                        ComposerAction::HistoryDown => self.move_focus(1),
                        ComposerAction::PasteImageRequested => {}
                    }
                }
                return GatePromptOutcome::Handled;
            }
        }

        if is_up_key(key) {
            self.move_focus(-1);
            return GatePromptOutcome::Handled;
        }
        if is_down_key(key) {
            self.move_focus(1);
            return GatePromptOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Enter) {
            let value = self.feedback.value.clone();
            return GatePromptOutcome::Submitted {
                resolution: self.build_resolution(&value),
                summarize_context: self.focused == GateFocusTarget::ConfirmSummary,
            };
        }
        GatePromptOutcome::Ignored
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        if self.busy {
            return false;
        }
        if !self.composer_is_active() {
            if self.focused != GateFocusTarget::Confirm {
                return true;
            }
            self.feedback_mode = Some(GateFocusTarget::Confirm);
        }
        self.feedback.paste_text(text);
        true
    }

    fn move_focus(&mut self, delta: isize) {
        let order = self.focus_order();
        let idx = order
            .iter()
            .position(|&item| item == self.focused)
            .unwrap_or(0) as isize;
        let next = (idx + delta).rem_euclid(order.len() as isize) as usize;
        self.focused = order[next];
    }

    fn build_resolution(&self, feedback_text: &str) -> GateResolution {
        let trimmed = feedback_text.trim();
        let feedback = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        let decision = match self.focused {
            GateFocusTarget::Confirm | GateFocusTarget::ConfirmSummary => GateDecision::Confirm,
            GateFocusTarget::Reject => GateDecision::Reject,
        };
        GateResolution { decision, feedback }
    }

    fn label_for(&self, decision: GateDecision, fallback: &str) -> String {
        self.gate
            .options
            .as_ref()
            .and_then(|opts| opts.iter().find(|opt| opt.decision == decision))
            .map(|opt| sanitize_gate_label(&opt.label))
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| fallback.to_owned())
    }
}

pub fn render_gate_prompt(
    area: Rect,
    buf: &mut Buffer,
    state: &GatePromptState,
    zone: PromptZone,
    palette: &ThemePalette,
) {
    if area.width < 4 || area.height < 3 {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.gate_border))
        .style(Style::default().bg(palette.bg));
    let inner = block.inner(area);
    block.render(area, buf);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let content_width = usize::from(inner.width).saturating_sub(2).max(8);
    let summary_wrap_width = content_width.saturating_sub(1).max(MIN_SUMMARY_WIDTH - 1);
    let max_summary_lines = gate_summary_line_budget(
        usize::from(inner.height).saturating_sub(4).max(1),
        state.composer_is_active(),
        usize::from(state.engine_switch_pending),
    );
    let summary_window = prompt_body_window(
        wrap_gate_summary(
            &render_gate_summary_text(&state.gate.summary),
            summary_wrap_width,
        ),
        max_summary_lines,
        0,
    );

    let confirm_label = state.label_for(GateDecision::Confirm, DEFAULT_CONFIRM_LABEL);
    let reject_label = state.label_for(GateDecision::Reject, DEFAULT_REJECT_LABEL);

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled("◆ ", Style::default().fg(palette.gate_accent)),
        Span::styled(
            truncate_line(
                &format!("Stop Gate: {}", state.gate.gate),
                content_width.saturating_sub(2).max(8),
            ),
            Style::default()
                .fg(palette.gate_accent)
                .add_modifier(Modifier::BOLD),
        ),
    ]));

    for line in &summary_window.lines[summary_window.start..summary_window.end] {
        lines.push(prompt_body_line(line, zone, palette.text_primary, palette));
    }
    if summary_window.show_indicator {
        let ind = if zone == PromptZone::Body {
            body_scroll_indicator(
                summary_window.start,
                summary_window.start + summary_window.visible,
                summary_window.lines.len(),
                content_width,
            )
        } else {
            body_read_affordance(
                summary_window
                    .lines
                    .len()
                    .saturating_sub(summary_window.visible),
                content_width,
            )
        };
        let fg = if zone == PromptZone::Body {
            palette.text_primary
        } else {
            palette.gate_accent
        };
        lines.push(prompt_body_line(&ind, zone, fg, palette));
    }

    lines.push(gate_option_row(
        1,
        &confirm_label,
        state.focused == GateFocusTarget::Confirm,
        content_width,
        palette,
    ));
    if state.feedback_mode == Some(GateFocusTarget::Confirm) {
        lines.push(render_inline_feedback_line(
            &state.feedback,
            "optional note: proceed, but also ...",
            content_width,
            zone != PromptZone::Body,
            palette,
        ));
    }
    if state.engine_switch_pending {
        lines.push(gate_option_row(
            2,
            "Confirm with summary - compact context first",
            state.focused == GateFocusTarget::ConfirmSummary,
            content_width,
            palette,
        ));
    }
    let reject_index = if state.engine_switch_pending { 3 } else { 2 };
    lines.push(gate_option_row(
        reject_index,
        &reject_label,
        state.focused == GateFocusTarget::Reject,
        content_width,
        palette,
    ));
    if state.focused == GateFocusTarget::Reject {
        lines.push(render_inline_feedback_line(
            &state.feedback,
            "optional: what should change?",
            content_width,
            zone != PromptZone::Body,
            palette,
        ));
    }

    let hint = if zone == PromptZone::Body {
        PROMPT_BODY_ZONE_HINT
    } else {
        GATE_OPTIONS_ZONE_HINT
    };
    lines.push(Line::from(Span::styled(
        truncate_line(hint, content_width),
        Style::default().fg(palette.text_dim),
    )));

    render_padded_lines(inner, buf, lines, palette);
}

fn gate_option_row(
    index: usize,
    label: &str,
    focused: bool,
    width: usize,
    palette: &ThemePalette,
) -> Line<'static> {
    let prefix = if focused { ">" } else { " " };
    let text = truncate_line(&format!("{prefix}{index}. {label}"), width);
    let style = if focused {
        Style::default()
            .fg(palette.text_primary)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.text_secondary)
    };
    Line::from(Span::styled(text, style))
}

// ---------------------------------------------------------------------------
// QuestionPromptState
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum QuestionPromptOutcome {
    Ignored,
    Handled,
    Status(String),
    Submitted(UserQuestionAnswer),
}

impl PartialEq for QuestionPromptOutcome {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Ignored, Self::Ignored) | (Self::Handled, Self::Handled) => true,
            (Self::Status(a), Self::Status(b)) => a == b,
            (Self::Submitted(a), Self::Submitted(b)) => {
                a.selected_index == b.selected_index && a.freeform_text == b.freeform_text
            }
            _ => false,
        }
    }
}

impl Eq for QuestionPromptOutcome {}

#[derive(Clone, Debug)]
pub struct QuestionPromptState {
    pub request: UserQuestionRequest,
    pub selected: usize,
    pub freeform: ComposerState,
    pub busy: bool,
}

impl QuestionPromptState {
    pub fn new(request: UserQuestionRequest) -> Self {
        Self {
            request,
            selected: 0,
            freeform: ComposerState::new(),
            busy: false,
        }
    }

    pub fn selected_option(&self) -> Option<&UserQuestionOption> {
        self.request.options.get(self.selected)
    }

    pub fn composer_is_active(&self) -> bool {
        self.selected_option()
            .is_some_and(|opt| opt.kind == QuestionOptionKind::Freeform)
    }

    pub fn min_panel_height(&self) -> u16 {
        let composer_rows = if self.composer_is_active() { 2 } else { 0 };
        (self.request.options.len() + 4 + composer_rows + QUESTION_TEXT_LINE_BUDGET - 1) as u16
    }

    pub fn handle_key(&mut self, key: KeyEvent, columns: Option<usize>) -> QuestionPromptOutcome {
        if matches!(key.kind, KeyEventKind::Release) {
            return QuestionPromptOutcome::Ignored;
        }
        if self.busy || self.request.options.is_empty() {
            return QuestionPromptOutcome::Ignored;
        }
        if is_tab_key(key) {
            return QuestionPromptOutcome::Handled;
        }

        let count = self.request.options.len();
        if self.composer_is_active() {
            if matches!(key.code, KeyCode::Esc) {
                self.freeform.clear();
                return QuestionPromptOutcome::Status(format!(
                    "question pending: {}",
                    self.request.header
                ));
            }
            let outcome = self
                .freeform
                .apply_key(normalize_composer_key(key), columns);
            if !outcome.handled {
                return QuestionPromptOutcome::Ignored;
            }
            if let Some(action) = outcome.action {
                match action {
                    ComposerAction::Submit { value, .. } => {
                        return QuestionPromptOutcome::Submitted(UserQuestionAnswer {
                            selected_index: self.selected,
                            freeform_text: Some(value),
                        });
                    }
                    ComposerAction::HistoryUp => self.move_selection(-1, count),
                    ComposerAction::HistoryDown => self.move_selection(1, count),
                    ComposerAction::PasteImageRequested => {}
                }
            }
            return QuestionPromptOutcome::Handled;
        }

        if is_up_key(key) {
            self.move_selection(-1, count);
            return QuestionPromptOutcome::Handled;
        }
        if is_down_key(key) {
            self.move_selection(1, count);
            return QuestionPromptOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Enter) {
            return QuestionPromptOutcome::Submitted(UserQuestionAnswer {
                selected_index: self.selected,
                freeform_text: None,
            });
        }
        QuestionPromptOutcome::Ignored
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        if self.busy || !self.composer_is_active() {
            return false;
        }
        self.freeform.paste_text(text);
        true
    }

    fn move_selection(&mut self, delta: isize, count: usize) {
        if count == 0 {
            return;
        }
        self.selected = (self.selected as isize + delta).rem_euclid(count as isize) as usize;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuestionLayoutBudget {
    pub composer_rows: usize,
    pub option_capacity: usize,
    pub question_budget: usize,
}

/// Shared row budget for `render_question_prompt` and `project_reading_document`
/// matching `src/tui/QuestionPrompt.tsx` (`panel_height` is the bordered height).
pub fn question_layout_budget(
    panel_height: usize,
    option_count: usize,
    composer_active: bool,
) -> QuestionLayoutBudget {
    let composer_rows = if composer_active { 2 } else { 0 };
    let option_capacity = panel_height
        .saturating_sub(4 + composer_rows)
        .min(option_count)
        .max(1);
    let question_budget = panel_height
        .saturating_sub(3 + option_capacity + composer_rows)
        .max(1);
    QuestionLayoutBudget {
        composer_rows,
        option_capacity,
        question_budget,
    }
}

pub fn render_question_prompt(
    area: Rect,
    buf: &mut Buffer,
    state: &QuestionPromptState,
    zone: PromptZone,
    palette: &ThemePalette,
) {
    if area.width < 4 || area.height < 3 {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.gate_border))
        .style(Style::default().bg(palette.bg));
    let inner = block.inner(area);
    block.render(area, buf);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let content_width = usize::from(inner.width).saturating_sub(2).max(8);
    let budget = question_layout_budget(
        usize::from(area.height),
        state.request.options.len(),
        state.composer_is_active(),
    );
    let option_capacity = budget.option_capacity;
    let question_budget = budget.question_budget;

    let question_window = prompt_body_window(
        wrap_display_lines(
            &state.request.question,
            content_width.saturating_sub(1).max(8),
        ),
        question_budget,
        0,
    );

    let mut lines: Vec<Line<'static>> = Vec::new();
    let header_hint = if zone == PromptZone::Body {
        format!("  {PROMPT_BODY_ZONE_HINT}")
    } else {
        "  ↑/↓ choose · Enter answer · Tab read".to_owned()
    };
    let header_budget = content_width
        .saturating_sub(display_width(&header_hint) + 2)
        .max(8);
    lines.push(Line::from(vec![
        Span::styled("◆ ", Style::default().fg(palette.gate_accent)),
        Span::styled(
            truncate_line(&state.request.header, header_budget),
            Style::default()
                .fg(palette.gate_accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(header_hint, Style::default().fg(palette.text_dim)),
    ]));

    for line in &question_window.lines[question_window.start..question_window.end] {
        lines.push(prompt_body_line(line, zone, palette.text_primary, palette));
    }
    if question_window.show_indicator {
        let ind = if zone == PromptZone::Body {
            body_scroll_indicator(
                question_window.start,
                question_window.start + question_window.visible,
                question_window.lines.len(),
                content_width,
            )
        } else {
            body_read_affordance(
                question_window
                    .lines
                    .len()
                    .saturating_sub(question_window.visible),
                content_width,
            )
        };
        let fg = if zone == PromptZone::Body {
            palette.text_primary
        } else {
            palette.gate_accent
        };
        lines.push(prompt_body_line(&ind, zone, fg, palette));
    }

    let opt_len = state.request.options.len();
    let option_start = if opt_len <= option_capacity {
        0
    } else {
        state
            .selected
            .saturating_sub(option_capacity / 2)
            .min(opt_len.saturating_sub(option_capacity))
    };
    for (offset, opt) in state
        .request
        .options
        .iter()
        .skip(option_start)
        .take(option_capacity)
        .enumerate()
    {
        let idx = option_start + offset;
        let is_selected = idx == state.selected;
        let marker = if is_selected { ">" } else { " " };
        let text = truncate_line(
            &format!("{marker}{}. {} - {}", idx + 1, opt.label, opt.description),
            content_width,
        );
        let style = if is_selected {
            Style::default()
                .fg(palette.text_primary)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.text_secondary)
        };
        lines.push(Line::from(Span::styled(text, style)));
        if is_selected && opt.kind == QuestionOptionKind::Freeform {
            lines.push(render_inline_feedback_line(
                &state.freeform,
                "Type your answer...",
                content_width,
                zone != PromptZone::Body,
                palette,
            ));
        }
    }

    render_padded_lines(inner, buf, lines, palette);
}

// ---------------------------------------------------------------------------
// QualityDecisionPromptState
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QualityDecisionReason {
    Exhausted,
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QualityDecisionTarget {
    pub id: String,
    pub path: Option<String>,
    pub finding_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QualityDecisionRequest {
    pub id: String,
    pub reason: QualityDecisionReason,
    pub producer: String,
    pub finding_count: usize,
    pub targets: Vec<QualityDecisionTarget>,
    pub can_retry: bool,
    pub blocked_reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QualityDecisionResolution {
    Retry,
    Accept,
    Stop,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QualityDecisionOutcome {
    Ignored,
    Handled,
    Status(String),
    Submitted(QualityDecisionResolution),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QualityDecisionPromptState {
    pub decision: QualityDecisionRequest,
    pub selected: usize,
    pub busy: bool,
}

impl QualityDecisionPromptState {
    pub fn new(decision: QualityDecisionRequest) -> Self {
        Self {
            decision,
            selected: 0,
            busy: false,
        }
    }

    pub fn items(&self) -> Vec<OptionItem> {
        quality_decision_items(&self.decision)
    }

    pub fn title(&self, width: usize) -> String {
        quality_decision_title(&self.decision, width)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> QualityDecisionOutcome {
        if matches!(key.kind, KeyEventKind::Release) || self.busy {
            return QualityDecisionOutcome::Ignored;
        }
        if is_tab_key(key) {
            return QualityDecisionOutcome::Handled;
        }
        if is_up_key(key) {
            self.selected = (self.selected + 2) % 3;
            return QualityDecisionOutcome::Handled;
        }
        if is_down_key(key) {
            self.selected = (self.selected + 1) % 3;
            return QualityDecisionOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Esc) {
            return QualityDecisionOutcome::Status("quality decision remains pending".to_owned());
        }
        if !matches!(key.code, KeyCode::Enter) {
            return QualityDecisionOutcome::Ignored;
        }
        let resolution = match self.selected {
            0 => QualityDecisionResolution::Retry,
            1 => QualityDecisionResolution::Accept,
            _ => QualityDecisionResolution::Stop,
        };
        if resolution == QualityDecisionResolution::Retry && !self.decision.can_retry {
            let reason = self.decision.blocked_reason.clone().unwrap_or_else(|| {
                "quality retry is unavailable under the active Harness identity".to_owned()
            });
            return QualityDecisionOutcome::Status(reason);
        }
        QualityDecisionOutcome::Submitted(resolution)
    }
}

pub fn quality_decision_items(decision: &QualityDecisionRequest) -> Vec<OptionItem> {
    vec![
        OptionItem::new(
            "retry",
            if decision.can_retry {
                "Revise again"
            } else {
                "Revision unavailable"
            },
            Some(if decision.can_retry {
                "one user-authorized Engine attempt".to_owned()
            } else {
                decision
                    .blocked_reason
                    .clone()
                    .unwrap_or_else(|| "verified identity mismatch".to_owned())
            }),
        ),
        OptionItem::new(
            "accept",
            "Use current version",
            Some("keep the quality warning and findings".to_owned()),
        ),
        OptionItem::new(
            "stop",
            "Stop",
            Some("no provider call; keep the warning for later".to_owned()),
        ),
    ]
}

pub fn quality_decision_title(decision: &QualityDecisionRequest, width: usize) -> String {
    let target = decision
        .targets
        .iter()
        .find_map(|entry| entry.path.as_deref())
        .unwrap_or("assistant response");
    let state = match decision.reason {
        QualityDecisionReason::Interrupted => "Revision interrupted",
        QualityDecisionReason::Exhausted => "Revision exhausted",
    };
    let plural = if decision.finding_count == 1 { "" } else { "s" };
    truncate_line(
        &format!(
            "{state} · {} finding{plural} · {target}",
            decision.finding_count
        ),
        width,
    )
}

pub fn render_quality_decision_prompt(
    area: Rect,
    buf: &mut Buffer,
    state: &QualityDecisionPromptState,
    palette: &ThemePalette,
) {
    let items = state.items();
    let title = state.title(usize::from(area.width).saturating_sub(4).max(8));
    render_option_picker_rows(
        area,
        buf,
        &title,
        &items,
        state.selected,
        Some("current version is not confirmed clean"),
        palette,
    );
}

// ---------------------------------------------------------------------------
// YoloPromptState (red two-stage 1 | 2 confirm)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TwoStageConfirmOutcome {
    Ignored,
    Handled,
    AdvancedToStage2,
    Confirmed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct YoloPromptState {
    pub stage: ConfirmStage,
    pub focused: ConfirmFocus,
}

impl Default for YoloPromptState {
    fn default() -> Self {
        Self::new()
    }
}

impl YoloPromptState {
    pub fn new() -> Self {
        Self {
            stage: ConfirmStage::Stage1,
            focused: ConfirmFocus::Confirm,
        }
    }

    pub fn description(&self) -> &'static str {
        match self.stage {
            ConfirmStage::Stage1 => YOLO_STAGE_1_DESCRIPTION,
            ConfirmStage::Stage2 => YOLO_STAGE_2_DESCRIPTION,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> TwoStageConfirmOutcome {
        if matches!(key.kind, KeyEventKind::Release) {
            return TwoStageConfirmOutcome::Ignored;
        }
        if is_tab_key(key) {
            return TwoStageConfirmOutcome::Handled;
        }
        if is_up_key(key) || is_down_key(key) {
            self.focused = self.focused.toggle();
            return TwoStageConfirmOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Esc) {
            self.focused = ConfirmFocus::Reject;
            return TwoStageConfirmOutcome::Cancelled;
        }
        if !matches!(key.code, KeyCode::Enter) {
            return TwoStageConfirmOutcome::Ignored;
        }
        if self.focused == ConfirmFocus::Reject {
            return TwoStageConfirmOutcome::Cancelled;
        }
        if self.stage == ConfirmStage::Stage1 {
            self.stage = ConfirmStage::Stage2;
            TwoStageConfirmOutcome::AdvancedToStage2
        } else {
            TwoStageConfirmOutcome::Confirmed
        }
    }
}

pub fn render_yolo_prompt(
    area: Rect,
    buf: &mut Buffer,
    state: &YoloPromptState,
    palette: &ThemePalette,
) {
    if area.width < 4 || area.height < 3 {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.error))
        .style(Style::default().bg(palette.bg));
    let inner = block.inner(area);
    block.render(area, buf);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let content_width = usize::from(inner.width).saturating_sub(2).max(8);
    let max_desc = usize::from(inner.height).saturating_sub(4).max(1);
    let desc_lines = wrap_display_lines(state.description(), content_width);

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(Span::styled(
        truncate_line(
            &format!("DANGER · Enable YOLO ({}/2)", state.stage.number()),
            content_width,
        ),
        Style::default()
            .fg(palette.error)
            .add_modifier(Modifier::BOLD),
    )));
    for line in desc_lines.into_iter().take(max_desc) {
        lines.push(Line::from(Span::styled(
            line,
            Style::default().fg(palette.error),
        )));
    }
    let action = match state.stage {
        ConfirmStage::Stage1 => "Continue",
        ConfirmStage::Stage2 => "Enable YOLO for this process",
    };
    lines.push(confirm_choice_line(
        action,
        state.focused == ConfirmFocus::Confirm,
        palette.error,
        palette.text_dim,
    ));
    lines.push(confirm_choice_line(
        "Cancel",
        state.focused == ConfirmFocus::Reject,
        palette.text_primary,
        palette.text_dim,
    ));
    let hint = if display_width("↑/↓ choose · Enter confirm · Esc cancel") <= content_width {
        "↑/↓ choose · Enter confirm · Esc cancel"
    } else {
        "↑/↓ · Enter confirm · Esc cancel"
    };
    lines.push(Line::from(Span::styled(
        truncate_line(hint, content_width),
        Style::default().fg(palette.text_dim),
    )));

    render_padded_lines(inner, buf, lines, palette);
}

// ---------------------------------------------------------------------------
// QualityRewriteConfirmState (red two-stage 1 | 2 confirm)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QualityJudgeCandidate {
    pub provider_alias: String,
    pub model_id: String,
    pub judge_timeout_ms: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QualityRewriteConfirmState {
    pub stage: ConfirmStage,
    pub focused: ConfirmFocus,
    pub candidate: QualityJudgeCandidate,
    pub busy: bool,
}

impl QualityRewriteConfirmState {
    pub fn new(candidate: QualityJudgeCandidate) -> Self {
        Self {
            stage: ConfirmStage::Stage1,
            focused: ConfirmFocus::Confirm,
            candidate,
            busy: false,
        }
    }

    pub fn description(&self) -> &'static str {
        match self.stage {
            ConfirmStage::Stage1 => QUALITY_REWRITE_STAGE_1_DESCRIPTION,
            ConfirmStage::Stage2 => QUALITY_REWRITE_STAGE_2_DESCRIPTION,
        }
    }

    pub fn judge_line(&self) -> String {
        format!(
            "Judge: {}/{} · {} ms",
            self.candidate.provider_alias, self.candidate.model_id, self.candidate.judge_timeout_ms
        )
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> TwoStageConfirmOutcome {
        if matches!(key.kind, KeyEventKind::Release) {
            return TwoStageConfirmOutcome::Ignored;
        }
        if self.busy {
            return TwoStageConfirmOutcome::Handled;
        }
        if is_tab_key(key) {
            return TwoStageConfirmOutcome::Handled;
        }
        if is_up_key(key) || is_down_key(key) {
            self.focused = self.focused.toggle();
            return TwoStageConfirmOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Esc) {
            return TwoStageConfirmOutcome::Cancelled;
        }
        if !matches!(key.code, KeyCode::Enter) {
            return TwoStageConfirmOutcome::Ignored;
        }
        if self.focused == ConfirmFocus::Reject {
            return TwoStageConfirmOutcome::Cancelled;
        }
        if self.stage == ConfirmStage::Stage1 {
            self.stage = ConfirmStage::Stage2;
            TwoStageConfirmOutcome::AdvancedToStage2
        } else {
            TwoStageConfirmOutcome::Confirmed
        }
    }
}

pub fn render_quality_rewrite_prompt(
    area: Rect,
    buf: &mut Buffer,
    state: &QualityRewriteConfirmState,
    palette: &ThemePalette,
) {
    if area.width < 4 || area.height < 3 {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.error))
        .style(Style::default().bg(palette.bg));
    let inner = block.inner(area);
    block.render(area, buf);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let content_width = usize::from(inner.width).saturating_sub(2).max(8);
    let max_desc = usize::from(inner.height).saturating_sub(5).max(1);

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(Span::styled(
        truncate_line(
            &format!(
                "CONFIRM · Enable Review and Rewrite ({}/2)",
                state.stage.number()
            ),
            content_width,
        ),
        Style::default()
            .fg(palette.error)
            .add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(Span::styled(
        truncate_line(&state.judge_line(), content_width),
        Style::default().fg(palette.text_primary),
    )));
    for line in wrap_display_lines(state.description(), content_width)
        .into_iter()
        .take(max_desc)
    {
        lines.push(Line::from(Span::styled(
            line,
            Style::default().fg(palette.error),
        )));
    }
    let action = match state.stage {
        ConfirmStage::Stage1 => "Continue",
        ConfirmStage::Stage2 => "Enable Review and Rewrite",
    };
    lines.push(confirm_choice_line(
        action,
        state.focused == ConfirmFocus::Confirm,
        palette.error,
        palette.text_dim,
    ));
    lines.push(confirm_choice_line(
        "Cancel",
        state.focused == ConfirmFocus::Reject,
        palette.text_primary,
        palette.text_dim,
    ));
    let hint = if display_width("↑/↓ choose · Enter confirm · Esc cancel") <= content_width {
        "↑/↓ choose · Enter confirm · Esc cancel"
    } else {
        "↑/↓ · Enter · Esc cancel"
    };
    lines.push(Line::from(Span::styled(
        truncate_line(hint, content_width),
        Style::default().fg(palette.text_dim),
    )));

    render_padded_lines(inner, buf, lines, palette);
}

// ---------------------------------------------------------------------------
// MigrationPromptState (preflight findings + two-stage confirm)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessIdentityRef {
    pub pack_id: String,
    pub pack_version: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigrationFindingSeverity {
    Blocking,
    Warning,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationPreflightFinding {
    pub severity: MigrationFindingSeverity,
    pub layer: String,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigrationVerdict {
    Clean,
    Warning,
    Blocking,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationPreflightReport {
    pub session_id: String,
    pub engine: String,
    pub from: Option<HarnessIdentityRef>,
    pub to: Option<HarnessIdentityRef>,
    pub findings: Vec<MigrationPreflightFinding>,
    pub verdict: MigrationVerdict,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationPromptState {
    pub stage: ConfirmStage,
    pub focused: ConfirmFocus,
    pub report: MigrationPreflightReport,
    pub busy: bool,
}

impl MigrationPromptState {
    pub fn new(report: MigrationPreflightReport) -> Self {
        Self {
            stage: ConfirmStage::Stage1,
            focused: ConfirmFocus::Confirm,
            report,
            busy: false,
        }
    }

    pub fn is_blocking(&self) -> bool {
        self.report.verdict == MigrationVerdict::Blocking
    }

    pub fn identity_line(&self) -> String {
        let from = self
            .report
            .from
            .as_ref()
            .map(|id| format!("{}@{}", id.pack_id, id.pack_version))
            .unwrap_or_else(|| "an unrecorded Harness baseline".to_owned());
        let to = self
            .report
            .to
            .as_ref()
            .map(|id| format!("{}@{}", id.pack_id, id.pack_version))
            .unwrap_or_else(|| "unknown baseline".to_owned());
        format!("{from} → {to}")
    }

    pub fn description(&self) -> &'static str {
        match self.stage {
            ConfirmStage::Stage1 => MIGRATION_STAGE_1_DESCRIPTION,
            ConfirmStage::Stage2 => MIGRATION_STAGE_2_DESCRIPTION,
        }
    }

    pub fn ordered_findings(&self) -> Vec<&MigrationPreflightFinding> {
        let mut ordered: Vec<&MigrationPreflightFinding> = self.report.findings.iter().collect();
        ordered.sort_by_key(|finding| match finding.severity {
            MigrationFindingSeverity::Blocking => 0,
            MigrationFindingSeverity::Warning => 1,
        });
        ordered
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> TwoStageConfirmOutcome {
        if matches!(key.kind, KeyEventKind::Release) {
            return TwoStageConfirmOutcome::Ignored;
        }
        if self.busy {
            return TwoStageConfirmOutcome::Handled;
        }
        if is_tab_key(key) {
            return TwoStageConfirmOutcome::Handled;
        }
        if is_up_key(key) || is_down_key(key) {
            self.focused = self.focused.toggle();
            return TwoStageConfirmOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Esc) {
            return TwoStageConfirmOutcome::Cancelled;
        }
        if !matches!(key.code, KeyCode::Enter) {
            return TwoStageConfirmOutcome::Ignored;
        }
        if self.is_blocking() || self.focused == ConfirmFocus::Reject {
            return TwoStageConfirmOutcome::Cancelled;
        }
        if self.stage == ConfirmStage::Stage1 {
            self.stage = ConfirmStage::Stage2;
            TwoStageConfirmOutcome::AdvancedToStage2
        } else {
            TwoStageConfirmOutcome::Confirmed
        }
    }
}

pub fn render_migration_prompt(
    area: Rect,
    buf: &mut Buffer,
    state: &MigrationPromptState,
    palette: &ThemePalette,
) {
    if area.width < 4 || area.height < 3 {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.error))
        .style(Style::default().bg(palette.bg));
    let inner = block.inner(area);
    block.render(area, buf);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let content_width = usize::from(inner.width).saturating_sub(2).max(8);
    let blocking = state.is_blocking();
    let title = if blocking {
        "BLOCKED · Session Harness migration".to_owned()
    } else {
        format!(
            "DANGER · Migrate session Harness baseline ({}/2)",
            state.stage.number()
        )
    };

    let footer_rows = if blocking || state.busy { 4 } else { 5 };
    let body_budget = usize::from(inner.height).saturating_sub(footer_rows);

    let mut body_rows: Vec<(String, bool)> = Vec::new();
    for line in wrap_display_lines(state.description(), content_width) {
        body_rows.push((line, false));
    }
    for finding in state.ordered_findings() {
        let is_block = finding.severity == MigrationFindingSeverity::Blocking;
        let prefix = if is_block { "✗" } else { "⚠" };
        for line in wrap_display_lines(&format!("{prefix} {}", finding.message), content_width) {
            body_rows.push((line, is_block));
        }
    }

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(Span::styled(
        truncate_line(&title, content_width),
        Style::default()
            .fg(palette.error)
            .add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(Span::styled(
        truncate_line(&state.identity_line(), content_width),
        Style::default().fg(palette.text_primary),
    )));
    for (text, is_block) in body_rows.into_iter().take(body_budget) {
        lines.push(Line::from(Span::styled(
            text,
            Style::default().fg(if is_block {
                palette.error
            } else {
                palette.text_primary
            }),
        )));
    }
    if blocking {
        lines.push(Line::from(Span::styled(
            truncate_line(
                "Resolve the findings above or start a new session; migration is refused.",
                content_width,
            ),
            Style::default().fg(palette.text_dim),
        )));
    } else if state.busy {
        lines.push(Line::from(Span::styled(
            truncate_line("archiving and rebinding the session…", content_width),
            Style::default().fg(palette.error),
        )));
    } else {
        let action = match state.stage {
            ConfirmStage::Stage1 => "Continue",
            ConfirmStage::Stage2 => "Archive and migrate session",
        };
        lines.push(confirm_choice_line(
            action,
            state.focused == ConfirmFocus::Confirm,
            palette.error,
            palette.text_dim,
        ));
        lines.push(confirm_choice_line(
            "Cancel",
            state.focused == ConfirmFocus::Reject,
            palette.text_primary,
            palette.text_dim,
        ));
    }
    let hint = if blocking {
        "Esc close"
    } else if display_width("↑/↓ choose · Enter confirm · Esc cancel") <= content_width {
        "↑/↓ choose · Enter confirm · Esc cancel"
    } else {
        "↑/↓ · Enter confirm · Esc cancel"
    };
    lines.push(Line::from(Span::styled(
        truncate_line(hint, content_width),
        Style::default().fg(palette.text_dim),
    )));

    render_padded_lines(inner, buf, lines, palette);
}

// ---------------------------------------------------------------------------
// Shared compact render helpers
// ---------------------------------------------------------------------------

fn confirm_choice_line(
    label: &str,
    focused: bool,
    active_fg: Color,
    dim_fg: Color,
) -> Line<'static> {
    let prefix = if focused { "›" } else { " " };
    let style = if focused {
        Style::default().fg(active_fg).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(dim_fg)
    };
    Line::from(Span::styled(format!("{prefix} {label}"), style))
}

pub(crate) fn floor_char_boundary(s: &str, index: usize) -> usize {
    let mut idx = index.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Format a single-line inline input window with UTF-8 char-boundary safety,
/// ensuring the cursor glyph remains visible even when the text exceeds `max_width`.
pub(crate) fn format_cursor_window(
    value: &str,
    cursor: usize,
    max_width: usize,
    show_cursor: bool,
) -> String {
    let limit = max_width.max(4);
    let safe_cursor = floor_char_boundary(value, cursor);
    let before = value[..safe_cursor].replace(['\r', '\n'], " ");
    let after = value[safe_cursor..].replace(['\r', '\n'], " ");

    let mut tokens: Vec<(String, usize)> = Vec::new();
    for g in unicode_segmentation::UnicodeSegmentation::graphemes(before.as_str(), true) {
        tokens.push((g.to_owned(), display_width(g)));
    }
    let cursor_idx = tokens.len();
    if show_cursor {
        tokens.push(("▏".to_owned(), display_width("▏")));
    }
    for g in unicode_segmentation::UnicodeSegmentation::graphemes(after.as_str(), true) {
        tokens.push((g.to_owned(), display_width(g)));
    }

    let total_width: usize = tokens.iter().map(|(_, w)| *w).sum();
    if total_width <= limit {
        return tokens.into_iter().map(|(s, _)| s).collect();
    }

    // Keep the cursor token inside the visible display-width slice.
    let anchor_end = if show_cursor {
        (cursor_idx + 1).min(tokens.len())
    } else {
        cursor_idx.min(tokens.len())
    };
    let mut start = 0usize;
    let mut prefix_width: usize = tokens[..anchor_end].iter().map(|(_, w)| *w).sum();
    while start < cursor_idx && prefix_width > limit.saturating_sub(1) {
        prefix_width = prefix_width.saturating_sub(tokens[start].1);
        start += 1;
    }

    let mut out = String::new();
    let mut used = 0usize;
    if start > 0 {
        out.push('…');
        used += 1;
    }
    let mut end = start;
    while end < tokens.len() {
        let w = tokens[end].1;
        let has_more = end + 1 < tokens.len();
        let reserve = usize::from(has_more && end >= anchor_end);
        if used + w + reserve > limit {
            break;
        }
        out.push_str(&tokens[end].0);
        used += w;
        end += 1;
    }
    if end < tokens.len() && used < limit {
        out.push('…');
    }
    out
}

fn render_inline_feedback_line(
    composer: &ComposerState,
    placeholder: &str,
    content_width: usize,
    focused: bool,
    palette: &ThemePalette,
) -> Line<'static> {
    let inner_budget = content_width.saturating_sub(6).max(8);
    if composer.value.is_empty() {
        let cursor = if focused { "▏" } else { "" };
        Line::from(vec![
            Span::raw("    "),
            Span::styled("✎ ", Style::default().fg(palette.warn)),
            Span::styled(
                cursor,
                Style::default()
                    .fg(palette.editor_cursor)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                truncate_line(placeholder, inner_budget),
                Style::default().fg(palette.text_dim),
            ),
        ])
    } else {
        let windowed =
            format_cursor_window(&composer.value, composer.cursor, inner_budget, focused);
        Line::from(vec![
            Span::raw("    "),
            Span::styled("✎ ", Style::default().fg(palette.warn)),
            Span::styled(windowed, Style::default().fg(palette.text_primary)),
        ])
    }
}

pub(crate) fn render_padded_lines(
    inner: Rect,
    buf: &mut Buffer,
    lines: Vec<Line<'static>>,
    palette: &ThemePalette,
) {
    let padded = Rect::new(
        inner.x.saturating_add(1),
        inner.y,
        inner.width.saturating_sub(2),
        inner.height,
    );
    if padded.width == 0 || padded.height == 0 {
        return;
    }
    Paragraph::new(lines)
        .style(Style::default().bg(palette.bg).fg(palette.text_primary))
        .render(padded, buf);
}
