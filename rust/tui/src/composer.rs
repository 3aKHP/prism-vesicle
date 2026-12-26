//! Host-owned multiline prompt composer, grapheme-safe soft-wrap layout,
//! prompt history, vision-gated image pills, and Ratatui rendering.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Widget};
use unicode_segmentation::UnicodeSegmentation;
use vesicle_i18n::{Locale, MessageKey, t_for};

use crate::clipboard::validate_clipboard_image;
use crate::format::{display_width, truncate_line};
use crate::theme::ThemePalette;

const MAX_UNDO_DEPTH: usize = 128;
const MAX_HISTORY_ENTRIES: usize = 50;
const MAX_COMPOSER_CHARS: usize = 32_000;

/// Atomic inline attachment element inside the composer buffer (e.g. `[Image #1]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerElement {
    pub attachment_id: String,
    pub placeholder: String,
    /// Start byte offset in `ComposerState::value`.
    pub start: usize,
    /// Exclusive end byte offset in `ComposerState::value`.
    pub end: usize,
}

/// Metadata for an image attached to the current composer draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerAttachment {
    pub id: String,
    pub media_type: String,
    pub bytes: usize,
    pub source: String,
    pub filename: Option<String>,
    pub source_path: Option<String>,
}

/// Outcome of attempting to attach a clipboard image to the composer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImagePasteOutcome {
    Attached {
        index: usize,
        attachment: ComposerAttachment,
        status: String,
    },
    VisionUnsupported {
        message: String,
    },
    NoImage {
        message: String,
    },
    InvalidImage {
        message: String,
    },
}

/// High-level semantic action emitted by composer key dispatch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposerAction {
    Submit {
        value: String,
        elements: Vec<ComposerElement>,
        attachments: Vec<ComposerAttachment>,
    },
    HistoryUp,
    HistoryDown,
    PasteImageRequested,
}

/// Result of dispatching a single key event to the composer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerKeyOutcome {
    pub handled: bool,
    pub action: Option<ComposerAction>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ComposerSnapshot {
    value: String,
    cursor: usize,
    elements: Vec<ComposerElement>,
    attachments: Vec<ComposerAttachment>,
}

/// Host-owned multiline draft buffer with grapheme-safe cursor, atomic image
/// pills, kill buffer, and undo/redo history.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComposerState {
    pub value: String,
    pub cursor: usize,
    pub kill_buffer: Option<String>,
    pub elements: Vec<ComposerElement>,
    pub attachments: Vec<ComposerAttachment>,
    undo_stack: Vec<ComposerSnapshot>,
    redo_stack: Vec<ComposerSnapshot>,
}

impl ComposerState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_value(value: impl Into<String>, cursor: usize) -> Self {
        let value = normalize_input_text(&value.into());
        let cursor = normalize_grapheme_cursor(&value, cursor.min(value.len()));
        Self {
            value,
            cursor,
            kill_buffer: None,
            elements: Vec::new(),
            attachments: Vec::new(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }

    pub fn set_value(&mut self, value: impl Into<String>, cursor: usize) {
        self.push_undo();
        self.value = normalize_input_text(&value.into());
        self.elements.clear();
        self.attachments.clear();
        self.cursor = normalize_grapheme_cursor(&self.value, cursor.min(self.value.len()));
    }

    pub fn clear(&mut self) {
        if !self.value.is_empty() || !self.elements.is_empty() || !self.attachments.is_empty() {
            self.push_undo();
        }
        self.value.clear();
        self.cursor = 0;
        self.elements.clear();
        self.attachments.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.value.is_empty() && self.elements.is_empty()
    }

    /// Return attachments referenced by current elements in visual order.
    pub fn resolved_attachments(&self) -> Vec<ComposerAttachment> {
        self.elements
            .iter()
            .filter_map(|el| {
                self.attachments
                    .iter()
                    .find(|att| att.id == el.attachment_id)
                    .cloned()
            })
            .collect()
    }

    /// Apply a terminal key event. `columns` is the inner visual line width used
    /// for soft-wrapped `Up`/`Down` movement before falling back to history.
    pub fn apply_key(&mut self, key: KeyEvent, columns: Option<usize>) -> ComposerKeyOutcome {
        if matches!(key.kind, KeyEventKind::Release) {
            return ComposerKeyOutcome {
                handled: false,
                action: None,
            };
        }

        self.cursor = normalize_composer_cursor(&self.value, self.cursor, &self.elements);

        // Distinct Shift+Enter (without Ctrl) is intentionally inert: never submits, never inserts.
        if is_shift_enter_only(key) {
            return handled();
        }

        // Ctrl+Enter / Ctrl+J inserts an explicit newline.
        if is_ctrl_newline(key) {
            self.push_undo();
            self.insert_text_raw("\n");
            return handled();
        }

        // Ctrl+V or Alt+V requests a vision-gated clipboard image paste.
        if is_image_paste_key(key) {
            return ComposerKeyOutcome {
                handled: true,
                action: Some(ComposerAction::PasteImageRequested),
            };
        }

        // Ctrl+B is reserved globally for opening the candidate-tree panel.
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Char('b' | 'B'))
        {
            return ComposerKeyOutcome {
                handled: false,
                action: None,
            };
        }

        // Undo / Redo (Ctrl+Z / Ctrl+Shift+Z).
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Char('z' | 'Z'))
        {
            if key.modifiers.contains(KeyModifiers::SHIFT) || matches!(key.code, KeyCode::Char('Z'))
            {
                self.redo();
            } else {
                self.undo();
            }
            return handled();
        }

        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
        {
            return self.apply_ctrl_key(key.code, columns);
        }

        if key.modifiers.contains(KeyModifiers::ALT)
            && !key.modifiers.contains(KeyModifiers::CONTROL)
        {
            let outcome = self.apply_alt_key(key.code);
            if outcome.handled {
                return outcome;
            }
        }

