use std::{
    cmp::Ordering,
    fs::{self, Metadata},
    io,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use icu_collator::{Collator, CollatorBorrowed};

use crate::{
    parser::sha256_hex,
    types::{SkillDiagnostic, SkillDiagnosticKind, SkillResource, SkillResourceKind},
};

/// Maximum supporting-resource entries indexed per Skill.
pub const MAX_RESOURCES_PER_SKILL: usize = 200;

/// Maximum size of a single text reference before it is flagged oversized.
pub const MAX_TEXT_REFERENCE_BYTES: usize = 256 * 1024;

const TEXT_EXTENSIONS: [&str; 25] = [
    ".md",
    ".markdown",
    ".txt",
    ".text",
    ".json",
    ".yaml",
    ".yml",
    ".csv",
    ".tsv",
    ".html",
    ".htm",
    ".css",
    ".js",
    ".ts",
    ".tsx",
    ".jsx",
    ".py",
    ".rb",
    ".go",
    ".rs",
    ".java",
    ".toml",
    ".ini",
    ".xml",
    ".log",
];

/// Unicode collation matching JavaScript `String.prototype.localeCompare`.
pub fn locale_compare(left: &str, right: &str) -> Ordering {
    static COLLATOR: OnceLock<CollatorBorrowed<'static>> = OnceLock::new();
    let collator = COLLATOR.get_or_init(|| {
        Collator::try_new(Default::default(), Default::default()).expect("compiled collation data")
    });
    collator.compare(left, right)
}

/// Check whether metadata represents a symbolic link or Windows reparse point.
pub(crate) fn is_symlink_or_reparse(metadata: &Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    false
}

/// Validate a skill-relative POSIX path string. Rejects empty, NUL, backslashes,
/// absolute/drive paths, empty/dot/parent segments, and normalization ambiguity.
pub fn assert_safe_relative_path(skill_relative_path: &str) -> Result<(), String> {
    if skill_relative_path.is_empty() || skill_relative_path.contains('\0') {
        return Err("Skill path is required.".into());
    }
    if skill_relative_path.contains('\\') {
        return Err(format!(
            "Skill path must use forward slashes: {skill_relative_path}."
        ));
    }
    let bytes = skill_relative_path.as_bytes();
    if skill_relative_path.starts_with('/')
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'/')
    {
        return Err(format!(
            "Skill path must be relative: {skill_relative_path}."
        ));
    }
    if skill_relative_path
        .split('/')
        .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(format!("Unsafe skill path: {skill_relative_path}."));
    }
    Ok(())
}

/// Classify a skill-relative resource path by conventional top-level directory.
pub fn classify_resource(skill_relative_path: &str) -> SkillResourceKind {
    match skill_relative_path.split('/').next().unwrap_or_default() {
        "references" => SkillResourceKind::Reference,
        "assets" => SkillResourceKind::Asset,
        "scripts" => SkillResourceKind::Script,
        _ => SkillResourceKind::Other,
    }
}

