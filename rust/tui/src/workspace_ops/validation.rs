//! Workspace B4 in-page artifact validation: path-owned current/stale
//! snapshots backed by `vesicle-validators`, anchor-based 1-indexed line jumps,
//! `v` findings panel state machine, and 80-col-safe Ratatui rendering.

use std::{fs, path::Path, time::SystemTime};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Widget},
};
use vesicle_i18n::{Locale, current_locale};
use vesicle_tools::roots::is_scratch_project_path;
use vesicle_validators::{ARTIFACT_VALIDATOR_NAMES, validate_content};

use crate::{
    format::{display_width, truncate_line, truncate_middle},
    theme::ThemePalette,
    workspace_ops::{
        file_ops::{FileOpOutcome, is_symlink_or_reparse_point},
        status_bar::{
            FindingsStatusInput, StatusTone, findings_status, render_workspace_status_bar,
        },
    },
};

/// Disk identity stamp used to verify that a cached validation snapshot or
/// open buffer still corresponds to the same on-disk file revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileIdentity {
    pub len: u64,
    pub modified: Option<SystemTime>,
    #[cfg(unix)]
    pub dev: u64,
    #[cfg(unix)]
    pub ino: u64,
}

impl FileIdentity {
    /// Capture disk identity via `symlink_metadata` (never follows symlinks or
    /// Windows NTFS reparse points). Returns `None` if the path does not exist,
    /// is a symlink/reparse point, or cannot be inspected.
    pub fn from_path(path: &Path) -> Option<Self> {
        let meta = fs::symlink_metadata(path).ok()?;
        if is_symlink_or_reparse_point(&meta) {
            return None;
        }
        Some(Self::from_metadata(&meta))
    }

