//! Bottom-surface picker state machines and Ratatui renderers.
//!
//! Covers:
//! - `RewindPickerState` (virtual `(current)` row default, authored prompts,
//!   conversation/code/both/summarize confirm step)
//! - `BranchPickerState` (any-depth candidate tree including inactive subtrees,
//!   active path expanded by default, read-only navigation until confirm accepted)
//! - `SessionPickerState` (title primary line, first-user preview supporting
//!   text, pending interaction badges)
//! - `SkillPickerState` (activatable catalog with scope/script badge + optional
//!   task input)
//! - `ModelPickerState` (2-stage provider -> model)
//! - `QualityPickerState` (mode -> provider -> model with `require_change_judge`)

use std::collections::HashSet;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Widget},
};
use vesicle_config::{
    DEFAULT_EXPERIMENTAL_QUALITY_TIMEOUT_MS, ExperimentalQualityMode, ProviderRegistry,
};

use crate::{
    commands::{OptionItem, model_option_items, provider_option_items},
    composer::ComposerState,
    format::{display_width, truncate_line},
    theme::ThemePalette,
};

use super::{
    decision_prompts::{
        QualityJudgeCandidate, is_down_key, is_plain_printable_key, is_tab_key, is_up_key,
        render_padded_lines,
    },
    render_option_picker_rows,
};

// ---------------------------------------------------------------------------
// RewindPickerState
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RewindDiffStats {
    pub files_changed: Vec<String>,
    pub insertions: usize,
    pub deletions: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewindPoint {
    pub uuid: String,
    pub parent_uuid: Option<String>,
    pub content: String,
    pub timestamp: String,
    pub branch_head_uuid: Option<String>,
    pub turn_diff_stats: Option<RewindDiffStats>,
    pub diff_stats: Option<RewindDiffStats>,
    pub checkpoint_tainted: bool,
    pub failed_turn: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RewindRestoreOption {
    Both,
    Conversation,
    Code,
    Summarize,
    Nevermind,
}

impl RewindRestoreOption {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Both => "Restore code and conversation",
            Self::Conversation => "Restore conversation",
            Self::Code => "Restore code",
            Self::Summarize => "Summarize from here",
            Self::Nevermind => "Never mind",
        }
    }
}