/// Whether a resource path looks like a text reference by extension.
pub fn is_text_reference(skill_relative_path: &str) -> bool {
    let lower = skill_relative_path.to_ascii_lowercase();
    TEXT_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

/// Largest prefix length <= `max_bytes` that does not split a UTF-8 sequence.
pub fn utf8_safe_boundary(raw: &[u8], max_bytes: usize) -> usize {
    let mut boundary = max_bytes.min(raw.len());
    while boundary > 0 && boundary < raw.len() && (raw[boundary] & 0b1100_0000) == 0b1000_0000 {
        boundary -= 1;
    }
    boundary
}

/// Join a validated skill-relative POSIX path onto a skill root directory.
pub(crate) fn join_relative(root: &Path, rel_posix: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for segment in rel_posix.split('/') {
        path.push(segment);
    }
    path
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkillFileEntry {
    pub path: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EnumeratedResources {
    pub resources: Vec<SkillResource>,
    pub diagnostics: Vec<SkillDiagnostic>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EnumeratedBundle {
    pub files: Vec<SkillFileEntry>,
    pub diagnostics: Vec<SkillDiagnostic>,
}

fn walk_skill_files(root_directory: &Path, skill_file_name: &str) -> EnumeratedBundle {
    let mut files = Vec::new();
    let mut diagnostics = Vec::new();
    visit_dir(
        root_directory,
        root_directory,
        skill_file_name,
        &mut files,
        &mut diagnostics,
    );
    files.sort_by(|left, right| locale_compare(&left.path, &right.path));
    EnumeratedBundle { files, diagnostics }
}

fn visit_dir(
    root_directory: &Path,
    directory: &Path,
    skill_file_name: &str,
    files: &mut Vec<SkillFileEntry>,
    diagnostics: &mut Vec<SkillDiagnostic>,
) {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            diagnostics.push(SkillDiagnostic::new(
                SkillDiagnosticKind::ReadError,
                io_error_code(&error),
            ));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                diagnostics.push(SkillDiagnostic::new(
                    SkillDiagnosticKind::ReadError,
                    io_error_code(&error),
                ));
                continue;
            }
        };
        let absolute_path = entry.path();
        let relative_path = match relative_posix(root_directory, &absolute_path) {
            Some(rel) => rel,
            None => {
                diagnostics.push(SkillDiagnostic::new(
                    SkillDiagnosticKind::ResourcePathUnsafe,
                    "Non-UTF-8 skill-relative path is not supported.",
                ));
                continue;
            }
        };
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(error) => {
                diagnostics.push(SkillDiagnostic::new(
                    SkillDiagnosticKind::ReadError,
                    format!("{relative_path}: {}", io_error_code(&error)),
                ));
                continue;
            }
        };
        if file_type.is_symlink() {
            diagnostics.push(SkillDiagnostic::new(
                SkillDiagnosticKind::ResourceSymlink,
                format!("Symbolic links are not supported: {relative_path}."),
            ));
            continue;
        }
        if file_type.is_dir() {
            let dir_meta = match fs::symlink_metadata(&absolute_path) {
                Ok(meta) => meta,
                Err(error) => {
                    diagnostics.push(SkillDiagnostic::new(
                        SkillDiagnosticKind::ReadError,
                        format!("{relative_path}: {}", io_error_code(&error)),
                    ));
                    continue;
                }
            };
            if is_symlink_or_reparse(&dir_meta) {
                diagnostics.push(SkillDiagnostic::new(
                    SkillDiagnosticKind::ResourceSymlink,
                    format!("Symbolic links are not supported: {relative_path}."),
                ));
                continue;
            }
            visit_dir(
                root_directory,
                &absolute_path,
                skill_file_name,
                files,
                diagnostics,
            );
        } else if file_type.is_file() {
            let is_skill_file = relative_path == skill_file_name;
            let resource_count = files
                .iter()
                .filter(|file| file.path != skill_file_name)
                .count();
            if !is_skill_file && resource_count >= MAX_RESOURCES_PER_SKILL {
                diagnostics.push(SkillDiagnostic::new(
                    SkillDiagnosticKind::ResourceCountOversize,
                    format!(
                        "Skill exceeds the {MAX_RESOURCES_PER_SKILL} resource limit; further entries are not indexed."
                    ),
                ));
                continue;
            }
            let info = match fs::symlink_metadata(&absolute_path) {
                Ok(info) => info,
                Err(error) => {
                    diagnostics.push(SkillDiagnostic::new(
                        SkillDiagnosticKind::ReadError,
                        format!("{relative_path}: {}", io_error_code(&error)),
                    ));
                    continue;
                }
            };
            if is_symlink_or_reparse(&info) || !info.is_file() {
                diagnostics.push(SkillDiagnostic::new(
                    SkillDiagnosticKind::ResourcePathUnsafe,
                    format!("{relative_path} is not a regular file."),
                ));
                continue;
            }
            if assert_safe_relative_path(&relative_path).is_err() {
                diagnostics.push(SkillDiagnostic::new(
                    SkillDiagnosticKind::ResourcePathUnsafe,
                    format!("{relative_path} is not a supported skill-relative path."),
                ));
                continue;
            }
            files.push(SkillFileEntry {
                path: relative_path,
                bytes: info.len(),
            });
        } else {
            diagnostics.push(SkillDiagnostic::new(
                SkillDiagnosticKind::ResourcePathUnsafe,
                format!("Unsupported filesystem entry: {relative_path}."),
            ));
        }
    }
}

/// Supporting resources for inspection: every regular file except `SKILL.md`,
/// classified by directory, hashed, and checked against the text reference cap.
pub fn enumerate_skill_resources(
    root_directory: &Path,
    skill_file_name: &str,
) -> EnumeratedResources {
    let mut walked = walk_skill_files(root_directory, skill_file_name);
    let mut resources = Vec::new();
    for file in walked.files {
        if file.path == skill_file_name {
            continue;
        }
        let kind = classify_resource(&file.path);
        if kind == SkillResourceKind::Reference
            && is_text_reference(&file.path)
            && file.bytes > MAX_TEXT_REFERENCE_BYTES as u64
        {
            walked.diagnostics.push(SkillDiagnostic::new(
                SkillDiagnosticKind::ResourceOversized,
                format!(
                    "{} exceeds the {MAX_TEXT_REFERENCE_BYTES}-byte text reference limit.",
                    file.path
                ),
            ));
        }
        let target = join_relative(root_directory, &file.path);
        match fs::read(&target) {
            Ok(raw) => resources.push(SkillResource {
                path: file.path,
                kind,
                bytes: file.bytes,
                sha256: sha256_hex(&raw),
            }),
            Err(error) => walked.diagnostics.push(SkillDiagnostic::new(
                SkillDiagnosticKind::ReadError,
                format!("{}: {}", file.path, io_error_code(&error)),
            )),
        }
    }
    EnumeratedResources {
        resources,
        diagnostics: walked.diagnostics,
    }
}

/// Complete file inventory of a skill bundle (including `SKILL.md`).
pub fn enumerate_skill_bundle(root_directory: &Path, skill_file_name: &str) -> EnumeratedBundle {
    walk_skill_files(root_directory, skill_file_name)
}

pub(crate) fn relative_posix(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for component in rel.components() {
        let s = component.as_os_str().to_str()?;
        parts.push(s);
    }
    Some(parts.join("/"))
}

pub(crate) fn io_error_code(error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::NotFound => "ENOENT".into(),
        io::ErrorKind::PermissionDenied => "EACCES".into(),
        io::ErrorKind::AlreadyExists => "EEXIST".into(),
        io::ErrorKind::NotADirectory => "ENOTDIR".into(),
        io::ErrorKind::IsADirectory => "EISDIR".into(),
        _ => "unknown read error".into(),
    }
}
