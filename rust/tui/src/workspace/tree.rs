use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::paths::{
    assert_project_relative_path, has_symlink_ancestor, is_symlink_or_reparse,
    is_symlink_or_reparse_meta,
};
use super::types::{WorkspaceEntryKind, WorkspaceFileKind, WorkspaceMutation};

/// Noisy directories hidden by default alongside dotfiles.
pub const HIDDEN_ENTRY_NAMES: &[&str] = &[".git", ".vesicle", "node_modules", "dist"];

/// Hard upper bound on indexed entries for `Ctrl+P` Quick Open.
pub const QUICK_OPEN_INDEX_CAP: usize = 2000;

/// Default maximum fuzzy matches returned by `match_files`.
pub const QUICK_OPEN_MATCH_CAP: usize = 50;

/// Returns `true` when `name` is hidden by default (dotfile or noisy directory).
pub fn is_hidden_project_name(name: &str) -> bool {
    name.starts_with('.') || HIDDEN_ENTRY_NAMES.contains(&name)
}

/// Classify a file by its extension, mirroring `src/tui/workspace/tree-data.ts`.
///
/// Extensionless regular files (e.g. `LICENSE`, `Makefile`) are treated as text;
/// binary bytes are reclassified by the NUL/UTF-8 check in `viewer.rs`.
pub fn classify_file(name: &str) -> WorkspaceFileKind {
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        ".gitignore" | ".gitattributes" | ".editorconfig" | ".env" | ".env.example"
    ) {
        return WorkspaceFileKind::Text;
    }

    let trimmed = lower.strip_prefix('.').unwrap_or(&lower);
    let ext = match trimmed.rfind('.') {
        Some(pos) if pos > 0 => &trimmed[pos..],
        _ => "",
    };

    match ext {
        ".md" | ".markdown" | ".mdx" => WorkspaceFileKind::Markdown,
        ".png" | ".jpg" | ".jpeg" | ".gif" | ".webp" | ".ico" | ".bmp" => WorkspaceFileKind::Image,
        "" | ".txt" | ".ts" | ".tsx" | ".js" | ".jsx" | ".mjs" | ".cjs" | ".rs" | ".json"
        | ".jsonl" | ".yaml" | ".yml" | ".toml" | ".xml" | ".html" | ".htm" | ".css" | ".svg"
        | ".py" | ".sh" | ".bash" | ".zsh" | ".ps1" | ".iss" | ".sql" | ".csv" | ".tsv"
        | ".lock" | ".log" | ".diff" | ".patch" | ".cfg" | ".ini" | ".conf" => {
            WorkspaceFileKind::Text
        }
        _ => WorkspaceFileKind::Binary,
    }
}

/// One node in the Workspace file tree.
///
/// Symlinks and Windows reparse points are always represented as metadata-only
/// `File` entries (`symlink = true`, `readonly = true`) and are never traversed
/// into directories.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceTreeNode {
    pub name: String,
    /// Project-relative forward-slash path.
    pub rel_path: String,
    pub kind: WorkspaceEntryKind,
    pub file_kind: Option<WorkspaceFileKind>,
    pub symlink: bool,
    pub readonly: bool,
    pub size: Option<u64>,
}

/// Flattened row of the visible file tree for rendering and keyboard navigation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceVisibleRow {
    pub node: WorkspaceTreeNode,
    pub depth: usize,
    pub expanded: bool,
}