    pub fn from_metadata(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                len: meta.len(),
                modified: meta.modified().ok(),
                dev: meta.dev(),
                ino: meta.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                len: meta.len(),
                modified: meta.modified().ok(),
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidationSeverity {
    Error,
    Warning,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FindingLocation {
    /// 1-indexed line number in the document, or `None` when unresolvable.
    pub line: Option<usize>,
    /// True when an explicit section header or frontmatter key anchor matched.
    pub anchored: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocatedFinding {
    pub severity: ValidationSeverity,
    pub validator: String,
    pub text: String,
    /// 1-indexed line jump target in the open document.
    pub line: Option<usize>,
    pub anchored: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidationVerdict {
    NoMatch,
    Passed,
    Issues { errors: usize, warnings: usize },
}

/// Strictly path-owned validation snapshot.
///
/// The `stale` flag collapses the projected summary to a neutral
/// `validation stale` without discarding the underlying verdict/findings, so
/// undo-back-to-clean restores the previous verdict without re-running
/// validators on every keystroke.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathValidationSnapshot {
    pub path: String,
    pub verdict: ValidationVerdict,
    pub findings: Vec<LocatedFinding>,
    pub stale: bool,
}

impl PathValidationSnapshot {
    /// Action-free semantic verdict localized for the active `vesicle-i18n`
    /// locale. Never embeds keybind instructions (`v`, `Enter`, `jump`, etc.).
    pub fn summary(&self) -> String {
        self.summary_for(current_locale())
    }

    /// Action-free semantic verdict localized for `locale`.
    pub fn summary_for(&self, locale: Locale) -> String {
        if self.stale {
            return match locale {
                Locale::En => "validation stale".into(),
                Locale::ZhCn => "校验已过期".into(),
            };
        }
        match self.verdict {
            ValidationVerdict::NoMatch => match locale {
                Locale::En => "no validator matched".into(),
                Locale::ZhCn => "无匹配校验器".into(),
            },
            ValidationVerdict::Passed => match locale {
                Locale::En => "✓ passed".into(),
                Locale::ZhCn => "✓ 校验通过".into(),
            },
            ValidationVerdict::Issues { errors, warnings } => {
                let mut parts = Vec::with_capacity(2);
                if errors > 0 {
                    parts.push(format!("✗ {errors}"));
                }
                if warnings > 0 {
                    parts.push(format!("⚠ {warnings}"));
                }
                if parts.is_empty() {
                    match locale {
                        Locale::En => "✓ passed".into(),
                        Locale::ZhCn => "✓ 校验通过".into(),
                    }
                } else {
                    parts.join(" · ")
                }
            }
        }
    }

    /// Semantic status-line tone, or `None` when the snapshot is neutral
    /// (`stale` or `NoMatch` — a stale verdict never borrows old pass/fail colour).
    pub fn status_tone(&self) -> Option<StatusTone> {
        if self.stale {
            return None;
        }
        match self.verdict {
            ValidationVerdict::NoMatch => None,
            ValidationVerdict::Passed => Some(StatusTone::Success),
            ValidationVerdict::Issues { errors, warnings } => {
                if errors > 0 {
                    Some(StatusTone::Error)
                } else if warnings > 0 {
                    Some(StatusTone::Warn)
                } else {
                    Some(StatusTone::Success)
                }
            }
        }
    }

    pub fn is_ok(&self) -> bool {
        !self.stale
            && match self.verdict {
                ValidationVerdict::Passed | ValidationVerdict::NoMatch => true,
                ValidationVerdict::Issues { errors, .. } => errors == 0,
            }
    }
}

/// Normalize a project-relative path to forward slashes for identity comparison.
pub fn normalize_rel_path(path: &str) -> String {
    let mut normalized = path.trim().replace('\\', "/");
    while let Some(stripped) = normalized.strip_prefix("./") {
        normalized = stripped.to_owned();
    }
    normalized.trim_end_matches('/').to_owned()
}

/// Whether `rel_path` is eligible for Workspace artifact validation.
///
/// Per `STATUS.md`, the scratch root `tmp/` is excluded from `/validate`, the
/// Artifact Workbench, and Workspace artifact validation.
pub fn is_validation_eligible_path(rel_path: &str) -> bool {
    let normalized = normalize_rel_path(rel_path);
    if normalized.is_empty() || normalized.contains('\0') || normalized.starts_with('/') {
        return false;
    }
    if is_scratch_project_path(&normalized) {
        return false;
    }
    true
}

/// Run the shared `ARTIFACT_VALIDATOR_NAMES` (`character-card`, `scenario-card`)
/// over `content`, binding the resulting snapshot to `rel_path`.
///
/// Paths under `tmp/` are excluded and return `ValidationVerdict::NoMatch`.
pub fn run_validation(rel_path: &str, content: &str) -> PathValidationSnapshot {
    run_validation_with(rel_path, content, &ARTIFACT_VALIDATOR_NAMES)
}

/// Run an explicit list of `vesicle-validators` names over `content`, respecting
/// the `tmp/` scratch-root exclusion.
pub fn run_validation_with(
    rel_path: &str,
    content: &str,
    validator_names: &[&str],
) -> PathValidationSnapshot {
    let path = normalize_rel_path(rel_path);
    if !is_validation_eligible_path(&path) {
        return PathValidationSnapshot {
            path,
            verdict: ValidationVerdict::NoMatch,
            findings: Vec::new(),
            stale: false,
        };
    }

    let outcome = match validate_content(validator_names, content) {
        Ok(Some(outcome)) => outcome,
        Ok(None) | Err(_) => {
            return PathValidationSnapshot {
                path,
                verdict: ValidationVerdict::NoMatch,
                findings: Vec::new(),
                stale: false,
            };
        }
    };

    let mut findings = Vec::new();
    let mut errors = 0usize;
    let mut warnings = 0usize;
    for entry in outcome.results {
        for text in entry.result.errors {
            let loc = locate_finding(content, &text);
            findings.push(LocatedFinding {
                severity: ValidationSeverity::Error,
                validator: entry.name.to_owned(),
                text,
                line: loc.line,
                anchored: loc.anchored,
            });
            errors += 1;
        }
        for text in entry.result.warnings {
            let loc = locate_finding(content, &text);
            findings.push(LocatedFinding {
                severity: ValidationSeverity::Warning,
                validator: entry.name.to_owned(),
                text,
                line: loc.line,
                anchored: loc.anchored,
            });
            warnings += 1;
        }
    }

    let verdict = if errors == 0 && warnings == 0 {
        ValidationVerdict::Passed
    } else {
        ValidationVerdict::Issues { errors, warnings }
    };

    PathValidationSnapshot {
        path,
        verdict,
        findings,
        stale: false,
    }
}

/// Compute the 1-indexed line jump target in `content` for `finding`.
pub fn find_finding_line(content: &str, finding: &LocatedFinding) -> Option<usize> {
    locate_finding(content, &finding.text).line
}

/// Resolve a validator finding message to a 1-indexed buffer line.
///
/// Extracts candidate section headers (`## ...`, `### ...`) and quoted
/// frontmatter keys (`"archetype"` -> `archetype:`) and returns the first match
/// in `content` (`anchored: true`). Findings about missing fields/sections fall
/// back to the frontmatter closing `---` line (or line 1 if absent) with
/// `anchored: false`.
pub fn locate_finding(content: &str, finding_text: &str) -> FindingLocation {
    for anchor in extract_anchors(finding_text) {
        if let Some(offset) = content.find(&anchor) {
            return FindingLocation {
                line: Some(line_at_1_indexed(content, offset)),
                anchored: true,
            };
        }
    }
    FindingLocation {
        line: Some(frontmatter_end_line_1_indexed(content)),
        anchored: false,
    }
}

/// Extract candidate anchors from a validator finding message, most-specific first.
pub fn extract_anchors(text: &str) -> Vec<String> {
    const HEADING_SUFFIXES: [&str; 3] =
        [" is empty", " is out of order", " must appear exactly once"];
    let mut anchors = Vec::new();
    let bytes = text.as_bytes();

    // 1. Markdown headings: `#{2,}\s+[^.,;)\n\r"]+`
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'#' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'#' {
                i += 1;
            }
            let hashes = i - start;
            if hashes >= 2 && i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                    i += 1;
                }
                let body_start = i;
                while i < bytes.len()
                    && !matches!(bytes[i], b'.' | b',' | b';' | b')' | b'\n' | b'\r' | b'"')
                {
                    i += 1;
                }
                if i > body_start {
                    let raw = text[start..i].trim();
                    if !raw.is_empty() {
                        let stripped = HEADING_SUFFIXES
                            .iter()
                            .find_map(|suffix| raw.strip_suffix(suffix))
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if let Some(clean) = stripped {
                            push_unique(&mut anchors, clean.to_owned());
                        }
                        push_unique(&mut anchors, raw.to_owned());
                    }
                }
                continue;
            }
        }
        i += 1;
    }

