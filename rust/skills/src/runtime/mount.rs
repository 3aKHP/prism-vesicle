use std::{
    collections::BTreeSet,
    fs,
    path::Path,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use chrono::{DateTime, Utc};
use vesicle_tools::skill_mount::{
    SkillMount, SkillMountEntry, SkillMountGrepFiles, SkillMountKind, SkillMountListing,
    SkillMountStat, SkillMountText, normalize_skill_mount_path,
};

use crate::{
    loader::SKILL_FILE_NAME,
    paths::{
        MAX_TEXT_REFERENCE_BYTES, io_error_code, is_symlink_or_reparse, join_relative,
        locale_compare, utf8_safe_boundary,
    },
    runtime::{
        activation::ActivationRegistry,
        sources::ResolvedSkillCatalog,
        tools::{resolve_active_skill, resolve_skill_file},
    },
    types::LoadedSkill,
};

/// Read-only virtual mount of activated Skills under the `skills/` namespace.
///
/// Implements `vesicle_tools::SkillMount` so `stat_path`, `list_directory`,
/// `grep_files`, `read_file`, and `view_image` can inspect active Skills
/// read-only while writes and symlink escapes remain strictly rejected.
pub struct SessionSkillMount {
    catalog: ResolvedSkillCatalog,
    activations: Arc<ActivationRegistry>,
    session_id: String,
}

impl SessionSkillMount {
    pub fn new(
        catalog: ResolvedSkillCatalog,
        activations: Arc<ActivationRegistry>,
        session_id: impl Into<String>,
    ) -> Self {
        Self {
            catalog,
            activations,
            session_id: session_id.into(),
        }
    }

    fn activated_skills(&self) -> Vec<&LoadedSkill> {
        let mut skills = Vec::new();
        for entry in &self.catalog.catalog.entries {
            if self
                .activations
                .get(&self.session_id, &entry.name)
                .is_none()
            {
                continue;
            }
            if let Ok(skill) = resolve_active_skill(
                &self.catalog,
                &self.activations,
                &self.session_id,
                &entry.name,
            ) {
                skills.push(skill);
            }
        }
        skills
    }

    fn gate(&self, name: &str) -> Result<&LoadedSkill, String> {
        resolve_active_skill(&self.catalog, &self.activations, &self.session_id, name)
    }

    fn resolve_file<'a>(
        &'a self,
        logical_path: &str,
    ) -> Result<(&'a LoadedSkill, String, std::path::PathBuf), String> {
        let normalized = normalize_skill_mount_path(logical_path);
        let (name, rel_path) = parse_mount_path(&normalized);
        let (Some(name), Some(rel_path)) = (name, rel_path) else {
            return Err(format!(
                "\"{logical_path}\" names the skills mount root, not a Skill file."
            ));
        };
        let skill = self.gate(name)?;
        let absolute_path = resolve_skill_file(skill, rel_path)?;
        Ok((skill, rel_path.to_owned(), absolute_path))
    }
}

impl SkillMount for SessionSkillMount {
    fn stat(&self, logical_path: &str) -> Result<Option<SkillMountStat>, String> {
        let normalized = normalize_skill_mount_path(logical_path);
        let (name, rel_path) = parse_mount_path(&normalized);
        let Some(name) = name else {
            return Ok(Some(SkillMountStat {
                kind: SkillMountKind::Directory,
                size: Some(0),
                modified_at: DateTime::<Utc>::from(UNIX_EPOCH),
            }));
        };
        let skill = self.gate(name)?;
        let Some(rel_path) = rel_path else {
            return Ok(stat_directory(&skill.root_directory));
        };
        if let Ok(absolute_path) = resolve_skill_file(skill, rel_path) {
            let Ok(info) = fs::symlink_metadata(&absolute_path) else {
                return Ok(None);
            };
            if !is_symlink_or_reparse(&info) && info.is_file() {
                return Ok(Some(SkillMountStat {
                    kind: SkillMountKind::File,
                    size: Some(info.len()),
                    modified_at: modified_utc(&info),
                }));
            }
            return Ok(None);
        }
        let dir_prefix = format!("{rel_path}/");
        if skill_inventory(skill)
            .iter()
            .any(|path| path.starts_with(&dir_prefix))
        {
            Ok(stat_directory(&join_relative(
                &skill.root_directory,
                rel_path,
            )))
        } else {
            Ok(None)
        }
    }