/// Scan a single directory level lazily. Children of subdirectories are never scanned here.
pub fn scan_directory(
    root_dir: &Path,
    rel_dir: &str,
    show_hidden: bool,
) -> io::Result<Vec<WorkspaceTreeNode>> {
    let (abs_dir, normalized_rel_dir) = if rel_dir.is_empty() {
        (root_dir.to_path_buf(), String::new())
    } else {
        let Ok(normalized) = assert_project_relative_path(root_dir, rel_dir) else {
            return Ok(Vec::new());
        };
        if has_symlink_ancestor(root_dir, &normalized.rel_path)
            || is_symlink_or_reparse(&normalized.abs_path)
        {
            return Ok(Vec::new());
        }
        (normalized.abs_path, normalized.rel_path)
    };

    let read_dir = match fs::read_dir(&abs_dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };

    let mut nodes = Vec::new();
    for entry in read_dir {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if !show_hidden && is_hidden_project_name(&name) {
            continue;
        }
        let abs_path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&abs_path) else {
            continue;
        };
        let rel_path = if normalized_rel_dir.is_empty() {
            name.clone()
        } else {
            format!("{normalized_rel_dir}/{name}")
        };
        let symlink = is_symlink_or_reparse_meta(&meta);
        let readonly = symlink || meta.permissions().readonly();
        if meta.is_dir() && !symlink {
            nodes.push(WorkspaceTreeNode {
                name,
                rel_path,
                kind: WorkspaceEntryKind::Directory,
                file_kind: None,
                symlink: false,
                readonly,
                size: None,
            });
        } else if meta.is_file() || symlink {
            let file_kind = classify_file(&name);
            nodes.push(WorkspaceTreeNode {
                name,
                rel_path,
                kind: WorkspaceEntryKind::File,
                file_kind: Some(file_kind),
                symlink,
                readonly,
                size: Some(meta.len()),
            });
        }
    }

    nodes.sort_by(|a, b| {
        let kind_ord = (a.kind != WorkspaceEntryKind::Directory)
            .cmp(&(b.kind != WorkspaceEntryKind::Directory));
        kind_ord
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(nodes)
}

/// Flatten the visible tree honoring `expanded`, lazily caching scanned directories.
pub fn flatten_visible_tree(
    root_dir: &Path,
    expanded: &BTreeSet<String>,
    show_hidden: bool,
    cache: &mut HashMap<String, Vec<WorkspaceTreeNode>>,
) -> io::Result<Vec<WorkspaceVisibleRow>> {
    fn walk(
        root_dir: &Path,
        rel_dir: &str,
        depth: usize,
        expanded: &BTreeSet<String>,
        show_hidden: bool,
        cache: &mut HashMap<String, Vec<WorkspaceTreeNode>>,
        rows: &mut Vec<WorkspaceVisibleRow>,
    ) -> io::Result<()> {
        if !cache.contains_key(rel_dir) {
            let scanned = scan_directory(root_dir, rel_dir, show_hidden)?;
            cache.insert(rel_dir.to_owned(), scanned);
        }
        let children = cache.get(rel_dir).cloned().unwrap_or_default();
        for node in children {
            let is_expanded =
                node.kind == WorkspaceEntryKind::Directory && expanded.contains(&node.rel_path);
            let child_rel = node.rel_path.clone();
            rows.push(WorkspaceVisibleRow {
                node,
                depth,
                expanded: is_expanded,
            });
            if is_expanded {
                walk(
                    root_dir,
                    &child_rel,
                    depth + 1,
                    expanded,
                    show_hidden,
                    cache,
                    rows,
                )?;
            }
        }
        Ok(())
    }

    let mut rows = Vec::new();
    walk(root_dir, "", 0, expanded, show_hidden, cache, &mut rows)?;
    Ok(rows)
}

/// Build a bounded project-relative file index for `Ctrl+P` Quick Open.
///
/// Uses breadth-first traversal without ever following symlinks or Windows
/// reparse points, so targets outside the project root are never enumerated or
/// leaked.
pub fn build_file_index(root_dir: &Path, show_hidden: bool, cap: usize) -> Vec<String> {
    let limit = cap.max(1);
    let mut files = Vec::new();
    let mut queue: VecDeque<(PathBuf, String)> = VecDeque::new();
    queue.push_back((root_dir.to_path_buf(), String::new()));

    while let Some((abs_dir, rel_dir)) = queue.pop_front() {
        if files.len() >= limit {
            break;
        }
        let Ok(read_dir) = fs::read_dir(&abs_dir) else {
            continue;
        };
        let mut entries: Vec<(String, PathBuf)> = read_dir
            .filter_map(Result::ok)
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    entry.path(),
                )
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, abs_path) in entries {
            if files.len() >= limit {
                break;
            }
            if !show_hidden && is_hidden_project_name(&name) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&abs_path) else {
                continue;
            };
            let rel_path = if rel_dir.is_empty() {
                name
            } else {
                format!("{rel_dir}/{name}")
            };
            if is_symlink_or_reparse_meta(&meta) {
                // Keep symlinked entries reachable as metadata-only paths, never traverse them.
                files.push(rel_path);
            } else if meta.is_dir() {
                queue.push_back((abs_path, rel_path));
            } else if meta.is_file() {
                files.push(rel_path);
            }
        }
    }

    files.sort();
    files
}

