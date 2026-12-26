pub mod buffer;
pub mod paths;
pub mod tree;
pub mod types;
pub mod view;
pub mod viewer;

use std::io;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

pub use buffer::{
    BufferPool, EDITOR_LRU_CAP, EditorBuffer, FindBarState, GotoBarState, OpenBufferOutcome,
    SaveAsBarState, SaveAsOutcome, SaveOutcome, atomic_write_file, compute_find_matches,
    read_editable_file, read_file_stamp,
};
pub use paths::{
    NormalizedProjectPath, assert_no_symlink_target, assert_project_relative_path,
    has_symlink_ancestor, is_symlink_or_reparse,
};
pub use tree::{
    HIDDEN_ENTRY_NAMES, QUICK_OPEN_INDEX_CAP, QUICK_OPEN_MATCH_CAP, QuickOpenState, TreeOwner,
    WorkspaceTreeNode, WorkspaceVisibleRow, build_file_index, classify_file, flatten_visible_tree,
    is_hidden_project_name, match_files, scan_directory,
};
pub use types::{
    EditorStatusTone, ExternalEditOutcome, FileInodeIdentity, FileStamp, ShellPage, ViewMode,
    ViewerScrollEdge, WorkspaceDialog, WorkspaceEntryKind, WorkspaceError, WorkspaceFileKind,
    WorkspaceFocusRegion, WorkspaceMutation,
};
pub use view::{
    WorkspaceRenderOptions, WorkspaceRenderResult, compose_dialog_status, compose_editor_status,
    compose_input_bar_status, compose_tree_status, compose_viewer_status, render_workspace_page,
};
pub use viewer::{
    ImageDimensions, ImageFormat, OVERSIZED_BYTES, PREVIEW_LINE_CAP, WorkspaceFilePreview,
    format_byte_size, parse_image_metadata, read_file_preview, render_numbered_source,
    render_preview_lines,
};

const FOCUS_CYCLE: [WorkspaceFocusRegion; 3] = [
    WorkspaceFocusRegion::Tree,
    WorkspaceFocusRegion::Editor,
    WorkspaceFocusRegion::Composer,
];

/// Top-level Workspace page controller composing the lazy file tree, Quick Open,
/// read-only viewer, B3 8-buffer LRU editor pool, dialogs, and three-region
/// `F6` focus routing.
#[derive(Clone, Debug)]
pub struct WorkspaceController {
    root_dir: PathBuf,
    page: ShellPage,
    focus_region: WorkspaceFocusRegion,
    pub tree: TreeOwner,
    open_file: Option<WorkspaceFilePreview>,
    view_mode: ViewMode,
    viewer_scroll: usize,
    pub buffers: BufferPool,
    dialog: Option<WorkspaceDialog>,
    close_after_save: bool,
    status_text: String,
    status_tone: EditorStatusTone,
    workspace_entered: bool,
    editor_wrap_width: usize,
    editor_viewport_height: usize,
}