        // Unhandled Control/Alt combinations (Alt+Up/Down/Left/Right, Alt+Enter,
        // Ctrl+Alt+S, etc.) belong to global/transcript/focus shortcuts, not composer editing.
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return ComposerKeyOutcome {
                handled: false,
                action: None,
            };
        }

        match key.code {
            KeyCode::Backspace => {
                self.delete_before();
                handled()
            }
            KeyCode::Delete => {
                self.delete_after();
                handled()
            }
            KeyCode::Left => {
                self.cursor =
                    move_cursor_across_elements(&self.value, self.cursor, -1, &self.elements);
                handled()
            }
            KeyCode::Right => {
                self.cursor =
                    move_cursor_across_elements(&self.value, self.cursor, 1, &self.elements);
                handled()
            }
            KeyCode::Home => {
                self.cursor = line_start(&self.value, self.cursor);
                handled()
            }
            KeyCode::End => {
                self.cursor = line_end(&self.value, self.cursor);
                handled()
            }
            KeyCode::Up => self.move_up_or_history(columns),
            KeyCode::Down => self.move_down_or_history(columns),
            KeyCode::Enter => self.apply_enter(),
            KeyCode::Tab => {
                self.push_undo();
                self.insert_text_raw("  ");
                handled()
            }
            KeyCode::Char(ch)
                if !ch.is_control()
                    && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT) =>
            {
                if self.remaining_capacity() > 0 {
                    self.push_undo();
                    let mut buf = [0u8; 4];
                    self.insert_text_raw(ch.encode_utf8(&mut buf));
                }
                handled()
            }
            _ => ComposerKeyOutcome {
                handled: false,
                action: None,
            },
        }
    }

    /// Bracketed paste entry point: normalizes `\r\n`/`\r` to `\n`, strips
    /// non-whitespace control characters, and inserts atomically as one undo step.
    pub fn paste_text(&mut self, input: &str) {
        self.cursor = normalize_composer_cursor(&self.value, self.cursor, &self.elements);
        let normalized = normalize_input_text(input);
        let clean: String = normalized
            .chars()
            .filter(|&ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
            .take(self.remaining_capacity())
            .collect();
        if clean.is_empty() {
            return;
        }
        self.push_undo();
        self.insert_text_raw(&clean);
    }

    /// Insert an image attachment pill at the current cursor position as one
    /// atomic undo step, renumbering all `[Image #N]` pills in visual order.
    /// Returns the 1-based visual index of the newly inserted image.
    pub fn insert_image(&mut self, attachment: ComposerAttachment) -> usize {
        self.cursor = normalize_composer_cursor(&self.value, self.cursor, &self.elements);
        self.push_undo();
        let start = self.cursor;
        let visual_index = self.elements.iter().filter(|el| el.start < start).count() + 1;
        let temp_placeholder = "[Image #0]";
        self.insert_text_raw(temp_placeholder);
        self.elements.push(ComposerElement {
            attachment_id: attachment.id.clone(),
            placeholder: temp_placeholder.to_owned(),
            start,
            end: start + temp_placeholder.len(),
        });
        if !self
            .attachments
            .iter()
            .any(|existing| existing.id == attachment.id)
        {
            self.attachments.push(attachment);
        }
        self.renumber_image_elements();
        visual_index
    }

    /// Vision-gated clipboard image paste handler. When `vision_capable` is false,
    /// returns a clean localized warning WITHOUT mutating or dropping the draft.
    pub fn handle_clipboard_image(
        &mut self,
        bytes: Option<&[u8]>,
        vision_capable: bool,
        locale: Locale,
        make_attachment: impl FnOnce(&[u8], &'static str) -> ComposerAttachment,
    ) -> ImagePasteOutcome {
        if !vision_capable {
            return ImagePasteOutcome::VisionUnsupported {
                message: vision_unsupported_warning(locale).to_owned(),
            };
        }
        let Some(bytes) = bytes else {
            return ImagePasteOutcome::NoImage {
                message: match locale {
                    Locale::En => "No supported image found in clipboard.".to_owned(),
                    Locale::ZhCn => "剪贴板中未找到受支持的图片。".to_owned(),
                },
            };
        };
        let Some(media_type) = validate_clipboard_image(bytes) else {
            return ImagePasteOutcome::InvalidImage {
                message: match locale {
                    Locale::En => "Clipboard image is unsupported or exceeds 20 MB.".to_owned(),
                    Locale::ZhCn => "剪贴板图片格式不受支持或超过 20 MB 限制。".to_owned(),
                },
            };
        };
        let attachment = make_attachment(bytes, media_type);
        let index = self.insert_image(attachment.clone());
        // Follow TS composer-controller: insert a trailing space after the pill.
        self.insert_text_raw(" ");
        let status = match locale {
            Locale::En => format!("attached Image #{index}"),
            Locale::ZhCn => format!("已附加图片 #{index}"),
        };
        ImagePasteOutcome::Attached {
            index,
            attachment,
            status,
        }
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop() else {
            return false;
        };
        self.redo_stack.push(self.snapshot());
        self.restore_snapshot(prev);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        self.undo_stack.push(self.snapshot());
        self.restore_snapshot(next);
        true
    }

    fn snapshot(&self) -> ComposerSnapshot {
        ComposerSnapshot {
            value: self.value.clone(),
            cursor: self.cursor,
            elements: self.elements.clone(),
            attachments: self.attachments.clone(),
        }
    }

    fn restore_snapshot(&mut self, snap: ComposerSnapshot) {
        self.value = snap.value;
        self.cursor = normalize_composer_cursor(&self.value, snap.cursor, &snap.elements);
        self.elements = snap.elements;
        self.attachments = snap.attachments;
    }

    fn push_undo(&mut self) {
        if self.undo_stack.len() >= MAX_UNDO_DEPTH {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(self.snapshot());
        self.redo_stack.clear();
    }

    fn remaining_capacity(&self) -> usize {
        MAX_COMPOSER_CHARS.saturating_sub(self.value.chars().count())
    }

    fn apply_ctrl_key(&mut self, code: KeyCode, columns: Option<usize>) -> ComposerKeyOutcome {
        match code {
            KeyCode::Char('a' | 'A') => {
                self.cursor = line_start(&self.value, self.cursor);
                handled()
            }
            KeyCode::Char('e' | 'E') => {
                self.cursor = line_end(&self.value, self.cursor);
                handled()
            }
            KeyCode::Char('f' | 'F') => {
                self.cursor =
                    move_cursor_across_elements(&self.value, self.cursor, 1, &self.elements);
                handled()
            }
            KeyCode::Char('h' | 'H') => {
                self.delete_before();
                handled()
            }
            KeyCode::Char('k' | 'K') => {
                let end = line_end(&self.value, self.cursor);
                self.kill_range(self.cursor, end);
                handled()
            }
            KeyCode::Char('u' | 'U') => {
                let start = line_start(&self.value, self.cursor);
                self.kill_range(start, self.cursor);
                handled()
            }
            KeyCode::Char('w' | 'W') => {
                let start = previous_word_offset(&self.value, self.cursor);
                self.kill_range(start, self.cursor);
                handled()
            }
            KeyCode::Char('y' | 'Y') => {
                if let Some(yank) = self.kill_buffer.clone()
                    && !yank.is_empty()
                {
                    self.push_undo();
                    self.insert_text_raw(&yank);
                }
                handled()
            }
            KeyCode::Char('p' | 'P') => self.move_up_or_history(columns),
            KeyCode::Char('n' | 'N') => self.move_down_or_history(columns),
            _ => ComposerKeyOutcome {
                handled: false,
                action: None,
            },
        }
    }

    fn apply_alt_key(&mut self, code: KeyCode) -> ComposerKeyOutcome {
        match code {
            KeyCode::Char('b' | 'B') => {
                let target = previous_word_offset(&self.value, self.cursor);
                self.cursor = directional_element_cursor(target, -1, &self.elements);
                handled()
            }
            KeyCode::Char('f' | 'F') => {
                let target = next_word_offset(&self.value, self.cursor);
                self.cursor = directional_element_cursor(target, 1, &self.elements);
                handled()
            }
            KeyCode::Backspace => {
                let start = previous_word_offset(&self.value, self.cursor);
                self.kill_range(start, self.cursor);
                handled()
            }
            KeyCode::Delete | KeyCode::Char('d' | 'D') => {
                let end = next_word_offset(&self.value, self.cursor);
                self.kill_range(self.cursor, end);
                handled()
            }
            _ => ComposerKeyOutcome {
                handled: false,
                action: None,
            },
        }
    }

    fn apply_enter(&mut self) -> ComposerKeyOutcome {
        // Compatibility fallback: trailing `\` + Enter inserts a newline.
        if self.cursor > 0 && self.value.as_bytes().get(self.cursor - 1) == Some(&b'\\') {
            self.push_undo();
            self.delete_range_raw(self.cursor - 1, self.cursor);
            self.insert_text_raw("\n");
            return handled();
        }
        ComposerKeyOutcome {
            handled: true,
            action: Some(ComposerAction::Submit {
                value: self.value.clone(),
                elements: self.elements.clone(),
                attachments: self.resolved_attachments(),
            }),
        }
    }

    fn move_up_or_history(&mut self, columns: Option<usize>) -> ComposerKeyOutcome {
        let next = normalize_composer_cursor(
            &self.value,
            move_vertical(&self.value, self.cursor, -1, columns),
            &self.elements,
        );
        if next != self.cursor {
            self.cursor = next;
            return handled();
        }
        ComposerKeyOutcome {
            handled: true,
            action: Some(ComposerAction::HistoryUp),
        }
    }

    fn move_down_or_history(&mut self, columns: Option<usize>) -> ComposerKeyOutcome {
        let next = normalize_composer_cursor(
            &self.value,
            move_vertical(&self.value, self.cursor, 1, columns),
            &self.elements,
        );
        if next != self.cursor {
            self.cursor = next;
            return handled();
        }
        ComposerKeyOutcome {
            handled: true,
            action: Some(ComposerAction::HistoryDown),
        }
    }

    fn insert_text_raw(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let cursor = self.cursor;
        self.value.insert_str(cursor, text);
        self.cursor = cursor + text.len();
        shift_elements(&mut self.elements, cursor, text.len());
    }

    fn delete_before(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.push_undo();
        let prev = previous_grapheme_offset(&self.value, self.cursor);
        self.delete_range_raw(prev, self.cursor);
    }

    fn delete_after(&mut self) {
        if self.cursor >= self.value.len() {
            return;
        }
        self.push_undo();
        let next = next_grapheme_offset(&self.value, self.cursor);
        self.delete_range_raw(self.cursor, next);
    }

    fn kill_range(&mut self, start: usize, end: usize) {
        if start >= end {
            return;
        }
        self.push_undo();
        let (exp_start, exp_end) = expand_range_for_elements(start, end, &self.elements);
        let killed = text_without_elements(&self.value, exp_start, exp_end, &self.elements);
        self.delete_range_raw(exp_start, exp_end);
        self.kill_buffer = Some(killed);
    }

    fn delete_range_raw(&mut self, start: usize, end: usize) {
        let (exp_start, exp_end) = expand_range_for_elements(start, end, &self.elements);
        if exp_start >= exp_end {
            return;
        }
        let removed = exp_end - exp_start;
        self.elements
            .retain(|el| el.end <= exp_start || el.start >= exp_end);
        for el in &mut self.elements {
            if el.start >= exp_end {
                el.start -= removed;
                el.end -= removed;
            }
        }
        self.value.replace_range(exp_start..exp_end, "");
        self.cursor = exp_start;
        self.renumber_image_elements();
    }

    fn renumber_image_elements(&mut self) {
        self.elements.sort_by_key(|el| el.start);
        let mut delta: isize = 0;
        for (idx, el) in self.elements.iter_mut().enumerate() {
            let start = (el.start as isize + delta) as usize;
            let end = (el.end as isize + delta) as usize;
            let placeholder = format!("[Image #{}]", idx + 1);
            self.value.replace_range(start..end, &placeholder);
            let len_delta = placeholder.len() as isize - (end - start) as isize;
            if self.cursor >= end {
                self.cursor = (self.cursor as isize + len_delta) as usize;
            }
            delta += len_delta;
            el.placeholder = placeholder;
            el.start = start;
            el.end = start + el.placeholder.len();
        }
    }
}

/// Localized warning emitted when pasting an image on a non-vision model.
pub const fn vision_unsupported_warning(locale: Locale) -> &'static str {
    match locale {
        Locale::En => "current model does not declare vision support; draft kept",
        Locale::ZhCn => "当前模型未声明支持视觉输入，已保留草稿",
    }
}

/// A recorded submitted prompt entry for Up/Down history recall.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerHistoryEntry {
    pub value: String,
    pub elements: Vec<ComposerElement>,
    pub attachments: Vec<ComposerAttachment>,
}

