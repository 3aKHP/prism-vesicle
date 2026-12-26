//! Workspace B4 file management: project-root-bounded path validation,
//! create/move/copy/trash primitives, interactive `FileOperationOwner` state
//! machine (`a`/`A`/`m`/`c`/`d`), and one-line Ratatui bar/dialog rendering.

use std::{
    fmt,
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use chrono::Local;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{buffer::Buffer, layout::Rect};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    theme::ThemePalette,
    workspace_ops::status_bar::{
        DialogStatusInput, InputBarStatusInput, StatusTone, dialog_status, input_bar_status,
        render_workspace_status_bar,
    },
};

const MAX_COPY_DEPTH: usize = 64;
const MAX_TRASH_COLLISIONS: usize = 10_000;

/// Structured error returned by Workspace B4 filesystem primitives.
#[derive(Debug)]
pub enum FileOpError {
    InvalidPath(String),
    PathEscapesRoot(String),
    SymlinkRejected(String),
    AlreadyExists(String),
    NotFound(String),
    TargetIsDirectory(String),
    DirectoryNotEmpty(String),
    SameSourceAndTarget(String),
    CannotCopyIntoSelf { source: String, target: String },
    CannotMoveIntoSelf { source: String, target: String },
    Io { path: String, source: io::Error },
}

impl fmt::Display for FileOpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(msg) => f.write_str(msg),
            Self::PathEscapesRoot(path) => write!(f, "Path escapes project root: {path}"),
            Self::SymlinkRejected(path) => {
                write!(f, "Symbolic links are not allowed on target path: {path}")
            }
            Self::AlreadyExists(path) => write!(f, "{path} already exists."),
            Self::NotFound(path) => write!(f, "{path} does not exist."),
            Self::TargetIsDirectory(path) => {
                write!(f, "{path} is a directory and cannot be overwritten.")
            }
            Self::DirectoryNotEmpty(path) => write!(
                f,
                "{path} is not empty — delete its contents first (directories are removed only when empty)."
            ),
            Self::SameSourceAndTarget(path) => {
                write!(f, "Target equals source: {path}")
            }
            Self::CannotCopyIntoSelf { source, target } => {
                write!(f, "Cannot copy directory {source} into itself ({target}).")
            }
            Self::CannotMoveIntoSelf { source, target } => {
                write!(f, "Cannot move directory {source} into itself ({target}).")
            }
            Self::Io { path, source } => write!(f, "{path}: {source}"),
        }
    }
}

impl std::error::Error for FileOpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Frozen mutation outcome returned by B4 file operations so callers apply
/// updates in deterministic tree -> buffer -> validation order (e.g. rekeying
/// open B3 buffers and validation snapshots on `Moved`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileOpOutcome {
    CreatedFile { path: String },
    CreatedDirectory { path: String },
    Moved { from: String, to: String },
    Copied { from: String, to: String },
    Trashed { path: String, trash_path: String },
}

/// Validated project-relative path resolved beneath a canonicalized root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedProjectPath {
    /// Forward-slash normalized project-relative path (never empty, no `..`).
    pub relative: String,
    /// Path segments comprising `relative`.
    pub segments: Vec<String>,
    /// Absolute path beneath the canonicalized project root.
    pub absolute: PathBuf,
    /// Canonicalized project root.
    pub canonical_root: PathBuf,
}

/// Validate a project-relative path without following symlinks on existing
/// components. Rejects empty paths, NUL bytes, POSIX/UNC/Windows-drive absolute
/// paths, `..` escapes, and the project root itself.
pub fn validate_project_relative_path(
    root: &Path,
    rel_path: &str,
) -> Result<ValidatedProjectPath, FileOpError> {
    if rel_path.is_empty() || rel_path.contains('\0') {
        return Err(FileOpError::InvalidPath("Path is required.".into()));
    }
    let posix = rel_path.replace('\\', "/");
    if posix.starts_with('/') || has_windows_drive_prefix(&posix) {
        return Err(FileOpError::InvalidPath(
            "Only project-relative paths are allowed.".into(),
        ));
    }

    let mut segments: Vec<String> = Vec::new();
    for segment in posix.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            if segments.pop().is_none() {
                return Err(FileOpError::PathEscapesRoot(rel_path.to_owned()));
            }
            continue;
        }
        segments.push(segment.to_owned());
    }

    if segments.is_empty() {
        return Err(FileOpError::PathEscapesRoot(rel_path.to_owned()));
    }

    let canonical_root = fs::canonicalize(root).map_err(|source| FileOpError::Io {
        path: root.display().to_string(),
        source,
    })?;
    let relative = segments.join("/");
    let mut absolute = canonical_root.clone();
    for seg in &segments {
        absolute.push(seg);
    }

    Ok(ValidatedProjectPath {
        relative,
        segments,
        absolute,
        canonical_root,
    })
}

