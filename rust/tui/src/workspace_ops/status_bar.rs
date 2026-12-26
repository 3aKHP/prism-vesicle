//! Display-width-priority single-line Workspace status composition.
//!
//! Mirrors `src/tui/workspace/status.ts` and `docs/dev/TUI.md` § Structured
//! Summaries And One-Line Status: drops low-priority hints before
//! middle-truncating long or CJK paths, preserves critical warnings, dirty
//! markers, and committing actions, and never exceeds the supplied width budget.

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};

use crate::{
    format::{StatusPriority, StatusSegment, compose_priority_line, truncate_middle},
    theme::ThemePalette,
};

/// Semantic colour tone for Workspace status lines, dialogs, and validation notices.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatusTone {
    #[default]
    Info,
    Success,
    Warn,
    Error,
}

impl StatusTone {
    pub fn style(self, palette: &ThemePalette) -> Style {
        match self {
            Self::Info => Style::default().fg(palette.text_muted),
            Self::Success => Style::default().fg(palette.success),
            Self::Warn => Style::default()
                .fg(palette.warn)
                .add_modifier(Modifier::BOLD),
            Self::Error => Style::default()
                .fg(palette.error)
                .add_modifier(Modifier::BOLD),
        }
    }
}

/// Middle-truncate a project-relative path or target to `budget` display
/// columns (minimum 8 columns).
pub fn truncate_path(path: &str, budget: usize) -> String {
    truncate_middle(path, budget.max(8))
}

/// Compose an arbitrary list of priority-tagged status segments within `budget`
/// display columns.
pub fn compose_status(segments: &[StatusSegment], budget: usize) -> String {
    compose_priority_line(segments, budget)
}

fn push_note(segments: &mut Vec<StatusSegment>, note: Option<&str>) {
    if let Some(text) = note.filter(|value| !value.is_empty()) {
        segments.push(StatusSegment::new(text, StatusPriority::Critical));
    }
}

#[derive(Clone, Debug, Default)]
pub struct TreeStatusInput<'a> {
    pub budget: usize,
    /// Selected row is a regular file (so `v validate` is reachable).
    pub selected_is_file: bool,
    /// When the validation panel is already open, omit `v validate`.
    pub validation_panel_open: bool,
    /// Action-free validation summary bound to the selected file, or empty.
    pub validation: &'a str,
    /// Controller notice (e.g. save/trash/refusal message), or `None`.
    pub note: Option<&'a str>,
}

pub fn tree_status(input: &TreeStatusInput<'_>) -> String {
    let mut segs = Vec::with_capacity(12);
    if !input.validation.is_empty() {
        segs.push(StatusSegment::new(
            input.validation,
            StatusPriority::Critical,
        ));
    }
    segs.push(StatusSegment::new("↑↓ nav", StatusPriority::Critical));
    segs.push(StatusSegment::new("Enter open", StatusPriority::Critical));
    if input.selected_is_file && !input.validation_panel_open {
        segs.push(StatusSegment::new("v validate", StatusPriority::Critical));
    }
    segs.push(StatusSegment::new("a file", StatusPriority::Medium));
    segs.push(StatusSegment::new("A dir", StatusPriority::Medium));
    segs.push(StatusSegment::new("m rename", StatusPriority::Low));
    segs.push(StatusSegment::new("c copy", StatusPriority::Low));
    segs.push(StatusSegment::new("d delete", StatusPriority::Low));
    segs.push(StatusSegment::new("r refresh", StatusPriority::Low));
    segs.push(StatusSegment::new(". hidden", StatusPriority::Low));
    push_note(&mut segs, input.note);
    compose_priority_line(&segs, input.budget)
}

#[derive(Clone, Debug, Default)]
pub struct ViewerStatusInput<'a> {
    pub budget: usize,
    pub target: &'a str,
    /// Viewing-mode label (`preview`, `source view`, `viewer`).
    pub mode: &'a str,
    /// Restriction flags joined into one segment (e.g. `RO · truncated`).
    pub flags: &'a str,
    /// Action-free validation summary bound to the open file, or empty.
    pub validation: &'a str,
    /// Reachable mode-toggle hint (e.g. `m edit`, `m source`, `m preview`).
    pub toggle_hint: &'a str,
    /// True when `v findings` is reachable and the findings panel is closed.
    pub can_view_findings: bool,
    pub validation_panel_open: bool,
    pub note: Option<&'a str>,
}