    fn list_directory(
        &self,
        logical_path: &str,
        recursive: bool,
        files_only: bool,
    ) -> Result<Option<SkillMountListing>, String> {
        let normalized = normalize_skill_mount_path(logical_path);
        let (name, rel_path) = parse_mount_path(&normalized);
        let Some(name) = name else {
            let mut entries = Vec::new();
            let mut omitted = false;
            for skill in self.activated_skills() {
                if let Some(entry) = mount_entry(
                    format!("skills/{}", skill.name),
                    SkillMountKind::Directory,
                    &skill.root_directory,
                ) {
                    entries.push(entry);
                } else {
                    omitted = true;
                }
            }
            let directory_count = entries.len();
            return Ok(Some(SkillMountListing {
                entries,
                truncated: omitted,
                file_count: 0,
                directory_count,
            }));
        };

        let skill = self.gate(name)?;
        let prefix = rel_path.unwrap_or("");
        let inventory = skill_inventory(skill);
        let descendants: Vec<String> = if prefix.is_empty() {
            inventory
        } else {
            let dir_prefix = format!("{prefix}/");
            inventory
                .into_iter()
                .filter(|path| path.starts_with(&dir_prefix))
                .collect()
        };
        if !prefix.is_empty() && descendants.is_empty() {
            return Ok(None);
        }

        let mut directory_paths = BTreeSet::new();
        let mut file_paths = Vec::new();
        for path in &descendants {
            let rest = if prefix.is_empty() {
                path.as_str()
            } else {
                &path[prefix.len() + 1..]
            };
            match rest.find('/') {
                None => file_paths.push(path.clone()),
                Some(slash) => {
                    let top_rel = if prefix.is_empty() {
                        rest[..slash].to_owned()
                    } else {
                        format!("{prefix}/{}", &rest[..slash])
                    };
                    directory_paths.insert(top_rel);
                    if recursive {
                        file_paths.push(path.clone());
                        let mut search_from = slash + 1;
                        while let Some(next_offset) = rest[search_from..].find('/') {
                            let end = search_from + next_offset;
                            let sub_rel = if prefix.is_empty() {
                                rest[..end].to_owned()
                            } else {
                                format!("{prefix}/{}", &rest[..end])
                            };
                            directory_paths.insert(sub_rel);
                            search_from = end + 1;
                        }
                    }
                }
            }
        }

        let mut entries = Vec::new();
        let mut omitted = false;
        if !files_only {
            for dir_path in directory_paths {
                let abs = join_relative(&skill.root_directory, &dir_path);
                if let Some(entry) = mount_entry(
                    format!("skills/{name}/{dir_path}"),
                    SkillMountKind::Directory,
                    &abs,
                ) {
                    entries.push(entry);
                } else {
                    omitted = true;
                }
            }
        }
        file_paths.sort_by(|left, right| locale_compare(left, right));
        for file_path in file_paths {
            let abs = join_relative(&skill.root_directory, &file_path);
            if let Some(entry) = mount_entry(
                format!("skills/{name}/{file_path}"),
                SkillMountKind::File,
                &abs,
            ) {
                entries.push(entry);
            } else {
                omitted = true;
            }
        }
        entries.sort_by(|left, right| locale_compare(&left.path, &right.path));
        let file_count = entries
            .iter()
            .filter(|entry| entry.kind == SkillMountKind::File)
            .count();
        let directory_count = entries.len() - file_count;
        Ok(Some(SkillMountListing {
            entries,
            truncated: omitted,
            file_count,
            directory_count,
        }))
    }

    fn grep_files(&self, prefix: &str, recursive: bool) -> Result<SkillMountGrepFiles, String> {
        let normalized = normalize_skill_mount_path(prefix);
        let (name, rel_path) = parse_mount_path(&normalized);
        let skills = match name {
            None => self.activated_skills(),
            Some(name) => vec![self.gate(name)?],
        };

        let mut files = Vec::new();
        let mut notes = Vec::new();
        for skill in skills {
            let inventory = skill_inventory(skill);
            let matches: Vec<String> = if let Some(rel) = rel_path
                && inventory.iter().any(|item| item == rel)
            {
                vec![rel.to_owned()]
            } else {
                let scoped: Vec<String> = match rel_path {
                    None => inventory,
                    Some(rel) => {
                        let dir_prefix = format!("{rel}/");
                        inventory
                            .into_iter()
                            .filter(|path| path.starts_with(&dir_prefix))
                            .collect()
                    }
                };
                if rel_path.is_some() && scoped.is_empty() {
                    return Err(format!(
                        "\"{normalized}\" is not a mounted Skill file or directory."
                    ));
                }
                let base_len = rel_path.map_or(0, |rel| rel.len() + 1);
                if recursive {
                    scoped
                } else {
                    scoped
                        .into_iter()
                        .filter(|path| !path[base_len..].contains('/'))
                        .collect()
                }
            };

            for path in matches {
                let logical = format!("skills/{}/{path}", skill.name);
                let abs = join_relative(&skill.root_directory, &path);
                match fs::symlink_metadata(&abs) {
                    Ok(info) if !is_symlink_or_reparse(&info) && info.is_file() => {
                        if info.len() > MAX_TEXT_REFERENCE_BYTES as u64 {
                            notes.push(format!(
                                "skipped {logical} (exceeds the {MAX_TEXT_REFERENCE_BYTES}-byte text limit)"
                            ));
                        } else {
                            files.push(logical);
                        }
                    }
                    _ => {
                        notes.push(format!(
                            "skipped {logical} (missing from the skill root since the catalog froze)"
                        ));
                    }
                }
            }
        }
        Ok(SkillMountGrepFiles { files, notes })
    }