pub fn rewind_restore_options(point: &RewindPoint) -> Vec<RewindRestoreOption> {
    let can_restore_code = point
        .diff_stats
        .as_ref()
        .is_some_and(|stats| !stats.files_changed.is_empty());
    let mut opts = Vec::new();
    if can_restore_code {
        opts.push(RewindRestoreOption::Both);
        opts.push(RewindRestoreOption::Conversation);
        opts.push(RewindRestoreOption::Code);
    } else {
        opts.push(RewindRestoreOption::Conversation);
    }
    opts.push(RewindRestoreOption::Summarize);
    opts.push(RewindRestoreOption::Nevermind);
    opts
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RewindPickerOutcome {
    Ignored,
    Handled,
    Closed,
    Execute {
        point: Box<RewindPoint>,
        option: RewindRestoreOption,
        summary_feedback: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewindPickerState {
    pub points: Vec<RewindPoint>,
    /// Defaults to `points.len()` — the virtual `(current)` row.
    pub selected: usize,
    pub target: Option<RewindPoint>,
    pub restore_selected: usize,
    pub summary_feedback: ComposerState,
    pub file_checkpointing_enabled: bool,
    pub busy: bool,
    pub restoring_option: Option<RewindRestoreOption>,
    pub error: Option<String>,
}

impl RewindPickerState {
    pub fn new(points: Vec<RewindPoint>, file_checkpointing_enabled: bool) -> Self {
        let selected = points.len();
        Self {
            points,
            selected,
            target: None,
            restore_selected: 0,
            summary_feedback: ComposerState::new(),
            file_checkpointing_enabled,
            busy: false,
            restoring_option: None,
            error: None,
        }
    }

    pub fn with_error(message: impl Into<String>) -> Self {
        Self {
            points: Vec::new(),
            selected: 0,
            target: None,
            restore_selected: 0,
            summary_feedback: ComposerState::new(),
            file_checkpointing_enabled: true,
            busy: false,
            restoring_option: None,
            error: Some(message.into()),
        }
    }

    pub fn is_on_current_row(&self) -> bool {
        self.target.is_none() && self.selected == self.points.len()
    }

    pub fn selected_point(&self) -> Option<&RewindPoint> {
        self.target
            .as_ref()
            .or_else(|| self.points.get(self.selected))
    }

    pub fn handle_key(&mut self, key: KeyEvent, columns: Option<usize>) -> RewindPickerOutcome {
        if matches!(key.kind, KeyEventKind::Release) {
            return RewindPickerOutcome::Ignored;
        }
        if self.busy {
            return RewindPickerOutcome::Handled;
        }
        if is_tab_key(key) {
            return RewindPickerOutcome::Handled;
        }
        if self.error.is_some() {
            if matches!(key.code, KeyCode::Esc) {
                return RewindPickerOutcome::Closed;
            }
            return RewindPickerOutcome::Handled;
        }

        if let Some(target) = self.target.clone() {
            let options = rewind_restore_options(&target);
            let on_summarize =
                options.get(self.restore_selected) == Some(&RewindRestoreOption::Summarize);

            if is_up_key(key)
                || (!on_summarize
                    && key.modifiers.is_empty()
                    && matches!(key.code, KeyCode::Char('k')))
            {
                self.restore_selected = self.restore_selected.saturating_sub(1);
                return RewindPickerOutcome::Handled;
            }
            if is_down_key(key)
                || (!on_summarize
                    && key.modifiers.is_empty()
                    && matches!(key.code, KeyCode::Char('j')))
            {
                self.restore_selected = (self.restore_selected + 1).min(options.len() - 1);
                return RewindPickerOutcome::Handled;
            }
            if matches!(key.code, KeyCode::Esc) {
                self.target = None;
                self.restore_selected = 0;
                self.summary_feedback.clear();
                return RewindPickerOutcome::Handled;
            }
            if matches!(key.code, KeyCode::Enter) {
                if let Some(&opt) = options.get(self.restore_selected) {
                    if opt == RewindRestoreOption::Nevermind {
                        self.target = None;
                        self.restore_selected = 0;
                        self.summary_feedback.clear();
                        return RewindPickerOutcome::Handled;
                    }
                    let trimmed = self.summary_feedback.value.trim();
                    let feedback = (opt == RewindRestoreOption::Summarize && !trimmed.is_empty())
                        .then(|| trimmed.to_owned());
                    return RewindPickerOutcome::Execute {
                        point: Box::new(target),
                        option: opt,
                        summary_feedback: feedback,
                    };
                }
                return RewindPickerOutcome::Handled;
            }
            if on_summarize {
                let _ = self.summary_feedback.apply_key(key, columns);
            }
            return RewindPickerOutcome::Handled;
        }

        let last_index = self.points.len();
        let jump_top = (key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::SHIFT | KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Up))
            || (key.modifiers.contains(KeyModifiers::SHIFT)
                && matches!(key.code, KeyCode::Char('K')));
        let jump_bottom = (key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::SHIFT | KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Down))
            || (key.modifiers.contains(KeyModifiers::SHIFT)
                && matches!(key.code, KeyCode::Char('J')));

        if jump_top {
            self.selected = 0;
            return RewindPickerOutcome::Handled;
        }
        if jump_bottom {
            self.selected = last_index;
            return RewindPickerOutcome::Handled;
        }
        if is_up_key(key) || (key.modifiers.is_empty() && matches!(key.code, KeyCode::Char('k'))) {
            self.selected = self.selected.saturating_sub(1);
            return RewindPickerOutcome::Handled;
        }
        if is_down_key(key) || (key.modifiers.is_empty() && matches!(key.code, KeyCode::Char('j')))
        {
            self.selected = (self.selected + 1).min(last_index);
            return RewindPickerOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Esc) {
            return RewindPickerOutcome::Closed;
        }
        if matches!(key.code, KeyCode::Enter) {
            let Some(point) = self.points.get(self.selected).cloned() else {
                // Virtual `(current)` row closes rewind with no changes.
                return RewindPickerOutcome::Closed;
            };
            if !self.file_checkpointing_enabled {
                return RewindPickerOutcome::Execute {
                    point: Box::new(point),
                    option: RewindRestoreOption::Conversation,
                    summary_feedback: None,
                };
            }
            self.target = Some(point);
            self.restore_selected = 0;
            self.summary_feedback.clear();
            return RewindPickerOutcome::Handled;
        }
        RewindPickerOutcome::Handled
    }
}

pub fn rewind_point_line(point: &RewindPoint, width: usize) -> String {
    let prompt_clean = clean_excerpt(&point.content);
    let prompt = if prompt_clean.is_empty() {
        "(no prompt)"
    } else {
        &prompt_clean
    };
    let ghost = if point.failed_turn {
        " · no reply"
    } else {
        ""
    };
    let stats = point.turn_diff_stats.as_ref().or(point.diff_stats.as_ref());
    let suffix = match stats {
        Some(s) if !s.files_changed.is_empty() => {
            let plural = if s.files_changed.len() == 1 { "" } else { "s" };
            format!(
                " · {} file{plural} +{} -{}",
                s.files_changed.len(),
                s.insertions,
                s.deletions
            )
        }
        Some(_) => " · No code changes".to_owned(),
        None => " · No code restore".to_owned(),
    };
    truncate_line(&format!("{prompt}{ghost}{suffix}"), width)
}

pub fn render_rewind_picker(
    area: Rect,
    buf: &mut Buffer,
    state: &RewindPickerState,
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
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(Span::styled(
        "Rewind",
        Style::default()
            .fg(palette.brand)
            .add_modifier(Modifier::BOLD),
    )));

    if let Some(err) = &state.error {
        lines.push(Line::from(Span::styled(
            format!(
                "Error: {}",
                truncate_line(err, content_width.saturating_sub(7).max(8))
            ),
            Style::default().fg(palette.error),
        )));
        lines.push(Line::from(Span::styled(
            "Esc to close",
            Style::default().fg(palette.text_dim),
        )));
        render_padded_lines(inner, buf, lines, palette);
        return;
    }

    if let Some(point) = &state.target {
        let options = rewind_restore_options(point);
        lines.push(Line::from(Span::styled(
            truncate_line(
                &format!("  {} · {}", clean_excerpt(&point.content), point.timestamp),
                content_width,
            ),
            Style::default().fg(palette.text_primary),
        )));
        for (idx, opt) in options.iter().enumerate() {
            let selected = idx == state.restore_selected;
            let marker = if selected { ">" } else { " " };
            let label = if *opt == RewindRestoreOption::Summarize && selected {
                let val = &state.summary_feedback.value;
                let cur = state.summary_feedback.cursor.min(val.len());
                truncate_line(
                    &format!("{}: {}▏{}", opt.label(), &val[..cur], &val[cur..]),
                    content_width.saturating_sub(1).max(8),
                )
            } else {
                truncate_line(opt.label(), content_width.saturating_sub(1).max(8))
            };
            lines.push(Line::from(vec![
                Span::styled(marker, Style::default().fg(palette.brand)),
                Span::styled(
                    label,
                    if selected {
                        Style::default()
                            .fg(palette.text_primary)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(palette.text_secondary)
                    },
                ),
            ]));
        }
        if point
            .diff_stats
            .as_ref()
            .is_some_and(|s| !s.files_changed.is_empty())
        {
            lines.push(Line::from(Span::styled(
                truncate_line(
                    "⚠ Rewinding does not affect files edited manually outside Vesicle tools.",
                    content_width,
                ),
                Style::default().fg(palette.warn),
            )));
        }
        if point.checkpoint_tainted {
            lines.push(Line::from(Span::styled(
                truncate_line(
                    "⚠ This turn ran a host process; its file changes may not be restored.",
                    content_width,
                ),
                Style::default().fg(palette.error),
            )));
        }
        if point.failed_turn {
            lines.push(Line::from(Span::styled(
                truncate_line(
                    "⚠ This turn failed before a reply; its prompt was not delivered to the provider.",
                    content_width,
                ),
                Style::default().fg(palette.warn),
            )));
        }
        let hint = if state.busy {
            if state.restoring_option == Some(RewindRestoreOption::Summarize) {
                "Summarizing…"
            } else {
                "Restoring…"
            }
        } else {
            "↑/↓ choose · Enter select · Esc back"
        };
        lines.push(Line::from(Span::styled(
            truncate_line(hint, content_width),
            Style::default().fg(palette.text_dim),
        )));
    } else if state.points.is_empty() {
        lines.push(Line::from(Span::styled(
            "Nothing to rewind to yet.",
            Style::default().fg(palette.text_secondary),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            truncate_line(
                "Restore the code and/or conversation to the point before…",
                content_width,
            ),
            Style::default().fg(palette.text_secondary),
        )));
        let max_rows = usize::from(inner.height).saturating_sub(3).max(1);
        let total_rows = state.points.len() + 1;
        let start = visible_window_start(total_rows, state.selected, max_rows);
        for row_idx in start..(start + max_rows).min(total_rows) {
            let selected = row_idx == state.selected;
            let text = match state.points.get(row_idx) {
                Some(pt) => rewind_point_line(pt, content_width.saturating_sub(1).max(8)),
                None => "(current)".to_owned(),
            };
            lines.push(Line::from(vec![
                Span::styled(
                    if selected { ">" } else { " " },
                    Style::default()
                        .fg(palette.brand)
                        .add_modifier(if selected {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
                Span::styled(
                    text,
                    if selected {
                        Style::default()
                            .fg(palette.text_primary)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(palette.text_secondary)
                    },
                ),
            ]));
        }
        lines.push(Line::from(Span::styled(
            truncate_line("Enter to continue · Esc to exit", content_width),
            Style::default().fg(palette.text_dim),
        )));
    }

    render_padded_lines(inner, buf, lines, palette);
}

// ---------------------------------------------------------------------------
// BranchPickerState (any-depth candidate tree)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchBundleStatus {
    Bundled,
    Missing,
    Degraded,
}

impl BranchBundleStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bundled => "bundled",
            Self::Missing => "missing",
            Self::Degraded => "degraded",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchTreeCandidate {
    pub root_uuid: String,
    pub endpoint_uuid: String,
    pub excerpt: String,
    pub ts: String,
    pub active_path: bool,
    pub authored_turn_count: usize,
    pub bundle_status: BranchBundleStatus,
    pub tainted: bool,
    pub fork: Option<Box<BranchTreeFork>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchTreeFork {
    pub fork_record_uuid: String,
    pub prompt_excerpt: String,
    pub active_path: bool,
    pub candidates: Vec<BranchTreeCandidate>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BranchRow {
    Fork {
        key: String,
        depth: usize,
        fork: BranchTreeFork,
    },
    Candidate {
        key: String,
        depth: usize,
        candidate: BranchTreeCandidate,
    },
}

impl BranchRow {
    pub fn key(&self) -> &str {
        match self {
            Self::Fork { key, .. } | Self::Candidate { key, .. } => key,
        }
    }

    pub fn depth(&self) -> usize {
        match self {
            Self::Fork { depth, .. } | Self::Candidate { depth, .. } => *depth,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchConfirmKind {
    Switch,
    Regenerate,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchPickerConfirm {
    pub kind: BranchConfirmKind,
    pub fork: BranchTreeFork,
    pub candidate: Option<BranchTreeCandidate>,
    pub selected: usize,
    pub diff_stats: Option<RewindDiffStats>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchConfirmOption {
    Go,
    Nevermind,
}

pub fn branch_confirm_options(
    confirm: &BranchPickerConfirm,
) -> Vec<(BranchConfirmOption, &'static str)> {
    match confirm.kind {
        BranchConfirmKind::Regenerate => vec![
            (BranchConfirmOption::Go, "Regenerate this turn"),
            (BranchConfirmOption::Nevermind, "Never mind"),
        ],
        BranchConfirmKind::Switch => {
            let bundled = confirm
                .candidate
                .as_ref()
                .is_some_and(|c| c.bundle_status == BranchBundleStatus::Bundled);
            vec![
                (
                    BranchConfirmOption::Go,
                    if bundled {
                        "Switch candidate (conversation + files)"
                    } else {
                        "Switch conversation only (no saved file state)"
                    },
                ),
                (BranchConfirmOption::Nevermind, "Never mind"),
            ]
        }
    }
}

pub fn flatten_branch_rows(forks: &[BranchTreeFork], expanded: &[String]) -> Vec<BranchRow> {
    let expanded_set: HashSet<&str> = expanded.iter().map(String::as_str).collect();
    let mut rows = Vec::new();
    fn walk_fork(
        fork: &BranchTreeFork,
        depth: usize,
        expanded_set: &HashSet<&str>,
        rows: &mut Vec<BranchRow>,
    ) {
        rows.push(BranchRow::Fork {
            key: fork.fork_record_uuid.clone(),
            depth,
            fork: fork.clone(),
        });
        if !expanded_set.contains(fork.fork_record_uuid.as_str()) {
            return;
        }
        for candidate in &fork.candidates {
            rows.push(BranchRow::Candidate {
                key: candidate.root_uuid.clone(),
                depth: depth + 1,
                candidate: candidate.clone(),
            });
            if let Some(nested) = &candidate.fork
                && expanded_set.contains(candidate.root_uuid.as_str())
            {
                walk_fork(nested, depth + 2, expanded_set, rows);
            }
        }
    }
    for fork in forks {
        walk_fork(fork, 0, &expanded_set, &mut rows);
    }
    rows
}

pub fn active_path_expansion_keys(forks: &[BranchTreeFork]) -> Vec<String> {
    let mut keys = Vec::new();
    fn walk(fork: &BranchTreeFork, keys: &mut Vec<String>) {
        if !fork.active_path {
            return;
        }
        keys.push(fork.fork_record_uuid.clone());
        if let Some(active) = fork.candidates.iter().find(|c| c.active_path)
            && let Some(nested) = &active.fork
        {
            keys.push(active.root_uuid.clone());
            walk(nested, keys);
        }
    }
    for fork in forks {
        walk(fork, &mut keys);
    }
    keys
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BranchPickerOutcome {
    Ignored,
    Handled,
    Closed,
    /// Emitted only when the user opens the confirm step on a candidate so the
    /// host may optionally compute a read-only file-diff preview.
    ConfirmSwitchOpened {
        endpoint_uuid: String,
    },
    /// Emitted ONLY after the user explicitly confirms switching in the confirm
    /// step — zero disk writes occur during navigation.
    ConfirmSwitch {
        endpoint_uuid: String,
    },
    /// Emitted ONLY after the user explicitly confirms regenerating a fork.
    ConfirmRegenerate {
        fork_record_uuid: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchPickerState {
    pub forks: Vec<BranchTreeFork>,
    pub selected: usize,
    pub expanded: Vec<String>,
    pub confirm: Option<BranchPickerConfirm>,
    pub busy: bool,
    pub error: Option<String>,
}

impl BranchPickerState {
    pub fn new(forks: Vec<BranchTreeFork>) -> Self {
        let expanded = active_path_expansion_keys(&forks);
        let rows = flatten_branch_rows(&forks, &expanded);
        let mut active_index = 0usize;
        for (idx, row) in rows.iter().enumerate() {
            if let BranchRow::Candidate { candidate, .. } = row
                && candidate.active_path
            {
                active_index = idx;
            }
        }
        Self {
            forks,
            selected: active_index,
            expanded,
            confirm: None,
            busy: false,
            error: None,
        }
    }

    pub fn with_error(message: impl Into<String>) -> Self {
        Self {
            forks: Vec::new(),
            selected: 0,
            expanded: Vec::new(),
            confirm: None,
            busy: false,
            error: Some(message.into()),
        }
    }

    pub fn rows(&self) -> Vec<BranchRow> {
        flatten_branch_rows(&self.forks, &self.expanded)
    }

    pub fn set_confirm_diff_stats(&mut self, diff_stats: Option<RewindDiffStats>) {
        if let Some(confirm) = self.confirm.as_mut() {
            confirm.diff_stats = diff_stats;
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> BranchPickerOutcome {
        if matches!(key.kind, KeyEventKind::Release) {
            return BranchPickerOutcome::Ignored;
        }
        if self.busy {
            return BranchPickerOutcome::Handled;
        }
        if is_tab_key(key) {
            return BranchPickerOutcome::Handled;
        }
        if self.error.is_some() {
            if matches!(key.code, KeyCode::Esc) {
                return BranchPickerOutcome::Closed;
            }
            return BranchPickerOutcome::Handled;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Char('b' | 'B'))
        {
            return BranchPickerOutcome::Closed;
        }

        if let Some(confirm) = self.confirm.clone() {
            let options = branch_confirm_options(&confirm);
            if is_up_key(key)
                || (key.modifiers.is_empty() && matches!(key.code, KeyCode::Char('k')))
            {
                if let Some(c) = self.confirm.as_mut() {
                    c.selected = c.selected.saturating_sub(1);
                }
                return BranchPickerOutcome::Handled;
            }
            if is_down_key(key)
                || (key.modifiers.is_empty() && matches!(key.code, KeyCode::Char('j')))
            {
                if let Some(c) = self.confirm.as_mut() {
                    c.selected = (c.selected + 1).min(options.len() - 1);
                }
                return BranchPickerOutcome::Handled;
            }
            if matches!(key.code, KeyCode::Esc) {
                self.confirm = None;
                return BranchPickerOutcome::Handled;
            }
            if matches!(key.code, KeyCode::Enter) {
                let chosen = options.get(confirm.selected).map(|(opt, _)| *opt);
                if chosen == Some(BranchConfirmOption::Nevermind) {
                    self.confirm = None;
                    return BranchPickerOutcome::Handled;
                }
                return match confirm.kind {
                    BranchConfirmKind::Switch => {
                        if let Some(candidate) = confirm.candidate {
                            BranchPickerOutcome::ConfirmSwitch {
                                endpoint_uuid: candidate.endpoint_uuid,
                            }
                        } else {
                            BranchPickerOutcome::Handled
                        }
                    }
                    BranchConfirmKind::Regenerate => BranchPickerOutcome::ConfirmRegenerate {
                        fork_record_uuid: confirm.fork.fork_record_uuid,
                    },
                };
            }
            return BranchPickerOutcome::Handled;
        }

        let rows = self.rows();
        if rows.is_empty() {
            if matches!(key.code, KeyCode::Esc) {
                return BranchPickerOutcome::Closed;
            }
            return BranchPickerOutcome::Handled;
        }
        let last_index = rows.len() - 1;
        let current_idx = self.selected.min(last_index);
        let row = &rows[current_idx];

        if is_up_key(key) || (key.modifiers.is_empty() && matches!(key.code, KeyCode::Char('k'))) {
            self.selected = current_idx.saturating_sub(1);
            return BranchPickerOutcome::Handled;
        }
        if is_down_key(key) || (key.modifiers.is_empty() && matches!(key.code, KeyCode::Char('j')))
        {
            self.selected = (current_idx + 1).min(last_index);
            return BranchPickerOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Left)
            || (key.modifiers.is_empty() && matches!(key.code, KeyCode::Char('h')))
        {
            if self.expanded.iter().any(|k| k == row.key()) {
                let key_to_remove = row.key().to_owned();
                self.expanded.retain(|k| k != &key_to_remove);
                return BranchPickerOutcome::Handled;
            }
            let depth = row.depth();
            let mut target = current_idx;
            while target > 0 && rows[target].depth() >= depth {
                target -= 1;
            }
            self.selected = target;
            return BranchPickerOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Right)
            || (key.modifiers.is_empty() && matches!(key.code, KeyCode::Char('l')))
        {
            let k = row.key().to_owned();
            if !self.expanded.contains(&k) {
                self.expanded.push(k);
            }
            return BranchPickerOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Esc) {
            return BranchPickerOutcome::Closed;
        }
        if matches!(key.code, KeyCode::Enter) {
            match row {
                BranchRow::Fork { key, .. } => {
                    if !self.expanded.contains(key) {
                        self.expanded.push(key.clone());
                    }
                    return BranchPickerOutcome::Handled;
                }
                BranchRow::Candidate {
                    candidate, depth, ..
                } => {
                    if let Some(fork) = enclosing_fork(&rows, current_idx, *depth) {
                        let endpoint_uuid = candidate.endpoint_uuid.clone();
                        self.confirm = Some(BranchPickerConfirm {
                            kind: BranchConfirmKind::Switch,
                            fork,
                            candidate: Some(candidate.clone()),
                            selected: 0,
                            diff_stats: None,
                        });
                        return BranchPickerOutcome::ConfirmSwitchOpened { endpoint_uuid };
                    }
                    return BranchPickerOutcome::Handled;
                }
            }
        }
        if key.modifiers.is_empty()
            && matches!(key.code, KeyCode::Char('r'))
            && let BranchRow::Fork { fork, .. } = row
        {
            self.confirm = Some(BranchPickerConfirm {
                kind: BranchConfirmKind::Regenerate,
                fork: fork.clone(),
                candidate: None,
                selected: 0,
                diff_stats: None,
            });
            return BranchPickerOutcome::Handled;
        }
        BranchPickerOutcome::Handled
    }
}

fn enclosing_fork(rows: &[BranchRow], idx: usize, depth: usize) -> Option<BranchTreeFork> {
    for cursor in (0..idx).rev() {
        if let BranchRow::Fork {
            depth: fork_depth,
            fork,
            ..
        } = &rows[cursor]
            && *fork_depth < depth
        {
            return Some(fork.clone());
        }
    }
    None
}

pub fn render_branch_picker(
    area: Rect,
    buf: &mut Buffer,
    state: &BranchPickerState,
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
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(Span::styled(
        "Candidate tree",
        Style::default()
            .fg(palette.brand)
            .add_modifier(Modifier::BOLD),
    )));

    if let Some(err) = &state.error {
        lines.push(Line::from(Span::styled(
            format!(
                "Error: {}",
                truncate_line(err, content_width.saturating_sub(7).max(8))
            ),
            Style::default().fg(palette.error),
        )));
        lines.push(Line::from(Span::styled(
            "Esc to close",
            Style::default().fg(palette.text_dim),
        )));
        render_padded_lines(inner, buf, lines, palette);
        return;
    }

    if let Some(confirm) = &state.confirm {
        let header = match confirm.kind {
            BranchConfirmKind::Regenerate => format!(
                "Regenerate this turn: {}",
                clean_excerpt(&confirm.fork.prompt_excerpt)
            ),
            BranchConfirmKind::Switch => format!(
                "Switch to candidate: {}",
                clean_excerpt(
                    confirm
                        .candidate
                        .as_ref()
                        .map(|c| c.excerpt.as_str())
                        .unwrap_or("")
                )
            ),
        };
        let detail = match confirm.kind {
            BranchConfirmKind::Regenerate => {
                "A new candidate re-runs the turn; later turns leave the active branch."
            }
            BranchConfirmKind::Switch => {
                "The active branch moves to this candidate; later turns on the current path are kept but hidden."
            }
        };
        lines.push(Line::from(Span::styled(
            truncate_line(&header, content_width),
            Style::default().fg(palette.text_secondary),
        )));
        lines.push(Line::from(Span::styled(
            truncate_line(detail, content_width),
            Style::default().fg(palette.text_dim),
        )));
        for (idx, (_, label)) in branch_confirm_options(confirm).into_iter().enumerate() {
            let selected = idx == confirm.selected;
            lines.push(Line::from(vec![
                Span::styled(
                    if selected { ">" } else { " " },
                    Style::default().fg(palette.brand),
                ),
                Span::styled(
                    truncate_line(label, content_width.saturating_sub(1).max(8)),
                    if selected {
                        Style::default()
                            .fg(palette.text_primary)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(palette.text_secondary)
                    },
                ),
            ]));
        }
        if let Some(stats) = &confirm.diff_stats
            && !stats.files_changed.is_empty()
        {
            let plural = if stats.files_changed.len() == 1 {
                ""
            } else {
                "s"
            };
            let suffix = if stats.files_changed.len() > 3 {
                format!(
                    " · {} … +{} more",
                    stats.files_changed[..3].join(", "),
                    stats.files_changed.len() - 3
                )
            } else {
                String::new()
            };
            lines.push(Line::from(Span::styled(
                truncate_line(
                    &format!(
                        "Files: {} change{plural} +{} -{}{suffix}",
                        stats.files_changed.len(),
                        stats.insertions,
                        stats.deletions
                    ),
                    content_width,
                ),
                Style::default().fg(palette.text_secondary),
            )));
        }
        if confirm.kind == BranchConfirmKind::Switch
            && confirm
                .candidate
                .as_ref()
                .is_some_and(|c| c.bundle_status != BranchBundleStatus::Bundled)
        {
            lines.push(Line::from(Span::styled(
                truncate_line(
                    "⚠ No saved file state for this candidate: files will not switch.",
                    content_width,
                ),
                Style::default().fg(palette.warn),
            )));
        }
        if confirm.candidate.as_ref().is_some_and(|c| c.tainted) {
            lines.push(Line::from(Span::styled(
                truncate_line(
                    "⚠ This branch ran a host process; some file changes may be incomplete.",
                    content_width,
                ),
                Style::default().fg(palette.error),
            )));
        }
        let hint = if state.busy {
            "Switching…"
        } else {
            "↑/↓ choose · Enter confirm · Esc back"
        };
        lines.push(Line::from(Span::styled(
            truncate_line(hint, content_width),
            Style::default().fg(palette.text_dim),
        )));
    } else {
        let rows = state.rows();
        if rows.is_empty() {
            lines.push(Line::from(Span::styled(
                truncate_line(
                    "No candidate branches yet — Ctrl+R regenerates the last turn.",
                    content_width,
                ),
                Style::default().fg(palette.text_secondary),
            )));
        } else {
            let max_rows = usize::from(inner.height).saturating_sub(2).max(1);
            let start = visible_window_start(rows.len(), state.selected, max_rows);
            for (offset, row) in rows.iter().skip(start).take(max_rows).enumerate() {
                let idx = start + offset;
                let selected = idx == state.selected;
                let row_text =
                    branch_row_line(row, &state.expanded, content_width.saturating_sub(1).max(8));
                lines.push(Line::from(vec![
                    Span::styled(
                        if selected { ">" } else { " " },
                        Style::default()
                            .fg(palette.brand)
                            .add_modifier(if selected {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            }),
                    ),
                    Span::styled(
                        row_text,
                        if selected {
                            Style::default()
                                .fg(palette.text_primary)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(palette.text_secondary)
                        },
                    ),
                ]));
            }
            lines.push(Line::from(Span::styled(
                truncate_line(
                    "↑/↓ move · ←/→ fold/unfold · Enter switch · r regenerate · Esc close",
                    content_width,
                ),
                Style::default().fg(palette.text_dim),
            )));
        }
    }

    render_padded_lines(inner, buf, lines, palette);
}

fn branch_row_line(row: &BranchRow, expanded: &[String], width: usize) -> String {
    let indent = " ".repeat((row.depth() * 2).min(8));
    match row {
        BranchRow::Fork { key, fork, .. } => {
            let arrow = if expanded.contains(key) { "▾" } else { "▸" };
            let count = fork.candidates.len();
            let plural = if count == 1 { "" } else { "s" };
            let excerpt_clean = clean_excerpt(&fork.prompt_excerpt);
            let excerpt = if excerpt_clean.is_empty() {
                "(no prompt)"
            } else {
                &excerpt_clean
            };
            truncate_line(
                &format!("{indent}{arrow} {excerpt} · {count} candidate{plural}"),
                width,
            )
        }
        BranchRow::Candidate { candidate, .. } => {
            let marker = if candidate.active_path { "●" } else { "○" };
            let turns = if candidate.authored_turn_count > 0 {
                let plural = if candidate.authored_turn_count == 1 {
                    ""
                } else {
                    "s"
                };
                format!(" · +{} turn{plural}", candidate.authored_turn_count)
            } else {
                String::new()
            };
            let files = match candidate.bundle_status {
                BranchBundleStatus::Bundled => " · files",
                BranchBundleStatus::Degraded => " · files degraded",
                BranchBundleStatus::Missing => " · no file state",
            };
            truncate_line(
                &format!(
                    "{indent}{marker} {}{turns}{files}",
                    clean_excerpt(&candidate.excerpt)
                ),
                width,
            )
        }
    }
}

// ---------------------------------------------------------------------------
// SessionPickerState
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPendingGate {
    pub gate: String,
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPendingEngineSwitch {
    pub target_engine: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPendingQuestion {
    pub header: String,
    pub question: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPendingPermission {
    pub tool: String,
    pub command: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPendingQuality {
    pub state: String,
    pub finding_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSummary {
    pub session_id: String,
    pub title: Option<String>,
    pub preview: String,
    pub record_count: usize,
    pub updated_at: String,
    pub pending_gate: Option<SessionPendingGate>,
    pub pending_engine_switch: Option<SessionPendingEngineSwitch>,
    pub pending_user_question: Option<SessionPendingQuestion>,
    pub pending_permission: Option<SessionPendingPermission>,
    pub pending_quality: Option<SessionPendingQuality>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionPickerOutcome {
    Ignored,
    Handled,
    Closed,
    Selected(Box<SessionSummary>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPickerState {
    pub sessions: Vec<SessionSummary>,
    pub selected: usize,
    pub busy: bool,
}

impl SessionPickerState {
    pub fn new(sessions: Vec<SessionSummary>) -> Self {
        Self {
            sessions,
            selected: 0,
            busy: false,
        }
    }

    pub fn selected_session(&self) -> Option<&SessionSummary> {
        self.sessions.get(self.selected)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SessionPickerOutcome {
        if matches!(key.kind, KeyEventKind::Release) {
            return SessionPickerOutcome::Ignored;
        }
        if self.busy {
            return SessionPickerOutcome::Handled;
        }
        if is_tab_key(key) {
            return SessionPickerOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Esc) {
            return SessionPickerOutcome::Closed;
        }
        if self.sessions.is_empty() {
            return SessionPickerOutcome::Ignored;
        }
        if is_up_key(key) {
            self.selected = (self.selected + self.sessions.len() - 1) % self.sessions.len();
            return SessionPickerOutcome::Handled;
        }
        if is_down_key(key) {
            self.selected = (self.selected + 1) % self.sessions.len();
            return SessionPickerOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Enter)
            && let Some(session) = self.sessions.get(self.selected).cloned()
        {
            return SessionPickerOutcome::Selected(Box::new(session));
        }
        SessionPickerOutcome::Ignored
    }
}

pub fn session_picker_line(
    session: &SessionSummary,
    index: usize,
    selected: bool,
    width: usize,
) -> String {
    let marker = if selected { ">" } else { " " };
    let mut badges = String::new();
    if let Some(gate) = &session.pending_gate {
        badges.push_str(&format!(" [gate:{}]", gate.gate));
    }
    if let Some(eng) = &session.pending_engine_switch {
        badges.push_str(&format!(" [engine:{}]", eng.target_engine));
    }
    if let Some(q) = &session.pending_user_question {
        badges.push_str(&format!(" [question:{}]", q.header));
    }
    if let Some(p) = &session.pending_permission {
        badges.push_str(&format!(" [permission:{}]", p.tool));
    }
    if let Some(qual) = &session.pending_quality {
        let tag = if qual.state == "interrupted" {
            "interrupted"
        } else {
            "decision"
        };
        badges.push_str(&format!(" [quality:{tag}]"));
    }
    let id_short: String = session.session_id.chars().take(24).collect();
    let primary = session.title.as_deref().unwrap_or(&id_short);
    let head = format!("{marker}{}. {primary}{badges}", index + 1);
    let detail = if session.title.is_some() {
        format!(
            "{} ({} records) · {id_short}",
            session.preview, session.record_count
        )
    } else {
        format!("{} ({} records)", session.preview, session.record_count)
    };
    truncate_line(&format!("{head}  {detail}"), width)
}

pub fn render_session_picker(
    area: Rect,
    buf: &mut Buffer,
    state: &SessionPickerState,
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
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(
            "Resume Session",
            Style::default()
                .fg(palette.brand)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "  ↑/↓ choose · Enter resume · Esc close",
            Style::default().fg(palette.text_dim),
        ),
    ]));
    let max_rows = usize::from(inner.height).saturating_sub(1).max(1);
    let start = visible_window_start(state.sessions.len(), state.selected, max_rows);
    for (offset, session) in state.sessions.iter().skip(start).take(max_rows).enumerate() {
        let idx = start + offset;
        let selected = idx == state.selected;
        lines.push(Line::from(Span::styled(
            session_picker_line(session, idx, selected, content_width),
            if selected {
                Style::default()
                    .fg(palette.text_primary)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(palette.text_secondary)
            },
        )));
    }
    render_padded_lines(inner, buf, lines, palette);
}

// ---------------------------------------------------------------------------
// SkillPickerState (activatable catalog + scope badge + optional task input)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillCatalogItem {
    pub name: String,
    pub scope: String,
    pub description: String,
    pub script_count: usize,
}

impl SkillCatalogItem {
    pub fn to_option_item(&self) -> OptionItem {
        let script_tag = if self.script_count > 0 {
            let plural = if self.script_count > 1 { "s" } else { "" };
            format!(" · {} script{plural}", self.script_count)
        } else {
            String::new()
        };
        OptionItem::new(
            self.name.clone(),
            self.name.clone(),
            Some(format!("[{}]{script_tag} {}", self.scope, self.description)),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkillPickerOutcome {
    Ignored,
    Handled,
    Closed,
    Activate { name: String, task: Option<String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillPickerState {
    pub items: Vec<SkillCatalogItem>,
    pub selected: usize,
    pub task: ComposerState,
    pub busy: bool,
}

impl SkillPickerState {
    pub fn new(items: Vec<SkillCatalogItem>) -> Self {
        Self {
            items,
            selected: 0,
            task: ComposerState::new(),
            busy: false,
        }
    }

    pub fn title(&self) -> String {
        if self.items.is_empty() {
            "No skills available".to_owned()
        } else {
            format!("Skills ({})", self.items.len())
        }
    }

    pub fn option_items(&self) -> Vec<OptionItem> {
        self.items
            .iter()
            .map(SkillCatalogItem::to_option_item)
            .collect()
    }

    pub fn selected_item(&self) -> Option<&SkillCatalogItem> {
        self.items.get(self.selected)
    }

    pub fn handle_key(&mut self, key: KeyEvent, columns: Option<usize>) -> SkillPickerOutcome {
        if matches!(key.kind, KeyEventKind::Release) {
            return SkillPickerOutcome::Ignored;
        }
        if self.busy {
            return SkillPickerOutcome::Handled;
        }
        if is_tab_key(key) {
            return SkillPickerOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Esc) {
            return SkillPickerOutcome::Closed;
        }
        if self.items.is_empty() {
            return SkillPickerOutcome::Ignored;
        }
        if is_up_key(key) {
            self.selected = (self.selected + self.items.len() - 1) % self.items.len();
            return SkillPickerOutcome::Handled;
        }
        if is_down_key(key) {
            self.selected = (self.selected + 1) % self.items.len();
            return SkillPickerOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Enter)
            && let Some(item) = self.items.get(self.selected)
        {
            let trimmed = self.task.value.trim();
            let task = (!trimmed.is_empty()).then(|| trimmed.to_owned());
            return SkillPickerOutcome::Activate {
                name: item.name.clone(),
                task,
            };
        }
        if is_plain_printable_key(key)
            || matches!(
                key.code,
                KeyCode::Backspace
                    | KeyCode::Delete
                    | KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Home
                    | KeyCode::End
            )
        {
            let outcome = self.task.apply_key(key, columns);
            if outcome.handled {
                return SkillPickerOutcome::Handled;
            }
        }
        SkillPickerOutcome::Ignored
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        if self.busy || self.items.is_empty() {
            return false;
        }
        self.task.paste_text(text);
        true
    }
}

pub fn render_skill_picker(
    area: Rect,
    buf: &mut Buffer,
    state: &SkillPickerState,
    palette: &ThemePalette,
) {
    let options = state.option_items();
    let title = state.title();
    let show_task = !state.task.is_empty() || area.height >= 6;
    if !show_task {
        render_option_picker_rows(
            area,
            buf,
            &title,
            &options,
            state.selected,
            Some("↑/↓ choose · Enter activate · Esc close"),
            palette,
        );
        return;
    }
    if area.width < 4 || area.height < 4 {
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
    let hint = "↑/↓ choose · Enter activate · Esc close";
    let title_budget = content_width.saturating_sub(display_width(hint) + 2).max(8);

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(
            truncate_line(&title, title_budget),
            Style::default()
                .fg(palette.brand)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("  {hint}"), Style::default().fg(palette.text_dim)),
    ]));

    let list_rows = usize::from(inner.height).saturating_sub(2).max(1);
    let start = visible_window_start(options.len(), state.selected, list_rows);
    for (offset, item) in options.iter().skip(start).take(list_rows).enumerate() {
        let idx = start + offset;
        lines.push(super::format_option_picker_row(
            item,
            idx == state.selected,
            content_width,
            palette,
        ));
    }

    let task_line = if state.task.value.is_empty() {
        Line::from(vec![
            Span::styled("Task: ", Style::default().fg(palette.text_dim)),
            Span::styled(
                truncate_line(
                    "optional task note…",
                    content_width.saturating_sub(6).max(8),
                ),
                Style::default().fg(palette.text_dim),
            ),
        ])
    } else {
        let cur = state.task.cursor.min(state.task.value.len());
        let with_cursor = format!("{}▏{}", &state.task.value[..cur], &state.task.value[cur..]);
        Line::from(vec![
            Span::styled("Task: ", Style::default().fg(palette.brand)),
            Span::styled(
                truncate_line(&with_cursor, content_width.saturating_sub(6).max(8)),
                Style::default().fg(palette.text_primary),
            ),
        ])
    };
    lines.push(task_line);
    render_padded_lines(inner, buf, lines, palette);
}

// ---------------------------------------------------------------------------
// ModelPickerState (2-stage provider -> model)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelPickerStep {
    Provider,
    Model,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelPickerOutcome {
    Ignored,
    Handled,
    Closed,
    Selected {
        provider_id: String,
        model_id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelPickerState {
    pub step: ModelPickerStep,
    pub provider_id: Option<String>,
    pub selected: usize,
    pub busy: bool,
}

impl Default for ModelPickerState {
    fn default() -> Self {
        Self::new()
    }
}

impl ModelPickerState {
    pub fn new() -> Self {
        Self {
            step: ModelPickerStep::Provider,
            provider_id: None,
            selected: 0,
            busy: false,
        }
    }

    pub fn title(&self) -> String {
        match self.step {
            ModelPickerStep::Provider => "Select provider".to_owned(),
            ModelPickerStep::Model => format!(
                "Select model · {}",
                self.provider_id.as_deref().unwrap_or("")
            ),
        }
    }

    pub fn items(&self, registry: &ProviderRegistry) -> Vec<OptionItem> {
        match self.step {
            ModelPickerStep::Provider => provider_option_items(registry),
            ModelPickerStep::Model => {
                model_option_items(registry, self.provider_id.as_deref().unwrap_or(""))
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, registry: &ProviderRegistry) -> ModelPickerOutcome {
        if matches!(key.kind, KeyEventKind::Release) {
            return ModelPickerOutcome::Ignored;
        }
        if self.busy {
            return ModelPickerOutcome::Handled;
        }
        if is_tab_key(key) {
            return ModelPickerOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Esc) {
            return if self.step == ModelPickerStep::Model {
                self.step = ModelPickerStep::Provider;
                self.provider_id = None;
                self.selected = 0;
                ModelPickerOutcome::Handled
            } else {
                ModelPickerOutcome::Closed
            };
        }
        let items = self.items(registry);
        if items.is_empty() {
            return ModelPickerOutcome::Ignored;
        }
        if is_up_key(key) {
            self.selected = (self.selected + items.len() - 1) % items.len();
            return ModelPickerOutcome::Handled;
        }
        if is_down_key(key) {
            self.selected = (self.selected + 1) % items.len();
            return ModelPickerOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Enter)
            && let Some(item) = items.get(self.selected)
        {
            return match self.step {
                ModelPickerStep::Provider => {
                    self.step = ModelPickerStep::Model;
                    self.provider_id = Some(item.id.clone());
                    self.selected = 0;
                    ModelPickerOutcome::Handled
                }
                ModelPickerStep::Model => ModelPickerOutcome::Selected {
                    provider_id: self.provider_id.clone().unwrap_or_default(),
                    model_id: item.id.clone(),
                },
            };
        }
        ModelPickerOutcome::Ignored
    }
}

pub fn render_model_picker(
    area: Rect,
    buf: &mut Buffer,
    state: &ModelPickerState,
    registry: Option<&ProviderRegistry>,
    palette: &ThemePalette,
) {
    let items = registry.map(|reg| state.items(reg)).unwrap_or_default();
    render_option_picker_rows(
        area,
        buf,
        &state.title(),
        &items,
        state.selected,
        Some("↑/↓ choose · Enter select · Esc back"),
        palette,
    );
}

// ---------------------------------------------------------------------------
// QualityPickerState (mode -> provider -> model, require_change_judge rule)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QualityPickerStep {
    Mode,
    Provider,
    Model,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QualityPickerOutcome {
    Ignored,
    Handled,
    Status(String),
    Closed(String),
    CommitOff(QualityJudgeCandidate),
    CommitObserve(QualityJudgeCandidate),
    StageRewrite(QualityJudgeCandidate),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QualityPickerState {
    pub step: QualityPickerStep,
    pub selected: usize,
    pub candidate: QualityJudgeCandidate,
    pub current_mode: ExperimentalQualityMode,
    pub current_tuple: Option<QualityJudgeCandidate>,
    pub browsing_provider: Option<String>,
    /// True when a retained profile exists but cannot be enabled (no longer
    /// resolves or lacks its key). While true, `observe` and `rewrite` route
    /// to Change Judge instead of silently substituting the active model.
    pub require_change_judge: bool,
    pub busy: bool,
}

impl QualityPickerState {
    pub fn new(
        current_mode: ExperimentalQualityMode,
        candidate: QualityJudgeCandidate,
        current_tuple: Option<QualityJudgeCandidate>,
        require_change_judge: bool,
    ) -> Self {
        Self {
            step: QualityPickerStep::Mode,
            selected: mode_index_for(current_mode),
            candidate,
            current_mode,
            current_tuple,
            browsing_provider: None,
            require_change_judge,
            busy: false,
        }
    }

    pub fn from_active_fallback(
        current_mode: ExperimentalQualityMode,
        active_provider: impl Into<String>,
        active_model: impl Into<String>,
    ) -> Self {
        Self::new(
            current_mode,
            QualityJudgeCandidate {
                provider_alias: active_provider.into(),
                model_id: active_model.into(),
                judge_timeout_ms: DEFAULT_EXPERIMENTAL_QUALITY_TIMEOUT_MS,
            },
            None,
            false,
        )
    }

    pub fn title(&self) -> String {
        match self.step {
            QualityPickerStep::Mode => {
                format!(
                    "Experimental Semantic Judge · {}",
                    self.current_mode.as_str()
                )
            }
            QualityPickerStep::Provider => "Change Judge · provider".to_owned(),
            QualityPickerStep::Model => format!(
                "Change Judge · model · {}",
                self.browsing_provider
                    .as_deref()
                    .unwrap_or(&self.candidate.provider_alias)
            ),
        }
    }

    pub fn items(&self, registry: Option<&ProviderRegistry>) -> Vec<OptionItem> {
        match self.step {
            QualityPickerStep::Mode => vec![
                OptionItem::new("off", "Off", Some("No Judge requests".to_owned())),
                OptionItem::new(
                    "observe",
                    "Review only",
                    Some("Record experimental findings; no revisions".to_owned()),
                ),
                OptionItem::new(
                    "rewrite",
                    "Review and revise",
                    Some("May request up to two Engine revisions".to_owned()),
                ),
                OptionItem::new(
                    "change-judge",
                    "Change Judge",
                    Some(format!(
                        "{}/{}",
                        self.candidate.provider_alias, self.candidate.model_id
                    )),
                ),
            ],
            QualityPickerStep::Provider => registry.map(provider_option_items).unwrap_or_default(),
            QualityPickerStep::Model => registry
                .map(|reg| {
                    model_option_items(
                        reg,
                        self.browsing_provider
                            .as_deref()
                            .unwrap_or(&self.candidate.provider_alias),
                    )
                })
                .unwrap_or_default(),
        }
    }

    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        registry: Option<&ProviderRegistry>,
    ) -> QualityPickerOutcome {
        if matches!(key.kind, KeyEventKind::Release) {
            return QualityPickerOutcome::Ignored;
        }
        if self.busy {
            return QualityPickerOutcome::Handled;
        }
        if is_tab_key(key) {
            return QualityPickerOutcome::Handled;
        }
        if matches!(key.code, KeyCode::Esc) {
            return match self.step {
                QualityPickerStep::Mode => {
                    QualityPickerOutcome::Closed("quality settings cancelled".to_owned())
                }
                QualityPickerStep::Provider => {
                    self.step = QualityPickerStep::Mode;
                    self.selected = mode_index_for(self.current_mode);
                    QualityPickerOutcome::Handled
                }
                QualityPickerStep::Model => {
                    let alias = self
                        .browsing_provider
                        .as_deref()
                        .unwrap_or(&self.candidate.provider_alias);
                    self.step = QualityPickerStep::Provider;
                    self.selected = provider_index(registry, alias);
                    QualityPickerOutcome::Handled
                }
            };
        }

        let items = self.items(registry);
        if items.is_empty() {
            return QualityPickerOutcome::Ignored;
        }
        if is_up_key(key) {
            self.selected = (self.selected + items.len() - 1) % items.len();
            return QualityPickerOutcome::Handled;
        }
        if is_down_key(key) {
            self.selected = (self.selected + 1) % items.len();
            return QualityPickerOutcome::Handled;
        }
        if !matches!(key.code, KeyCode::Enter) {
            return QualityPickerOutcome::Ignored;
        }
        let Some(selected) = items.get(self.selected) else {
            return QualityPickerOutcome::Handled;
        };

        match self.step {
            QualityPickerStep::Mode => self.select_mode(&selected.id, registry),
            QualityPickerStep::Provider => {
                self.step = QualityPickerStep::Model;
                self.browsing_provider = Some(selected.id.clone());
                self.selected = 0;
                QualityPickerOutcome::Handled
            }
            QualityPickerStep::Model => {
                let provider_alias = self
                    .browsing_provider
                    .clone()
                    .unwrap_or_else(|| self.candidate.provider_alias.clone());
                self.candidate = QualityJudgeCandidate {
                    provider_alias,
                    model_id: selected.id.clone(),
                    judge_timeout_ms: self.candidate.judge_timeout_ms,
                };
                self.step = QualityPickerStep::Mode;
                self.selected = mode_index_for(self.current_mode);
                self.require_change_judge = false;
                QualityPickerOutcome::Status(format!(
                    "Judge candidate: {}/{}",
                    self.candidate.provider_alias, self.candidate.model_id
                ))
            }
        }
    }

    fn select_mode(
        &mut self,
        id: &str,
        registry: Option<&ProviderRegistry>,
    ) -> QualityPickerOutcome {
        match id {
            "change-judge" => {
                self.step = QualityPickerStep::Provider;
                self.selected = provider_index(registry, &self.candidate.provider_alias);
                QualityPickerOutcome::Handled
            }
            "off" => {
                if self.current_mode == ExperimentalQualityMode::Off
                    && self.current_tuple.as_ref() == Some(&self.candidate)
                {
                    return QualityPickerOutcome::Closed("Semantic Judge is off".to_owned());
                }
                QualityPickerOutcome::CommitOff(self.candidate.clone())
            }
            "observe" | "rewrite" if self.require_change_judge => {
                self.step = QualityPickerStep::Provider;
                self.selected = provider_index(registry, &self.candidate.provider_alias);
                QualityPickerOutcome::Status(
                    "retained Judge profile is unavailable; use Change Judge to pick a valid profile"
                        .to_owned(),
                )
            }
            "observe" => {
                if self.current_mode == ExperimentalQualityMode::Observe
                    && self.current_tuple.as_ref() == Some(&self.candidate)
                {
                    return QualityPickerOutcome::Closed(
                        "Semantic Judge observe already active".to_owned(),
                    );
                }
                QualityPickerOutcome::CommitObserve(self.candidate.clone())
            }
            "rewrite" => {
                if self.current_mode == ExperimentalQualityMode::Rewrite
                    && self.current_tuple.as_ref() == Some(&self.candidate)
                {
                    return QualityPickerOutcome::Closed(
                        "Semantic Judge rewrite already active".to_owned(),
                    );
                }
                QualityPickerOutcome::StageRewrite(self.candidate.clone())
            }
            _ => QualityPickerOutcome::Handled,
        }
    }
}

pub fn render_quality_picker(
    area: Rect,
    buf: &mut Buffer,
    state: &QualityPickerState,
    registry: Option<&ProviderRegistry>,
    palette: &ThemePalette,
) {
    let items = state.items(registry);
    render_option_picker_rows(
        area,
        buf,
        &state.title(),
        &items,
        state.selected,
        Some("↑/↓ choose · Enter select · Esc back"),
        palette,
    );
}

fn mode_index_for(mode: ExperimentalQualityMode) -> usize {
    match mode {
        ExperimentalQualityMode::Off => 0,
        ExperimentalQualityMode::Observe => 1,
        ExperimentalQualityMode::Rewrite => 2,
    }
}

fn provider_index(registry: Option<&ProviderRegistry>, provider_id: &str) -> usize {
    let Some(reg) = registry else {
        return 0;
    };
    reg.providers
        .iter()
        .position(|p| p.id == provider_id)
        .unwrap_or(0)
}

fn clean_excerpt(content: &str) -> String {
    content.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn visible_window_start(total: usize, selected: usize, max_rows: usize) -> usize {
    let max_rows = max_rows.max(1);
    if total <= max_rows {
        return 0;
    }
    let bounded = selected.min(total - 1);
    bounded
        .saturating_sub(max_rows / 2)
        .min(total.saturating_sub(max_rows))
}
