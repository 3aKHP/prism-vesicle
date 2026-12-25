use std::{fs, path::Path};

use crate::{
    loader::SKILL_FILE_NAME,
    paths::{io_error_code, is_symlink_or_reparse, locale_compare, relative_posix},
};

const SKIP_DIRECTORIES: [&str; 2] = [".git", "node_modules"];
const MAX_DEPTH: usize = 8;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SkillRepoShape {
    RootSkill { skill_root: String },
    SingleNested { skill_root: String },
    SkillsCollection { skill_roots: Vec<String> },
    MultiArbitrary { skill_roots: Vec<String> },
    None,
}

/// Classify the Skill layout of `source_root` without following symlinks or
/// descending into `.git` / `node_modules` or beyond depth 8.
pub fn detect_skill_repo(
    source_root: &Path,
    skill_file_name: Option<&str>,
) -> Result<SkillRepoShape, String> {
    let skill_file_name = skill_file_name.unwrap_or(SKILL_FILE_NAME);
    let root_info = fs::symlink_metadata(source_root)
        .map_err(|error| format!("Cannot access source directory: {}", io_error_code(&error)))?;
    if is_symlink_or_reparse(&root_info) || !root_info.is_dir() {
        return Err("Source must be a real directory, not a file or symbolic link.".into());
    }

    let mut found = Vec::new();
    find_skill_roots(source_root, source_root, skill_file_name, 0, &mut found);
    found.sort_by(|left, right| locale_compare(left, right));

    if found.iter().any(|root| root == ".") {
        return Ok(SkillRepoShape::RootSkill {
            skill_root: ".".into(),
        });
    }
    if found.is_empty() {
        return Ok(SkillRepoShape::None);
    }
    if found.len() == 1 {
        return Ok(SkillRepoShape::SingleNested {
            skill_root: found.remove(0),
        });
    }
    if found.iter().all(|root| is_collection_root(root)) {
        return Ok(SkillRepoShape::SkillsCollection { skill_roots: found });
    }
    Ok(SkillRepoShape::MultiArbitrary { skill_roots: found })
}

fn is_collection_root(root: &str) -> bool {
    root.strip_prefix("skills/")
        .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
}

fn find_skill_roots(
    source_root: &Path,
    directory: &Path,
    skill_file_name: &str,
    depth: usize,
    roots: &mut Vec<String>,
) {
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut subdirs = Vec::new();
    let mut has_skill_file = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_symlink_or_reparse(&meta) {
            continue;
        }
        if name == skill_file_name && meta.is_file() {
            has_skill_file = true;
        } else if meta.is_dir() {
            if let Some(name_str) = name.to_str()
                && SKIP_DIRECTORIES.contains(&name_str)
            {
                continue;
            }
            subdirs.push(path);
        }
    }
    if has_skill_file {
        let rel = relative_posix(source_root, directory).unwrap_or_default();
        roots.push(if rel.is_empty() { ".".into() } else { rel });
    }
    for subdir in subdirs {
        find_skill_roots(source_root, &subdir, skill_file_name, depth + 1, roots);
    }
}