/// Subsequence fuzzy match over indexed project paths with score ranking.
///
/// Scores contiguous runs and basename-prefix matches highest, returning
/// best-first results capped at `cap`.
pub fn match_files(index: &[String], query: &str, cap: usize) -> Vec<String> {
    let needle_str = query.trim().to_lowercase();
    if needle_str.is_empty() {
        return index.iter().take(cap).cloned().collect();
    }
    let needle: Vec<char> = needle_str.chars().collect();
    let mut scored: Vec<(&str, f64)> = Vec::new();

    for path in index {
        let hay_str = path.to_lowercase();
        let hay: Vec<char> = hay_str.chars().collect();
        let mut cursor = 0usize;
        let mut score = 0.0_f64;
        let mut run = 0usize;
        let mut matched = true;

        for &ch in &needle {
            let Some(rel_hit) = hay[cursor..].iter().position(|&c| c == ch) else {
                matched = false;
                break;
            };
            let hit = cursor + rel_hit;
            run = if hit == cursor { run + 1 } else { 0 };
            score += 1.0 + (run as f64) * 2.0;
            cursor = hit + 1;
        }
        if !matched {
            continue;
        }

        let base = hay_str.rsplit('/').next().unwrap_or(&hay_str);
        if base.starts_with(&needle_str) {
            score += 30.0;
        } else if hay_str.contains(&needle_str) {
            score += 12.0;
        }
        score -= (path.len() as f64) * 0.01;
        scored.push((path.as_str(), score));
    }

    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    scored
        .into_iter()
        .take(cap)
        .map(|(path, _)| path.to_owned())
        .collect()
}

/// Classify a project-relative path via `symlink_metadata` for `locate_path`.
pub fn stat_entry(root_dir: &Path, rel_path: &str) -> Option<(String, WorkspaceEntryKind)> {
    let normalized = assert_project_relative_path(root_dir, rel_path).ok()?;
    if has_symlink_ancestor(root_dir, &normalized.rel_path) {
        return None;
    }
    let meta = fs::symlink_metadata(&normalized.abs_path).ok()?;
    if is_symlink_or_reparse_meta(&meta) || meta.is_file() {
        Some((normalized.rel_path, WorkspaceEntryKind::File))
    } else if meta.is_dir() {
        Some((normalized.rel_path, WorkspaceEntryKind::Directory))
    } else {
        None
    }
}

/// State machine for the `Ctrl+P` fuzzy Quick Open overlay.
#[derive(Clone, Debug, Default)]
pub struct QuickOpenState {
    pub active: bool,
    pub query: String,
    pub selected_index: usize,
    file_index: Vec<String>,
    matches: Vec<String>,
}

