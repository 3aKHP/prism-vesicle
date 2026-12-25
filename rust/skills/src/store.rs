use std::{
    collections::HashSet,
    fmt, fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use vesicle_permissions::new_uuid;

use crate::{
    bundle::{
        InspectedSkillBundle, SkillBundleFile, compute_bundle_hash, hash_bundle_directory,
        inspect_skill_bundle, stage_skill_bundle,
    },
    mutex::with_default_file_mutex,
    paths::{is_symlink_or_reparse, locale_compare},
};

pub const INDEX_SCHEMA: &str = "prism-vesicle-skill-store/v1";
pub const PROVENANCE_SCHEMA: &str = "prism-vesicle-skill-provenance/v1";
const INDEX_FILE: &str = "index.json";
const PROVENANCE_FILE: &str = "provenance.json";
const INDEX_LOCK_FILE: &str = "index.lock";
const STAGING_DIR_PREFIX: &str = ".staging-";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SkillSourceKind {
    LocalDirectory,
    LocalGit,
    Github,
}

impl SkillSourceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalDirectory => "local-directory",
            Self::LocalGit => "local-git",
            Self::Github => "github",
        }
    }
}

impl fmt::Display for SkillSourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillStoreIndexEntry {
    pub name: String,
    pub version: String,
    pub enabled: bool,
    pub installed_at: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SkillStoreIndex {
    pub schema: String,
    pub entries: Vec<SkillStoreIndexEntry>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillProvenance {
    pub schema: String,
    pub name: String,
    pub version: String,
    pub source_kind: SkillSourceKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_identity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dirty_source: Option<bool>,
    pub skill_root: String,
    pub content_sha256: String,
    pub bundle_sha256: String,
    pub file_inventory: Vec<SkillBundleFile>,
    pub installed_at: String,
}

#[derive(Clone, Debug)]
pub struct InstallSnapshotOptions<'a> {
    pub source_directory: &'a Path,
    pub version: Option<String>,
    pub source_kind: SkillSourceKind,
    pub source_identity: Option<String>,
    pub requested_ref: Option<String>,
    pub resolved_commit: Option<String>,
    pub dirty_source: bool,
    pub skill_root: Option<String>,
    pub enabled: bool,
}

impl<'a> InstallSnapshotOptions<'a> {
    pub fn local_directory(source_directory: &'a Path) -> Self {
        Self {
            source_directory,
            version: None,
            source_kind: SkillSourceKind::LocalDirectory,
            source_identity: None,
            requested_ref: None,
            resolved_commit: None,
            dirty_source: false,
            skill_root: None,
            enabled: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkillStoreErrorCode {
    TargetExists,
    Conflict,
    NotFound,
    Invalid,
    Io,
}

#[derive(Clone, Debug)]
pub struct SkillStoreError {
    pub code: SkillStoreErrorCode,
    pub message: String,
}

impl SkillStoreError {
    pub fn new(code: SkillStoreErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for SkillStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SkillStoreError {}

impl From<String> for SkillStoreError {
    fn from(message: String) -> Self {
        Self::new(SkillStoreErrorCode::Io, message)
    }
}

/// Root directory of the host-owned Skill Store.
pub fn skill_store_directory(user_config_dir: &Path) -> PathBuf {
    user_config_dir.join("skill-store")
}

/// Read the active index, or an empty index when not initialized.
pub fn read_active_index(user_config_dir: &Path) -> Result<SkillStoreIndex, SkillStoreError> {
    read_index_file(&skill_store_directory(user_config_dir))
}

/// Read the provenance sidecar for one installed version, if present.
pub fn read_provenance(
    user_config_dir: &Path,
    name: &str,
    version: &str,
) -> Result<Option<SkillProvenance>, SkillStoreError> {
    assert_store_segment(name, "name")?;
    assert_store_segment(version, "version")?;
    let path = skill_store_directory(user_config_dir)
        .join(name)
        .join(format!("{version}.{PROVENANCE_FILE}"));
    let raw = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(SkillStoreError::new(
                SkillStoreErrorCode::Io,
                error.to_string(),
            ));
        }
    };
    parse_provenance(&raw).map(Some)
}

/// Install one validated skill directory as an immutable snapshot.
/// Idempotent by bundle hash; differing bundle under same version is a hard conflict.
pub fn install_snapshot(
    user_config_dir: &Path,
    options: &InstallSnapshotOptions<'_>,
) -> Result<SkillProvenance, SkillStoreError> {
    let inspected = inspect_skill_bundle(options.source_directory)
        .map_err(|error| SkillStoreError::new(SkillStoreErrorCode::Invalid, error.message))?;
    let name = inspected.name.clone();
    let version = options
        .version
        .clone()
        .unwrap_or_else(|| inspected.version.clone());
    assert_store_segment(&name, "name")?;
    assert_store_segment(&version, "version")?;

    let store_root = skill_store_directory(user_config_dir);
    let family_root = store_root.join(&name);
    let version_dir = family_root.join(&version);
    let provenance_path = family_root.join(format!("{version}.{PROVENANCE_FILE}"));

    if path_exists(&version_dir)? {
        let existing = hash_bundle_directory(&version_dir)
            .map_err(|error| SkillStoreError::new(SkillStoreErrorCode::Invalid, error.message))?;
        if compute_bundle_hash(&existing) != inspected.bundle_sha256 {
            return Err(SkillStoreError::new(
                SkillStoreErrorCode::Conflict,
                format!(
                    "Skill \"{name}\" version \"{version}\" already exists with different content; use a distinct version."
                ),
            ));
        }
        if let Some(existing_provenance) = read_provenance(user_config_dir, &name, &version)? {
            ensure_active_index_entry(
                &store_root,
                &name,
                &version,
                options.enabled,
                &existing_provenance.installed_at,
            )?;
            return Ok(existing_provenance);
        }
        return write_provenance_and_index(
            &provenance_path,
            build_provenance(&name, &version, options, &inspected),
            &name,
            &version,
            options.enabled,
            &store_root,
        );
    }

    let uuid = new_uuid()
        .map_err(|error| SkillStoreError::new(SkillStoreErrorCode::Io, error.to_string()))?;
    let staging = family_root.join(format!("{STAGING_DIR_PREFIX}{version}-{uuid}"));
    fs::create_dir_all(&family_root)
        .map_err(|error| SkillStoreError::new(SkillStoreErrorCode::Io, error.to_string()))?;
    let stage_result = (|| -> Result<(), SkillStoreError> {
        stage_skill_bundle(options.source_directory, &staging, &inspected)
            .map_err(|error| SkillStoreError::new(SkillStoreErrorCode::Invalid, error.message))?;
        fs::rename(&staging, &version_dir)
            .map_err(|error| SkillStoreError::new(SkillStoreErrorCode::Io, error.to_string()))?;
        Ok(())
    })();
    if let Err(error) = stage_result {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }

    write_provenance_and_index(
        &provenance_path,
        build_provenance(&name, &version, options, &inspected),
        &name,
        &version,
        options.enabled,
        &store_root,
    )
}

/// Create-only publication into the Skill Store under the cross-process lock.
/// Rejects any pre-existing name or conflicting retained state with `TargetExists`,
/// while safely completing an interrupted first publication whose exact content
/// reached disk before provenance or index commit.
pub fn install_snapshot_create_only(
    user_config_dir: &Path,
    options: &InstallSnapshotOptions<'_>,
) -> Result<SkillProvenance, SkillStoreError> {
    let inspected = inspect_skill_bundle(options.source_directory)
        .map_err(|error| SkillStoreError::new(SkillStoreErrorCode::Invalid, error.message))?;
    let name = inspected.name.clone();
    let version = inspected.version.clone();
    assert_store_segment(&name, "name")?;
    assert_store_segment(&version, "version")?;

    let store_root = skill_store_directory(user_config_dir);
    let family_root = store_root.join(&name);
    let version_dir = family_root.join(&version);
    let provenance_path = family_root.join(format!("{version}.{PROVENANCE_FILE}"));
    let uuid = new_uuid()
        .map_err(|error| SkillStoreError::new(SkillStoreErrorCode::Io, error.to_string()))?;
    let staging = family_root.join(format!("{STAGING_DIR_PREFIX}{version}-{uuid}"));

    with_index_lock(&store_root, || {
        let index = read_index_file(&store_root)?;
        if index.entries.iter().any(|entry| entry.name == name) {
            return Err(SkillStoreError::new(
                SkillStoreErrorCode::TargetExists,
                format!(
                    "Skill \"{name}\" is already installed; create-only publication does not overwrite or upgrade."
                ),
            ));
        }

        match fs::symlink_metadata(&family_root) {
            Ok(info) if is_symlink_or_reparse(&info) || !info.is_dir() => {
                return Err(SkillStoreError::new(
                    SkillStoreErrorCode::TargetExists,
                    format!(
                        "Skill \"{name}\" has conflicting retained Store state; create-only publication refuses linked or non-directory families."
                    ),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(SkillStoreError::new(
                    SkillStoreErrorCode::Io,
                    error.to_string(),
                ));
            }
        }

        if path_exists(&version_dir)? {
            let version_info = fs::symlink_metadata(&version_dir).map_err(|error| {
                SkillStoreError::new(SkillStoreErrorCode::Io, error.to_string())
            })?;
            if is_symlink_or_reparse(&version_info) || !version_info.is_dir() {
                return Err(SkillStoreError::new(
                    SkillStoreErrorCode::TargetExists,
                    format!(
                        "Skill \"{name}\" has conflicting retained Store state; create-only publication refuses linked or non-directory versions."
                    ),
                ));
            }
            if let Some(existing_provenance) = read_provenance(user_config_dir, &name, &version)? {
                let retained = retained_publication_names(&family_root)?;
                let expected_entries: HashSet<String> =
                    [version.clone(), format!("{version}.{PROVENANCE_FILE}")]
                        .into_iter()
                        .collect();
                if retained
                    .iter()
                    .any(|entry| !expected_entries.contains(entry))
                {
                    return Err(SkillStoreError::new(
                        SkillStoreErrorCode::TargetExists,
                        format!(
                            "Skill \"{name}\" has another retained publication; create-only publication does not overwrite or upgrade."
                        ),
                    ));
                }
                let existing_inventory = hash_bundle_directory(&version_dir).map_err(|error| {
                    SkillStoreError::new(SkillStoreErrorCode::TargetExists, error.message)
                })?;
                if !provenance_matches_inspection(
                    &existing_provenance,
                    &inspected,
                    &existing_inventory,
                ) {
                    return Err(SkillStoreError::new(
                        SkillStoreErrorCode::TargetExists,
                        format!(
                            "Skill \"{name}\" has conflicting retained publication state; create-only publication does not overwrite or repair it."
                        ),
                    ));
                }
                let updated = upsert_entry(
                    index,
                    &name,
                    &version,
                    options.enabled,
                    &existing_provenance.installed_at,
                );
                write_index_file(&store_root, &updated)?;
                return Ok(existing_provenance);
            }
        }

        if path_exists(&family_root)? {
            let retained = retained_publication_names(&family_root)?;
            if retained.iter().any(|entry| entry != &version) {
                return Err(SkillStoreError::new(
                    SkillStoreErrorCode::TargetExists,
                    format!(
                        "Skill \"{name}\" has a retained version; create-only publication does not overwrite or upgrade."
                    ),
                ));
            }
        }

        if path_exists(&version_dir)? {
            let existing_inventory = hash_bundle_directory(&version_dir).map_err(|error| {
                SkillStoreError::new(SkillStoreErrorCode::TargetExists, error.message)
            })?;
            if compute_bundle_hash(&existing_inventory) != inspected.bundle_sha256 {
                return Err(SkillStoreError::new(
                    SkillStoreErrorCode::TargetExists,
                    format!(
                        "Skill \"{name}\" already has different content under \"{version}\"; create-only publication does not overwrite."
                    ),
                ));
            }
            let provenance = build_provenance(&name, &version, options, &inspected);
            write_json_atomic(&provenance_path, &provenance)?;
            let updated = upsert_entry(
                index,
                &name,
                &version,
                options.enabled,
                &provenance.installed_at,
            );
            write_index_file(&store_root, &updated)?;
            return Ok(provenance);
        }

        let result = (|| -> Result<SkillProvenance, SkillStoreError> {
            fs::create_dir_all(&family_root).map_err(|error| {
                SkillStoreError::new(SkillStoreErrorCode::Io, error.to_string())
            })?;
            stage_skill_bundle(options.source_directory, &staging, &inspected).map_err(
                |error| SkillStoreError::new(SkillStoreErrorCode::Invalid, error.message),
            )?;
            fs::rename(&staging, &version_dir).map_err(|error| {
                SkillStoreError::new(SkillStoreErrorCode::Io, error.to_string())
            })?;
            let provenance = build_provenance(&name, &version, options, &inspected);
            write_json_atomic(&provenance_path, &provenance)?;
            let updated = upsert_entry(
                index,
                &name,
                &version,
                options.enabled,
                &provenance.installed_at,
            );
            write_index_file(&store_root, &updated)?;
            Ok(provenance)
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(&staging);
        }
        result
    })
}

/// List every installed version directory of a skill family, oldest first by
/// provenance `installedAt`. Skips in-flight staging dirs and orphan versions.
pub fn list_skill_versions(
    user_config_dir: &Path,
    name: &str,
) -> Result<Vec<String>, SkillStoreError> {
    assert_store_segment(name, "name")?;
    let family_root = skill_store_directory(user_config_dir).join(name);
    let entries = match fs::read_dir(&family_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(SkillStoreError::new(
                SkillStoreErrorCode::Io,
                error.to_string(),
            ));
        }
    };
    let mut stamped = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() || is_symlink_or_reparse(&meta) {
            continue;
        }
        let Some(version) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if version.starts_with(STAGING_DIR_PREFIX) {
            continue;
        }
        assert_store_segment(&version, "version")?;
        if let Some(provenance) = read_provenance(user_config_dir, name, &version)? {
            stamped.push((version, provenance.installed_at));
        }
    }
    stamped.sort_by(|left, right| {
        locale_compare(&left.1, &right.1).then_with(|| locale_compare(&left.0, &right.0))
    });
    Ok(stamped.into_iter().map(|(version, _)| version).collect())
}

/// Point a skill's active index entry at an already-installed version.
pub fn set_active_version(
    user_config_dir: &Path,
    name: &str,
    version: &str,
) -> Result<(), SkillStoreError> {
    assert_store_segment(name, "name")?;
    assert_store_segment(version, "version")?;
    let store_root = skill_store_directory(user_config_dir);
    if !path_exists(&store_root.join(name).join(version))? {
        return Err(SkillStoreError::new(
            SkillStoreErrorCode::NotFound,
            format!("Version \"{version}\" is not installed for skill \"{name}\"."),
        ));
    }
    update_active_index(&store_root, |index| {
        let Some(existing) = index
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .cloned()
        else {
            return Err(SkillStoreError::new(
                SkillStoreErrorCode::NotFound,
                format!("No installed skill named \"{name}\"."),
            ));
        };
        let mut entries: Vec<SkillStoreIndexEntry> = index
            .entries
            .into_iter()
            .filter(|entry| entry.name != name)
            .collect();
        entries.push(SkillStoreIndexEntry {
            name: existing.name,
            version: version.to_owned(),
            enabled: existing.enabled,
            installed_at: now_iso_timestamp(),
        });
        entries.sort_by(|left, right| locale_compare(&left.name, &right.name));
        Ok(SkillStoreIndex {
            schema: INDEX_SCHEMA.into(),
            entries,
        })
    })
}

/// Roll a skill back to the most recently installed version that is not current.
pub fn rollback_skill(user_config_dir: &Path, name: &str) -> Result<String, SkillStoreError> {
    let index = read_active_index(user_config_dir)?;
    let Some(entry) = index.entries.iter().find(|item| item.name == name) else {
        return Err(SkillStoreError::new(
            SkillStoreErrorCode::NotFound,
            format!("No installed skill named \"{name}\"."),
        ));
    };
    let versions: Vec<String> = list_skill_versions(user_config_dir, name)?
        .into_iter()
        .filter(|version| version != &entry.version)
        .collect();
    let Some(target) = versions.last().cloned() else {
        return Err(SkillStoreError::new(
            SkillStoreErrorCode::NotFound,
            format!("No previous version to roll back to for \"{name}\"."),
        ));
    };
    set_active_version(user_config_dir, name, &target)?;
    Ok(target)
}

/// Remove a skill entirely: delete its version family first, then drop its index entry.
pub fn uninstall_skill(user_config_dir: &Path, name: &str) -> Result<(), SkillStoreError> {
    assert_store_segment(name, "name")?;
    let store_root = skill_store_directory(user_config_dir);
    let family_root = store_root.join(name);
    let index = read_active_index(user_config_dir)?;
    let index_has = index.entries.iter().any(|entry| entry.name == name);
    let dir_has = path_exists(&family_root)?;
    if !index_has && !dir_has {
        return Err(SkillStoreError::new(
            SkillStoreErrorCode::NotFound,
            format!("No installed skill named \"{name}\"."),
        ));
    }
    if dir_has {
        fs::remove_dir_all(&family_root)
            .map_err(|error| SkillStoreError::new(SkillStoreErrorCode::Io, error.to_string()))?;
    }
    update_active_index(&store_root, |current| {
        let mut entries: Vec<SkillStoreIndexEntry> = current
            .entries
            .into_iter()
            .filter(|entry| entry.name != name)
            .collect();
        entries.sort_by(|left, right| locale_compare(&left.name, &right.name));
        Ok(SkillStoreIndex {
            schema: INDEX_SCHEMA.into(),
            entries,
        })
    })
}

/// Toggle the enabled flag of an installed skill in the active index.
pub fn set_skill_enabled(
    user_config_dir: &Path,
    name: &str,
    enabled: bool,
) -> Result<(), SkillStoreError> {
    assert_store_segment(name, "name")?;
    let store_root = skill_store_directory(user_config_dir);
    update_active_index(&store_root, |index| {
        if !index.entries.iter().any(|item| item.name == name) {
            return Err(SkillStoreError::new(
                SkillStoreErrorCode::NotFound,
                format!("No installed skill named \"{name}\"."),
            ));
        }
        let entries = index
            .entries
            .into_iter()
            .map(|mut item| {
                if item.name == name {
                    item.enabled = enabled;
                }
                item
            })
            .collect();
        Ok(SkillStoreIndex {
            schema: INDEX_SCHEMA.into(),
            entries,
        })
    })
}

fn write_provenance_and_index(
    provenance_path: &Path,
    provenance: SkillProvenance,
    name: &str,
    version: &str,
    enabled: bool,
    store_root: &Path,
) -> Result<SkillProvenance, SkillStoreError> {
    write_json_atomic(provenance_path, &provenance)?;
    let installed_at = provenance.installed_at.clone();
    update_active_index(store_root, |index| {
        let mut entries: Vec<SkillStoreIndexEntry> = index
            .entries
            .into_iter()
            .filter(|entry| entry.name != name)
            .collect();
        entries.push(SkillStoreIndexEntry {
            name: name.to_owned(),
            version: version.to_owned(),
            enabled,
            installed_at: installed_at.clone(),
        });
        entries.sort_by(|left, right| locale_compare(&left.name, &right.name));
        Ok(SkillStoreIndex {
            schema: INDEX_SCHEMA.into(),
            entries,
        })
    })?;
    Ok(provenance)
}

fn ensure_active_index_entry(
    store_root: &Path,
    name: &str,
    version: &str,
    enabled: bool,
    installed_at: &str,
) -> Result<(), SkillStoreError> {
    update_active_index(store_root, |index| {
        if index
            .entries
            .iter()
            .any(|entry| entry.name == name && entry.version == version)
        {
            return Ok(index);
        }
        Ok(upsert_entry(index, name, version, enabled, installed_at))
    })
}

fn upsert_entry(
    index: SkillStoreIndex,
    name: &str,
    version: &str,
    enabled: bool,
    installed_at: &str,
) -> SkillStoreIndex {
    let existing = index
        .entries
        .iter()
        .find(|entry| entry.name == name)
        .cloned();
    let mut entries: Vec<SkillStoreIndexEntry> = index
        .entries
        .into_iter()
        .filter(|entry| entry.name != name)
        .collect();
    entries.push(match existing {
        Some(mut prev) => {
            prev.version = version.to_owned();
            prev
        }
        None => SkillStoreIndexEntry {
            name: name.to_owned(),
            version: version.to_owned(),
            enabled,
            installed_at: installed_at.to_owned(),
        },
    });
    entries.sort_by(|left, right| locale_compare(&left.name, &right.name));
    SkillStoreIndex {
        schema: INDEX_SCHEMA.into(),
        entries,
    }
}

fn retained_publication_names(family_root: &Path) -> Result<Vec<String>, SkillStoreError> {
    let entries = match fs::read_dir(family_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(SkillStoreError::new(
                SkillStoreErrorCode::Io,
                error.to_string(),
            ));
        }
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(STAGING_DIR_PREFIX) {
            names.push(name);
        }
    }
    Ok(names)
}

fn provenance_matches_inspection(
    provenance: &SkillProvenance,
    inspected: &InspectedSkillBundle,
    actual_inventory: &[SkillBundleFile],
) -> bool {
    if provenance.name != inspected.name
        || provenance.version != inspected.version
        || provenance.installed_at.is_empty()
        || provenance.content_sha256 != inspected.body_sha256
        || provenance.bundle_sha256 != inspected.bundle_sha256
        || compute_bundle_hash(actual_inventory) != inspected.bundle_sha256
    {
        return false;
    }
    let normalize = |inventory: &[SkillBundleFile]| -> Vec<String> {
        let mut sorted = inventory.to_vec();
        sorted.sort_by(|left, right| locale_compare(&left.path, &right.path));
        sorted
            .into_iter()
            .map(|file| format!("{}\0{}\0{}", file.path, file.sha256, file.bytes))
            .collect()
    };
    normalize(&provenance.file_inventory) == normalize(&inspected.files)
}

fn build_provenance(
    name: &str,
    version: &str,
    options: &InstallSnapshotOptions<'_>,
    inspected: &InspectedSkillBundle,
) -> SkillProvenance {
    let mut inventory = inspected.files.clone();
    inventory.sort_by(|left, right| locale_compare(&left.path, &right.path));
    SkillProvenance {
        schema: PROVENANCE_SCHEMA.into(),
        name: name.to_owned(),
        version: version.to_owned(),
        source_kind: options.source_kind,
        source_identity: options.source_identity.clone(),
        requested_ref: options.requested_ref.clone(),
        resolved_commit: options.resolved_commit.clone(),
        dirty_source: options.dirty_source.then_some(true),
        skill_root: options.skill_root.clone().unwrap_or_else(|| ".".to_owned()),
        content_sha256: inspected.body_sha256.clone(),
        bundle_sha256: inspected.bundle_sha256.clone(),
        file_inventory: inventory,
        installed_at: now_iso_timestamp(),
    }
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), SkillStoreError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| SkillStoreError::new(SkillStoreErrorCode::Io, error.to_string()))?;
    }
    let uuid = new_uuid()
        .map_err(|error| SkillStoreError::new(SkillStoreErrorCode::Io, error.to_string()))?;
    let staging = PathBuf::from(format!("{}.tmp-{uuid}", path.display()));
    let mut serialized = serde_json::to_string_pretty(value)
        .map_err(|error| SkillStoreError::new(SkillStoreErrorCode::Invalid, error.to_string()))?;
    serialized.push('\n');
    fs::write(&staging, serialized)
        .map_err(|error| SkillStoreError::new(SkillStoreErrorCode::Io, error.to_string()))?;
    if let Err(error) = fs::rename(&staging, path) {
        let _ = fs::remove_file(&staging);
        return Err(SkillStoreError::new(
            SkillStoreErrorCode::Io,
            error.to_string(),
        ));
    }
    Ok(())
}

fn with_index_lock<T>(
    store_root: &Path,
    critical: impl FnOnce() -> Result<T, SkillStoreError>,
) -> Result<T, SkillStoreError> {
    fs::create_dir_all(store_root)
        .map_err(|error| SkillStoreError::new(SkillStoreErrorCode::Io, error.to_string()))?;
    with_default_file_mutex(
        &store_root.join(INDEX_LOCK_FILE),
        "Skill Store index is locked by another process; retry later.",
        critical,
    )
}

fn update_active_index(
    store_root: &Path,
    mutate: impl FnOnce(SkillStoreIndex) -> Result<SkillStoreIndex, SkillStoreError>,
) -> Result<(), SkillStoreError> {
    with_index_lock(store_root, || {
        let current = read_index_file(store_root)?;
        let updated = mutate(current)?;
        write_index_file(store_root, &updated)
    })
}

fn read_index_file(store_root: &Path) -> Result<SkillStoreIndex, SkillStoreError> {
    let index_path = store_root.join(INDEX_FILE);
    let raw = match fs::read(&index_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(SkillStoreIndex {
                schema: INDEX_SCHEMA.into(),
                entries: Vec::new(),
            });
        }
        Err(error) => {
            return Err(SkillStoreError::new(
                SkillStoreErrorCode::Io,
                error.to_string(),
            ));
        }
    };
    parse_active_index(&raw)
}