fn has_windows_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn reject_symlinks_along(validated: &ValidatedProjectPath) -> Result<(), FileOpError> {
    let mut cursor = validated.canonical_root.clone();
    let mut walked = Vec::with_capacity(validated.segments.len());
    for seg in &validated.segments {
        cursor.push(seg);
        walked.push(seg.as_str());
        match fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(FileOpError::SymlinkRejected(walked.join("/")));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => break,
            Err(source) => {
                return Err(FileOpError::Io {
                    path: walked.join("/"),
                    source,
                });
            }
        }
    }
    Ok(())
}

fn create_parents_safely(validated: &ValidatedProjectPath) -> Result<(), FileOpError> {
    if validated.segments.len() <= 1 {
        return Ok(());
    }
    create_dir_chain_safely(
        &validated.canonical_root,
        &validated.segments[..validated.segments.len() - 1],
    )
}

fn create_dir_chain_safely(root: &Path, segments: &[String]) -> Result<(), FileOpError> {
    let mut cursor = root.to_path_buf();
    let mut walked = Vec::with_capacity(segments.len());
    for seg in segments {
        cursor.push(seg);
        walked.push(seg.as_str());
        match fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(FileOpError::SymlinkRejected(walked.join("/")));
                }
                if !meta.is_dir() {
                    return Err(FileOpError::Io {
                        path: walked.join("/"),
                        source: io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "parent path component is not a directory",
                        ),
                    });
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&cursor).map_err(|source| FileOpError::Io {
                    path: walked.join("/"),
                    source,
                })?;
            }
            Err(source) => {
                return Err(FileOpError::Io {
                    path: walked.join("/"),
                    source,
                });
            }
        }
    }
    Ok(())
}

/// Whether a project-relative path currently exists (file, directory, or symlink).
pub fn entry_exists(root: &Path, rel_path: &str) -> Result<bool, FileOpError> {
    let validated = validate_project_relative_path(root, rel_path)?;
    match fs::symlink_metadata(&validated.absolute) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(FileOpError::Io {
            path: validated.relative,
            source,
        }),
    }
}

/// Create a new empty file using `create_new(true)`, refusing existing targets
/// and symlinked ancestors.
pub fn create_file(root: &Path, rel_path: &str) -> Result<FileOpOutcome, FileOpError> {
    let validated = validate_project_relative_path(root, rel_path)?;
    reject_symlinks_along(&validated)?;
    create_parents_safely(&validated)?;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&validated.absolute)
        .map_err(|source| {
            if source.kind() == io::ErrorKind::AlreadyExists {
                FileOpError::AlreadyExists(validated.relative.clone())
            } else {
                FileOpError::Io {
                    path: validated.relative.clone(),
                    source,
                }
            }
        })?;
    Ok(FileOpOutcome::CreatedFile {
        path: validated.relative,
    })
}

/// Create a new directory (creating parents safely), refusing existing targets.
pub fn create_directory(root: &Path, rel_path: &str) -> Result<FileOpOutcome, FileOpError> {
    let validated = validate_project_relative_path(root, rel_path)?;
    reject_symlinks_along(&validated)?;
    match fs::symlink_metadata(&validated.absolute) {
        Ok(_) => return Err(FileOpError::AlreadyExists(validated.relative)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(FileOpError::Io {
                path: validated.relative,
                source,
            });
        }
    }
    create_parents_safely(&validated)?;
    fs::create_dir(&validated.absolute).map_err(|source| {
        if source.kind() == io::ErrorKind::AlreadyExists {
            FileOpError::AlreadyExists(validated.relative.clone())
        } else {
            FileOpError::Io {
                path: validated.relative.clone(),
                source,
            }
        }
    })?;
    Ok(FileOpOutcome::CreatedDirectory {
        path: validated.relative,
    })
}

/// Remove an existing regular file for a confirmed move/copy overwrite. Never
/// removes a directory or symlink.
pub fn remove_file(root: &Path, rel_path: &str) -> Result<(), FileOpError> {
    let validated = validate_project_relative_path(root, rel_path)?;
    reject_symlinks_along(&validated)?;
    match fs::symlink_metadata(&validated.absolute) {
        Ok(meta) => {
            if meta.is_dir() {
                return Err(FileOpError::TargetIsDirectory(validated.relative));
            }
            fs::remove_file(&validated.absolute).map_err(|source| FileOpError::Io {
                path: validated.relative,
                source,
            })
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(FileOpError::Io {
            path: validated.relative,
            source,
        }),
    }
}

/// Move or rename a file or directory. Always refuses replacing an existing
/// directory; supports confirmed file overwrite when `overwrite` is `true`.
pub fn move_entry(
    root: &Path,
    source: &str,
    target: &str,
    overwrite: bool,
) -> Result<FileOpOutcome, FileOpError> {
    let src = validate_project_relative_path(root, source)?;
    let dst = validate_project_relative_path(root, target)?;
    if src.relative == dst.relative {
        return Err(FileOpError::SameSourceAndTarget(src.relative));
    }
    if is_descendant_path(&src.relative, &dst.relative) {
        return Err(FileOpError::CannotMoveIntoSelf {
            source: src.relative,
            target: dst.relative,
        });
    }
    reject_symlinks_along(&src)?;
    reject_symlinks_along(&dst)?;

    match fs::symlink_metadata(&src.absolute) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(FileOpError::SymlinkRejected(src.relative));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(FileOpError::NotFound(src.relative));
        }
        Err(err) => {
            return Err(FileOpError::Io {
                path: src.relative,
                source: err,
            });
        }
    }

    match fs::symlink_metadata(&dst.absolute) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(FileOpError::SymlinkRejected(dst.relative));
            }
            if meta.is_dir() {
                return Err(FileOpError::TargetIsDirectory(dst.relative));
            }
            if !overwrite {
                return Err(FileOpError::AlreadyExists(dst.relative));
            }
            fs::remove_file(&dst.absolute).map_err(|err| FileOpError::Io {
                path: dst.relative.clone(),
                source: err,
            })?;
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(FileOpError::Io {
                path: dst.relative,
                source: err,
            });
        }
    }

    create_parents_safely(&dst)?;
    fs::rename(&src.absolute, &dst.absolute).map_err(|err| FileOpError::Io {
        path: dst.relative.clone(),
        source: err,
    })?;

    Ok(FileOpOutcome::Moved {
        from: src.relative,
        to: dst.relative,
    })
}

