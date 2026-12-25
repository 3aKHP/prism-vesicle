use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use vesicle_permissions::new_uuid;

use crate::{
    bundle::{
        InspectedSkillBundle, SkillBundleErrorCode, inspect_skill_bundle, stage_skill_bundle,
    },
    parser::is_valid_skill_name,
    paths::is_symlink_or_reparse,
    store::{
        InstallSnapshotOptions, SkillSourceKind, SkillStoreErrorCode, install_snapshot_create_only,
    },
};

pub const SKILL_DRAFT_SCHEMA: &str = "vesicle.skill-draft/v1";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SkillDraftTarget {
    Project,
    Installed,
}

impl SkillDraftTarget {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Installed => "installed",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SkillDraftErrorCode {
    InvalidArguments,
    InvalidDraftPath,
    DraftUnavailable,
    BundleInvalid,
    ValidationFailed,
    TargetExists,
    StagingFailed,
    PublicationFailed,
}

impl SkillDraftErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArguments => "invalid-arguments",
            Self::InvalidDraftPath => "invalid-draft-path",
            Self::DraftUnavailable => "draft-unavailable",
            Self::BundleInvalid => "bundle-invalid",
            Self::ValidationFailed => "validation-failed",
            Self::TargetExists => "target-exists",
            Self::StagingFailed => "staging-failed",
            Self::PublicationFailed => "publication-failed",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DraftDiagnostic {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct SkillDraftError {
    pub code: SkillDraftErrorCode,
    pub message: String,
    pub diagnostics: Vec<DraftDiagnostic>,
}

impl SkillDraftError {
    pub fn new(
        code: SkillDraftErrorCode,
        message: impl Into<String>,
        diagnostics: Vec<DraftDiagnostic>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            diagnostics,
        }
    }
}

impl fmt::Display for SkillDraftError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SkillDraftError {}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillDraftInspection {
    pub ok: bool,
    pub name: String,
    pub source: String,
    pub bundle_sha256: String,
    pub version: String,
    pub file_count: usize,
    pub diagnostics: Vec<DraftDiagnostic>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillDraftPublication {
    pub schema: &'static str,
    pub operation: &'static str,
    pub ok: bool,
    pub name: String,
    pub source: String,
    pub target: SkillDraftTarget,
    pub destination: String,
    pub bundle_sha256: String,
    pub version: String,
    pub file_count: usize,
    pub draft_retained: bool,
    pub current_session_catalog_changed: bool,
    pub catalog_refresh: &'static str,
}

struct ResolvedDraft {
    source: String,
    draft_root: PathBuf,
    project_root: PathBuf,
}

/// Inspect one draft directory under `tmp/skillify/<name>`.
pub fn inspect_skill_draft(
    project_root: &Path,
    input: &str,
) -> Result<SkillDraftInspection, SkillDraftError> {
    let resolved = resolve_draft(project_root, input)?;
    let inspected = inspect_draft_bundle(&resolved)?;
    Ok(SkillDraftInspection {
        ok: true,
        name: inspected.name,
        source: resolved.source,
        bundle_sha256: inspected.bundle_sha256,
        version: inspected.version,
        file_count: inspected.files.len(),
        diagnostics: inspected
            .diagnostics
            .into_iter()
            .map(|d| DraftDiagnostic {
                code: d.kind.as_str().to_owned(),
                message: d.message,
            })
            .collect(),
    })
}

/// Publish one validated draft create-only to `project` or `installed`.
pub fn publish_skill_draft(
    project_root: &Path,
    user_config_dir: &Path,
    input: &str,
    target: SkillDraftTarget,
) -> Result<SkillDraftPublication, SkillDraftError> {
    let resolved = resolve_draft(project_root, input)?;
    let inspected = inspect_draft_bundle(&resolved)?;

    match target {
        SkillDraftTarget::Installed => {
            let install_opts = InstallSnapshotOptions {
                source_directory: &resolved.draft_root,
                version: None,
                source_kind: SkillSourceKind::LocalDirectory,
                source_identity: Some(resolved.source.clone()),
                requested_ref: None,
                resolved_commit: None,
                dirty_source: false,
                skill_root: Some(resolved.source.clone()),
                enabled: true,
            };
            let provenance =
                install_snapshot_create_only(user_config_dir, &install_opts).map_err(|error| {
                    if error.code == SkillStoreErrorCode::TargetExists {
                        SkillDraftError::new(
                            SkillDraftErrorCode::TargetExists,
                            error.message,
                            Vec::new(),
                        )
                    } else {
                        SkillDraftError::new(
                            SkillDraftErrorCode::PublicationFailed,
                            "Installed Skill publication failed unexpectedly.",
                            Vec::new(),
                        )
                    }
                })?;
            Ok(SkillDraftPublication {
                schema: SKILL_DRAFT_SCHEMA,
                operation: "publish",
                ok: true,
                destination: format!("installed:{}@{}", provenance.name, provenance.version),
                name: provenance.name,
                source: resolved.source,
                target,
                bundle_sha256: provenance.bundle_sha256,
                version: provenance.version,
                file_count: provenance.file_inventory.len(),
                draft_retained: true,
                current_session_catalog_changed: false,
                catalog_refresh: "new-session-required",
            })
        }
        SkillDraftTarget::Project => {
            let destination = publish_project(&resolved, &inspected)?;
            Ok(SkillDraftPublication {
                schema: SKILL_DRAFT_SCHEMA,
                operation: "publish",
                ok: true,
                name: inspected.name,
                source: resolved.source,
                target,
                destination,
                bundle_sha256: inspected.bundle_sha256,
                version: inspected.version,
                file_count: inspected.files.len(),
                draft_retained: true,
                current_session_catalog_changed: false,
                catalog_refresh: "new-session-required",
            })
        }
    }
}

fn resolve_draft(project_root: &Path, input: &str) -> Result<ResolvedDraft, SkillDraftError> {
    let name = parse_draft_input(input)?;
    let project_info = fs::symlink_metadata(project_root).map_err(|_| {
        SkillDraftError::new(
            SkillDraftErrorCode::DraftUnavailable,
            "Project root must be an accessible real directory.",
            Vec::new(),
        )
    })?;
    if is_symlink_or_reparse(&project_info) || !project_info.is_dir() {
        return Err(SkillDraftError::new(
            SkillDraftErrorCode::DraftUnavailable,
            "Project root must be an accessible real directory.",
            Vec::new(),
        ));
    }
    let project_real = fs::canonicalize(project_root).map_err(|_| {
        SkillDraftError::new(
            SkillDraftErrorCode::DraftUnavailable,
            "Project root is not accessible.",
            Vec::new(),
        )
    })?;

    let mut current = project_root.to_path_buf();
    for segment in ["tmp", "skillify", name.as_str()] {
        current.push(segment);
        let info = fs::symlink_metadata(&current).map_err(|_| {
            SkillDraftError::new(
                SkillDraftErrorCode::DraftUnavailable,
                format!("Draft path component is missing or inaccessible: {segment}."),
                Vec::new(),
            )
        })?;
        if is_symlink_or_reparse(&info) {
            return Err(SkillDraftError::new(
                SkillDraftErrorCode::InvalidDraftPath,
                format!(
                    "Draft path component \"{segment}\" is a symbolic link; symbolic links are not permitted in the draft path."
                ),
                Vec::new(),
            ));
        }
        if !info.is_dir() {
            return Err(SkillDraftError::new(
                SkillDraftErrorCode::DraftUnavailable,
                format!("Draft path component \"{segment}\" is not a directory."),
                Vec::new(),
            ));
        }
        let resolved = fs::canonicalize(&current).map_err(|_| {
            SkillDraftError::new(
                SkillDraftErrorCode::InvalidDraftPath,
                format!("Draft path component \"{segment}\" escapes the project root."),
                Vec::new(),
            )
        })?;
        if !resolved.starts_with(&project_real) {
            return Err(SkillDraftError::new(
                SkillDraftErrorCode::InvalidDraftPath,
                format!("Draft path component \"{segment}\" escapes the project root."),
                Vec::new(),
            ));
        }
    }

    Ok(ResolvedDraft {
        source: input.to_owned(),
        draft_root: project_real.join("tmp").join("skillify").join(&name),
        project_root: project_real,
    })
}

fn parse_draft_input(input: &str) -> Result<String, SkillDraftError> {
    if input.is_empty() || input.contains('\0') {
        return Err(SkillDraftError::new(
            SkillDraftErrorCode::InvalidDraftPath,
            "Draft directory is required.",
            Vec::new(),
        ));
    }
    if input.contains('\\') {
        return Err(SkillDraftError::new(
            SkillDraftErrorCode::InvalidDraftPath,
            format!("Draft path must use forward slashes: {input}."),
            Vec::new(),
        ));
    }
    if input.starts_with('/') {
        return Err(SkillDraftError::new(
            SkillDraftErrorCode::InvalidDraftPath,
            format!("Draft path must be project-relative, not absolute: {input}."),
            Vec::new(),
        ));
    }
    let segments: Vec<&str> = input.split('/').collect();
    if segments.len() != 3 || segments[0] != "tmp" || segments[1] != "skillify" {
        return Err(SkillDraftError::new(
            SkillDraftErrorCode::InvalidDraftPath,
            format!("Draft path must be exactly tmp/skillify/<name>: {input}."),
            Vec::new(),
        ));
    }
    let name = segments[2];
    if name.is_empty() || matches!(name, "." | "..") || name.contains('\0') {
        return Err(SkillDraftError::new(
            SkillDraftErrorCode::InvalidDraftPath,
            format!("Draft name segment is invalid: \"{name}\"."),
            Vec::new(),
        ));
    }
    if !is_valid_skill_name(name) {
        return Err(SkillDraftError::new(
            SkillDraftErrorCode::InvalidDraftPath,
            format!(
                "Draft name \"{name}\" must be lowercase alphanumeric segments joined by single hyphens."
            ),
            Vec::new(),
        ));
    }
    Ok(name.to_owned())
}

fn inspect_draft_bundle(resolved: &ResolvedDraft) -> Result<InspectedSkillBundle, SkillDraftError> {
    inspect_skill_bundle(&resolved.draft_root).map_err(|error| {
        let code = match error.code {
            SkillBundleErrorCode::BundleUnavailable => SkillDraftErrorCode::DraftUnavailable,
            SkillBundleErrorCode::BundleInvalid => SkillDraftErrorCode::BundleInvalid,
        };
        let diagnostics = error
            .diagnostics
            .into_iter()
            .map(|d| DraftDiagnostic {
                code: d.kind.as_str().to_owned(),
                message: d.message,
            })
            .collect();
        SkillDraftError::new(code, error.message, diagnostics)
    })
}

fn publish_project(
    resolved: &ResolvedDraft,
    inspected: &InspectedSkillBundle,
) -> Result<String, SkillDraftError> {
    let agents_path = resolved.project_root.join(".agents");
    let skills_path = agents_path.join("skills");
    let destination = skills_path.join(&inspected.name);

    ensure_publication_parent(&agents_path, ".agents")?;
    assert_publication_parents(&resolved.project_root, &[&agents_path])?;
    ensure_publication_parent(&skills_path, ".agents/skills")?;
    assert_publication_parents(&resolved.project_root, &[&agents_path, &skills_path])?;

    if fs::symlink_metadata(&destination).is_ok() {
        return Err(SkillDraftError::new(
            SkillDraftErrorCode::TargetExists,
            format!(
                "Destination .agents/skills/{} already exists; create-only publication does not overwrite or upgrade.",
                inspected.name
            ),
            Vec::new(),
        ));
    }

    let uuid = new_uuid().map_err(|error| {
        SkillDraftError::new(
            SkillDraftErrorCode::StagingFailed,
            error.to_string(),
            Vec::new(),
        )
    })?;
    let staging = skills_path.join(format!(".staging-{}-{uuid}", inspected.name));
    let result = (|| -> Result<(), SkillDraftError> {
        stage_skill_bundle(&resolved.draft_root, &staging, inspected).map_err(|error| {
            SkillDraftError::new(
                SkillDraftErrorCode::StagingFailed,
                error.message,
                Vec::new(),
            )
        })?;
        assert_publication_parents(&resolved.project_root, &[&agents_path, &skills_path])?;
        if let Err(error) = fs::rename(&staging, &destination) {
            if fs::symlink_metadata(&destination).is_ok() {
                return Err(SkillDraftError::new(
                    SkillDraftErrorCode::TargetExists,
                    format!(
                        "Destination .agents/skills/{} was created concurrently; create-only publication does not overwrite.",
                        inspected.name
                    ),
                    Vec::new(),
                ));
            }
            return Err(SkillDraftError::new(
                SkillDraftErrorCode::StagingFailed,
                error.to_string(),
                Vec::new(),
            ));
        }
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }

    Ok(format!(".agents/skills/{}", inspected.name))
}

fn ensure_publication_parent(path: &Path, label: &str) -> Result<(), SkillDraftError> {
    if fs::symlink_metadata(path).is_err() {
        match fs::create_dir(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => {
                return Err(SkillDraftError::new(
                    SkillDraftErrorCode::StagingFailed,
                    format!("{label} could not be created."),
                    Vec::new(),
                ));
            }
        }
    }
    let current = fs::symlink_metadata(path).map_err(|_| {
        SkillDraftError::new(
            SkillDraftErrorCode::StagingFailed,
            format!("{label} could not be created."),
            Vec::new(),
        )
    })?;
    if is_symlink_or_reparse(&current) {
        return Err(SkillDraftError::new(
            SkillDraftErrorCode::StagingFailed,
            format!(
                "{label} is a symbolic link; refusing to publish through a linked target parent."
            ),
            Vec::new(),
        ));
    }
    if !current.is_dir() {
        return Err(SkillDraftError::new(
            SkillDraftErrorCode::StagingFailed,
            format!("{label} exists as a non-directory; refusing to publish."),
            Vec::new(),
        ));
    }
    Ok(())
}

fn assert_publication_parents(
    project_root: &Path,
    parents: &[&Path],
) -> Result<(), SkillDraftError> {
    let mut expected_parent = project_root.to_path_buf();
    for path in parents {
        let info = fs::symlink_metadata(path).map_err(|_| {
            SkillDraftError::new(
                SkillDraftErrorCode::StagingFailed,
                "Publication parent changed or became linked during publication.",
                Vec::new(),
            )
        })?;
        if is_symlink_or_reparse(&info) || !info.is_dir() {
            return Err(SkillDraftError::new(
                SkillDraftErrorCode::StagingFailed,
                "Publication parent changed or became linked during publication.",
                Vec::new(),
            ));
        }
        let resolved = fs::canonicalize(path).map_err(|_| {
            SkillDraftError::new(
                SkillDraftErrorCode::StagingFailed,
                "Publication parent changed or became linked during publication.",
                Vec::new(),
            )
        })?;
        if !resolved.starts_with(&expected_parent) || resolved == expected_parent {
            return Err(SkillDraftError::new(
                SkillDraftErrorCode::StagingFailed,
                "Publication parent changed or became linked during publication.",
                Vec::new(),
            ));
        }
        expected_parent = resolved;
    }
    Ok(())
}