fn write_index_file(store_root: &Path, index: &SkillStoreIndex) -> Result<(), SkillStoreError> {
    write_json_atomic(&store_root.join(INDEX_FILE), index)
}

fn parse_active_index(raw: &[u8]) -> Result<SkillStoreIndex, SkillStoreError> {
    let value: Value = serde_json::from_slice(raw).map_err(|error| {
        SkillStoreError::new(
            SkillStoreErrorCode::Invalid,
            format!("Skill Store index is not valid JSON: {error}"),
        )
    })?;
    let Some(obj) = value.as_object() else {
        return Err(SkillStoreError::new(
            SkillStoreErrorCode::Invalid,
            "Skill Store index must be a JSON object.",
        ));
    };
    if obj.get("schema").and_then(Value::as_str) != Some(INDEX_SCHEMA) {
        return Err(SkillStoreError::new(
            SkillStoreErrorCode::Invalid,
            "Skill Store index has an unsupported schema.",
        ));
    }
    let Some(entries_val) = obj.get("entries").and_then(Value::as_array) else {
        return Err(SkillStoreError::new(
            SkillStoreErrorCode::Invalid,
            "Skill Store index entries must be a list.",
        ));
    };
    let mut entries = Vec::with_capacity(entries_val.len());
    for entry in entries_val {
        let Some(entry_obj) = entry.as_object() else {
            return Err(SkillStoreError::new(
                SkillStoreErrorCode::Invalid,
                "Skill Store index entry must be an object.",
            ));
        };
        let Some(name) = entry_obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err(SkillStoreError::new(
                SkillStoreErrorCode::Invalid,
                "Skill Store index entry name must be a non-empty string.",
            ));
        };
        let Some(version) = entry_obj
            .get("version")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err(SkillStoreError::new(
                SkillStoreErrorCode::Invalid,
                "Skill Store index entry version must be a non-empty string.",
            ));
        };
        let Some(enabled) = entry_obj.get("enabled").and_then(Value::as_bool) else {
            return Err(SkillStoreError::new(
                SkillStoreErrorCode::Invalid,
                "Skill Store index entry enabled must be a boolean.",
            ));
        };
        let Some(installed_at) = entry_obj.get("installedAt").and_then(Value::as_str) else {
            return Err(SkillStoreError::new(
                SkillStoreErrorCode::Invalid,
                "Skill Store index entry installedAt must be a string.",
            ));
        };
        entries.push(SkillStoreIndexEntry {
            name: name.to_owned(),
            version: version.to_owned(),
            enabled,
            installed_at: installed_at.to_owned(),
        });
    }
    Ok(SkillStoreIndex {
        schema: INDEX_SCHEMA.into(),
        entries,
    })
}