    // 2. Quoted YAML frontmatter keys: `"([A-Za-z_][A-Za-z0-9_]*)"` -> `<key>:`
    let mut j = 0;
    while j < bytes.len() {
        if bytes[j] == b'"' {
            let start = j + 1;
            if let Some(rel_end) = text[start..].find('"') {
                let candidate = &text[start..start + rel_end];
                if is_yaml_key_ident(candidate) {
                    push_unique(&mut anchors, format!("{candidate}:"));
                }
                j = start + rel_end + 1;
                continue;
            }
        }
        j += 1;
    }

    anchors
}

fn push_unique(list: &mut Vec<String>, item: String) {
    if !list.contains(&item) {
        list.push(item);
    }
}

fn is_yaml_key_ident(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn line_at_1_indexed(content: &str, byte_offset: usize) -> usize {
    content[..byte_offset]
        .bytes()
        .filter(|&b| b == b'\n')
        .count()
        + 1
}

fn frontmatter_end_line_1_indexed(content: &str) -> usize {
    let mut lines = content.split('\n').enumerate();
    let first_non_empty = lines.find(|(_, line)| !line.trim().is_empty());
    let Some((_, first_line)) = first_non_empty else {
        return 1;
    };
    if first_line.trim() != "---" {
        return 1;
    }
    for (idx, line) in lines {
        if line.trim() == "---" {
            return idx + 1;
        }
    }
    1
}

// ---------------------------------------------------------------------------
// ValidationPanelState (`v` toggle + navigation + Ratatui renderer)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ValidationKeyOutcome {
    Ignored,
    Consumed,
    Closed,
    JumpTo {
        path: String,
        /// 1-indexed line in the open document.
        line: usize,
    },
}