impl QuickOpenState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_index(&mut self, index: Vec<String>) {
        self.file_index = index;
        self.recompute_matches();
    }

    pub fn file_index(&self) -> &[String] {
        &self.file_index
    }

    pub fn matches(&self) -> &[String] {
        &self.matches
    }

    pub fn open(&mut self) {
        self.active = true;
        self.query.clear();
        self.selected_index = 0;
        self.recompute_matches();
    }

    pub fn close(&mut self) {
        self.active = false;
    }

    pub fn move_selection(&mut self, delta: isize) {
        self.selected_index = clamp_index(self.selected_index, delta, self.matches.len());
    }

    pub fn append_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.query.push_str(text);
        self.selected_index = 0;
        self.recompute_matches();
    }

    pub fn backspace(&mut self) {
        self.query.pop();
        self.selected_index = 0;
        self.recompute_matches();
    }

    pub fn selected_match(&self) -> Option<&str> {
        self.matches.get(self.selected_index).map(String::as_str)
    }

    fn recompute_matches(&mut self) {
        self.matches = match_files(&self.file_index, &self.query, QUICK_OPEN_MATCH_CAP);
        if self.matches.is_empty() {
            self.selected_index = 0;
        } else {
            self.selected_index = self.selected_index.min(self.matches.len() - 1);
        }
    }
}

/// Lazy-loading Workspace file-tree owner + Quick Open index owner.
#[derive(Clone, Debug)]
pub struct TreeOwner {
    root_dir: PathBuf,
    expanded: BTreeSet<String>,
    show_hidden: bool,
    rows: Vec<WorkspaceVisibleRow>,
    selected_index: usize,
    loaded: bool,
    scan_cache: HashMap<String, Vec<WorkspaceTreeNode>>,
    pub quick_open: QuickOpenState,
}