/// Bounded prompt history with draft preservation during Up/Down browsing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComposerHistory {
    entries: Vec<ComposerHistoryEntry>,
    index: Option<usize>,
    saved_draft: Option<ComposerHistoryEntry>,
}

impl ComposerHistory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn entries(&self) -> &[ComposerHistoryEntry] {
        &self.entries
    }

    pub fn active_index(&self) -> Option<usize> {
        self.index
    }

    pub fn reset_navigation(&mut self) {
        self.index = None;
        self.saved_draft = None;
    }

    pub fn record(
        &mut self,
        value: String,
        elements: Vec<ComposerElement>,
        attachments: Vec<ComposerAttachment>,
    ) {
        if value.trim().is_empty() && elements.is_empty() {
            return;
        }
        self.entries.retain(|candidate| candidate.value != value);
        self.entries.push(ComposerHistoryEntry {
            value,
            elements,
            attachments,
        });
        if self.entries.len() > MAX_HISTORY_ENTRIES {
            let overflow = self.entries.len() - MAX_HISTORY_ENTRIES;
            self.entries.drain(0..overflow);
        }
        self.reset_navigation();
    }

    pub fn recall_up(&mut self, state: &mut ComposerState) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        let next = match self.index {
            None => {
                self.saved_draft = Some(ComposerHistoryEntry {
                    value: state.value.clone(),
                    elements: state.elements.clone(),
                    attachments: state.attachments.clone(),
                });
                self.entries.len() - 1
            }
            Some(curr) => curr.saturating_sub(1),
        };
        self.index = Some(next);
        self.apply_entry(next, state);
        true
    }

    pub fn recall_down(&mut self, state: &mut ComposerState) -> bool {
        let Some(curr) = self.index else {
            return false;
        };
        if curr + 1 < self.entries.len() {
            let next = curr + 1;
            self.index = Some(next);
            self.apply_entry(next, state);
            return true;
        }
        self.index = None;
        if let Some(draft) = self.saved_draft.take() {
            state.value = draft.value;
            state.cursor = state.value.len();
            state.elements = draft.elements;
            state.attachments = draft.attachments;
        }
        true
    }

    fn apply_entry(&self, index: usize, state: &mut ComposerState) {
        if let Some(entry) = self.entries.get(index) {
            state.value = entry.value.clone();
            state.cursor = state.value.len();
            state.elements = entry.elements.clone();
            state.attachments = entry.attachments.clone();
        }
    }
}