/// Copy a file or directory tree recursively, refusing symlinks/cycles and
/// refusing copying a directory into itself.
pub fn copy_entry(
    root: &Path,
    source: &str,
    target: &str,
    overwrite: bool,
) -> Result<FileOpOutcome, FileOpError> {
    let src = validate_project_relative_path(root, source)?;
    let dst = validate_project_relative_path(root, target)?;
    if src.relative == dst.relative {
        return Err(FileOpError::SameSourceAndTarget(src.relative));
    }
    if is_descendant_path(&src.relative, &dst.relative) {
        return Err(FileOpError::CannotCopyIntoSelf {
            source: src.relative,
            target: dst.relative,
        });
    }
    reject_symlinks_along(&src)?;
    reject_symlinks_along(&dst)?;

    let src_meta = fs::symlink_metadata(&src.absolute).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            FileOpError::NotFound(src.relative.clone())
        } else {
            FileOpError::Io {
                path: src.relative.clone(),
                source: err,
            }
        }
    })?;
    if src_meta.file_type().is_symlink() {
        return Err(FileOpError::SymlinkRejected(src.relative));
    }

    let mut target_was_file = false;
    match fs::symlink_metadata(&dst.absolute) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(FileOpError::SymlinkRejected(dst.relative));
            }
            if meta.is_dir() {
                return Err(FileOpError::TargetIsDirectory(dst.relative));
            }
            if !overwrite {
                return Err(FileOpError::AlreadyExists(dst.relative));
            }
            target_was_file = true;
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(FileOpError::Io {
                path: dst.relative,
                source: err,
            });
        }
    }

    if src_meta.is_dir() {
        preflight_copy_tree(&src.absolute, &src.relative, 0)?;
        if target_was_file {
            fs::remove_file(&dst.absolute).map_err(|err| FileOpError::Io {
                path: dst.relative.clone(),
                source: err,
            })?;
        }
        create_parents_safely(&dst)?;
        copy_tree_recursive(&src.absolute, &dst.absolute, &dst.relative, 0)?;
    } else {
        create_parents_safely(&dst)?;
        fs::copy(&src.absolute, &dst.absolute).map_err(|err| FileOpError::Io {
            path: dst.relative.clone(),
            source: err,
        })?;
    }

    Ok(FileOpOutcome::Copied {
        from: src.relative,
        to: dst.relative,
    })
}