impl WorkspaceController {
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        let root_dir = root_dir.into();
        Self {
            tree: TreeOwner::new(root_dir.clone()),
            buffers: BufferPool::new(root_dir.clone()),
            root_dir,
            page: ShellPage::Chat,
            focus_region: WorkspaceFocusRegion::Tree,
            open_file: None,
            view_mode: ViewMode::Source,
            viewer_scroll: 0,
            dialog: None,
            close_after_save: false,
            status_text: String::new(),
            status_tone: EditorStatusTone::Info,
            workspace_entered: false,
            editor_wrap_width: 80,
            editor_viewport_height: 20,
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn active_page(&self) -> ShellPage {
        self.page
    }

    pub fn focus_region(&self) -> WorkspaceFocusRegion {
        self.focus_region
    }

    pub fn set_focus_region(&mut self, region: WorkspaceFocusRegion) {
        self.focus_region = region;
    }

    pub fn open_file(&self) -> Option<&WorkspaceFilePreview> {
        self.open_file.as_ref()
    }

    pub fn view_mode(&self) -> ViewMode {
        self.view_mode
    }

    pub fn viewer_scroll(&self) -> usize {
        self.viewer_scroll
    }

    pub fn dialog(&self) -> Option<&WorkspaceDialog> {
        self.dialog.as_ref()
    }

    pub fn status_text(&self) -> &str {
        &self.status_text
    }

    pub fn status_tone(&self) -> EditorStatusTone {
        self.status_tone
    }

    pub fn set_status(&mut self, text: impl Into<String>, tone: EditorStatusTone) {
        let next = text.into();
        if self.status_text == next && self.status_tone == tone {
            return;
        }
        self.status_text = next;
        self.status_tone = tone;
    }

    pub fn set_viewport_metrics(&mut self, wrap_width: usize, viewport_height: usize) {
        self.editor_wrap_width = wrap_width.max(1);
        self.editor_viewport_height = viewport_height.max(1);
    }

    /// Switch the active shell page (`Ctrl+O` / `/workspace`).
    pub fn set_active_page(&mut self, next: ShellPage) {
        let reentering = next == ShellPage::Workspace && self.page == ShellPage::Workspace;
        self.page = next;
        if next == ShellPage::Workspace {
            if let Err(err) = self.tree.ensure_loaded() {
                self.set_status(
                    format!("failed to load workspace: {err}"),
                    EditorStatusTone::Error,
                );
            }
            if reentering || self.workspace_entered {
                let changed = self.buffers.check_external_modifications();
                if !changed.is_empty() {
                    self.set_status(
                        format!(
                            "{} file(s) changed on disk — Ctrl+R to reload",
                            changed.len()
                        ),
                        EditorStatusTone::Warning,
                    );
                }
            }
            self.workspace_entered = true;
        }
    }

    pub fn toggle_page(&mut self) {
        let next = match self.page {
            ShellPage::Chat => ShellPage::Workspace,
            ShellPage::Workspace => ShellPage::Chat,
        };
        self.set_active_page(next);
    }

    /// Cycle three-region focus (`F6` forward / `Shift+F6` backward), skipping
    /// `Editor` when no file is open.
    pub fn cycle_focus(&mut self, direction: i8) {
        let order: Vec<WorkspaceFocusRegion> = FOCUS_CYCLE
            .iter()
            .copied()
            .filter(|&r| r != WorkspaceFocusRegion::Editor || self.open_file.is_some())
            .collect();
        if order.is_empty() {
            self.focus_region = WorkspaceFocusRegion::Tree;
            return;
        }
        let current = order
            .iter()
            .position(|&r| r == self.focus_region)
            .unwrap_or(0) as isize;
        let step = if direction < 0 { -1 } else { 1 };
        let next = (current + step).rem_euclid(order.len() as isize) as usize;
        self.focus_region = order[next];
    }

    /// Whether the currently open file has an admitted editable buffer.
    pub fn can_edit_open_file(&self) -> bool {
        let Some(file) = self.open_file.as_ref() else {
            return false;
        };
        file.is_editable() && self.buffers.active_path() == Some(file.path())
    }

    /// Whether the currently open file is displayed in the editable B3 buffer.
    pub fn is_editing(&self) -> bool {
        self.can_edit_open_file() && self.view_mode == ViewMode::Source
    }

    /// Predicate matching TS `editableSourcePasteActive()` for Slice 8 App paste routing.
    pub fn editable_source_paste_active(&self) -> bool {
        self.page == ShellPage::Workspace
            && self.focus_region == WorkspaceFocusRegion::Editor
            && self.is_editing()
            && !self.tree.quick_open.active
            && self.dialog.is_none()
            && !self.buffers.find.active
            && !self.buffers.goto.active
            && !self.buffers.save_as.active
    }

    /// Open `rel_path` in the viewer and admit it into the B3 buffer pool if editable.
    pub fn open_path(&mut self, rel_path: &str) -> bool {
        let Some(preview) = read_file_preview(&self.root_dir, rel_path) else {
            return false;
        };
        let normalized_path = preview.path().to_owned();
        let initial_mode = if preview.is_markdown() {
            ViewMode::Preview
        } else {
            ViewMode::Source
        };
        let editable = preview.is_editable();
        self.open_file = Some(preview);
        self.view_mode = initial_mode;
        self.viewer_scroll = 0;
        self.focus_region = WorkspaceFocusRegion::Editor;
        self.set_status("", EditorStatusTone::Info);

        if editable {
            match self.buffers.open(&normalized_path) {
                OpenBufferOutcome::Opened => {}
                OpenBufferOutcome::AllDirtyEvictionRequired {
                    incoming_path,
                    candidate_path,
                } => {
                    self.set_status(
                        format!(
                            "{EDITOR_LRU_CAP} buffers open and all dirty — save or discard one first"
                        ),
                        EditorStatusTone::Error,
                    );
                    self.dialog = Some(WorkspaceDialog::DirtyEvictConfirm {
                        incoming_path,
                        candidate_path,
                    });
                }
                OpenBufferOutcome::Unreadable => {
                    self.buffers.set_active_path(None);
                }
            }
        } else {
            self.buffers.set_active_path(None);
        }
        true
    }

    /// Command bridge for `/workspace [path]`.
    pub fn open_workspace_target(
        &mut self,
        rel_path: Option<&str>,
    ) -> io::Result<Option<WorkspaceEntryKind>> {
        self.set_active_page(ShellPage::Workspace);
        self.tree.ensure_loaded()?;
        let Some(target) = rel_path else {
            return Ok(None);
        };
        let Some((normalized, kind)) = self.tree.locate_path(target)? else {
            return Ok(None);
        };
        if kind == WorkspaceEntryKind::File {
            self.open_path(&normalized);
        }
        Ok(Some(kind))
    }

    /// Command bridge for `/artifact <path>`: enters Workspace, locates & opens the file.
    pub fn open_artifact_target(&mut self, rel_path: &str) -> io::Result<bool> {
        let located = self.open_workspace_target(Some(rel_path))?;
        Ok(located == Some(WorkspaceEntryKind::File))
    }

    /// Toggle Markdown `Preview` <-> `Source` (only for Markdown files with loaded text).
    pub fn toggle_view_mode(&mut self) {
        let Some(file) = self.open_file.as_ref() else {
            return;
        };
        if !file.is_markdown() {
            return;
        }
        self.view_mode = match self.view_mode {
            ViewMode::Source => ViewMode::Preview,
            ViewMode::Preview => ViewMode::Source,
        };
    }

    /// Re-read the open file's read-only viewer preview.
    pub fn reload_viewer(&mut self) -> bool {
        let Some(path) = self.open_file.as_ref().map(|f| f.path().to_owned()) else {
            return false;
        };
        if let Some(preview) = read_file_preview(&self.root_dir, &path) {
            self.open_file = Some(preview);
            self.set_status(format!("reloaded {path}"), EditorStatusTone::Success);
            true
        } else {
            false
        }
    }

    /// Apply a frozen Slice 7 `WorkspaceMutation` in the fixed `tree -> buffer -> viewer` order.
    pub fn apply_mutation(&mut self, mutation: &WorkspaceMutation) -> io::Result<()> {
        self.tree.apply_mutation(mutation)?;
        self.buffers.apply_mutation(mutation);

        match mutation {
            WorkspaceMutation::Created {
                path,
                entry_type: WorkspaceEntryKind::Directory,
            } => {
                self.tree.select_rel_path(path);
            }
            WorkspaceMutation::Copied { target, .. } => {
                self.tree.select_rel_path(target);
            }
            WorkspaceMutation::Moved { source, target } => {
                self.tree.select_rel_path(target);
                if let Some(file) = self.open_file.as_ref()
                    && file.path() == source
                {
                    self.open_file = Some(file.with_path(target.clone()));
                }
            }
            WorkspaceMutation::Deleted { path } => {
                if self.open_file.as_ref().is_some_and(|f| f.path() == path) {
                    self.open_file = None;
                    self.focus_region = WorkspaceFocusRegion::Tree;
                }
            }
            WorkspaceMutation::Created {
                entry_type: WorkspaceEntryKind::File,
                ..
            } => {}
        }
        Ok(())
    }

    /// Reconcile a file modified by an external editor (Slice 7 B5 hook).
    pub fn reconcile_external_change(&mut self, rel_path: &str) -> ExternalEditOutcome {
        let outcome = self.buffers.reconcile_external_change(rel_path);
        match outcome {
            ExternalEditOutcome::Modified => {
                if self
                    .open_file
                    .as_ref()
                    .is_some_and(|f| f.path() == rel_path)
                {
                    self.open_file = read_file_preview(&self.root_dir, rel_path);
                }
                self.set_status(format!("reloaded {rel_path}"), EditorStatusTone::Success);
            }
            ExternalEditOutcome::Removed => {
                if self
                    .open_file
                    .as_ref()
                    .is_some_and(|f| f.path() == rel_path)
                {
                    self.open_file = None;
                    self.focus_region = WorkspaceFocusRegion::Tree;
                }
                self.set_status(
                    format!("{rel_path} was removed on disk"),
                    EditorStatusTone::Error,
                );
            }
            ExternalEditOutcome::Unreadable => {
                self.set_status(
                    format!("{rel_path} is no longer readable"),
                    EditorStatusTone::Error,
                );
            }
            ExternalEditOutcome::Unchanged => {
                self.set_status("no changes from external editor", EditorStatusTone::Info);
            }
            ExternalEditOutcome::NotResident => {}
        }
        outcome
    }

    /// Save the active buffer atomically, raising `OverwriteConfirm` on external disk conflict.
    pub fn save_active(&mut self) -> bool {
        self.close_after_save = false;
        self.execute_save(false)
    }

    /// Route a bracketed paste event while on the Workspace page.
    ///
    /// Returns `true` when consumed or blocked (tree / read-only viewer / modal
    /// bars), and `false` only when the paste should fall through to the shared
    /// composer (Chat page or Workspace Composer focus with no active overlay).
    pub fn handle_paste(&mut self, text: &str) -> bool {
        if self.page != ShellPage::Workspace {
            return false;
        }
        if self.dialog.is_some() {
            return true;
        }
        if self.tree.quick_open.active {
            let clean = single_line_paste(text);
            self.tree.quick_open.append_str(&clean);
            return true;
        }
        if self.buffers.find.active {
            let clean = single_line_paste(text);
            self.buffers
                .find_append(&clean, self.editor_wrap_width, self.editor_viewport_height);
            return true;
        }
        if self.buffers.goto.active {
            self.buffers.goto_append_digits(text);
            return true;
        }
        if self.buffers.save_as.active {
            let clean = single_line_paste(text);
            self.buffers.save_as_append(&clean);
            return true;
        }
        if self.focus_region == WorkspaceFocusRegion::Editor && self.is_editing() {
            if let Some(buf) = self.buffers.active_buffer_mut() {
                buf.paste_text(text);
                buf.ensure_cursor_visible(self.editor_wrap_width, self.editor_viewport_height);
                if buf.is_dirty() {
                    self.set_status("", EditorStatusTone::Info);
                }
            }
            return true;
        }
        if self.focus_region == WorkspaceFocusRegion::Composer {
            return false;
        }
        // Tree or read-only viewer: explicitly block paste so it never leaks to composer.
        true
    }

    /// Route a terminal key event. Returns `true` when consumed by the Workspace page.
    ///
    /// Always ignores Windows `KeyEventKind::Release` events cleanly.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        if matches!(key.kind, KeyEventKind::Release) {
            return false;
        }
        if self.page != ShellPage::Workspace {
            return false;
        }