/// One soft-wrapped visual row inside the composer viewport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerVisualLine {
    pub text: String,
    pub start: usize,
    pub end: usize,
    pub width: usize,
}

/// Cursor-following viewport window over the soft-wrapped composer buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerLayout {
    pub lines: Vec<ComposerVisualLine>,
    pub visible_lines: Vec<ComposerVisualLine>,
    pub cursor_line: usize,
    pub visible_start: usize,
    pub hidden_before: usize,
    pub hidden_after: usize,
}

/// 0-based cursor coordinates relative to the visible composer content area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComposerCursorCoords {
    pub row: usize,
    pub col: usize,
}

/// Wrap logical lines into visual rows bounded by terminal display columns
/// without ever splitting a grapheme cluster.
pub fn wrap_composer_text(value: &str, columns: usize) -> Vec<ComposerVisualLine> {
    let width = columns.max(1);
    let mut lines = Vec::new();
    let mut logical_start = 0;

    loop {
        let newline = value[logical_start..]
            .find('\n')
            .map(|offset| logical_start + offset);
        let logical_end = newline.unwrap_or(value.len());
        wrap_logical_line(value, logical_start, logical_end, width, &mut lines);
        match newline {
            Some(pos) => logical_start = pos + 1,
            None => break,
        }
    }

    if lines.is_empty() {
        lines.push(ComposerVisualLine {
            text: String::new(),
            start: 0,
            end: 0,
            width: 0,
        });
    }
    lines
}

fn wrap_logical_line(
    value: &str,
    start: usize,
    end: usize,
    columns: usize,
    lines: &mut Vec<ComposerVisualLine>,
) {
    if start == end {
        lines.push(ComposerVisualLine {
            text: String::new(),
            start,
            end,
            width: 0,
        });
        return;
    }

    let mut line_start = start;
    let mut line_width = 0usize;
    for (rel_offset, grapheme) in value[start..end].grapheme_indices(true) {
        let abs_offset = start + rel_offset;
        let part_width = display_width(grapheme);
        if abs_offset > line_start && line_width > 0 && line_width + part_width > columns {
            lines.push(ComposerVisualLine {
                text: value[line_start..abs_offset].to_owned(),
                start: line_start,
                end: abs_offset,
                width: line_width,
            });
            line_start = abs_offset;
            line_width = 0;
        }
        line_width += part_width;
    }

    lines.push(ComposerVisualLine {
        text: value[line_start..end].to_owned(),
        start: line_start,
        end,
        width: line_width,
    });
}

pub fn composer_visual_line_count(value: &str, columns: usize) -> usize {
    wrap_composer_text(value, columns.max(1)).len()
}

pub fn layout_composer_text(
    value: &str,
    cursor: usize,
    columns: usize,
    max_visible_lines: usize,
) -> ComposerLayout {
    let width = columns.max(1);
    let lines = wrap_composer_text(value, width);
    let safe_cursor = normalize_grapheme_cursor(value, cursor.min(value.len()));
    let cursor_line = find_cursor_line(&lines, value, safe_cursor);
    let visible_count = max_visible_lines.clamp(1, lines.len().max(1));
    let visible_start = if lines.len() <= visible_count {
        0
    } else {
        cursor_line
            .saturating_sub(visible_count - 1)
            .min(lines.len() - visible_count)
    };
    let visible_lines = lines[visible_start..visible_start + visible_count].to_vec();
    let hidden_after = lines
        .len()
        .saturating_sub(visible_start + visible_lines.len());
    ComposerLayout {
        lines,
        visible_lines,
        cursor_line,
        visible_start,
        hidden_before: visible_start,
        hidden_after,
    }
}

pub fn composer_cursor_coords(
    value: &str,
    cursor: usize,
    layout: &ComposerLayout,
) -> ComposerCursorCoords {
    let safe_cursor = normalize_grapheme_cursor(value, cursor.min(value.len()));
    let row = layout.cursor_line.saturating_sub(layout.visible_start);
    let Some(line) = layout.lines.get(layout.cursor_line) else {
        return ComposerCursorCoords { row, col: 0 };
    };
    let col = display_width(&value[line.start..safe_cursor.clamp(line.start, line.end)]);
    ComposerCursorCoords { row, col }
}