impl TreeOwner {
    pub fn new(root_dir: PathBuf) -> Self {
        Self {
            root_dir,
            expanded: BTreeSet::new(),
            show_hidden: false,
            rows: Vec::new(),
            selected_index: 0,
            loaded: false,
            scan_cache: HashMap::new(),
            quick_open: QuickOpenState::new(),
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    pub fn show_hidden(&self) -> bool {
        self.show_hidden
    }

    pub fn rows(&self) -> &[WorkspaceVisibleRow] {
        &self.rows
    }

    pub fn selected_index(&self) -> usize {
        self.selected_index
    }

    pub fn selected_row(&self) -> Option<&WorkspaceVisibleRow> {
        self.rows.get(self.selected_index)
    }

    pub fn ensure_loaded(&mut self) -> io::Result<()> {
        if !self.loaded {
            self.recompute_rows()?;
            self.rebuild_index();
            self.loaded = true;
        }
        Ok(())
    }

    pub fn recompute_rows(&mut self) -> io::Result<()> {
        self.rows = flatten_visible_tree(
            &self.root_dir,
            &self.expanded,
            self.show_hidden,
            &mut self.scan_cache,
        )?;
        self.selected_index = if self.rows.is_empty() {
            0
        } else {
            self.selected_index.min(self.rows.len() - 1)
        };
        Ok(())
    }

    pub fn rebuild_index(&mut self) {
        let index = build_file_index(&self.root_dir, self.show_hidden, QUICK_OPEN_INDEX_CAP);
        self.quick_open.set_index(index);
    }

    pub fn refresh(&mut self) -> io::Result<()> {
        self.scan_cache.clear();
        self.recompute_rows()?;
        self.rebuild_index();
        self.loaded = true;
        Ok(())
    }

    pub fn toggle_hidden(&mut self) -> io::Result<()> {
        self.show_hidden = !self.show_hidden;
        self.refresh()
    }

    pub fn move_selection(&mut self, delta: isize) {
        self.selected_index = clamp_index(self.selected_index, delta, self.rows.len());
    }

    pub fn set_dir_expanded(&mut self, rel_path: &str, value: bool) -> io::Result<()> {
        if value {
            self.expanded.insert(rel_path.to_owned());
        } else {
            self.expanded.remove(rel_path);
        }
        self.recompute_rows()
    }

    /// Toggle an expanded directory or return the selected file's relative path to open.
    pub fn open_selected(&mut self) -> io::Result<Option<String>> {
        let Some(row) = self.rows.get(self.selected_index).cloned() else {
            return Ok(None);
        };
        if row.node.kind == WorkspaceEntryKind::Directory {
            self.set_dir_expanded(&row.node.rel_path, !row.expanded)?;
            return Ok(None);
        }
        Ok(Some(row.node.rel_path))
    }

    /// Collapse an expanded directory, or jump selection to the parent directory row.
    pub fn collapse_selected(&mut self) -> io::Result<()> {
        let Some(row) = self.rows.get(self.selected_index).cloned() else {
            return Ok(());
        };
        if row.node.kind == WorkspaceEntryKind::Directory && row.expanded {
            return self.set_dir_expanded(&row.node.rel_path, false);
        }
        if let Some((parent, _)) = row.node.rel_path.rsplit_once('/') {
            self.select_rel_path(parent);
        }
        Ok(())
    }

    /// Expand a collapsed directory, or return the selected file's relative path to open.
    pub fn expand_selected(&mut self) -> io::Result<Option<String>> {
        let Some(row) = self.rows.get(self.selected_index).cloned() else {
            return Ok(None);
        };
        if row.node.kind == WorkspaceEntryKind::Directory {
            if !row.expanded {
                self.set_dir_expanded(&row.node.rel_path, true)?;
            }
            return Ok(None);
        }
        Ok(Some(row.node.rel_path))
    }

    /// Expand the ancestor chain of `rel_path` and select it in the tree.
    /// Returns `Some((normalized_rel, kind))` when resolved, or `None` if invalid/missing.
    pub fn locate_path(
        &mut self,
        rel_path: &str,
    ) -> io::Result<Option<(String, WorkspaceEntryKind)>> {
        let Some((normalized, kind)) = stat_entry(&self.root_dir, rel_path) else {
            return Ok(None);
        };

        let parts: Vec<&str> = normalized.split('/').collect();
        for i in 1..parts.len() {
            self.expanded.insert(parts[..i].join("/"));
        }
        if kind == WorkspaceEntryKind::Directory {
            self.expanded.insert(normalized.clone());
        }

        self.recompute_rows()?;
        self.select_rel_path(&normalized);
        Ok(Some((normalized, kind)))
    }

    pub fn select_rel_path(&mut self, rel_path: &str) -> bool {
        if let Some(idx) = self
            .rows
            .iter()
            .position(|row| row.node.rel_path == rel_path)
        {
            self.selected_index = idx;
            true
        } else {
            false
        }
    }

    /// Directory prefix of the current tree selection (directory itself or file's parent).
    pub fn selection_dir_prefix(&self) -> String {
        let Some(row) = self.rows.get(self.selected_index) else {
            return String::new();
        };
        if row.node.kind == WorkspaceEntryKind::Directory {
            format!("{}/", row.node.rel_path.trim_end_matches('/'))
        } else if let Some((parent, _)) = row.node.rel_path.rsplit_once('/') {
            format!("{parent}/")
        } else {
            String::new()
        }
    }

    /// Clear cached listings along `rel_path`'s ancestor chain plus the root.
    pub fn invalidate_cache(&mut self, rel_path: &str) {
        let parts: Vec<&str> = rel_path.split('/').collect();
        for i in (1..parts.len()).rev() {
            self.scan_cache.remove(&parts[..i].join("/"));
        }
        self.scan_cache.remove("");
    }

    pub fn refresh_rows_and_index(&mut self) -> io::Result<()> {
        self.recompute_rows()?;
        self.rebuild_index();
        Ok(())
    }

    pub fn apply_mutation(&mut self, mutation: &WorkspaceMutation) -> io::Result<()> {
        match mutation {
            WorkspaceMutation::Created { path, .. } | WorkspaceMutation::Deleted { path } => {
                self.invalidate_cache(path);
            }
            WorkspaceMutation::Copied { source, target }
            | WorkspaceMutation::Moved { source, target } => {
                self.invalidate_cache(source);
                self.invalidate_cache(target);
            }
        }
        self.refresh_rows_and_index()
    }
}

fn clamp_index(index: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let next = index as isize + delta;
    next.clamp(0, (len - 1) as isize) as usize
}