/// Owns the path-bound validation snapshot, disk identity stamp, and `v`
/// findings panel navigation state.
#[derive(Clone, Debug, Default)]
pub struct ValidationPanelState {
    snapshot: Option<PathValidationSnapshot>,
    stamp: Option<FileIdentity>,
    open: bool,
    selected: usize,
}

impl ValidationPanelState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn open_panel(&mut self) {
        self.open = true;
        self.clamp_selection();
    }

    pub fn close_panel(&mut self) {
        self.open = false;
    }

    pub fn toggle_panel(&mut self) {
        self.open = !self.open;
        if self.open {
            self.clamp_selection();
        }
    }

    pub fn selected_index(&self) -> usize {
        self.selected
    }

    pub fn raw_snapshot(&self) -> Option<&PathValidationSnapshot> {
        self.snapshot.as_ref()
    }

    /// Strictly path-owned snapshot lookup: returns `Some` ONLY when the stored
    /// snapshot describes `focused_path`. A tree selection never wears another
    /// file's verdict.
    pub fn snapshot_for(&self, focused_path: &str) -> Option<&PathValidationSnapshot> {
        let normalized = normalize_rel_path(focused_path);
        self.snapshot
            .as_ref()
            .filter(|snap| snap.path == normalized)
    }

    /// Action-free summary bound to `focused_path`, or empty string when no
    /// snapshot belongs to that path.
    pub fn summary_for(&self, focused_path: &str, locale: Locale) -> String {
        self.snapshot_for(focused_path)
            .map(|snap| snap.summary_for(locale))
            .unwrap_or_default()
    }

    /// Run `vesicle-validators` over `content` and store the resulting snapshot
    /// bound to `rel_path` (with optional disk identity stamp).
    pub fn validate_and_store(
        &mut self,
        rel_path: &str,
        content: &str,
        stamp: Option<FileIdentity>,
    ) -> &PathValidationSnapshot {
        let snapshot = run_validation(rel_path, content);
        self.snapshot = Some(snapshot);
        self.stamp = stamp;
        self.selected = 0;
        self.snapshot.as_ref().expect("snapshot just stored")
    }

    /// Mark an existing snapshot for `rel_path` stale when the editor becomes
    /// dirty (retaining the underlying verdict/findings without re-running
    /// validators on keystrokes).
    pub fn mark_dirty(&mut self, rel_path: &str) {
        let normalized = normalize_rel_path(rel_path);
        if let Some(snap) = &mut self.snapshot
            && snap.path == normalized
        {
            snap.stale = true;
        }
    }

    /// Restore a stale snapshot when the buffer returns to clean (e.g.
    /// undo-back-to-clean), without re-running validators.
    pub fn mark_clean(&mut self, rel_path: &str) {
        let normalized = normalize_rel_path(rel_path);
        if let Some(snap) = &mut self.snapshot
            && snap.path == normalized
        {
            snap.stale = false;
        }
    }

    /// Clear any stored snapshot and close the findings panel.
    pub fn clear(&mut self) {
        self.snapshot = None;
        self.stamp = None;
        self.selected = 0;
        self.open = false;
    }

    /// Rekey the snapshot path on rename/move (supporting both direct file
    /// renames and parent-directory moves), preserving its verdict & findings.
    pub fn rekey(&mut self, old_path: &str, new_path: &str) {
        let old_norm = normalize_rel_path(old_path);
        let new_norm = normalize_rel_path(new_path);
        if let Some(snap) = &mut self.snapshot {
            if snap.path == old_norm {
                snap.path = new_norm;
            } else if let Some(rest) = snap
                .path
                .strip_prefix(&old_norm)
                .and_then(|s| s.strip_prefix('/'))
            {
                snap.path = format!("{new_norm}/{rest}");
            }
        }
    }

    /// Apply a frozen B4 file-operation outcome to validation state.
    pub fn apply_file_op(&mut self, outcome: &FileOpOutcome) {
        match outcome {
            FileOpOutcome::Moved { from, to } => {
                let from_norm = normalize_rel_path(from);
                let to_norm = normalize_rel_path(to);
                if from_norm != to_norm
                    && self
                        .snapshot
                        .as_ref()
                        .is_some_and(|snap| path_matches_or_descendant(&to_norm, &snap.path))
                {
                    self.clear();
                    return;
                }
                self.rekey(&from_norm, &to_norm);
            }
            FileOpOutcome::Copied { to, .. } => {
                let to_norm = normalize_rel_path(to);
                if self
                    .snapshot
                    .as_ref()
                    .is_some_and(|snap| path_matches_or_descendant(&to_norm, &snap.path))
                {
                    self.clear();
                }
            }
            FileOpOutcome::Trashed { path, .. } => {
                let path_norm = normalize_rel_path(path);
                if self
                    .snapshot
                    .as_ref()
                    .is_some_and(|snap| path_matches_or_descendant(&path_norm, &snap.path))
                {
                    self.clear();
                }
            }
            FileOpOutcome::CreatedFile { .. } | FileOpOutcome::CreatedDirectory { .. } => {}
        }
    }

    /// Whether the stored snapshot is still current against the live file on
    /// disk (comparing disk identity so a deleted-and-recreated or externally
    /// modified file cannot inherit old findings).
    pub fn is_current_for_disk(&self, root_dir: &Path, rel_path: &str) -> bool {
        let Some(snap) = self.snapshot_for(rel_path) else {
            return false;
        };
        if snap.stale {
            return false;
        }
        let Some(stored) = self.stamp else {
            return false;
        };
        let Some(live) = FileIdentity::from_path(&root_dir.join(&snap.path)) else {
            return false;
        };
        stored == live
    }

    /// Whether `Enter` in the findings panel can jump to the selected finding.
    /// Requires an editable open file whose path matches the snapshot (refusing
    /// cross-file jumps and stale snapshots).
    pub fn can_jump(&self, open_file_path: Option<&str>, can_edit_open_file: bool) -> bool {
        if !can_edit_open_file {
            return false;
        }
        let Some(open_path) = open_file_path else {
            return false;
        };
        let Some(snap) = self.snapshot_for(open_path) else {
            return false;
        };
        if snap.stale {
            return false;
        }
        snap.findings
            .get(self.selected)
            .is_some_and(|finding| finding.line.is_some())
    }

    /// Handle keyboard navigation while the `v` findings panel is open.
    /// Ignores `KeyEventKind::Release` for Windows safety.
    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        open_file_path: Option<&str>,
        can_edit_open_file: bool,
    ) -> ValidationKeyOutcome {
        if key.kind == KeyEventKind::Release || !self.open {
            return ValidationKeyOutcome::Ignored;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            || key.modifiers.contains(KeyModifiers::ALT)
        {
            return ValidationKeyOutcome::Consumed;
        }

        let count = self.snapshot.as_ref().map_or(0, |snap| snap.findings.len());

        match key.code {
            KeyCode::Esc => {
                if key.kind != KeyEventKind::Press {
                    return ValidationKeyOutcome::Ignored;
                }
                self.open = false;
                ValidationKeyOutcome::Closed
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                ValidationKeyOutcome::Consumed
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if count > 0 {
                    self.selected = (self.selected + 1).min(count - 1);
                }
                ValidationKeyOutcome::Consumed
            }
            KeyCode::Enter => {
                if key.kind != KeyEventKind::Press {
                    return ValidationKeyOutcome::Ignored;
                }
                if self.can_jump(open_file_path, can_edit_open_file)
                    && let Some(snap) = &self.snapshot
                    && let Some(finding) = snap.findings.get(self.selected)
                    && let Some(line) = finding.line
                {
                    let path = snap.path.clone();
                    self.open = false;
                    return ValidationKeyOutcome::JumpTo { path, line };
                }
                ValidationKeyOutcome::Consumed
            }
            _ => ValidationKeyOutcome::Consumed,
        }
    }

    fn clamp_selection(&mut self) {
        let len = self.snapshot.as_ref().map_or(0, |snap| snap.findings.len());
        if len == 0 {
            self.selected = 0;
        } else if self.selected >= len {
            self.selected = len - 1;
        }
    }
}