pub fn move_composer_cursor_visual(
    value: &str,
    cursor: usize,
    direction: i8,
    columns: usize,
) -> usize {
    let lines = wrap_composer_text(value, columns.max(1));
    let safe_cursor = normalize_grapheme_cursor(value, cursor.min(value.len()));
    let line_index = find_cursor_line(&lines, value, safe_cursor);
    let next_index = if direction < 0 {
        let Some(prev) = line_index.checked_sub(1) else {
            return safe_cursor;
        };
        prev
    } else {
        let next = line_index + 1;
        if next >= lines.len() {
            return safe_cursor;
        }
        next
    };
    let current = &lines[line_index];
    let target = &lines[next_index];
    let desired_col = display_width(&value[current.start..safe_cursor]);
    let raw = offset_for_column(value, target.start, target.end, desired_col);
    // On a soft-wrapped row (not terminated by `\n` and not the last row),
    // `target.end` is the start of the following row. Clamp to the final
    // grapheme on `target` so vertical movement always changes visual rows.
    let is_soft_wrapped_end = raw == target.end
        && next_index + 1 < lines.len()
        && value.as_bytes().get(target.end) != Some(&b'\n')
        && target.end > target.start;
    if is_soft_wrapped_end {
        previous_grapheme_offset(value, target.end)
    } else {
        raw
    }
}

/// Compute adaptive bordered composer height (including top + bottom borders).
pub fn adaptive_composer_height(
    value: &str,
    columns: usize,
    min_content_lines: u16,
    max_content_lines: u16,
) -> u16 {
    let visual = composer_visual_line_count(value, columns.max(8)) as u16;
    let max_lines = max_content_lines.max(min_content_lines.max(1));
    let content = visual.clamp(min_content_lines.max(1), max_lines);
    content.saturating_add(2)
}

/// One rendered line ready for display inside the composer box.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedComposerLine {
    pub text: String,
    pub placeholder: bool,
    pub start: usize,
    pub end: usize,
}

/// Produce rendered lines with placeholder and `⋯ ` scrolled-above indicator.
pub fn render_composer_lines(
    value: &str,
    cursor: usize,
    placeholder: &str,
    width: usize,
    max_lines: usize,
) -> Vec<RenderedComposerLine> {
    let content_width = width.max(8);
    let layout = layout_composer_text(value, cursor, content_width, max_lines.max(1));
    render_composer_layout(value, placeholder, content_width, &layout)
}

fn render_composer_layout(
    value: &str,
    placeholder: &str,
    content_width: usize,
    layout: &ComposerLayout,
) -> Vec<RenderedComposerLine> {
    if value.is_empty() {
        return vec![RenderedComposerLine {
            text: clip_placeholder(placeholder, content_width),
            placeholder: true,
            start: 0,
            end: 0,
        }];
    }
    let rendered: Vec<RenderedComposerLine> = layout
        .visible_lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let text = if layout.hidden_before > 0
                && index == 0
                && layout.visible_start != layout.cursor_line
            {
                with_hidden_prefix(&line.text)
            } else {
                line.text.clone()
            };
            RenderedComposerLine {
                text: if text.is_empty() {
                    " ".to_owned()
                } else {
                    text
                },
                placeholder: false,
                start: line.start,
                end: line.end,
            }
        })
        .collect();
    if rendered.is_empty() {
        vec![RenderedComposerLine {
            text: " ".to_owned(),
            placeholder: false,
            start: 0,
            end: 0,
        }]
    } else {
        rendered
    }
}

/// Rendering options for the Ratatui host-owned composer widget.
#[derive(Clone, Copy, Debug)]
pub struct ComposerRenderOptions<'a> {
    pub placeholder: &'a str,
    pub focused: bool,
    pub busy: bool,
    pub queued_count: usize,
    pub locale: Locale,
    pub palette: &'a ThemePalette,
}

