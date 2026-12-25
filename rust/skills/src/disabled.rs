use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

use vesicle_permissions::new_uuid;

use crate::{mutex::with_default_file_mutex, types::SkillScope};

pub fn user_disabled_path(user_config_dir: &Path) -> PathBuf {
    user_config_dir.join("skills").join(".disabled")
}

pub fn project_disabled_path(project_root: &Path) -> PathBuf {
    project_root.join(".vesicle").join("disabled-skills")
}

/// Resolve the disabled-names file path for a filesystem scope.
/// Host Skills share the user-level `.disabled` file; harness and installed
/// return `None` (installed uses the store active index; harness cannot be disabled).
pub fn disabled_path_for_scope(
    scope: SkillScope,
    project_root: &Path,
    user_config_dir: &Path,
) -> Option<PathBuf> {
    match scope {
        SkillScope::User | SkillScope::Host => Some(user_disabled_path(user_config_dir)),
        SkillScope::Project => Some(project_disabled_path(project_root)),
        SkillScope::Harness | SkillScope::Installed => None,
    }
}

pub fn read_disabled_names(path: &Path) -> Result<BTreeSet<String>, String> {
    let raw = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => return Err(error.to_string()),
    };
    Ok(raw
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

pub fn set_disabled(path: &Path, name: &str, disabled: bool) -> Result<(), String> {
    let lock_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let lock_path = lock_dir.join(".disabled.lock");
    with_default_file_mutex(
        &lock_path,
        "Skill disable state is locked by another process; retry later.",
        || {
            let mut names = read_disabled_names(path)?;
            if disabled {
                names.insert(name.to_owned());
            } else {
                names.remove(name);
            }
            write_disabled_names(path, &names)
        },
    )
}

fn write_disabled_names(path: &Path, names: &BTreeSet<String>) -> Result<(), String> {
    if names.is_empty() {
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        };
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let mut sorted: Vec<&str> = names.iter().map(String::as_str).collect();
    sorted.sort();
    let content = format!("{}\n", sorted.join("\n"));
    let uuid = new_uuid().map_err(|error| error.to_string())?;
    let tmp = PathBuf::from(format!("{}.{uuid}.tmp", path.display()));
    fs::write(&tmp, content).map_err(|error| error.to_string())?;
    if let Err(error) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(error.to_string());
    }
    Ok(())
}