pub fn viewer_status(input: &ViewerStatusInput<'_>) -> String {
    let mut segs = Vec::with_capacity(9);
    if !input.validation.is_empty() {
        segs.push(StatusSegment::new(
            input.validation,
            StatusPriority::Critical,
        ));
    }
    segs.push(StatusSegment::new(input.target, StatusPriority::High).shrinkable());
    let mode_and_flags = if input.flags.is_empty() {
        input.mode.to_owned()
    } else {
        format!("{} · {}", input.mode, input.flags)
    };
    segs.push(StatusSegment::new(mode_and_flags, StatusPriority::High));
    if !input.toggle_hint.is_empty() {
        segs.push(StatusSegment::new(
            input.toggle_hint,
            StatusPriority::Medium,
        ));
    }
    if input.can_view_findings && !input.validation_panel_open {
        segs.push(StatusSegment::new("v findings", StatusPriority::Medium));
    }
    segs.push(StatusSegment::new("r reload", StatusPriority::Low));
    segs.push(StatusSegment::new("Esc", StatusPriority::Critical));
    push_note(&mut segs, input.note);
    compose_priority_line(&segs, input.budget)
}

#[derive(Clone, Debug, Default)]
pub struct EditorStatusInput<'a> {
    pub budget: usize,
    pub target: &'a str,
    /// `"●"` when the buffer has unsaved edits, else empty.
    pub dirty_mark: &'a str,
    /// `"†disk"` when externally modified on disk, else empty.
    pub disk_mark: &'a str,
    /// Cursor position string, e.g. `"Ln 12:5"`.
    pub cursor: &'a str,
    /// Action-free validation summary bound to the open buffer, or empty.
    pub validation: &'a str,
    pub note: Option<&'a str>,
}

pub fn editor_status(input: &EditorStatusInput<'_>) -> String {
    let mut segs = Vec::with_capacity(11);
    if !input.validation.is_empty() {
        segs.push(StatusSegment::new(
            input.validation,
            StatusPriority::Critical,
        ));
    }
    segs.push(StatusSegment::new(input.target, StatusPriority::High).shrinkable());
    if !input.dirty_mark.is_empty() {
        segs.push(StatusSegment::new(
            input.dirty_mark,
            StatusPriority::Critical,
        ));
    }
    if !input.disk_mark.is_empty() {
        segs.push(StatusSegment::new(
            input.disk_mark,
            StatusPriority::Critical,
        ));
    }
    segs.push(StatusSegment::new(input.cursor, StatusPriority::Critical));
    segs.push(StatusSegment::new("Ctrl+S save", StatusPriority::Critical));
    segs.push(StatusSegment::new("Ctrl+F find", StatusPriority::Low));
    segs.push(StatusSegment::new("Ctrl+G line", StatusPriority::Low));
    segs.push(StatusSegment::new("Ctrl+X external", StatusPriority::Low));
    segs.push(StatusSegment::new("Esc", StatusPriority::Critical));
    push_note(&mut segs, input.note);
    compose_priority_line(&segs, input.budget)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FindingsStatusInput {
    pub budget: usize,
    pub can_jump: bool,
}

pub fn findings_status(input: &FindingsStatusInput) -> String {
    let mut segs = Vec::with_capacity(3);
    segs.push(StatusSegment::new("↑↓ nav", StatusPriority::High));
    if input.can_jump {
        segs.push(StatusSegment::new("Enter jump", StatusPriority::Medium));
    }
    segs.push(StatusSegment::new("Esc", StatusPriority::High));
    compose_priority_line(&segs, input.budget)
}

#[derive(Clone, Debug, Default)]
pub struct InputBarStatusInput<'a> {
    pub budget: usize,
    pub label: &'a str,
    /// Draft text including trailing cursor glyph (e.g. `▌`).
    pub draft: &'a str,
    pub choices: &'a str,
}

pub fn input_bar_status(input: &InputBarStatusInput<'_>) -> String {
    let mut segs = Vec::with_capacity(3);
    segs.push(StatusSegment::new(input.label, StatusPriority::High).shrinkable());
    segs.push(StatusSegment::new(input.draft, StatusPriority::Critical).shrinkable());
    if !input.choices.is_empty() {
        segs.push(StatusSegment::new(input.choices, StatusPriority::Critical));
    }
    compose_priority_line(&segs, input.budget)
}

#[derive(Clone, Debug, Default)]
pub struct DialogStatusInput<'a> {
    pub budget: usize,
    pub lead: &'a str,
    pub choices: &'a str,
}

pub fn dialog_status(input: &DialogStatusInput<'_>) -> String {
    let segs = [
        StatusSegment::new(input.lead, StatusPriority::High).shrinkable(),
        StatusSegment::new(input.choices, StatusPriority::Critical),
    ];
    compose_priority_line(&segs, input.budget)
}

/// Render a pre-composed one-line Workspace status string into `area`.
pub fn render_workspace_status_bar(
    area: Rect,
    buf: &mut Buffer,
    line: &str,
    tone: StatusTone,
    palette: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let paragraph = Paragraph::new(Line::from(Span::styled(line, tone.style(palette))));
    paragraph.render(area, buf);
}
