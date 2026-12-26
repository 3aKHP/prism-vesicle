use std::fmt;
use std::fs;
use std::time::UNIX_EPOCH;

/// Top-level interactive shell page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ShellPage {
    #[default]
    Chat,
    Workspace,
}

/// Three-region keyboard focus model on the Workspace page (`F6` / `Shift+F6`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WorkspaceFocusRegion {
    #[default]
    Tree,
    Editor,
    Composer,
}

/// Viewer / editor mode for the Workspace right pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ViewMode {
    #[default]
    Source,
    Preview,
}

/// Edge-jump targets for the read-only viewer scroller.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ViewerScrollEdge {
    Home,
    End,
}

/// Semantic severity tone for the Workspace status line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EditorStatusTone {
    #[default]
    Info,
    Success,
    Warning,
    Error,
}

/// Coarse file classification used by the Workspace tree and viewer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WorkspaceFileKind {
    Markdown,
    Text,
    Image,
    Binary,
}

impl WorkspaceFileKind {
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::Text => "text",
            Self::Image => "image",
            Self::Binary => "bin",
        }
    }
}

/// Entry kind in the Workspace file tree and mutation events.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WorkspaceEntryKind {
    File,
    Directory,
}

/// Platform-safe file inode/identity component used for external-modification detection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileInodeIdentity {
    #[cfg(unix)]
    Unix { dev: u64, ino: u64 },
    #[cfg(not(unix))]
    SizeOnly { size: u64 },
}

/// On-disk identity snapshot for detecting external writes or atomic replacements.
///
/// Compares modification timestamp (nanoseconds), file size, and platform inode
/// identity (`(dev, ino)` on Unix, `(mtime_ns, size)` on Windows).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileStamp {
    pub mtime_ns: i128,
    pub size: u64,
    pub inode_identity: FileInodeIdentity,
}

impl FileStamp {
    pub fn from_metadata(meta: &fs::Metadata) -> Self {
        let mtime_ns = meta
            .modified()
            .ok()
            .map(|ts| match ts.duration_since(UNIX_EPOCH) {
                Ok(dur) => dur.as_nanos() as i128,
                Err(err) => -(err.duration().as_nanos() as i128),
            })
            .unwrap_or(0);
        let size = meta.len();

        #[cfg(unix)]
        let inode_identity = {
            use std::os::unix::fs::MetadataExt;
            FileInodeIdentity::Unix {
                dev: meta.dev(),
                ino: meta.ino(),
            }
        };

        #[cfg(not(unix))]
        let inode_identity = FileInodeIdentity::SizeOnly { size };

        Self {
            mtime_ns,
            size,
            inode_identity,
        }
    }
}

/// Frozen file-operation event so Slice 7 (`workspace_ops`) and Slice 8 (`App`)
/// compose cleanly in the fixed `tree -> buffer -> viewer` order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceMutation {
    Created {
        path: String,
        entry_type: WorkspaceEntryKind,
    },
    Copied {
        source: String,
        target: String,
    },
    Moved {
        source: String,
        target: String,
    },
    Deleted {
        path: String,
    },
}

/// Classification of reconciling a resident editor buffer against disk after an external edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExternalEditOutcome {
    NotResident,
    Unchanged,
    Modified,
    Removed,
    Unreadable,
}

/// Workspace-local modal confirmation dialogs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceDialog {
    /// Esc on a dirty editor buffer (`y` save & close, `n` discard & close, `Esc` cancel).
    DirtyConfirm { path: String },
    /// Disk stamp changed externally before save (`o` overwrite, `s` save as, `c`/`Esc` cancel).
    OverwriteConfirm { path: String },
    /// Save-as destination already exists (`o` overwrite, `c`/`Esc` cancel).
    SaveAsOverwrite { target: String },
    /// Reload requested on a dirty or externally changed buffer (`y` reload, `n`/`Esc` cancel).
    ReloadConfirm { path: String },
    /// Opening a 9th editable file when all 8 resident buffers are dirty:
    /// `s` save LRU buffer & open incoming, `d` discard LRU buffer & open incoming, `c`/`Esc` cancel.
    DirtyEvictConfirm {
        incoming_path: String,
        candidate_path: String,
    },
}

/// Domain error for Workspace path validation and atomic buffer I/O.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceError {
    EmptyPath,
    NulByte,
    AbsolutePath(String),
    EscapesProjectRoot(String),
    SymlinkForbidden(String),
    Io(String),
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPath => write!(f, "Path is required."),
            Self::NulByte => write!(f, "Path must not contain NUL bytes."),
            Self::AbsolutePath(_) => write!(f, "Only project-relative paths are allowed."),
            Self::EscapesProjectRoot(path) => write!(f, "Path escapes project root: {path}"),
            Self::SymlinkForbidden(path) => write!(f, "Symbolic links are not writable: {path}"),
            Self::Io(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for WorkspaceError {}
