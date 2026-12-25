use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::{
    parser::parse_skill_markdown,
    paths::{enumerate_skill_resources, io_error_code, is_symlink_or_reparse, locale_compare},
    types::{
        LoadedSkill, LoadedSkillContent, LoadedSkillOutcome, ParseSkillResult, SkillDiagnostic,
        SkillDiagnosticKind, SkillScope,
    },
};

const UTF8_BOM: [u8; 3] = [0xef, 0xbb, 0xbf];

pub const SKILL_FILE_NAME: &str = "SKILL.md";

#[derive(Clone, Debug, Default)]
pub struct LoadSkillOptions<'a> {
    /// Override the entry file name (default `SKILL.md`).
    pub skill_file_name: Option<&'a str>,
    /// Override the expected Skill name instead of deriving it from directory basename.
    pub expected_name: Option<&'a str>,
}

/// Fail-soft read and validate of one Skill root from disk.
pub fn load_skill(
    root_directory: &Path,
    scope: SkillScope,
    options: LoadSkillOptions<'_>,
) -> LoadedSkill {
    let skill_file_name = options.skill_file_name.unwrap_or(SKILL_FILE_NAME);
    let name = options.expected_name.map(str::to_owned).unwrap_or_else(|| {
        root_directory
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_owned()
    });

    let root_info = match fs::symlink_metadata(root_directory) {
        Ok(info) => info,
        Err(error) => {
            return failed(
                name,
                scope,
                root_directory,
                vec![SkillDiagnostic::new(
                    SkillDiagnosticKind::ReadError,
                    io_error_code(&error),
                )],
            );
        }
    };
    if is_symlink_or_reparse(&root_info) {
        return failed(
            name,
            scope,
            root_directory,
            vec![SkillDiagnostic::new(
                SkillDiagnosticKind::LinkedRoot,
                "Skill root is a symbolic link; skipped to protect host filesystem authority.",
            )],
        );
    }
    if !root_info.is_dir() {
        return failed(
            name,
            scope,
            root_directory,
            vec![SkillDiagnostic::new(
                SkillDiagnosticKind::NotARegularFile,
                "Skill root is not a directory.",
            )],
        );
    }

    let skill_path = root_directory.join(skill_file_name);
    let entry_info = match fs::symlink_metadata(&skill_path) {
        Ok(info) => info,
        Err(error) => {
            return failed(
                name,
                scope,
                root_directory,
                vec![SkillDiagnostic::new(
                    SkillDiagnosticKind::ReadError,
                    format!("{skill_file_name}: {}", io_error_code(&error)),
                )],
            );
        }
    };
    if is_symlink_or_reparse(&entry_info) || !entry_info.is_file() {
        return failed(
            name,
            scope,
            root_directory,
            vec![SkillDiagnostic::new(
                SkillDiagnosticKind::NotARegularFile,
                format!("{skill_file_name} is not a regular file."),
            )],
        );
    }

    let raw = match fs::read(&skill_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return failed(
                name,
                scope,
                root_directory,
                vec![SkillDiagnostic::new(
                    SkillDiagnosticKind::ReadError,
                    io_error_code(&error),
                )],
            );
        }
    };

    // Race-aware re-check with symlink_metadata (lstat) to detect a swap to a
    // symbolic link or non-regular file between check and read.
    match fs::symlink_metadata(&skill_path) {
        Ok(rechecked) if !is_symlink_or_reparse(&rechecked) && rechecked.is_file() => {}
        Ok(_) => {
            return failed(
                name,
                scope,
                root_directory,
                vec![SkillDiagnostic::new(
                    SkillDiagnosticKind::NotARegularFile,
                    format!("{skill_file_name} changed to a non-regular file during read."),
                )],
            );
        }
        Err(error) => {
            return failed(
                name,
                scope,
                root_directory,
                vec![SkillDiagnostic::new(
                    SkillDiagnosticKind::ReadError,
                    io_error_code(&error),
                )],
            );
        }
    }

    let bom_stripped = raw.strip_prefix(&UTF8_BOM).unwrap_or(&raw);
    let content = match std::str::from_utf8(bom_stripped) {
        Ok(text) => text,
        Err(_) => {
            return failed(
                name,
                scope,
                root_directory,
                vec![SkillDiagnostic::new(
                    SkillDiagnosticKind::InvalidUtf8,
                    format!("{skill_file_name} is not valid UTF-8."),
                )],
            );
        }
    };

    let parsed = match parse_skill_markdown(content, Some(&name)) {
        ParseSkillResult::Ok(parsed) => parsed,
        ParseSkillResult::Err { diagnostics } => {
            return failed(name, scope, root_directory, diagnostics);
        }
    };

    let enumerated = enumerate_skill_resources(root_directory, skill_file_name);
    let mut diagnostics = parsed.diagnostics;
    diagnostics.extend(enumerated.diagnostics);

    LoadedSkill {
        name,
        scope,
        root_directory: root_directory.to_path_buf(),
        parsed: LoadedSkillOutcome::Ok(Box::new(LoadedSkillContent {
            metadata: parsed.metadata,
            body: parsed.body,
            body_sha256: parsed.body_sha256,
            bytes: parsed.bytes,
            lines: parsed.lines,
            resources: enumerated.resources,
            diagnostics,
        })),
    }
}

/// True if `SKILL.md` is a regular file (not a symlink) inside `directory`.
pub fn skill_root_exists(directory: &Path, skill_file_name: &str) -> bool {
    fs::symlink_metadata(directory.join(skill_file_name))
        .is_ok_and(|info| !is_symlink_or_reparse(&info) && info.is_file())
}

/// Non-recursively list immediate child directories that look like skill roots.
pub fn list_child_skill_roots(parent_directory: &Path, skill_file_name: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(parent_directory) else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() || is_symlink_or_reparse(&meta) {
            continue;
        }
        if skill_root_exists(&path, skill_file_name) {
            roots.push(path);
        }
    }
    roots.sort_by(|left, right| locale_compare(&left.to_string_lossy(), &right.to_string_lossy()));
    roots
}

fn failed(
    name: String,
    scope: SkillScope,
    root_directory: &Path,
    diagnostics: Vec<SkillDiagnostic>,
) -> LoadedSkill {
    LoadedSkill {
        name,
        scope,
        root_directory: root_directory.to_path_buf(),
        parsed: LoadedSkillOutcome::Err { diagnostics },
    }
}