fn parse_provenance(raw: &[u8]) -> Result<SkillProvenance, SkillStoreError> {
    let value: Value = serde_json::from_slice(raw).map_err(|error| {
        SkillStoreError::new(
            SkillStoreErrorCode::Invalid,
            format!("Skill provenance is not valid JSON: {error}"),
        )
    })?;
    let Some(obj) = value.as_object() else {
        return Err(SkillStoreError::new(
            SkillStoreErrorCode::Invalid,
            "Skill provenance must be a JSON object.",
        ));
    };
    if obj.get("schema").and_then(Value::as_str) != Some(PROVENANCE_SCHEMA) {
        return Err(SkillStoreError::new(
            SkillStoreErrorCode::Invalid,
            "Skill provenance has an unsupported schema.",
        ));
    }
    let name = require_str(obj, "name", "Skill provenance name must be a string.")?;
    let version = require_str(obj, "version", "Skill provenance version must be a string.")?;
    let source_kind = match obj.get("sourceKind").and_then(Value::as_str) {
        Some("local-directory") => SkillSourceKind::LocalDirectory,
        Some("local-git") => SkillSourceKind::LocalGit,
        Some("github") => SkillSourceKind::Github,
        _ => {
            return Err(SkillStoreError::new(
                SkillStoreErrorCode::Invalid,
                "Skill provenance sourceKind is invalid.",
            ));
        }
    };
    let skill_root = require_str(
        obj,
        "skillRoot",
        "Skill provenance skillRoot must be a string.",
    )?;
    let content_sha256 = require_str(
        obj,
        "contentSha256",
        "Skill provenance contentSha256 must be a string.",
    )?;
    let bundle_sha256 = require_str(
        obj,
        "bundleSha256",
        "Skill provenance bundleSha256 must be a string.",
    )?;
    let Some(inv_arr) = obj.get("fileInventory").and_then(Value::as_array) else {
        return Err(SkillStoreError::new(
            SkillStoreErrorCode::Invalid,
            "Skill provenance fileInventory must be a list.",
        ));
    };
    let mut file_inventory = Vec::with_capacity(inv_arr.len());
    for item in inv_arr {
        let Some(entry) = item.as_object() else {
            return Err(SkillStoreError::new(
                SkillStoreErrorCode::Invalid,
                "Skill provenance inventory entry must be an object.",
            ));
        };
        let (Some(path), Some(sha256), Some(bytes)) = (
            entry.get("path").and_then(Value::as_str),
            entry.get("sha256").and_then(Value::as_str),
            entry.get("bytes").and_then(Value::as_u64),
        ) else {
            return Err(SkillStoreError::new(
                SkillStoreErrorCode::Invalid,
                "Skill provenance inventory entry is malformed.",
            ));
        };
        file_inventory.push(SkillBundleFile {
            path: path.to_owned(),
            sha256: sha256.to_owned(),
            bytes,
        });
    }
    Ok(SkillProvenance {
        schema: PROVENANCE_SCHEMA.into(),
        name: name.to_owned(),
        version: version.to_owned(),
        source_kind,
        source_identity: obj
            .get("sourceIdentity")
            .and_then(Value::as_str)
            .map(str::to_owned),
        requested_ref: obj
            .get("requestedRef")
            .and_then(Value::as_str)
            .map(str::to_owned),
        resolved_commit: obj
            .get("resolvedCommit")
            .and_then(Value::as_str)
            .map(str::to_owned),
        dirty_source: (obj.get("dirtySource").and_then(Value::as_bool) == Some(true))
            .then_some(true),
        skill_root: skill_root.to_owned(),
        content_sha256: content_sha256.to_owned(),
        bundle_sha256: bundle_sha256.to_owned(),
        file_inventory,
        installed_at: obj
            .get("installedAt")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    })
}

fn require_str<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
    message: &str,
) -> Result<&'a str, SkillStoreError> {
    obj.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| SkillStoreError::new(SkillStoreErrorCode::Invalid, message))
}

fn path_exists(path: &Path) -> Result<bool, SkillStoreError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(SkillStoreError::new(
            SkillStoreErrorCode::Io,
            error.to_string(),
        )),
    }
}

fn assert_store_segment(label: &str, kind: &str) -> Result<(), SkillStoreError> {
    if label.is_empty() || label.contains('\0') {
        return Err(SkillStoreError::new(
            SkillStoreErrorCode::Invalid,
            format!("Skill Store {kind} is required."),
        ));
    }
    if label == "." || label == ".." || label.contains('/') || label.contains('\\') {
        return Err(SkillStoreError::new(
            SkillStoreErrorCode::Invalid,
            format!("Skill Store {kind} must be a single path segment: {label}."),
        ));
    }
    Ok(())
}

fn now_iso_timestamp() -> String {
    DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true)
}