/// Render the host-owned multiline composer into `area`.
/// Returns the 0-based terminal cursor `(x, y)` when `options.focused` is true.
pub fn render_composer(
    state: &ComposerState,
    area: Rect,
    buf: &mut Buffer,
    options: ComposerRenderOptions<'_>,
) -> Option<(u16, u16)> {
    if area.width < 3 || area.height == 0 {
        return None;
    }

    let border_color = if options.focused {
        options.palette.brand
    } else {
        options.palette.section_border
    };

    let title_text = if options.busy {
        let interrupt = if options.queued_count > 0 {
            t_for(options.locale, MessageKey::TuiInterruptAndSendNext, &[])
        } else {
            t_for(options.locale, MessageKey::TuiInterruptBusy, &[])
        };
        if options.queued_count > 0 {
            format!(" Prompt · queued {} · {} ", options.queued_count, interrupt)
        } else {
            format!(" Prompt · {} ", interrupt)
        }
    } else {
        " Prompt ".to_owned()
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .style(Style::default().bg(options.palette.bg))
        .title(Span::styled(
            truncate_line(&title_text, usize::from(area.width.saturating_sub(2))),
            Style::default()
                .fg(if options.focused {
                    options.palette.brand
                } else {
                    options.palette.text_muted
                })
                .add_modifier(Modifier::BOLD),
        ));

    let inner = block.inner(area);
    block.render(area, buf);

    if inner.width == 0 || inner.height == 0 {
        return None;
    }

    let content_width = usize::from(inner.width).max(1);
    let max_lines = usize::from(inner.height).max(1);
    let layout = layout_composer_text(&state.value, state.cursor, content_width, max_lines);
    let rendered =
        render_composer_layout(&state.value, options.placeholder, content_width, &layout);

    let styled_lines: Vec<Line<'static>> = rendered
        .into_iter()
        .map(|row| {
            if row.placeholder {
                Line::from(Span::styled(
                    row.text,
                    Style::default().fg(options.palette.text_dim),
                ))
            } else {
                style_composer_line(&row.text, row.start, &state.elements, options.palette)
            }
        })
        .collect();

    Paragraph::new(styled_lines)
        .style(Style::default().bg(options.palette.bg))
        .render(inner, buf);

    if !options.focused {
        return None;
    }
    let coords = composer_cursor_coords(&state.value, state.cursor, &layout);
    let cursor_x = inner
        .x
        .saturating_add(u16::try_from(coords.col).unwrap_or(u16::MAX))
        .min(inner.x.saturating_add(inner.width.saturating_sub(1)));
    let cursor_y = inner
        .y
        .saturating_add(u16::try_from(coords.row).unwrap_or(u16::MAX))
        .min(inner.y.saturating_add(inner.height.saturating_sub(1)));
    Some((cursor_x, cursor_y))
}

fn style_composer_line(
    text: &str,
    line_start: usize,
    elements: &[ComposerElement],
    palette: &ThemePalette,
) -> Line<'static> {
    if elements.is_empty() || text.starts_with('⋯') {
        return Line::from(Span::styled(
            text.to_owned(),
            Style::default().fg(palette.text_primary),
        ));
    }

    let line_end = line_start + text.len();
    let mut spans = Vec::new();
    let mut pos = line_start;
    for el in elements {
        if el.end <= line_start || el.start >= line_end {
            continue;
        }
        let seg_start = el.start.max(line_start);
        let seg_end = el.end.min(line_end);
        if seg_start > pos {
            let rel_a = pos - line_start;
            let rel_b = seg_start - line_start;
            if text.is_char_boundary(rel_a) && text.is_char_boundary(rel_b) {
                spans.push(Span::styled(
                    text[rel_a..rel_b].to_owned(),
                    Style::default().fg(palette.text_primary),
                ));
            }
        }
        let rel_a = seg_start - line_start;
        let rel_b = seg_end - line_start;
        if text.is_char_boundary(rel_a) && text.is_char_boundary(rel_b) {
            spans.push(Span::styled(
                text[rel_a..rel_b].to_owned(),
                Style::default()
                    .fg(palette.user)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        pos = seg_end;
    }
    if pos < line_end {
        let rel = pos - line_start;
        if text.is_char_boundary(rel) {
            spans.push(Span::styled(
                text[rel..].to_owned(),
                Style::default().fg(palette.text_primary),
            ));
        }
    }
    if spans.is_empty() {
        Line::from(Span::styled(
            text.to_owned(),
            Style::default().fg(palette.text_primary),
        ))
    } else {
        Line::from(spans)
    }
}

fn is_shift_enter_only(key: KeyEvent) -> bool {
    key.code == KeyCode::Enter
        && key.modifiers.contains(KeyModifiers::SHIFT)
        && !key.modifiers.contains(KeyModifiers::CONTROL)
}

fn is_ctrl_newline(key: KeyEvent) -> bool {
    (key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::CONTROL))
        || (matches!(key.code, KeyCode::Char('j' | 'J'))
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT))
}

fn is_image_paste_key(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('v' | 'V'))
        && !key.modifiers.contains(KeyModifiers::SHIFT)
        && (key.modifiers.contains(KeyModifiers::CONTROL)
            ^ key.modifiers.contains(KeyModifiers::ALT))
}

fn handled() -> ComposerKeyOutcome {
    ComposerKeyOutcome {
        handled: true,
        action: None,
    }
}

fn move_vertical(value: &str, cursor: usize, direction: i8, columns: Option<usize>) -> usize {
    if let Some(cols) = columns
        && cols > 0
    {
        return move_composer_cursor_visual(value, cursor, direction, cols);
    }

    let start = line_start(value, cursor);
    let end = line_end(value, cursor);
    let desired_col = display_width(&value[start..cursor]);
    if direction < 0 {
        if start == 0 {
            return cursor;
        }
        let prev_end = start - 1;
        let prev_start = line_start(value, prev_end);
        return offset_for_column(value, prev_start, prev_end, desired_col);
    }
    if end >= value.len() {
        return cursor;
    }
    let next_start = end + 1;
    let next_end = line_end(value, next_start);
    offset_for_column(value, next_start, next_end, desired_col)
}

fn find_cursor_line(lines: &[ComposerVisualLine], value: &str, cursor: usize) -> usize {
    for (index, line) in lines.iter().enumerate() {
        let is_last = index + 1 == lines.len();
        if cursor < line.start || cursor > line.end {
            continue;
        }
        if cursor < line.end {
            return index;
        }
        if value.as_bytes().get(cursor) == Some(&b'\n') || is_last {
            return index;
        }
    }
    lines.len().saturating_sub(1)
}

fn offset_for_column(value: &str, start: usize, end: usize, column: usize) -> usize {
    if column == 0 {
        return start;
    }
    let mut width = 0usize;
    for (rel_offset, grapheme) in value[start..end].grapheme_indices(true) {
        let abs_offset = start + rel_offset;
        let next_offset = abs_offset + grapheme.len();
        let next_width = width + display_width(grapheme);
        if next_width > column {
            return abs_offset;
        }
        if next_width == column {
            return next_offset;
        }
        width = next_width;
    }
    end
}

fn expand_range_for_elements(
    start: usize,
    end: usize,
    elements: &[ComposerElement],
) -> (usize, usize) {
    let mut exp_start = start;
    let mut exp_end = end;
    loop {
        let mut changed = false;
        for el in elements {
            if el.end <= exp_start || el.start >= exp_end {
                continue;
            }
            let next_start = exp_start.min(el.start);
            let next_end = exp_end.max(el.end);
            if next_start != exp_start || next_end != exp_end {
                exp_start = next_start;
                exp_end = next_end;
                changed = true;
            }
        }
        if !changed {
            return (exp_start, exp_end);
        }
    }
}

fn text_without_elements(
    value: &str,
    start: usize,
    end: usize,
    elements: &[ComposerElement],
) -> String {
    let mut text = value[start..end].to_owned();
    let mut sorted: Vec<&ComposerElement> = elements.iter().collect();
    sorted.sort_by_key(|b| std::cmp::Reverse(b.start));
    for el in sorted {
        if el.start < start || el.end > end {
            continue;
        }
        text.replace_range((el.start - start)..(el.end - start), "");
    }
    text
}

fn shift_elements(elements: &mut [ComposerElement], offset: usize, delta: usize) {
    for el in elements {
        if el.start >= offset {
            el.start += delta;
            el.end += delta;
        }
    }
}