fn preflight_copy_tree(dir: &Path, rel: &str, depth: usize) -> Result<(), FileOpError> {
    if depth > MAX_COPY_DEPTH {
        return Err(FileOpError::Io {
            path: rel.to_owned(),
            source: io::Error::other("directory nesting exceeds maximum copy depth"),
        });
    }
    let entries = fs::read_dir(dir).map_err(|source| FileOpError::Io {
        path: rel.to_owned(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| FileOpError::Io {
            path: rel.to_owned(),
            source,
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let child_rel = format!("{rel}/{name}");
        let file_type = entry.file_type().map_err(|source| FileOpError::Io {
            path: child_rel.clone(),
            source,
        })?;
        if file_type.is_symlink() {
            return Err(FileOpError::SymlinkRejected(child_rel));
        }
        if file_type.is_dir() {
            preflight_copy_tree(&entry.path(), &child_rel, depth + 1)?;
        }
    }
    Ok(())
}

fn copy_tree_recursive(
    src_dir: &Path,
    dst_dir: &Path,
    dst_rel: &str,
    depth: usize,
) -> Result<(), FileOpError> {
    if depth > MAX_COPY_DEPTH {
        return Err(FileOpError::Io {
            path: dst_rel.to_owned(),
            source: io::Error::other("directory nesting exceeds maximum copy depth"),
        });
    }
    fs::create_dir_all(dst_dir).map_err(|source| FileOpError::Io {
        path: dst_rel.to_owned(),
        source,
    })?;
    let entries = fs::read_dir(src_dir).map_err(|source| FileOpError::Io {
        path: dst_rel.to_owned(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| FileOpError::Io {
            path: dst_rel.to_owned(),
            source,
        })?;
        let file_name = entry.file_name();
        let child_name = file_name.to_string_lossy();
        let child_dst_rel = format!("{dst_rel}/{child_name}");
        let file_type = entry.file_type().map_err(|source| FileOpError::Io {
            path: child_dst_rel.clone(),
            source,
        })?;
        if file_type.is_symlink() {
            return Err(FileOpError::SymlinkRejected(child_dst_rel));
        }
        let dst_child = dst_dir.join(&file_name);
        if file_type.is_dir() {
            copy_tree_recursive(&entry.path(), &dst_child, &child_dst_rel, depth + 1)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &dst_child).map_err(|source| FileOpError::Io {
                path: child_dst_rel,
                source,
            })?;
        }
    }
    Ok(())
}

/// Move a file or **empty** directory into `.vesicle/trash/<timestamp>-<basename>`
/// with collision-safe suffixing. Never permanently deletes.
pub fn trash_entry(root: &Path, rel_path: &str) -> Result<FileOpOutcome, FileOpError> {
    let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
    trash_entry_with_timestamp(root, rel_path, &stamp)
}

/// Deterministic-timestamp variant of [`trash_entry`] for testing collision
/// suffixing without waiting across wall-clock seconds.
pub fn trash_entry_with_timestamp(
    root: &Path,
    rel_path: &str,
    stamp: &str,
) -> Result<FileOpOutcome, FileOpError> {
    let validated = validate_project_relative_path(root, rel_path)?;
    if validated.relative == ".vesicle" || validated.relative == ".vesicle/trash" {
        return Err(FileOpError::CannotMoveIntoSelf {
            source: validated.relative,
            target: ".vesicle/trash".into(),
        });
    }
    reject_symlinks_along(&validated)?;

    let meta = fs::symlink_metadata(&validated.absolute).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            FileOpError::NotFound(validated.relative.clone())
        } else {
            FileOpError::Io {
                path: validated.relative.clone(),
                source: err,
            }
        }
    })?;
    if meta.file_type().is_symlink() {
        return Err(FileOpError::SymlinkRejected(validated.relative));
    }
    if meta.is_dir() {
        let mut dir_entries =
            fs::read_dir(&validated.absolute).map_err(|source| FileOpError::Io {
                path: validated.relative.clone(),
                source,
            })?;
        if dir_entries.next().is_some() {
            return Err(FileOpError::DirectoryNotEmpty(validated.relative));
        }
    }

    let trash_segments = vec![".vesicle".to_owned(), "trash".to_owned()];
    create_dir_chain_safely(&validated.canonical_root, &trash_segments)?;
    let trash_dir = validated.canonical_root.join(".vesicle").join("trash");

    let basename = validated
        .segments
        .last()
        .cloned()
        .ok_or_else(|| FileOpError::InvalidPath("Path is required.".into()))?;
    let (chosen_name, trash_abs) = allocate_trash_destination(&trash_dir, stamp, &basename)?;

    fs::rename(&validated.absolute, &trash_abs).map_err(|source| FileOpError::Io {
        path: format!(".vesicle/trash/{chosen_name}"),
        source,
    })?;

    Ok(FileOpOutcome::Trashed {
        path: validated.relative,
        trash_path: format!(".vesicle/trash/{chosen_name}"),
    })
}

fn allocate_trash_destination(
    trash_dir: &Path,
    stamp: &str,
    basename: &str,
) -> Result<(String, PathBuf), FileOpError> {
    for attempt in 0..=MAX_TRASH_COLLISIONS {
        let name = if attempt == 0 {
            format!("{stamp}-{basename}")
        } else {
            format!("{stamp}-{basename}-{attempt}")
        };
        let candidate = trash_dir.join(&name);
        match fs::symlink_metadata(&candidate) {
            Ok(_) => continue,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((name, candidate)),
            Err(source) => {
                return Err(FileOpError::Io {
                    path: format!(".vesicle/trash/{name}"),
                    source,
                });
            }
        }
    }
    Err(FileOpError::AlreadyExists(format!(
        ".vesicle/trash/{stamp}-{basename}"
    )))
}

fn is_descendant_path(ancestor: &str, candidate: &str) -> bool {
    candidate
        .strip_prefix(ancestor)
        .is_some_and(|rest| rest.starts_with('/'))
}

// ---------------------------------------------------------------------------
// Interactive FileOperationOwner state machine + Ratatui renderer
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpsBarKind {
    CreateFile,
    CreateDir,
    Move,
    Copy,
}

