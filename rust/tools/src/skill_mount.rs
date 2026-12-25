use chrono::{DateTime, Utc};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkillMountKind {
    File,
    Directory,
}

impl SkillMountKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Directory => "directory",
        }
    }
}

#[derive(Clone, Debug)]
pub struct SkillMountStat {
    pub kind: SkillMountKind,
    pub size: Option<u64>,
    pub modified_at: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub struct SkillMountEntry {
    pub path: String,
    pub kind: SkillMountKind,
    pub size: Option<u64>,
    pub modified_at: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub struct SkillMountListing {
    pub entries: Vec<SkillMountEntry>,
    pub truncated: bool,
    pub file_count: usize,
    pub directory_count: usize,
}

#[derive(Clone, Debug, Default)]
pub struct SkillMountGrepFiles {
    pub files: Vec<String>,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct SkillMountText {
    pub text: String,
    pub bytes: usize,
    pub truncated: bool,
    pub note: Option<String>,
}

/// Read-only virtual mount for activated Skills under the `skills/` namespace.
/// Implemented by `vesicle-skills` so `vesicle-tools` stays decoupled from
/// Skill catalog and session runtime details.
pub trait SkillMount {
    fn stat(&self, logical_path: &str) -> Result<Option<SkillMountStat>, String>;
    fn list_directory(
        &self,
        logical_path: &str,
        recursive: bool,
        files_only: bool,
    ) -> Result<Option<SkillMountListing>, String>;
    fn grep_files(&self, prefix: &str, recursive: bool) -> Result<SkillMountGrepFiles, String>;
    fn read_text(&self, logical_path: &str) -> Result<SkillMountText, String>;
    fn read_bytes(&self, logical_path: &str) -> Result<Vec<u8>, String>;
    fn grep_read_text(&self, logical_path: &str) -> Result<String, String>;
}

/// Normalize user-supplied separators to the mount's forward-slash grammar and
/// drop trailing separators so persisted event paths are canonical.
pub fn normalize_skill_mount_path(requested: &str) -> String {
    requested.replace('\\', "/").trim_end_matches('/').into()
}

/// Whether a requested path addresses the read-only `skills/` mount.
pub fn is_skill_path(requested: &str) -> bool {
    let normalized = normalize_skill_mount_path(requested);
    normalized == "skills" || normalized.starts_with("skills/")
}