fn normalize_element_cursor(cursor: usize, elements: &[ComposerElement]) -> usize {
    for el in elements {
        if cursor > el.start && cursor < el.end {
            return el.end;
        }
    }
    cursor
}

fn directional_element_cursor(cursor: usize, direction: i8, elements: &[ComposerElement]) -> usize {
    for el in elements {
        if cursor > el.start && cursor < el.end {
            return if direction < 0 { el.start } else { el.end };
        }
    }
    cursor
}

fn move_cursor_across_elements(
    value: &str,
    cursor: usize,
    direction: i8,
    elements: &[ComposerElement],
) -> usize {
    let target = if direction < 0 {
        previous_grapheme_offset(value, cursor)
    } else {
        next_grapheme_offset(value, cursor)
    };
    directional_element_cursor(target, direction, elements)
}

fn normalize_composer_cursor(value: &str, cursor: usize, elements: &[ComposerElement]) -> usize {
    normalize_element_cursor(
        normalize_grapheme_cursor(value, cursor.min(value.len())),
        elements,
    )
}

fn normalize_grapheme_cursor(value: &str, cursor: usize) -> usize {
    if cursor == 0 || cursor >= value.len() {
        return cursor.min(value.len());
    }
    for (offset, grapheme) in value.grapheme_indices(true) {
        let next = offset + grapheme.len();
        if cursor <= offset {
            return offset;
        }
        if cursor < next {
            return next;
        }
    }
    value.len()
}

fn previous_grapheme_offset(value: &str, cursor: usize) -> usize {
    let bounded = cursor.min(value.len());
    let mut prev = 0;
    for (offset, grapheme) in value.grapheme_indices(true) {
        let next = offset + grapheme.len();
        if next >= bounded {
            return offset;
        }
        prev = next;
    }
    prev
}

fn next_grapheme_offset(value: &str, cursor: usize) -> usize {
    let bounded = cursor.min(value.len());
    for (offset, grapheme) in value.grapheme_indices(true) {
        let next = offset + grapheme.len();
        if next > bounded {
            return next;
        }
    }
    value.len()
}

fn previous_word_offset(value: &str, cursor: usize) -> usize {
    let bounded = normalize_grapheme_cursor(value, cursor.min(value.len()));
    let prefix = &value[..bounded];
    let graphemes: Vec<(usize, &str)> = prefix.grapheme_indices(true).collect();
    let mut idx = graphemes.len();
    while idx > 0 && graphemes[idx - 1].1.chars().all(char::is_whitespace) {
        idx -= 1;
    }
    while idx > 0 && !graphemes[idx - 1].1.chars().all(char::is_whitespace) {
        idx -= 1;
    }
    if idx == 0 { 0 } else { graphemes[idx].0 }
}

fn next_word_offset(value: &str, cursor: usize) -> usize {
    let bounded = normalize_grapheme_cursor(value, cursor.min(value.len()));
    let suffix = &value[bounded..];
    let graphemes: Vec<(usize, &str)> = suffix.grapheme_indices(true).collect();
    let mut idx = 0;
    while idx < graphemes.len() && graphemes[idx].1.chars().all(char::is_whitespace) {
        idx += 1;
    }
    while idx < graphemes.len() && !graphemes[idx].1.chars().all(char::is_whitespace) {
        idx += 1;
    }
    if idx >= graphemes.len() {
        value.len()
    } else {
        bounded + graphemes[idx].0
    }
}

fn line_start(value: &str, cursor: usize) -> usize {
    let bounded = normalize_grapheme_cursor(value, cursor.min(value.len()));
    value[..bounded].rfind('\n').map_or(0, |pos| pos + 1)
}

fn line_end(value: &str, cursor: usize) -> usize {
    let bounded = normalize_grapheme_cursor(value, cursor.min(value.len()));
    value[bounded..]
        .find('\n')
        .map_or(value.len(), |offset| bounded + offset)
}

fn normalize_input_text(value: &str) -> String {
    value.replace("\r\n", "\n").replace('\r', "\n")
}

fn clip_placeholder(value: &str, width: usize) -> String {
    let limit = width.max(4);
    if display_width(value) <= limit {
        return value.to_owned();
    }
    let mut prefix = String::new();
    let mut used = 0;
    for grapheme in value.graphemes(true) {
        let w = display_width(grapheme);
        if used + w > limit - 3 {
            break;
        }
        prefix.push_str(grapheme);
        used += w;
    }
    format!("{prefix}...")
}