impl OpsBarKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CreateFile => "create-file",
            Self::CreateDir => "create-dir",
            Self::Move => "move",
            Self::Copy => "copy",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpsBarState {
    pub kind: OpsBarKind,
    pub draft: String,
    pub source: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverwriteOp {
    Move,
    Copy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileOpDialog {
    DirtyConfirm {
        path: String,
    },
    OverwriteConfirm {
        path: String,
    },
    ReloadConfirm {
        path: String,
    },
    DeleteConfirm {
        path: String,
    },
    OpsOverwrite {
        op: OverwriteOp,
        source: String,
        target: String,
    },
    SaveAsOverwrite {
        path: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusNotice {
    pub text: String,
    pub tone: StatusTone,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileOpKeyOutcome {
    Ignored,
    Consumed,
    Cancelled,
    Committed(FileOpOutcome),
    DialogRaised(FileOpDialog),
    Error(String),
}

/// Interactive B4 file-operation owner for tree shortcuts (`a`/`A`/`m`/`c`/`d`),
/// the path input bar, and overwrite/delete confirmations.
#[derive(Clone, Debug)]
pub struct FileOperationOwner {
    root_dir: PathBuf,
    ops_bar: Option<OpsBarState>,
    dialog: Option<FileOpDialog>,
    last_status: Option<StatusNotice>,
    close_after_save: bool,
}

impl FileOperationOwner {
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
            ops_bar: None,
            dialog: None,
            last_status: None,
            close_after_save: false,
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn ops_bar(&self) -> Option<&OpsBarState> {
        self.ops_bar.as_ref()
    }

    pub fn dialog(&self) -> Option<&FileOpDialog> {
        self.dialog.as_ref()
    }

    pub fn is_modal_active(&self) -> bool {
        self.dialog.is_some() || self.ops_bar.is_some()
    }

    pub fn last_status(&self) -> Option<&StatusNotice> {
        self.last_status.as_ref()
    }

    pub fn set_status(&mut self, text: impl Into<String>, tone: StatusTone) {
        self.last_status = Some(StatusNotice {
            text: text.into(),
            tone,
        });
    }

    pub fn clear_status(&mut self) {
        self.last_status = None;
    }

    pub fn raise_dialog(&mut self, dialog: FileOpDialog) {
        self.ops_bar = None;
        self.dialog = Some(dialog);
    }

    pub fn close_dialog(&mut self) {
        self.dialog = None;
    }

    pub fn arm_close_after_save(&mut self) {
        self.close_after_save = true;
    }

    pub fn clear_close_after_save(&mut self) {
        self.close_after_save = false;
    }

    pub fn close_after_save_pending(&self) -> bool {
        self.close_after_save
    }

    pub fn open_ops_bar(
        &mut self,
        kind: OpsBarKind,
        source: impl Into<String>,
        dir_prefix: impl Into<String>,
    ) {
        self.dialog = None;
        self.ops_bar = Some(OpsBarState {
            kind,
            draft: dir_prefix.into(),
            source: source.into(),
        });
    }

    pub fn close_ops_bar(&mut self) {
        self.ops_bar = None;
    }

    pub fn ops_bar_append(&mut self, text: &str) {
        if let Some(bar) = &mut self.ops_bar {
            bar.draft.push_str(text);
        }
    }

    pub fn ops_bar_backspace(&mut self) {
        if let Some(bar) = &mut self.ops_bar
            && let Some((idx, _)) = bar.draft.grapheme_indices(true).next_back()
        {
            bar.draft.truncate(idx);
        }
    }

    /// Handle tree-focus file-operation shortcuts (`a`, `A`, `m`, `c`, `d`).
    /// Ignores `KeyEventKind::Release` on Windows.
    pub fn handle_tree_shortcut(
        &mut self,
        key: KeyEvent,
        selected_path: Option<&str>,
        selected_is_dir: bool,
    ) -> FileOpKeyOutcome {
        if key.kind != KeyEventKind::Press {
            return FileOpKeyOutcome::Ignored;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            || key.modifiers.contains(KeyModifiers::ALT)
        {
            return FileOpKeyOutcome::Ignored;
        }
        let prefix = dir_prefix_for(selected_path, selected_is_dir);
        match key.code {
            KeyCode::Char('a') => {
                self.open_ops_bar(
                    OpsBarKind::CreateFile,
                    selected_path.unwrap_or_default(),
                    prefix,
                );
                FileOpKeyOutcome::Consumed
            }
            KeyCode::Char('A') => {
                self.open_ops_bar(
                    OpsBarKind::CreateDir,
                    selected_path.unwrap_or_default(),
                    prefix,
                );
                FileOpKeyOutcome::Consumed
            }
            KeyCode::Char('m') => {
                let Some(source) = selected_path else {
                    let msg = "select an entry to move".to_owned();
                    self.set_status(&msg, StatusTone::Info);
                    return FileOpKeyOutcome::Error(msg);
                };
                self.open_ops_bar(OpsBarKind::Move, source, parent_dir_prefix(source));
                FileOpKeyOutcome::Consumed
            }
            KeyCode::Char('c') => {
                let Some(source) = selected_path else {
                    let msg = "select an entry to copy".to_owned();
                    self.set_status(&msg, StatusTone::Info);
                    return FileOpKeyOutcome::Error(msg);
                };
                self.open_ops_bar(OpsBarKind::Copy, source, parent_dir_prefix(source));
                FileOpKeyOutcome::Consumed
            }
            KeyCode::Char('d') => {
                let Some(target) = selected_path else {
                    let msg = "select an entry to delete".to_owned();
                    self.set_status(&msg, StatusTone::Info);
                    return FileOpKeyOutcome::Error(msg);
                };
                let dialog = FileOpDialog::DeleteConfirm {
                    path: target.to_owned(),
                };
                self.raise_dialog(dialog.clone());
                FileOpKeyOutcome::DialogRaised(dialog)
            }
            _ => FileOpKeyOutcome::Ignored,
        }
    }

    /// Route keyboard input while a B4 dialog or ops bar is active.
    /// Always ignores `KeyEventKind::Release` for Windows safety.
    pub fn handle_key(&mut self, key: KeyEvent) -> FileOpKeyOutcome {
        if key.kind == KeyEventKind::Release {
            return FileOpKeyOutcome::Ignored;
        }
        if let Some(dialog) = self.dialog.clone() {
            if key.kind != KeyEventKind::Press {
                return FileOpKeyOutcome::Ignored;
            }
            return self.handle_dialog_key(dialog, key);
        }
        if self.ops_bar.is_some() {
            return self.handle_ops_bar_key(key);
        }
        FileOpKeyOutcome::Ignored
    }

    fn handle_dialog_key(&mut self, dialog: FileOpDialog, key: KeyEvent) -> FileOpKeyOutcome {
        let is_yes = !key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Char('y' | 'Y'));
        self.dialog = None;

        match dialog {
            FileOpDialog::DeleteConfirm { path } => {
                if !is_yes {
                    self.set_status("delete cancelled", StatusTone::Info);
                    return FileOpKeyOutcome::Cancelled;
                }
                self.exec_delete(&path)
            }
            FileOpDialog::OpsOverwrite { op, source, target } => {
                if !is_yes {
                    self.set_status("overwrite cancelled", StatusTone::Info);
                    return FileOpKeyOutcome::Cancelled;
                }
                match op {
                    OverwriteOp::Move => self.exec_move(&source, &target, true),
                    OverwriteOp::Copy => self.exec_copy(&source, &target, true),
                }
            }
            // Buffer-owned dialogs are interpreted by the Workspace facade;
            // Escape cancels them cleanly if routed here directly.
            _ => {
                if key.code == KeyCode::Esc {
                    FileOpKeyOutcome::Cancelled
                } else {
                    self.dialog = Some(dialog);
                    FileOpKeyOutcome::Ignored
                }
            }
        }
    }

    fn handle_ops_bar_key(&mut self, key: KeyEvent) -> FileOpKeyOutcome {
        match key.code {
            KeyCode::Esc => {
                if key.kind != KeyEventKind::Press {
                    return FileOpKeyOutcome::Ignored;
                }
                self.ops_bar = None;
                FileOpKeyOutcome::Cancelled
            }
            KeyCode::Backspace => {
                self.ops_bar_backspace();
                FileOpKeyOutcome::Consumed
            }
            KeyCode::Enter => {
                if key.kind != KeyEventKind::Press {
                    return FileOpKeyOutcome::Ignored;
                }
                self.commit_ops_bar()
            }
            KeyCode::Char(ch)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                if let Some(bar) = &mut self.ops_bar {
                    bar.draft.push(ch);
                }
                FileOpKeyOutcome::Consumed
            }
            _ => FileOpKeyOutcome::Consumed,
        }
    }

    /// Commit the current ops-bar draft as a guarded B4 mutation.
    pub fn commit_ops_bar(&mut self) -> FileOpKeyOutcome {
        let Some(bar) = self.ops_bar.take() else {
            return FileOpKeyOutcome::Ignored;
        };
        let draft = bar.draft.trim().replace('\\', "/");
        if draft.is_empty() {
            let msg = format!("{} needs a path", bar.kind.as_str());
            self.set_status(&msg, StatusTone::Error);
            return FileOpKeyOutcome::Error(msg);
        }
        if let Err(err) = validate_project_relative_path(&self.root_dir, &draft) {
            let msg = err.to_string();
            self.set_status(&msg, StatusTone::Error);
            return FileOpKeyOutcome::Error(msg);
        }
        match bar.kind {
            OpsBarKind::CreateFile => self.exec_create_file(&draft),
            OpsBarKind::CreateDir => self.exec_create_dir(&draft),
            OpsBarKind::Move => self.exec_move(&bar.source, &draft, false),
            OpsBarKind::Copy => self.exec_copy(&bar.source, &draft, false),
        }
    }

    pub fn exec_create_file(&mut self, rel_path: &str) -> FileOpKeyOutcome {
        match create_file(&self.root_dir, rel_path) {
            Ok(outcome) => {
                if let FileOpOutcome::CreatedFile { path } = &outcome {
                    self.set_status(format!("created {path}"), StatusTone::Success);
                }
                FileOpKeyOutcome::Committed(outcome)
            }
            Err(err) => {
                let msg = err.to_string();
                self.set_status(&msg, StatusTone::Error);
                FileOpKeyOutcome::Error(msg)
            }
        }
    }

    pub fn exec_create_dir(&mut self, rel_path: &str) -> FileOpKeyOutcome {
        match create_directory(&self.root_dir, rel_path) {
            Ok(outcome) => {
                if let FileOpOutcome::CreatedDirectory { path } = &outcome {
                    self.set_status(format!("created directory {path}"), StatusTone::Success);
                }
                FileOpKeyOutcome::Committed(outcome)
            }
            Err(err) => {
                let msg = err.to_string();
                self.set_status(&msg, StatusTone::Error);
                FileOpKeyOutcome::Error(msg)
            }
        }
    }

    pub fn exec_move(&mut self, source: &str, target: &str, overwrite: bool) -> FileOpKeyOutcome {
        let Ok(src_v) = validate_project_relative_path(&self.root_dir, source) else {
            return self.report_move_or_copy_error(move_entry(
                &self.root_dir,
                source,
                target,
                overwrite,
            ));
        };
        let Ok(dst_v) = validate_project_relative_path(&self.root_dir, target) else {
            return self.report_move_or_copy_error(move_entry(
                &self.root_dir,
                source,
                target,
                overwrite,
            ));
        };
        if src_v.relative == dst_v.relative {
            let msg = "move target equals source".to_owned();
            self.set_status(&msg, StatusTone::Error);
            return FileOpKeyOutcome::Error(msg);
        }
        if is_descendant_path(&src_v.relative, &dst_v.relative) {
            let msg = FileOpError::CannotMoveIntoSelf {
                source: src_v.relative,
                target: dst_v.relative,
            }
            .to_string();
            self.set_status(&msg, StatusTone::Error);
            return FileOpKeyOutcome::Error(msg);
        }
        if let Err(err) = ensure_valid_source(&src_v) {
            let msg = err.to_string();
            self.set_status(&msg, StatusTone::Error);
            return FileOpKeyOutcome::Error(msg);
        }
        if !overwrite && let Ok(meta) = fs::symlink_metadata(&dst_v.absolute) {
            if meta.file_type().is_symlink() {
                let msg = FileOpError::SymlinkRejected(dst_v.relative).to_string();
                self.set_status(&msg, StatusTone::Error);
                return FileOpKeyOutcome::Error(msg);
            }
            if meta.is_dir() {
                let msg = FileOpError::TargetIsDirectory(dst_v.relative).to_string();
                self.set_status(&msg, StatusTone::Error);
                return FileOpKeyOutcome::Error(msg);
            }
            let dialog = FileOpDialog::OpsOverwrite {
                op: OverwriteOp::Move,
                source: src_v.relative,
                target: dst_v.relative,
            };
            self.raise_dialog(dialog.clone());
            return FileOpKeyOutcome::DialogRaised(dialog);
        }
        match move_entry(&self.root_dir, source, target, overwrite) {
            Ok(outcome) => {
                if let FileOpOutcome::Moved { from, to } = &outcome {
                    self.set_status(format!("moved {from} → {to}"), StatusTone::Success);
                }
                FileOpKeyOutcome::Committed(outcome)
            }
            Err(err) => {
                let msg = err.to_string();
                self.set_status(&msg, StatusTone::Error);
                FileOpKeyOutcome::Error(msg)
            }
        }
    }

    pub fn exec_copy(&mut self, source: &str, target: &str, overwrite: bool) -> FileOpKeyOutcome {
        let Ok(src_v) = validate_project_relative_path(&self.root_dir, source) else {
            return self.report_move_or_copy_error(copy_entry(
                &self.root_dir,
                source,
                target,
                overwrite,
            ));
        };
        let Ok(dst_v) = validate_project_relative_path(&self.root_dir, target) else {
            return self.report_move_or_copy_error(copy_entry(
                &self.root_dir,
                source,
                target,
                overwrite,
            ));
        };
        if src_v.relative == dst_v.relative {
            let msg = "copy target equals source".to_owned();
            self.set_status(&msg, StatusTone::Error);
            return FileOpKeyOutcome::Error(msg);
        }
        if is_descendant_path(&src_v.relative, &dst_v.relative) {
            let msg = FileOpError::CannotCopyIntoSelf {
                source: src_v.relative,
                target: dst_v.relative,
            }
            .to_string();
            self.set_status(&msg, StatusTone::Error);
            return FileOpKeyOutcome::Error(msg);
        }
        if let Err(err) = ensure_valid_source(&src_v) {
            let msg = err.to_string();
            self.set_status(&msg, StatusTone::Error);
            return FileOpKeyOutcome::Error(msg);
        }
        if !overwrite && let Ok(meta) = fs::symlink_metadata(&dst_v.absolute) {
            if meta.file_type().is_symlink() {
                let msg = FileOpError::SymlinkRejected(dst_v.relative).to_string();
                self.set_status(&msg, StatusTone::Error);
                return FileOpKeyOutcome::Error(msg);
            }
            if meta.is_dir() {
                let msg = FileOpError::TargetIsDirectory(dst_v.relative).to_string();
                self.set_status(&msg, StatusTone::Error);
                return FileOpKeyOutcome::Error(msg);
            }
            let dialog = FileOpDialog::OpsOverwrite {
                op: OverwriteOp::Copy,
                source: src_v.relative,
                target: dst_v.relative,
            };
            self.raise_dialog(dialog.clone());
            return FileOpKeyOutcome::DialogRaised(dialog);
        }
        match copy_entry(&self.root_dir, source, target, overwrite) {
            Ok(outcome) => {
                if let FileOpOutcome::Copied { from, to } = &outcome {
                    self.set_status(format!("copied {from} → {to}"), StatusTone::Success);
                }
                FileOpKeyOutcome::Committed(outcome)
            }
            Err(err) => {
                let msg = err.to_string();
                self.set_status(&msg, StatusTone::Error);
                FileOpKeyOutcome::Error(msg)
            }
        }
    }

    pub fn exec_delete(&mut self, rel_path: &str) -> FileOpKeyOutcome {
        match trash_entry(&self.root_dir, rel_path) {
            Ok(outcome) => {
                if let FileOpOutcome::Trashed { path, trash_path } = &outcome {
                    self.set_status(
                        format!("moved {path} → {trash_path} (trash)"),
                        StatusTone::Success,
                    );
                }
                FileOpKeyOutcome::Committed(outcome)
            }
            Err(err) => {
                let msg = err.to_string();
                self.set_status(&msg, StatusTone::Error);
                FileOpKeyOutcome::Error(msg)
            }
        }
    }

    fn report_move_or_copy_error(
        &mut self,
        res: Result<FileOpOutcome, FileOpError>,
    ) -> FileOpKeyOutcome {
        match res {
            Ok(outcome) => FileOpKeyOutcome::Committed(outcome),
            Err(err) => {
                let msg = err.to_string();
                self.set_status(&msg, StatusTone::Error);
                FileOpKeyOutcome::Error(msg)
            }
        }
    }

    /// Format the active ops bar or dialog as a width-bounded single line.
    pub fn format_active_bar(&self, budget: usize) -> Option<(String, StatusTone)> {
        if let Some(dialog) = &self.dialog {
            let (lead, choices) = match dialog {
                FileOpDialog::DeleteConfirm { path } => (
                    format!("delete {path} to .vesicle/trash/?"),
                    "y delete · Esc cancel",
                ),
                FileOpDialog::OpsOverwrite { op, target, .. } => {
                    let verb = match op {
                        OverwriteOp::Move => "move",
                        OverwriteOp::Copy => "copy",
                    };
                    (
                        format!("{verb}: overwrite existing {target}?"),
                        "y overwrite · Esc cancel",
                    )
                }
                FileOpDialog::DirtyConfirm { path } => (
                    format!("{path} has unsaved changes"),
                    "s save · d discard · Esc cancel",
                ),
                FileOpDialog::OverwriteConfirm { path } => (
                    format!("{path} changed on disk"),
                    "y overwrite · Esc cancel",
                ),
                FileOpDialog::ReloadConfirm { path } => (
                    format!("discard unsaved edits and reload {path}?"),
                    "y reload · Esc cancel",
                ),
                FileOpDialog::SaveAsOverwrite { path } => {
                    (format!("overwrite {path}?"), "y overwrite · Esc cancel")
                }
            };
            let line = dialog_status(&DialogStatusInput {
                budget,
                lead: &lead,
                choices,
            });
            return Some((line, StatusTone::Warn));
        }
        if let Some(bar) = &self.ops_bar {
            let label = match bar.kind {
                OpsBarKind::CreateFile => "new file:".to_owned(),
                OpsBarKind::CreateDir => "new dir:".to_owned(),
                OpsBarKind::Move => format!("move {} →:", bar.source),
                OpsBarKind::Copy => format!("copy {} →:", bar.source),
            };
            let draft_with_cursor = format!("{}▌", bar.draft);
            let line = input_bar_status(&InputBarStatusInput {
                budget,
                label: &label,
                draft: &draft_with_cursor,
                choices: "Enter confirm · Esc cancel",
            });
            return Some((line, StatusTone::Info));
        }
        None
    }
}

fn ensure_valid_source(src: &ValidatedProjectPath) -> Result<(), FileOpError> {
    reject_symlinks_along(src)?;
    match fs::symlink_metadata(&src.absolute) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(FileOpError::SymlinkRejected(src.relative.clone()))
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            Err(FileOpError::NotFound(src.relative.clone()))
        }
        Err(source) => Err(FileOpError::Io {
            path: src.relative.clone(),
            source,
        }),
    }
}

fn dir_prefix_for(selected_path: Option<&str>, selected_is_dir: bool) -> String {
    let Some(path) = selected_path.filter(|p| !p.is_empty()) else {
        return String::new();
    };
    let norm = path.replace('\\', "/");
    if selected_is_dir {
        format!("{}/", norm.trim_end_matches('/'))
    } else {
        parent_dir_prefix(&norm)
    }
}

fn parent_dir_prefix(path: &str) -> String {
    let norm = path.replace('\\', "/");
    match norm.rsplit_once('/') {
        Some((dir, _)) if !dir.is_empty() => format!("{dir}/"),
        _ => String::new(),
    }
}

/// Render the active B4 ops bar or confirmation dialog into `area` (one line).
pub fn render_file_op_bar(
    area: Rect,
    buf: &mut Buffer,
    owner: &FileOperationOwner,
    palette: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    if let Some((line, tone)) = owner.format_active_bar(usize::from(area.width)) {
        render_workspace_status_bar(area, buf, &line, tone, palette);
    }
}