    fn read_text(&self, logical_path: &str) -> Result<SkillMountText, String> {
        let (_, rel_path, absolute_path) = self.resolve_file(logical_path)?;
        let raw = read_skill_file_bytes(&rel_path, &absolute_path)?;
        let capped = raw.len() > MAX_TEXT_REFERENCE_BYTES;
        let kept = if capped {
            &raw[..utf8_safe_boundary(&raw, MAX_TEXT_REFERENCE_BYTES)]
        } else {
            &raw[..]
        };
        let text = std::str::from_utf8(kept)
            .map_err(|_| {
                format!(
                    "Skill resource \"{rel_path}\" is not valid UTF-8 text and cannot be read through the skills mount. Binary assets are disclosed by activate_skill; view images with view_image."
                )
            })?
            .to_owned();
        let note = capped.then(|| {
            format!(
                "[truncated: resource exceeds the {MAX_TEXT_REFERENCE_BYTES}-byte text limit; only the first part is shown]"
            )
        });
        Ok(SkillMountText {
            text,
            bytes: raw.len(),
            truncated: capped,
            note,
        })
    }

    fn read_bytes(&self, logical_path: &str) -> Result<Vec<u8>, String> {
        let (_, rel_path, absolute_path) = self.resolve_file(logical_path)?;
        read_skill_file_bytes(&rel_path, &absolute_path)
    }

    fn grep_read_text(&self, logical_path: &str) -> Result<String, String> {
        let (_, rel_path, absolute_path) = self.resolve_file(logical_path)?;
        let raw = read_skill_file_bytes(&rel_path, &absolute_path)?;
        Ok(String::from_utf8_lossy(&raw).into_owned())
    }
}

fn parse_mount_path(normalized: &str) -> (Option<&str>, Option<&str>) {
    let rest = if normalized == "skills" || normalized == "skills/" {
        ""
    } else if let Some(tail) = normalized.strip_prefix("skills/") {
        tail
    } else {
        return (None, None);
    };
    if rest.is_empty() {
        return (None, None);
    }
    match rest.split_once('/') {
        None => (Some(rest), None),
        Some((name, "")) => (Some(name), None),
        Some((name, rel)) => (Some(name), Some(rel)),
    }
}

fn skill_inventory(skill: &LoadedSkill) -> Vec<String> {
    let mut paths = vec![SKILL_FILE_NAME.to_owned()];
    if let Some(parsed) = skill.parsed.ok() {
        paths.extend(parsed.resources.iter().map(|r| r.path.clone()));
    }
    paths
}

fn stat_directory(absolute_path: &Path) -> Option<SkillMountStat> {
    let info = fs::symlink_metadata(absolute_path).ok()?;
    (!is_symlink_or_reparse(&info) && info.is_dir()).then(|| SkillMountStat {
        kind: SkillMountKind::Directory,
        size: Some(info.len()),
        modified_at: modified_utc(&info),
    })
}

fn mount_entry(
    path: String,
    kind: SkillMountKind,
    absolute_path: &Path,
) -> Option<SkillMountEntry> {
    let info = fs::symlink_metadata(absolute_path).ok()?;
    if is_symlink_or_reparse(&info) {
        return None;
    }
    let matches = match kind {
        SkillMountKind::File => info.is_file(),
        SkillMountKind::Directory => info.is_dir(),
    };
    matches.then(|| SkillMountEntry {
        path,
        kind,
        size: Some(info.len()),
        modified_at: modified_utc(&info),
    })
}

fn modified_utc(info: &fs::Metadata) -> DateTime<Utc> {
    let time = info.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    DateTime::<Utc>::from(time)
}

fn read_skill_file_bytes(rel_path: &str, absolute_path: &Path) -> Result<Vec<u8>, String> {
    fs::read(absolute_path).map_err(|error| {
        format!(
            "Skill resource \"{rel_path}\" could not be read ({}).",
            io_error_code(&error)
        )
    })
}