fn with_hidden_prefix(value: &str) -> String {
    let graphemes: Vec<&str> = value.graphemes(true).collect();
    if graphemes.len() <= 2 {
        return "⋯".to_owned();
    }
    format!("⋯ {}", graphemes[2..].concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn enter_ctrl_enter_shift_enter_and_backslash_rules_match_contract() {
        // Shift+Enter is inert
        let mut s = ComposerState::with_value("line one", 8);
        let res = s.apply_key(key(KeyCode::Enter, KeyModifiers::SHIFT), Some(40));
        assert!(res.handled);
        assert!(res.action.is_none());
        assert_eq!(s.value, "line one");

        // Ctrl+Enter inserts newline
        let res = s.apply_key(key(KeyCode::Enter, KeyModifiers::CONTROL), Some(40));
        assert!(res.handled);
        assert!(res.action.is_none());
        assert_eq!(s.value, "line one\n");

        // Trailing backslash + Enter inserts newline
        let mut bs = ComposerState::with_value("one\\", 4);
        let res = bs.apply_key(key(KeyCode::Enter, KeyModifiers::NONE), Some(40));
        assert!(res.handled);
        assert!(res.action.is_none());
        assert_eq!(bs.value, "one\n");

        // Plain Enter submits
        let mut sub = ComposerState::with_value("send me", 7);
        let res = sub.apply_key(key(KeyCode::Enter, KeyModifiers::NONE), Some(40));
        assert!(matches!(
            res.action,
            Some(ComposerAction::Submit { ref value, .. }) if value == "send me"
        ));
    }

    #[test]
    fn soft_wrapped_cjk_and_combining_clusters_navigate_and_delete_atomically() {
        let family = "👨‍👩‍👧‍👦";
        let value = format!("A{family}e\u{0301}中文");
        let mut s = ComposerState::with_value(value.clone(), value.len());
        // Left moves across 文, 中, é, family, A cleanly
        s.apply_key(key(KeyCode::Left, KeyModifiers::NONE), Some(20));
        assert_eq!(&s.value[..s.cursor], format!("A{family}e\u{0301}中"));
        s.apply_key(key(KeyCode::Left, KeyModifiers::NONE), Some(20));
        assert_eq!(&s.value[..s.cursor], format!("A{family}e\u{0301}"));
        // Backspace removes whole combining cluster e\u{0301}
        s.apply_key(key(KeyCode::Backspace, KeyModifiers::NONE), Some(20));
        assert_eq!(s.value, format!("A{family}中文"));
        // Undo restores combining cluster
        assert!(s.undo());
        assert_eq!(s.value, value);

        // Soft-wrapped CJK visual Up/Down stays inside wrapped line before HistoryUp/Down
        let cjk = "中文内容中文内容"; // 16 display cols -> wraps into two 8-col rows
        let mut wrap_state = ComposerState::with_value(cjk, cjk.len());
        let up = wrap_state.apply_key(key(KeyCode::Up, KeyModifiers::NONE), Some(8));
        assert!(up.action.is_none());
        assert_eq!(&wrap_state.value[..wrap_state.cursor], "中文内");
        let hist_up = wrap_state.apply_key(key(KeyCode::Up, KeyModifiers::NONE), Some(8));
        assert_eq!(hist_up.action, Some(ComposerAction::HistoryUp));
    }

    #[test]
    fn bracketed_paste_normalizes_newlines_as_single_undo_step() {
        let mut s = ComposerState::with_value("hello ", 6);
        s.paste_text("line1\r\nline2\rline3\x1b");
        assert_eq!(s.value, "hello line1\nline2\nline3");
        assert!(s.undo());
        assert_eq!(s.value, "hello ");
        assert!(s.redo());
        assert_eq!(s.value, "hello line1\nline2\nline3");
    }

    #[test]
    fn image_pills_renumber_and_vision_gate_preserves_draft() {
        let mut s = ComposerState::with_value("describe ", 9);
        let png = b"\x89PNG\r\n\x1a\n1234";

        // Non-vision model rejects cleanly without dropping text draft
        let rejected = s.handle_clipboard_image(Some(png), false, Locale::ZhCn, |_, _| {
            unreachable!("non-vision model should not construct attachment")
        });
        assert!(matches!(
            rejected,
            ImagePasteOutcome::VisionUnsupported { .. }
        ));
        assert_eq!(s.value, "describe ");
        assert!(s.elements.is_empty());

        // Vision model attaches pill #1
        let attached = s.handle_clipboard_image(Some(png), true, Locale::En, |bytes, media| {
            ComposerAttachment {
                id: "img_1".to_owned(),
                media_type: media.to_owned(),
                bytes: bytes.len(),
                source: "clipboard".to_owned(),
                filename: Some("clipboard.png".to_owned()),
                source_path: None,
            }
        });
        assert!(matches!(
            attached,
            ImagePasteOutcome::Attached { index: 1, .. }
        ));
        assert_eq!(s.value, "describe [Image #1] ");

        // Insert a second image at offset 0 -> renumbers to #1 and old becomes #2
        s.cursor = 0;
        let idx = s.insert_image(ComposerAttachment {
            id: "img_2".to_owned(),
            media_type: "image/png".to_owned(),
            bytes: 12,
            source: "clipboard".to_owned(),
            filename: Some("clipboard.png".to_owned()),
            source_path: None,
        });
        assert_eq!(idx, 1);
        assert_eq!(s.value, "[Image #1]describe [Image #2] ");
        assert_eq!(s.elements[0].attachment_id, "img_2");
        assert_eq!(s.elements[1].attachment_id, "img_1");

        // Atomic deletion via Delete at start removes #1 and renumbers #2 -> #1
        s.cursor = 0;
        s.apply_key(key(KeyCode::Delete, KeyModifiers::NONE), Some(40));
        assert_eq!(s.value, "describe [Image #1] ");
        assert_eq!(s.elements.len(), 1);
        assert_eq!(s.elements[0].attachment_id, "img_1");

        // Atomic deletion via Backspace immediately after pill removes it cleanly
        s.cursor = s.elements[0].end;
        s.apply_key(key(KeyCode::Backspace, KeyModifiers::NONE), Some(40));
        assert_eq!(s.value, "describe  ");
        assert!(s.elements.is_empty());

        // Undo restores the pill, and Ctrl+W kills the pill atomically
        assert!(s.undo());
        assert_eq!(s.value, "describe [Image #1] ");
        s.cursor = s.elements[0].end;
        s.apply_key(key(KeyCode::Char('w'), KeyModifiers::CONTROL), Some(40));
        assert_eq!(s.value, "describe  ");
        assert!(s.elements.is_empty());

        // Undo restores pill + attachments; clear() -> undo() MUST preserve resolved_attachments()
        assert!(s.undo());
        assert_eq!(s.resolved_attachments().len(), 1);
        s.clear();
        assert!(s.resolved_attachments().is_empty());
        assert!(s.undo());
        assert_eq!(s.value, "describe [Image #1] ");
        assert_eq!(s.resolved_attachments().len(), 1);
        assert_eq!(s.resolved_attachments()[0].id, "img_1");
    }

    #[test]
    fn modified_navigation_shortcuts_and_key_release_are_never_swallowed() {
        let mut s = ComposerState::with_value("alpha\nbeta", 10);
        let original = s.clone();

        for evt in [
            key(KeyCode::Up, KeyModifiers::ALT),
            key(KeyCode::Down, KeyModifiers::ALT),
            key(KeyCode::Left, KeyModifiers::ALT),
            key(KeyCode::Right, KeyModifiers::ALT),
            key(KeyCode::Enter, KeyModifiers::ALT),
            key(
                KeyCode::Char('s'),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            ),
            key(
                KeyCode::Char('v'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            key(KeyCode::Char('v'), KeyModifiers::ALT | KeyModifiers::SHIFT),
            KeyEvent::new_with_kind(
                KeyCode::Char('x'),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            ),
            KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Release),
        ] {
            let outcome = s.apply_key(evt, Some(40));
            assert!(!outcome.handled, "event {evt:?} must not be swallowed");
            assert!(outcome.action.is_none());
            assert_eq!(s.value, original.value);
            assert_eq!(s.cursor, original.cursor);
        }
    }
}
