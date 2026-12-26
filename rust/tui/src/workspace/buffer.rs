use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tempfile::NamedTempFile;
use unicode_segmentation::UnicodeSegmentation;

use super::paths::{
    assert_no_symlink_target, assert_project_relative_path, has_symlink_ancestor,
    is_symlink_or_reparse, is_symlink_or_reparse_meta,
};
use super::types::{ExternalEditOutcome, FileStamp, WorkspaceError, WorkspaceMutation};
use super::viewer::{OVERSIZED_BYTES, PREVIEW_LINE_CAP};
use crate::composer::{ComposerVisualLine, move_composer_cursor_visual, wrap_composer_text};
use crate::format::display_width;

/// Maximum resident editable buffers in the LRU pool.
pub const EDITOR_LRU_CAP: usize = 8;

/// Maximum per-buffer undo entries.
pub const MAX_UNDO_DEPTH: usize = 256;

const NUL_SNIFF_WINDOW: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
struct EditorSnapshot {
    content: String,
    cursor: usize,
}

/// Complete B3 per-file multiline editing buffer with grapheme-safe movement,
/// soft-wrap visual navigation, per-file undo/redo, dirty tracking, find
/// selection, goto line, and cursor-following viewport scroll.
#[derive(Clone, Debug)]
pub struct EditorBuffer {
    path: String,
    content: String,
    saved_snapshot: String,
    eol_crlf: bool,
    revision: u64,
    stamp: FileStamp,
    cursor: usize,
    selection: Option<(usize, usize)>,
    scroll_top: usize,
    undo_stack: Vec<EditorSnapshot>,
    redo_stack: Vec<EditorSnapshot>,
}

