use std::fs;
use std::path::{Path, PathBuf};

use super::types::WorkspaceError;

/// Validated project-relative path paired with its resolved path beneath `root`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizedProjectPath {
    /// Forward-slash normalized relative path (e.g. `"workspace/cards/mira.md"`).
    pub rel_path: String,
    /// Absolute/joined filesystem path under the project root.
    pub abs_path: PathBuf,
}

/// Normalize a project-relative path and assert it stays inside `root_dir`.
///
/// Rejects empty strings, NUL bytes, POSIX absolute paths, UNC paths, Windows
/// drive-letter/drive-relative paths (`C:\...`, `C:foo`), `.` root references,
/// and any `..` traversal escaping `root_dir`.
pub fn assert_project_relative_path(
    root_dir: &Path,
    rel_path: &str,
) -> Result<NormalizedProjectPath, WorkspaceError> {
    if rel_path.is_empty() {
        return Err(WorkspaceError::EmptyPath);
    }
    if rel_path.contains('\0') {
        return Err(WorkspaceError::NulByte);
    }

    let posix = rel_path.replace('\\', "/");
    if posix.starts_with('/') || has_windows_drive_prefix(&posix) {
        return Err(WorkspaceError::AbsolutePath(rel_path.to_owned()));
    }

    let mut segments: Vec<&str> = Vec::new();
    for part in posix.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                if segments.pop().is_none() {
                    return Err(WorkspaceError::EscapesProjectRoot(rel_path.to_owned()));
                }
            }
            segment => {
                if has_windows_drive_prefix(segment) {
                    return Err(WorkspaceError::AbsolutePath(rel_path.to_owned()));
                }
                segments.push(segment);
            }
        }
    }

    if segments.is_empty() {
        return Err(WorkspaceError::EscapesProjectRoot(rel_path.to_owned()));
    }

    let normalized = segments.join("/");
    let mut abs_path = root_dir.to_path_buf();
    for segment in &segments {
        abs_path.push(segment);
    }

    Ok(NormalizedProjectPath {
        rel_path: normalized,
        abs_path,
    })
}

/// Returns `true` when `path` exists as a symbolic link or Windows reparse point.
pub fn is_symlink_or_reparse(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => is_symlink_or_reparse_meta(&meta),
        Err(_) => false,
    }
}

/// Returns `true` when `meta` (obtained via `symlink_metadata`) represents a
/// symbolic link or Windows reparse point.
pub fn is_symlink_or_reparse_meta(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// Returns `true` if any existing parent directory between `root_dir` and
/// `normalized_rel` (excluding the leaf itself) is a symlink/reparse point.
pub fn has_symlink_ancestor(root_dir: &Path, normalized_rel: &str) -> bool {
    let mut cursor = root_dir.to_path_buf();
    let mut parts = normalized_rel.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            break;
        }
        cursor.push(part);
        if is_symlink_or_reparse(&cursor) {
            return true;
        }
    }
    false
}

/// Validate a project-relative path and assert that neither any existing
/// ancestor directory nor the target itself is a symlink/reparse point.
pub fn assert_no_symlink_target(
    root_dir: &Path,
    rel_path: &str,
) -> Result<NormalizedProjectPath, WorkspaceError> {
    let normalized = assert_project_relative_path(root_dir, rel_path)?;
    if has_symlink_ancestor(root_dir, &normalized.rel_path)
        || is_symlink_or_reparse(&normalized.abs_path)
    {
        return Err(WorkspaceError::SymlinkForbidden(normalized.rel_path));
    }
    Ok(normalized)
}

fn has_windows_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}