        if self.tree.quick_open.active {
            return self.handle_quick_open_key(key);
        }
        if self.dialog.is_some() {
            return self.handle_dialog_key(key);
        }
        if self.buffers.find.active {
            return self.handle_find_key(key);
        }
        if self.buffers.goto.active {
            return self.handle_goto_key(key);
        }
        if self.buffers.save_as.active {
            return self.handle_save_as_key(key);
        }
        if self.handle_global_keys(key) {
            return true;
        }
        self.handle_region_keys(key)
    }

    fn handle_global_keys(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        if ctrl && !alt && !shift && matches!(key.code, KeyCode::Char('p' | 'P')) {
            let _ = self.tree.ensure_loaded();
            self.tree.quick_open.open();
            return true;
        }
        if key.code == KeyCode::F(6) && !ctrl && !alt {
            self.cycle_focus(if shift { -1 } else { 1 });
            return true;
        }
        false
    }

    fn handle_region_keys(&mut self, key: KeyEvent) -> bool {
        match self.focus_region {
            WorkspaceFocusRegion::Composer => false,
            WorkspaceFocusRegion::Tree => self.handle_tree_key(normalize_vim_key(key)),
            WorkspaceFocusRegion::Editor => {
                if self.open_file.is_none() {
                    self.focus_region = WorkspaceFocusRegion::Tree;
                    return true;
                }
                if self.is_editing() {
                    self.handle_editable_key(key)
                } else {
                    self.handle_viewer_key(normalize_vim_key(key))
                }
            }
        }
    }

    fn handle_quick_open_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => {
                self.tree.quick_open.close();
            }
            KeyCode::Up => self.tree.quick_open.move_selection(-1),
            KeyCode::Down => self.tree.quick_open.move_selection(1),
            KeyCode::Enter => {
                if let Some(target) = self.tree.quick_open.selected_match().map(str::to_owned) {
                    self.tree.quick_open.close();
                    self.open_path(&target);
                }
            }
            KeyCode::Backspace => self.tree.quick_open.backspace(),
            KeyCode::Char(ch)
                if !ch.is_control()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let mut buf = [0u8; 4];
                self.tree.quick_open.append_str(ch.encode_utf8(&mut buf));
            }
            _ => {}
        }
        true
    }

    fn handle_find_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => self.buffers.close_find(),
            KeyCode::Enter => {
                if self.buffers.find.query.is_empty() {
                    self.buffers.close_find();
                } else {
                    let step = if key.modifiers.contains(KeyModifiers::SHIFT) {
                        -1
                    } else {
                        1
                    };
                    self.buffers.find_advance(
                        step,
                        self.editor_wrap_width,
                        self.editor_viewport_height,
                    );
                }
            }
            KeyCode::Backspace => self
                .buffers
                .find_backspace(self.editor_wrap_width, self.editor_viewport_height),
            KeyCode::Char(ch)
                if !ch.is_control()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let mut buf = [0u8; 4];
                self.buffers.find_append(
                    ch.encode_utf8(&mut buf),
                    self.editor_wrap_width,
                    self.editor_viewport_height,
                );
            }
            _ => {}
        }
        true
    }

    fn handle_goto_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => self.buffers.close_goto(),
            KeyCode::Enter => {
                self.buffers
                    .goto_commit(self.editor_wrap_width, self.editor_viewport_height);
            }
            KeyCode::Backspace => self.buffers.goto_backspace(),
            KeyCode::Char(ch)
                if ch.is_ascii_digit()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let mut buf = [0u8; 4];
                self.buffers.goto_append_digits(ch.encode_utf8(&mut buf));
            }
            _ => {}
        }
        true
    }

    fn handle_save_as_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => self.buffers.close_save_as(),
            KeyCode::Enter => {
                let target = self.buffers.save_as.draft.clone();
                self.buffers.close_save_as();
                self.execute_save_as(&target, false);
            }
            KeyCode::Backspace => self.buffers.save_as_backspace(),
            KeyCode::Char(ch)
                if !ch.is_control()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let mut buf = [0u8; 4];
                self.buffers.save_as_append(ch.encode_utf8(&mut buf));
            }
            _ => {}
        }
        true
    }

    fn handle_dialog_key(&mut self, key: KeyEvent) -> bool {
        let Some(current) = self.dialog.clone() else {
            return false;
        };
        if key.code == KeyCode::Esc {
            self.close_after_save = false;
            self.dialog = None;
            return true;
        }

        let lower_char = match key.code {
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                Some(ch.to_ascii_lowercase())
            }
            _ => None,
        };

        match current {
            WorkspaceDialog::DirtyConfirm { .. } => match lower_char {
                Some('y') => {
                    self.dialog = None;
                    if self.execute_save(false) {
                        self.after_dirty_confirm();
                    } else if matches!(self.dialog, Some(WorkspaceDialog::OverwriteConfirm { .. }))
                    {
                        self.close_after_save = true;
                    }
                }
                Some('n') => {
                    self.dialog = None;
                    self.after_dirty_confirm();
                }
                _ => {}
            },
            WorkspaceDialog::OverwriteConfirm { .. } => match lower_char {
                Some('o') => {
                    self.dialog = None;
                    let saved = self.execute_save(true);
                    if saved && self.close_after_save {
                        self.close_after_save = false;
                        self.after_dirty_confirm();
                    }
                }
                Some('s') => {
                    self.close_after_save = false;
                    self.dialog = None;
                    self.buffers.open_save_as();
                }
                Some('c') => {
                    self.close_after_save = false;
                    self.dialog = None;
                }
                _ => {}
            },
            WorkspaceDialog::SaveAsOverwrite { target } => match lower_char {
                Some('o') => {
                    self.dialog = None;
                    self.execute_save_as(&target, true);
                }
                Some('c') => {
                    self.dialog = None;
                }
                _ => {}
            },
            WorkspaceDialog::ReloadConfirm { .. } => match lower_char {
                Some('y') => {
                    self.dialog = None;
                    self.execute_reload_active();
                }
                Some('n') => {
                    self.dialog = None;
                }
                _ => {}
            },
            WorkspaceDialog::DirtyEvictConfirm {
                incoming_path,
                candidate_path,
            } => match lower_char {
                Some('s') => {
                    self.dialog = None;
                    match self
                        .buffers
                        .evict_and_open(&candidate_path, &incoming_path, true)
                    {
                        Ok(OpenBufferOutcome::Opened) => {
                            self.tree.invalidate_cache(&candidate_path);
                            self.open_file = read_file_preview(&self.root_dir, &incoming_path);
                            self.set_status(
                                format!("saved {candidate_path} · opened {incoming_path}"),
                                EditorStatusTone::Success,
                            );
                        }
                        Ok(_) => {
                            self.set_status(
                                format!("saved {candidate_path}; {incoming_path} unreadable"),
                                EditorStatusTone::Error,
                            );
                        }
                        Err(SaveOutcome::ExternalConflict { path }) => {
                            self.buffers.set_active_path(Some(path.clone()));
                            self.open_file = read_file_preview(&self.root_dir, &path);
                            self.dialog = Some(WorkspaceDialog::OverwriteConfirm { path });
                        }
                        Err(SaveOutcome::Error(msg)) => {
                            self.set_status(
                                format!("failed to save {candidate_path}: {msg}"),
                                EditorStatusTone::Error,
                            );
                        }
                        Err(_) => {}
                    }
                }
                Some('d') => {
                    self.dialog = None;
                    if let Ok(OpenBufferOutcome::Opened) =
                        self.buffers
                            .evict_and_open(&candidate_path, &incoming_path, false)
                    {
                        self.open_file = read_file_preview(&self.root_dir, &incoming_path);
                        self.set_status(
                            format!("discarded {candidate_path} · opened {incoming_path}"),
                            EditorStatusTone::Warning,
                        );
                    }
                }
                Some('c') => {
                    self.dialog = None;
                    self.set_status(
                        format!("kept read-only viewer ({EDITOR_LRU_CAP} dirty buffers open)"),
                        EditorStatusTone::Info,
                    );
                }
                _ => {}
            },
        }
        true
    }

    fn handle_tree_key(&mut self, key: KeyEvent) -> bool {
        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Up if no_ctrl_alt => self.tree.move_selection(-1),
            KeyCode::Down if no_ctrl_alt => self.tree.move_selection(1),
            KeyCode::Left if no_ctrl_alt => {
                let _ = self.tree.collapse_selected();
            }
            KeyCode::Right if no_ctrl_alt => {
                if let Ok(Some(path)) = self.tree.expand_selected() {
                    self.open_path(&path);
                }
            }
            KeyCode::Enter if no_ctrl_alt => {
                if let Ok(Some(path)) = self.tree.open_selected() {
                    self.open_path(&path);
                }
            }
            KeyCode::Char('r') if no_ctrl_alt => {
                let _ = self.tree.refresh();
            }
            KeyCode::Char('.') if no_ctrl_alt => {
                let _ = self.tree.toggle_hidden();
            }
            KeyCode::Char('/') if no_ctrl_alt => {
                let _ = self.tree.ensure_loaded();
                self.tree.quick_open.open();
            }
            KeyCode::Char('q') | KeyCode::Esc if no_ctrl_alt => {
                self.focus_region = WorkspaceFocusRegion::Composer;
            }
            _ => {}
        }
        true
    }

    fn handle_viewer_key(&mut self, key: KeyEvent) -> bool {
        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if no_ctrl_alt => {
                self.focus_region = WorkspaceFocusRegion::Tree;
            }
            KeyCode::Char('r') if no_ctrl_alt => {
                self.reload_viewer();
            }
            KeyCode::Char('r' | 'R')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.reload_viewer();
            }
            KeyCode::Char('m') if no_ctrl_alt => {
                self.toggle_view_mode();
            }
            KeyCode::Up if no_ctrl_alt => {
                self.viewer_scroll = self.viewer_scroll.saturating_sub(1);
            }
            KeyCode::Down if no_ctrl_alt => {
                self.viewer_scroll = self.viewer_scroll.saturating_add(1);
            }
            KeyCode::PageUp if no_ctrl_alt => {
                self.viewer_scroll = self.viewer_scroll.saturating_sub(10);
            }
            KeyCode::PageDown if no_ctrl_alt => {
                self.viewer_scroll = self.viewer_scroll.saturating_add(10);
            }
            KeyCode::Home if no_ctrl_alt => {
                self.viewer_scroll = 0;
            }
            KeyCode::End if no_ctrl_alt => {
                let max = self
                    .open_file
                    .as_ref()
                    .and_then(WorkspaceFilePreview::lines)
                    .map_or(0, |lines| lines.len().saturating_sub(1));
                self.viewer_scroll = max;
            }
            _ => {}
        }
        true
    }

    fn handle_editable_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        // Ctrl+Shift+S -> Save As (checked before Ctrl+S).
        if ctrl && shift && !alt && matches!(key.code, KeyCode::Char('s' | 'S')) {
            self.buffers.open_save_as();
            return true;
        }
        // Ctrl+S OR raw DC3 byte (0x13) -> atomic save.
        if is_save_key(key) {
            self.save_active();
            return true;
        }
        if ctrl && !alt && !shift && matches!(key.code, KeyCode::Char('f' | 'F')) {
            self.buffers.open_find();
            return true;
        }
        if ctrl && !alt && !shift && matches!(key.code, KeyCode::Char('g' | 'G')) {
            self.buffers.open_goto();
            return true;
        }
        if ctrl && !alt && !shift && matches!(key.code, KeyCode::Char('r' | 'R')) {
            self.request_reload_active();
            return true;
        }
        if key.code == KeyCode::Esc && !ctrl && !alt {
            if let Some(path) = self.buffers.active_path().map(str::to_owned)
                && self.buffers.is_dirty(&path)
            {
                self.dialog = Some(WorkspaceDialog::DirtyConfirm { path });
                return true;
            }
            self.leave_editor_source();
            return true;
        }

        if let Some(buf) = self.buffers.active_buffer_mut() {
            let before_dirty = buf.is_dirty();
            let handled = buf.apply_key(key, self.editor_wrap_width, self.editor_viewport_height);
            let after_dirty = buf.is_dirty();
            if handled && after_dirty && (!before_dirty || !self.status_text.is_empty()) {
                self.set_status("", EditorStatusTone::Info);
            }
            return handled;
        }
        true
    }

    fn execute_save(&mut self, force: bool) -> bool {
        let outcome = if force {
            self.buffers.force_save_active()
        } else {
            self.buffers.save_active()
        };
        match outcome {
            SaveOutcome::Saved { path, .. } => {
                self.tree.invalidate_cache(&path);
                if self.open_file.as_ref().is_some_and(|f| f.path() == path) {
                    self.open_file = read_file_preview(&self.root_dir, &path);
                }
                self.set_status(format!("saved {path}"), EditorStatusTone::Success);
                true
            }
            SaveOutcome::ExternalConflict { path } => {
                self.dialog = Some(WorkspaceDialog::OverwriteConfirm { path });
                false
            }
            SaveOutcome::Error(msg) => {
                self.set_status(format!("failed to save: {msg}"), EditorStatusTone::Error);
                false
            }
            SaveOutcome::NoActiveBuffer => false,
        }
    }

    fn execute_save_as(&mut self, target: &str, force_overwrite: bool) {
        match self.buffers.commit_save_as(target, force_overwrite) {
            SaveAsOutcome::SavedAs { new_path, .. } => {
                self.tree.invalidate_cache(&new_path);
                let _ = self.tree.refresh_rows_and_index();
                self.open_file = read_file_preview(&self.root_dir, &new_path);
                self.view_mode = ViewMode::Source;
                self.set_status(format!("saved {new_path}"), EditorStatusTone::Success);
            }
            SaveAsOutcome::TargetExists { target } => {
                self.dialog = Some(WorkspaceDialog::SaveAsOverwrite { target });
            }
            SaveAsOutcome::InvalidPath(msg) => {
                self.set_status(msg, EditorStatusTone::Error);
            }
            SaveAsOutcome::Error(msg) => {
                self.set_status(format!("failed to save: {msg}"), EditorStatusTone::Error);
            }
            SaveAsOutcome::NoActiveBuffer => {}
        }
    }

    fn request_reload_active(&mut self) {
        let Some(path) = self.buffers.active_path().map(str::to_owned) else {
            return;
        };
        if self.buffers.is_dirty(&path) || self.buffers.external_changed().contains(&path) {
            self.dialog = Some(WorkspaceDialog::ReloadConfirm { path });
        } else {
            self.set_status(format!("{path} is already current"), EditorStatusTone::Info);
        }
    }

    fn execute_reload_active(&mut self) {
        match self.buffers.reload_active() {
            Ok((path, _)) => {
                if self.open_file.as_ref().is_some_and(|f| f.path() == path) {
                    self.open_file = read_file_preview(&self.root_dir, &path);
                }
                self.set_status(format!("reloaded {path}"), EditorStatusTone::Success);
            }
            Err(msg) => {
                self.set_status(msg, EditorStatusTone::Error);
            }
        }
    }

    fn leave_editor_source(&mut self) {
        if self
            .open_file
            .as_ref()
            .is_some_and(WorkspaceFilePreview::is_markdown)
            && self.view_mode == ViewMode::Source
        {
            self.view_mode = ViewMode::Preview;
        } else {
            self.focus_region = WorkspaceFocusRegion::Tree;
        }
    }

    fn after_dirty_confirm(&mut self) {
        if let Some(path) = self.buffers.active_path().map(str::to_owned) {
            self.buffers.close(&path);
        }
        self.open_file = None;
        self.focus_region = WorkspaceFocusRegion::Tree;
    }
}

fn normalize_vim_key(mut key: KeyEvent) -> KeyEvent {
    if key.modifiers.is_empty() {
        key.code = match key.code {
            KeyCode::Char('h') => KeyCode::Left,
            KeyCode::Char('j') => KeyCode::Down,
            KeyCode::Char('k') => KeyCode::Up,
            KeyCode::Char('l') => KeyCode::Right,
            other => other,
        };
    }
    key
}

fn is_save_key(key: KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    (ctrl && !alt && !shift && matches!(key.code, KeyCode::Char('s' | 'S')))
        || matches!(key.code, KeyCode::Char('\x13'))
}

fn single_line_paste(input: &str) -> String {
    input.chars().filter(|&ch| !ch.is_control()).collect()
}