impl EditorBuffer {
    pub fn new(path: String, raw_content: String, stamp: FileStamp) -> Self {
        let eol_crlf = raw_content.contains("\r\n");
        let content = normalize_line_endings(&raw_content);
        Self {
            path,
            saved_snapshot: content.clone(),
            content,
            eol_crlf,
            revision: 0,
            stamp,
            cursor: 0,
            selection: None,
            scroll_top: 0,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn content(&self) -> &str {
        &self.content
    }

    /// Serialized file content preserving original CRLF line endings when present.
    pub fn content_for_disk(&self) -> String {
        if self.eol_crlf {
            self.content.replace('\n', "\r\n")
        } else {
            self.content.clone()
        }
    }

    /// Monotonic revision counter incremented only when buffer text mutates
    /// (never on pure cursor movement).
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn saved_snapshot(&self) -> &str {
        &self.saved_snapshot
    }

    pub fn stamp(&self) -> FileStamp {
        self.stamp
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn selection(&self) -> Option<(usize, usize)> {
        self.selection
    }

    pub fn scroll_top(&self) -> usize {
        self.scroll_top
    }

    /// Dirty state is exact content equality against the saved snapshot, so
    /// undoing back to the saved state automatically returns to clean.
    pub fn is_dirty(&self) -> bool {
        self.content != self.saved_snapshot
    }

    /// 0-indexed `(line, display_col)` of the cursor for status-bar readout.
    pub fn cursor_line_col(&self) -> (usize, usize) {
        let safe = normalize_grapheme_cursor(&self.content, self.cursor);
        let prefix = &self.content[..safe];
        let line = prefix.bytes().filter(|&b| b == b'\n').count();
        let line_start = prefix.rfind('\n').map_or(0, |pos| pos + 1);
        let col = display_width(&self.content[line_start..safe]);
        (line, col)
    }

    pub fn line_count(&self) -> usize {
        self.content.bytes().filter(|&b| b == b'\n').count() + 1
    }

    pub fn insert_char(&mut self, ch: char) {
        let mut buf = [0u8; 4];
        self.insert_str(ch.encode_utf8(&mut buf));
    }

    pub fn insert_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let normalized = normalize_line_endings(text);
        self.cursor = normalize_grapheme_cursor(&self.content, self.cursor);
        self.push_undo();
        self.content.insert_str(self.cursor, &normalized);
        self.cursor += normalized.len();
        self.selection = None;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Bracketed paste: normalizes CRLF/CR to LF, strips non-whitespace
    /// control characters, and inserts as a single atomic undo step.
    pub fn paste_text(&mut self, input: &str) {
        let normalized = normalize_line_endings(input);
        let clean: String = normalized
            .chars()
            .filter(|&ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
            .collect();
        if clean.is_empty() {
            return;
        }
        self.insert_str(&clean);
    }

    /// Delete one whole grapheme cluster before the cursor (never splits CJK/combining/ZWJ).
    pub fn backspace(&mut self) {
        self.cursor = normalize_grapheme_cursor(&self.content, self.cursor);
        if self.cursor == 0 {
            return;
        }
        let prev = previous_grapheme_offset(&self.content, self.cursor);
        self.push_undo();
        self.content.drain(prev..self.cursor);
        self.cursor = prev;
        self.selection = None;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Delete one whole grapheme cluster after the cursor.
    pub fn delete_forward(&mut self) {
        self.cursor = normalize_grapheme_cursor(&self.content, self.cursor);
        if self.cursor >= self.content.len() {
            return;
        }
        let next = next_grapheme_offset(&self.content, self.cursor);
        self.push_undo();
        self.content.drain(self.cursor..next);
        self.selection = None;
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn move_left(&mut self) {
        self.cursor = previous_grapheme_offset(&self.content, self.cursor);
        self.selection = None;
    }

    pub fn move_right(&mut self) {
        self.cursor = next_grapheme_offset(&self.content, self.cursor);
        self.selection = None;
    }

    pub fn move_word_left(&mut self) {
        self.cursor = previous_word_offset(&self.content, self.cursor);
        self.selection = None;
    }

    pub fn move_word_right(&mut self) {
        self.cursor = next_word_offset(&self.content, self.cursor);
        self.selection = None;
    }

    pub fn move_home(&mut self) {
        self.cursor = line_start(&self.content, self.cursor);
        self.selection = None;
    }

    pub fn move_end(&mut self) {
        self.cursor = line_end(&self.content, self.cursor);
        self.selection = None;
    }

    /// Soft-wrap visual `Up` (`direction < 0`) / `Down` (`direction > 0`).
    pub fn move_vertical(&mut self, direction: i8, wrap_width: usize) {
        self.cursor =
            move_composer_cursor_visual(&self.content, self.cursor, direction, wrap_width.max(1));
        self.selection = None;
    }

    pub fn page_move(&mut self, delta_rows: isize, wrap_width: usize) {
        let steps = delta_rows.unsigned_abs();
        let direction = if delta_rows < 0 { -1 } else { 1 };
        for _ in 0..steps {
            let before = self.cursor;
            self.move_vertical(direction, wrap_width);
            if self.cursor == before {
                break;
            }
        }
    }

    /// Jump cursor to the start of a 1-indexed logical line.
    pub fn goto_line(&mut self, one_based_line: usize) {
        let target_zero = one_based_line.saturating_sub(1);
        let mut current_line = 0usize;
        let mut offset = 0usize;
        for (idx, byte) in self.content.bytes().enumerate() {
            if current_line == target_zero {
                offset = idx;
                break;
            }
            if byte == b'\n' {
                current_line += 1;
                offset = idx + 1;
            }
        }
        self.cursor = normalize_grapheme_cursor(&self.content, offset.min(self.content.len()));
        self.selection = None;
    }

    /// Set a highlighted byte-offset selection (e.g. from Find) and place cursor at start.
    pub fn set_selection(&mut self, start: usize, end: usize) {
        let clamped_start = normalize_grapheme_cursor(&self.content, start.min(self.content.len()));
        let clamped_end = normalize_grapheme_cursor(
            &self.content,
            end.max(clamped_start).min(self.content.len()),
        );
        self.cursor = clamped_start;
        self.selection = if clamped_end > clamped_start {
            Some((clamped_start, clamped_end))
        } else {
            None
        };
    }

    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop() else {
            return false;
        };
        self.redo_stack.push(self.snapshot());
        self.content = prev.content;
        self.cursor = normalize_grapheme_cursor(&self.content, prev.cursor);
        self.selection = None;
        self.revision = self.revision.wrapping_add(1);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        self.undo_stack.push(self.snapshot());
        self.content = next.content;
        self.cursor = normalize_grapheme_cursor(&self.content, next.cursor);
        self.selection = None;
        self.revision = self.revision.wrapping_add(1);
        true
    }

    /// Replace buffer contents from disk (preserving one undo step back to the local text).
    pub fn replace_from_disk(&mut self, new_raw_content: String, new_stamp: FileStamp) {
        let eol_crlf = new_raw_content.contains("\r\n");
        let new_content = normalize_line_endings(&new_raw_content);
        if self.content != new_content {
            self.push_undo();
            self.revision = self.revision.wrapping_add(1);
        }
        self.eol_crlf = eol_crlf;
        self.saved_snapshot = new_content.clone();
        self.content = new_content;
        self.stamp = new_stamp;
        self.cursor = normalize_grapheme_cursor(&self.content, self.cursor.min(self.content.len()));
        self.selection = None;
    }

    pub fn mark_saved(&mut self, new_stamp: FileStamp) {
        self.saved_snapshot = self.content.clone();
        self.stamp = new_stamp;
    }

    /// Adjust `scroll_top` so the cursor's visual row stays visible inside `viewport_height`.
    pub fn ensure_cursor_visible(&mut self, wrap_width: usize, viewport_height: usize) {
        let width = wrap_width.max(1);
        let height = viewport_height.max(1);
        let lines = wrap_composer_text(&self.content, width);
        let safe_cursor = normalize_grapheme_cursor(&self.content, self.cursor);
        let cursor_row = find_cursor_visual_row(&lines, &self.content, safe_cursor);
        let max_scroll = lines.len().saturating_sub(height);

        if cursor_row < self.scroll_top {
            self.scroll_top = cursor_row;
        } else if cursor_row >= self.scroll_top + height {
            self.scroll_top = cursor_row + 1 - height;
        }
        self.scroll_top = self.scroll_top.min(max_scroll);
    }

    /// Apply a terminal key event to the editor buffer.
    ///
    /// Ignores Windows `KeyEventKind::Release` events cleanly.
    pub fn apply_key(&mut self, key: KeyEvent, wrap_width: usize, viewport_height: usize) -> bool {
        if matches!(key.kind, KeyEventKind::Release) {
            return false;
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        // Windows AltGr arrives as CONTROL | ALT with a non-letter symbol (e.g. `\`, `@`, `{`, `}`).
        // Ctrl+Alt+<ASCII letter> (such as Ctrl+Alt+S Stage toggle) still returns false.
        let handled = if let KeyCode::Char(ch) = key.code
            && is_altgr_char(key, ch)
        {
            self.insert_char(ch);
            true
        } else if ctrl && !alt {
            match key.code {
                KeyCode::Char('z' | 'Z') => {
                    if shift || matches!(key.code, KeyCode::Char('Z')) {
                        self.redo();
                    } else {
                        self.undo();
                    }
                    true
                }
                KeyCode::Char('_') => {
                    self.undo();
                    true
                }
                KeyCode::Char('y' | 'Y') => {
                    self.redo();
                    true
                }
                KeyCode::Left => {
                    self.move_word_left();
                    true
                }
                KeyCode::Right => {
                    self.move_word_right();
                    true
                }
                KeyCode::Home => {
                    self.cursor = 0;
                    self.selection = None;
                    true
                }
                KeyCode::End => {
                    self.cursor = self.content.len();
                    self.selection = None;
                    true
                }
                _ => false,
            }
        } else if alt && !ctrl {
            match key.code {
                KeyCode::Left | KeyCode::Char('b' | 'B') => {
                    self.move_word_left();
                    true
                }
                KeyCode::Right | KeyCode::Char('f' | 'F') => {
                    self.move_word_right();
                    true
                }
                _ => false,
            }
        } else if !ctrl && !alt {
            match key.code {
                KeyCode::Left => {
                    self.move_left();
                    true
                }
                KeyCode::Right => {
                    self.move_right();
                    true
                }
                KeyCode::Up => {
                    self.move_vertical(-1, wrap_width);
                    true
                }
                KeyCode::Down => {
                    self.move_vertical(1, wrap_width);
                    true
                }
                KeyCode::Home => {
                    self.move_home();
                    true
                }
                KeyCode::End => {
                    self.move_end();
                    true
                }
                KeyCode::PageUp => {
                    let step = (viewport_height.saturating_sub(1)).max(1) as isize;
                    self.page_move(-step, wrap_width);
                    true
                }
                KeyCode::PageDown => {
                    let step = (viewport_height.saturating_sub(1)).max(1) as isize;
                    self.page_move(step, wrap_width);
                    true
                }
                KeyCode::Backspace => {
                    self.backspace();
                    true
                }
                KeyCode::Delete => {
                    self.delete_forward();
                    true
                }
                KeyCode::Enter => {
                    self.insert_str("\n");
                    true
                }
                KeyCode::Tab => {
                    self.insert_str("  ");
                    true
                }
                KeyCode::Char(ch) if !ch.is_control() => {
                    self.insert_char(ch);
                    true
                }
                _ => false,
            }
        } else {
            false
        };

        if handled {
            self.ensure_cursor_visible(wrap_width, viewport_height);
        }
        handled
    }

    fn snapshot(&self) -> EditorSnapshot {
        EditorSnapshot {
            content: self.content.clone(),
            cursor: self.cursor,
        }
    }

    fn push_undo(&mut self) {
        if self.undo_stack.len() >= MAX_UNDO_DEPTH {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(self.snapshot());
        self.redo_stack.clear();
    }
}

/// Case-insensitive non-overlapping substring search returning exact UTF-8 byte
/// ranges `(start, end)` in `text`.
pub fn compute_find_matches(text: &str, query: &str) -> Vec<(usize, usize)> {
    if query.is_empty() || text.is_empty() {
        return Vec::new();
    }
    let query_chars: Vec<char> = query.chars().collect();
    let mut matches = Vec::new();
    let mut skip_until = 0usize;

    for (start_byte, _) in text.char_indices() {
        if start_byte < skip_until {
            continue;
        }
        let mut hay_iter = text[start_byte..].char_indices();
        let mut matched = true;
        let mut end_byte = start_byte;

        for &q_ch in &query_chars {
            let Some((rel_idx, h_ch)) = hay_iter.next() else {
                matched = false;
                break;
            };
            if !chars_eq_ignore_case(h_ch, q_ch) {
                matched = false;
                break;
            }
            end_byte = start_byte + rel_idx + h_ch.len_utf8();
        }

        if matched && end_byte > start_byte {
            matches.push((start_byte, end_byte));
            skip_until = end_byte;
        }
    }
    matches
}

fn chars_eq_ignore_case(left: char, right: char) -> bool {
    if left.is_ascii() && right.is_ascii() {
        left.eq_ignore_ascii_case(&right)
    } else {
        left.to_lowercase().eq(right.to_lowercase())
    }
}

/// Read the current on-disk `FileStamp` for a regular project-relative file.
/// Returns `None` for missing files, directories, symlinks/reparse points, or escaping paths.
pub fn read_file_stamp(root_dir: &Path, rel_path: &str) -> Option<FileStamp> {
    let normalized = assert_project_relative_path(root_dir, rel_path).ok()?;
    if has_symlink_ancestor(root_dir, &normalized.rel_path) {
        return None;
    }
    let meta = fs::symlink_metadata(&normalized.abs_path).ok()?;
    if is_symlink_or_reparse_meta(&meta) || !meta.is_file() {
        return None;
    }
    Some(FileStamp::from_metadata(&meta))
}

/// Read an editable UTF-8 regular file within bounds alongside its `FileStamp`.
pub fn read_editable_file(root_dir: &Path, rel_path: &str) -> Option<(String, FileStamp)> {
    let normalized = assert_project_relative_path(root_dir, rel_path).ok()?;
    if has_symlink_ancestor(root_dir, &normalized.rel_path) {
        return None;
    }
    let meta = fs::symlink_metadata(&normalized.abs_path).ok()?;
    if is_symlink_or_reparse_meta(&meta) || !meta.is_file() || meta.permissions().readonly() {
        return None;
    }
    if meta.len() > OVERSIZED_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    File::open(&normalized.abs_path)
        .ok()?
        .take(OVERSIZED_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > OVERSIZED_BYTES {
        return None;
    }
    if bytes[..bytes.len().min(NUL_SNIFF_WINDOW)].contains(&0) {
        return None;
    }
    let content = String::from_utf8(bytes).ok()?;
    if content.split('\n').count() > PREVIEW_LINE_CAP {
        return None;
    }
    Some((content, FileStamp::from_metadata(&meta)))
}

/// Crash-safe atomic save via a sibling temp file + `sync_all` + atomic rename.
///
/// Rejects absolute/escaping paths and refuses to write through any symbolic
/// link or Windows reparse point (target or ancestor directory).
pub fn atomic_write_file(
    root_dir: &Path,
    rel_path: &str,
    content: &str,
) -> Result<FileStamp, WorkspaceError> {
    let normalized = assert_no_symlink_target(root_dir, rel_path)?;
    let parent = normalized
        .abs_path
        .parent()
        .ok_or_else(|| WorkspaceError::Io("target has no parent directory".to_owned()))?;
    fs::create_dir_all(parent).map_err(|err| WorkspaceError::Io(err.to_string()))?;

    #[cfg(unix)]
    let existing_perms = fs::symlink_metadata(&normalized.abs_path)
        .ok()
        .filter(|meta| !is_symlink_or_reparse_meta(meta) && meta.is_file())
        .map(|meta| meta.permissions());

    let mut tmp =
        NamedTempFile::new_in(parent).map_err(|err| WorkspaceError::Io(err.to_string()))?;
    tmp.write_all(content.as_bytes())
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    tmp.as_file()
        .sync_all()
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    #[cfg(unix)]
    if let Some(perms) = existing_perms {
        let _ = fs::set_permissions(tmp.path(), perms);
    }

    // Re-check target immediately before rename to narrow symlink race window.
    if is_symlink_or_reparse(&normalized.abs_path) {
        return Err(WorkspaceError::SymlinkForbidden(normalized.rel_path));
    }

    tmp.persist(&normalized.abs_path)
        .map_err(|err| WorkspaceError::Io(err.error.to_string()))?;

    let meta = fs::symlink_metadata(&normalized.abs_path)
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    Ok(FileStamp::from_metadata(&meta))
}

/// State of the inline `Ctrl+F` Find bar.
#[derive(Clone, Debug, Default)]
pub struct FindBarState {
    pub active: bool,
    pub query: String,
    pub matches: Vec<(usize, usize)>,
    pub match_index: Option<usize>,
}

/// State of the inline `Ctrl+G` Goto-line bar.
#[derive(Clone, Debug, Default)]
pub struct GotoBarState {
    pub active: bool,
    pub draft: String,
}

/// State of the inline `Ctrl+Shift+S` Save-As bar.
#[derive(Clone, Debug, Default)]
pub struct SaveAsBarState {
    pub active: bool,
    pub draft: String,
}

/// Result of attempting to admit a file into the 8-buffer LRU pool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenBufferOutcome {
    Opened,
    /// All 8 resident buffers are dirty; caller must confirm eviction rather
    /// than silently discarding unsaved edits.
    AllDirtyEvictionRequired {
        incoming_path: String,
        candidate_path: String,
    },
    Unreadable,
}

/// Result of saving an editor buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved { path: String, stamp: FileStamp },
    ExternalConflict { path: String },
    NoActiveBuffer,
    Error(String),
}

/// Result of committing a Save-As target path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveAsOutcome {
    SavedAs {
        old_path: String,
        new_path: String,
        stamp: FileStamp,
    },
    TargetExists {
        target: String,
    },
    InvalidPath(String),
    NoActiveBuffer,
    Error(String),
}

/// 8-buffer LRU editable buffer pool (`BufferOwner`) with dirty eviction guard,
/// external-modification detection, atomic save/save-as, reload, find/goto,
/// and `rekey_buffer` for Slice 7 renames.
#[derive(Clone, Debug)]
pub struct BufferPool {
    root_dir: PathBuf,
    order: Vec<String>,
    buffers: HashMap<String, EditorBuffer>,
    active_path: Option<String>,
    external_changed: BTreeSet<String>,
    pub find: FindBarState,
    pub goto: GotoBarState,
    pub save_as: SaveAsBarState,
}

impl BufferPool {
    pub fn new(root_dir: PathBuf) -> Self {
        Self {
            root_dir,
            order: Vec::new(),
            buffers: HashMap::new(),
            active_path: None,
            external_changed: BTreeSet::new(),
            find: FindBarState::default(),
            goto: GotoBarState::default(),
            save_as: SaveAsBarState::default(),
        }
    }

    pub fn order(&self) -> &[String] {
        &self.order
    }

    pub fn active_path(&self) -> Option<&str> {
        self.active_path.as_deref()
    }

    pub fn set_active_path(&mut self, path: Option<String>) {
        self.active_path = path;
    }

    pub fn active_buffer(&self) -> Option<&EditorBuffer> {
        self.active_path
            .as_deref()
            .and_then(|path| self.buffers.get(path))
    }

    pub fn active_buffer_mut(&mut self) -> Option<&mut EditorBuffer> {
        let path = self.active_path.clone()?;
        self.buffers.get_mut(&path)
    }

    pub fn buffer(&self, rel_path: &str) -> Option<&EditorBuffer> {
        self.buffers.get(rel_path)
    }

    pub fn buffer_mut(&mut self, rel_path: &str) -> Option<&mut EditorBuffer> {
        self.buffers.get_mut(rel_path)
    }

    pub fn is_dirty(&self, rel_path: &str) -> bool {
        self.buffers
            .get(rel_path)
            .is_some_and(EditorBuffer::is_dirty)
    }

    pub fn dirty_paths(&self) -> BTreeSet<String> {
        self.buffers
            .iter()
            .filter(|(_, buf)| buf.is_dirty())
            .map(|(path, _)| path.clone())
            .collect()
    }

    pub fn external_changed(&self) -> &BTreeSet<String> {
        &self.external_changed
    }

    pub fn stamp_of(&self, rel_path: &str) -> Option<FileStamp> {
        self.buffers.get(rel_path).map(EditorBuffer::stamp)
    }

    /// Admit `rel_path` into the 8-buffer LRU pool.
    ///
    /// Evicts the least-recently-used **clean** buffer when at capacity; if all
    /// 8 resident buffers are dirty, refuses silent eviction and returns
    /// `OpenBufferOutcome::AllDirtyEvictionRequired`.
    pub fn open(&mut self, rel_path: &str) -> OpenBufferOutcome {
        if self.buffers.contains_key(rel_path) {
            self.promote_mru(rel_path);
            self.active_path = Some(rel_path.to_owned());
            self.external_changed.remove(rel_path);
            return OpenBufferOutcome::Opened;
        }

        if self.order.len() >= EDITOR_LRU_CAP {
            let clean_victim = self
                .order
                .iter()
                .rev()
                .find(|path| !self.is_dirty(path))
                .cloned();
            let Some(victim) = clean_victim else {
                let candidate = self.order.last().cloned().unwrap_or_default();
                self.active_path = None;
                return OpenBufferOutcome::AllDirtyEvictionRequired {
                    incoming_path: rel_path.to_owned(),
                    candidate_path: candidate,
                };
            };
            self.close(&victim);
        }

        let Some((content, stamp)) = read_editable_file(&self.root_dir, rel_path) else {
            self.active_path = None;
            return OpenBufferOutcome::Unreadable;
        };

        self.buffers.insert(
            rel_path.to_owned(),
            EditorBuffer::new(rel_path.to_owned(), content, stamp),
        );
        self.promote_mru(rel_path);
        self.active_path = Some(rel_path.to_owned());
        self.external_changed.remove(rel_path);
        OpenBufferOutcome::Opened
    }

    /// Complete a user-confirmed dirty eviction (either saving or discarding
    /// `victim_path` first) and then open `incoming_path`.
    pub fn evict_and_open(
        &mut self,
        victim_path: &str,
        incoming_path: &str,
        save_victim_first: bool,
    ) -> Result<OpenBufferOutcome, SaveOutcome> {
        if save_victim_first {
            let outcome = self.save_path(victim_path, false);
            if !matches!(outcome, SaveOutcome::Saved { .. }) {
                return Err(outcome);
            }
        }
        self.close(victim_path);
        Ok(self.open(incoming_path))
    }

    pub fn close(&mut self, rel_path: &str) {
        self.order.retain(|path| path != rel_path);
        self.buffers.remove(rel_path);
        self.external_changed.remove(rel_path);
        if self.active_path.as_deref() == Some(rel_path) {
            self.active_path = None;
        }
    }

    /// Save the active buffer atomically, refusing silent overwrite if disk
    /// `FileStamp` changed externally since load/save.
    pub fn save_active(&mut self) -> SaveOutcome {
        let Some(path) = self.active_path.clone() else {
            return SaveOutcome::NoActiveBuffer;
        };
        self.save_path(&path, false)
    }

    /// Force-overwrite the active buffer even when the disk stamp changed.
    pub fn force_save_active(&mut self) -> SaveOutcome {
        let Some(path) = self.active_path.clone() else {
            return SaveOutcome::NoActiveBuffer;
        };
        self.save_path(&path, true)
    }

    pub fn save_path(&mut self, rel_path: &str, force: bool) -> SaveOutcome {
        let Some((disk_content, loaded_stamp)) = self
            .buffers
            .get(rel_path)
            .map(|buf| (buf.content_for_disk(), buf.stamp()))
        else {
            return SaveOutcome::NoActiveBuffer;
        };

        if !force
            && let Some(disk_stamp) = read_file_stamp(&self.root_dir, rel_path)
            && disk_stamp != loaded_stamp
        {
            self.external_changed.insert(rel_path.to_owned());
            return SaveOutcome::ExternalConflict {
                path: rel_path.to_owned(),
            };
        }

        match atomic_write_file(&self.root_dir, rel_path, &disk_content) {
            Ok(new_stamp) => {
                if let Some(buf) = self.buffers.get_mut(rel_path) {
                    buf.mark_saved(new_stamp);
                }
                self.external_changed.remove(rel_path);
                SaveOutcome::Saved {
                    path: rel_path.to_owned(),
                    stamp: new_stamp,
                }
            }
            Err(err) => SaveOutcome::Error(err.to_string()),
        }
    }

    /// Save the active buffer to `target`, rejecting invalid/symlink/directory
    /// targets and refusing to overwrite an existing different file unless
    /// `force_overwrite`.
    pub fn commit_save_as(&mut self, target: &str, force_overwrite: bool) -> SaveAsOutcome {
        let Some(old_path) = self.active_path.clone() else {
            return SaveAsOutcome::NoActiveBuffer;
        };
        let Some(disk_content) = self
            .buffers
            .get(&old_path)
            .map(EditorBuffer::content_for_disk)
        else {
            return SaveAsOutcome::NoActiveBuffer;
        };

        let trimmed = target.trim();
        let normalized = match assert_no_symlink_target(&self.root_dir, trimmed) {
            Ok(norm) => norm,
            Err(err) => return SaveAsOutcome::InvalidPath(err.to_string()),
        };

        if let Ok(meta) = fs::symlink_metadata(&normalized.abs_path) {
            if meta.is_dir() {
                return SaveAsOutcome::InvalidPath(format!(
                    "target is a directory: {}",
                    normalized.rel_path
                ));
            }
            if !force_overwrite && normalized.rel_path != old_path {
                return SaveAsOutcome::TargetExists {
                    target: normalized.rel_path,
                };
            }
        }

        let stamp = match atomic_write_file(&self.root_dir, &normalized.rel_path, &disk_content) {
            Ok(stamp) => stamp,
            Err(err) => return SaveAsOutcome::Error(err.to_string()),
        };

        let new_path = normalized.rel_path;
        if new_path == old_path {
            if let Some(buf) = self.buffers.get_mut(&old_path) {
                buf.mark_saved(stamp);
            }
            self.external_changed.remove(&old_path);
        } else {
            self.close(&old_path);
            if self.buffers.contains_key(&new_path) {
                self.close(&new_path);
            }
            self.buffers.insert(
                new_path.clone(),
                EditorBuffer::new(new_path.clone(), disk_content, stamp),
            );
            self.promote_mru(&new_path);
            self.active_path = Some(new_path.clone());
            self.external_changed.remove(&new_path);
        }

        SaveAsOutcome::SavedAs {
            old_path,
            new_path,
            stamp,
        }
    }

    /// Reload the active buffer from disk, preserving one undo step back to local edits.
    pub fn reload_active(&mut self) -> Result<(String, FileStamp), String> {
        let Some(path) = self.active_path.clone() else {
            return Err("no active buffer".to_owned());
        };
        let Some((content, stamp)) = read_editable_file(&self.root_dir, &path) else {
            return Err(format!("{path} is gone or unreadable on disk"));
        };
        if let Some(buf) = self.buffers.get_mut(&path) {
            buf.replace_from_disk(content, stamp);
        }
        self.external_changed.remove(&path);
        Ok((path, stamp))
    }

    /// Check all resident buffers against current disk `FileStamp`s.
    pub fn check_external_modifications(&mut self) -> Vec<String> {
        let mut changed = Vec::new();
        for path in &self.order {
            let Some(buf) = self.buffers.get(path) else {
                continue;
            };
            if let Some(disk_stamp) = read_file_stamp(&self.root_dir, path)
                && disk_stamp != buf.stamp()
            {
                changed.push(path.clone());
            }
        }
        self.external_changed = changed.iter().cloned().collect();
        changed
    }

    /// Reconcile a resident buffer after an external editor returns.
    pub fn reconcile_external_change(&mut self, rel_path: &str) -> ExternalEditOutcome {
        let Some(loaded_stamp) = self.stamp_of(rel_path) else {
            return ExternalEditOutcome::NotResident;
        };
        let Some(current_stamp) = read_file_stamp(&self.root_dir, rel_path) else {
            self.close(rel_path);
            return ExternalEditOutcome::Removed;
        };
        if current_stamp == loaded_stamp {
            return ExternalEditOutcome::Unchanged;
        }
        let Some((content, stamp)) = read_editable_file(&self.root_dir, rel_path) else {
            self.close(rel_path);
            return ExternalEditOutcome::Unreadable;
        };
        if let Some(buf) = self.buffers.get_mut(rel_path) {
            buf.replace_from_disk(content, stamp);
        }
        self.external_changed.remove(rel_path);
        ExternalEditOutcome::Modified
    }

    /// Rekey a resident buffer after a rename/move (Slice 7 `workspace_ops` hook).
    ///
    /// Preserves buffer content, dirty state, stamp, and undo/redo history.
    /// If `new_path` already occupied a slot, that stale buffer is closed first
    /// so `order` never contains duplicate entries.
    pub fn rekey_buffer(&mut self, old_path: &str, new_path: &str) -> bool {
        if old_path == new_path || !self.buffers.contains_key(old_path) {
            return false;
        }
        if self.buffers.contains_key(new_path) {
            self.close(new_path);
        }
        if let Some(mut buf) = self.buffers.remove(old_path) {
            buf.path = new_path.to_owned();
            self.buffers.insert(new_path.to_owned(), buf);
        }
        for entry in &mut self.order {
            if entry == old_path {
                *entry = new_path.to_owned();
            }
        }
        if self.active_path.as_deref() == Some(old_path) {
            self.active_path = Some(new_path.to_owned());
        }
        if self.external_changed.remove(old_path) {
            self.external_changed.insert(new_path.to_owned());
        }
        true
    }

    /// Apply a frozen `WorkspaceMutation` to pool state.
    pub fn apply_mutation(&mut self, mutation: &WorkspaceMutation) {
        match mutation {
            WorkspaceMutation::Moved { source, target } => {
                self.rekey_buffer(source, target);
            }
            WorkspaceMutation::Deleted { path } => {
                if self.buffers.contains_key(path) {
                    self.close(path);
                }
            }
            WorkspaceMutation::Created { .. } | WorkspaceMutation::Copied { .. } => {}
        }
    }

    // —— Find / Goto / Save-As bars ——

    pub fn open_find(&mut self) -> bool {
        if self.active_buffer().is_none() {
            return false;
        }
        self.find = FindBarState {
            active: true,
            query: String::new(),
            matches: Vec::new(),
            match_index: None,
        };
        true
    }

    pub fn close_find(&mut self) {
        self.find.active = false;
        if let Some(buf) = self.active_buffer_mut() {
            buf.clear_selection();
        }
    }

    pub fn find_append(&mut self, text: &str, wrap_width: usize, viewport_height: usize) {
        if text.is_empty() {
            return;
        }
        self.find.query.push_str(text);
        self.refresh_find(wrap_width, viewport_height);
    }

    pub fn find_backspace(&mut self, wrap_width: usize, viewport_height: usize) {
        self.find.query.pop();
        self.refresh_find(wrap_width, viewport_height);
    }

    pub fn find_advance(&mut self, step: isize, wrap_width: usize, viewport_height: usize) {
        let len = self.find.matches.len();
        if len == 0 {
            return;
        }
        let current = self.find.match_index.unwrap_or(0) as isize;
        let next = (current + step).rem_euclid(len as isize) as usize;
        self.find.match_index = Some(next);
        self.select_current_find_match(wrap_width, viewport_height);
    }

    fn refresh_find(&mut self, wrap_width: usize, viewport_height: usize) {
        let matches = self
            .active_buffer()
            .map(|buf| compute_find_matches(buf.content(), &self.find.query))
            .unwrap_or_default();
        self.find.match_index = if matches.is_empty() { None } else { Some(0) };
        self.find.matches = matches;
        if self.find.match_index.is_some() {
            self.select_current_find_match(wrap_width, viewport_height);
        } else if let Some(buf) = self.active_buffer_mut() {
            buf.clear_selection();
        }
    }

    fn select_current_find_match(&mut self, wrap_width: usize, viewport_height: usize) {
        let Some(idx) = self.find.match_index else {
            return;
        };
        let Some(&(start, end)) = self.find.matches.get(idx) else {
            return;
        };
        if let Some(buf) = self.active_buffer_mut() {
            buf.set_selection(start, end);
            buf.ensure_cursor_visible(wrap_width, viewport_height);
        }
    }

    pub fn open_goto(&mut self) -> bool {
        if self.active_buffer().is_none() {
            return false;
        }
        self.goto = GotoBarState {
            active: true,
            draft: String::new(),
        };
        true
    }

    pub fn close_goto(&mut self) {
        self.goto.active = false;
    }

    pub fn goto_append_digits(&mut self, text: &str) {
        for ch in text.chars() {
            if ch.is_ascii_digit() {
                self.goto.draft.push(ch);
            }
        }
    }

    pub fn goto_backspace(&mut self) {
        self.goto.draft.pop();
    }

    pub fn goto_commit(&mut self, wrap_width: usize, viewport_height: usize) -> Option<usize> {
        self.goto.active = false;
        let line = self.goto.draft.trim().parse::<usize>().ok()?;
        if line == 0 {
            return None;
        }
        if let Some(buf) = self.active_buffer_mut() {
            buf.goto_line(line);
            buf.ensure_cursor_visible(wrap_width, viewport_height);
        }
        Some(line)
    }

    pub fn open_save_as(&mut self) -> bool {
        if self.active_path.is_none() {
            return false;
        }
        self.save_as = SaveAsBarState {
            active: true,
            draft: String::new(),
        };
        true
    }

    pub fn close_save_as(&mut self) {
        self.save_as.active = false;
    }

    pub fn save_as_append(&mut self, text: &str) {
        for ch in text.chars() {
            if !ch.is_control() {
                self.save_as.draft.push(ch);
            }
        }
    }

    pub fn save_as_backspace(&mut self) {
        self.save_as.draft.pop();
    }

    fn promote_mru(&mut self, rel_path: &str) {
        self.order.retain(|path| path != rel_path);
        self.order.insert(0, rel_path.to_owned());
    }
}

// —— grapheme, EOL & keyboard helpers ——

/// Returns `true` when `key` represents a Windows `AltGr` (`CONTROL | ALT`)
/// non-letter symbol (such as `\`, `@`, `{`, `}`, `[`, `]`, `€`) so international
/// keyboards work in B3 editor and text input bars without stealing `Ctrl+Alt+<letter>`
/// shortcuts such as `Ctrl+Alt+S`.
pub(crate) fn is_altgr_char(key: KeyEvent, ch: char) -> bool {
    key.modifiers
        .contains(KeyModifiers::CONTROL | KeyModifiers::ALT)
        && !ch.is_control()
        && !ch.is_ascii_alphabetic()
}

fn normalize_line_endings(input: &str) -> String {
    if !input.contains('\r') {
        return input.to_owned();
    }
    input.replace("\r\n", "\n").replace('\r', "\n")
}

pub(crate) fn normalize_grapheme_cursor(value: &str, cursor: usize) -> usize {
    let clamped = cursor.min(value.len());
    if clamped == 0 || clamped == value.len() {
        return clamped;
    }
    let mut last_boundary = 0;
    for (idx, _) in value.grapheme_indices(true) {
        if idx == clamped {
            return clamped;
        }
        if idx > clamped {
            return last_boundary;
        }
        last_boundary = idx;
    }
    last_boundary
}

pub(crate) fn previous_grapheme_offset(value: &str, cursor: usize) -> usize {
    let safe = normalize_grapheme_cursor(value, cursor);
    if safe == 0 {
        return 0;
    }
    value[..safe]
        .grapheme_indices(true)
        .next_back()
        .map_or(0, |(idx, _)| idx)
}

pub(crate) fn next_grapheme_offset(value: &str, cursor: usize) -> usize {
    let safe = normalize_grapheme_cursor(value, cursor);
    if safe >= value.len() {
        return value.len();
    }
    value[safe..]
        .grapheme_indices(true)
        .next()
        .map_or(value.len(), |(_, g)| safe + g.len())
}

fn line_start(value: &str, cursor: usize) -> usize {
    let safe = normalize_grapheme_cursor(value, cursor);
    value[..safe].rfind('\n').map_or(0, |pos| pos + 1)
}

fn line_end(value: &str, cursor: usize) -> usize {
    let safe = normalize_grapheme_cursor(value, cursor);
    value[safe..]
        .find('\n')
        .map_or(value.len(), |rel| safe + rel)
}

fn previous_word_offset(value: &str, cursor: usize) -> usize {
    let safe = normalize_grapheme_cursor(value, cursor);
    let mut pos = safe;
    while pos > 0 {
        let prev = previous_grapheme_offset(value, pos);
        let g = &value[prev..pos];
        if !g.chars().all(char::is_whitespace) {
            break;
        }
        pos = prev;
    }
    while pos > 0 {
        let prev = previous_grapheme_offset(value, pos);
        let g = &value[prev..pos];
        if g.chars().all(char::is_whitespace) {
            break;
        }
        pos = prev;
    }
    pos
}

fn next_word_offset(value: &str, cursor: usize) -> usize {
    let safe = normalize_grapheme_cursor(value, cursor);
    let mut pos = safe;
    while pos < value.len() {
        let next = next_grapheme_offset(value, pos);
        let g = &value[pos..next];
        if !g.chars().all(char::is_whitespace) {
            break;
        }
        pos = next;
    }
    while pos < value.len() {
        let next = next_grapheme_offset(value, pos);
        let g = &value[pos..next];
        if g.chars().all(char::is_whitespace) {
            break;
        }
        pos = next;
    }
    pos
}

pub(crate) fn find_cursor_visual_row(
    lines: &[ComposerVisualLine],
    value: &str,
    cursor: usize,
) -> usize {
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