/// Render the `v` validation findings panel (80-col safe).
pub fn render_validation_panel(
    area: Rect,
    buf: &mut Buffer,
    state: &ValidationPanelState,
    can_jump: bool,
    palette: &ThemePalette,
    locale: Locale,
) {
    if area.width < 12 || area.height < 3 {
        return;
    }
    Clear.render(area, buf);

    let title_budget = usize::from(area.width).saturating_sub(4).max(8);
    let title_text = match state.raw_snapshot() {
        Some(snap) => {
            let verdict = snap.summary_for(locale);
            let path_budget = title_budget
                .saturating_sub(display_width(&verdict) + 5)
                .max(8);
            let short_path = truncate_middle(&snap.path, path_budget);
            truncate_line(&format!(" {short_path} · {verdict} "), title_budget)
        }
        None => match locale {
            Locale::En => " Validation ".into(),
            Locale::ZhCn => " 校验结果 ".into(),
        },
    };

    let border_color = state
        .raw_snapshot()
        .and_then(PathValidationSnapshot::status_tone)
        .map_or(palette.panel_border, |tone| match tone {
            StatusTone::Error => palette.error,
            StatusTone::Warn => palette.warn,
            StatusTone::Success => palette.success,
            StatusTone::Info => palette.panel_border,
        });

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(Span::styled(
            title_text,
            Style::default()
                .fg(palette.text_primary)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    block.render(area, buf);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);
    let body_area = chunks[0];
    let footer_area = chunks[1];

    let inner_width = usize::from(body_area.width);
    let visible_rows = usize::from(body_area.height);

    let mut lines: Vec<Line<'_>> = Vec::new();
    match state.raw_snapshot() {
        Some(snap) if snap.stale => {
            let msg = truncate_line(&snap.summary_for(locale), inner_width);
            lines.push(Line::from(Span::styled(
                msg,
                Style::default().fg(palette.text_muted),
            )));
        }
        Some(snap) if !snap.findings.is_empty() => {
            let total = snap.findings.len();
            let selected = state.selected_index().min(total - 1);
            let start = if selected >= visible_rows {
                selected + 1 - visible_rows
            } else {
                0
            };
            let end = (start + visible_rows).min(total);

            for (idx, finding) in snap.findings[start..end].iter().enumerate() {
                let absolute_idx = start + idx;
                let is_selected = absolute_idx == selected;
                let badge = match finding.severity {
                    ValidationSeverity::Error => "✗",
                    ValidationSeverity::Warning => "⚠",
                };
                let loc = match (finding.line, finding.anchored) {
                    (Some(line), true) => format!("L{line}"),
                    (Some(line), false) => format!("L{line} (no anchor)"),
                    (None, _) => "(no anchor)".into(),
                };
                let raw = format!("{badge} [{loc}] {}", finding.text);
                let text = truncate_line(&raw, inner_width);
                let style = if is_selected {
                    Style::default()
                        .fg(palette.selection_foreground)
                        .bg(palette.selection_background)
                        .add_modifier(Modifier::BOLD)
                } else {
                    let fg = match finding.severity {
                        ValidationSeverity::Error => palette.error,
                        ValidationSeverity::Warning => palette.warn,
                    };
                    Style::default().fg(fg)
                };
                lines.push(Line::from(Span::styled(text, style)));
            }
        }
        Some(snap) => {
            let msg = truncate_line(&snap.summary_for(locale), inner_width);
            lines.push(Line::from(Span::styled(
                msg,
                Style::default().fg(palette.text_secondary),
            )));
        }
        None => {
            let empty = match locale {
                Locale::En => "No validation result.",
                Locale::ZhCn => "暂无校验结果。",
            };
            lines.push(Line::from(Span::styled(
                truncate_line(empty, inner_width),
                Style::default().fg(palette.text_muted),
            )));
        }
    }

    Paragraph::new(lines).render(body_area, buf);

    let footer = findings_status(&FindingsStatusInput {
        budget: usize::from(footer_area.width),
        can_jump,
    });
    render_workspace_status_bar(footer_area, buf, &footer, StatusTone::Info, palette);
}

fn path_matches_or_descendant(target: &str, candidate: &str) -> bool {
    candidate == target
        || candidate
            .strip_prefix(target)
            .is_some_and(|rest| rest.starts_with('/'))
}
