use std::{fmt, fs, path::Path};

use serde::{Deserialize, Serialize};

use crate::{
    loader::SKILL_FILE_NAME,
    parser::{parse_skill_markdown, sha256_hex},
    paths::{
        enumerate_skill_bundle, io_error_code, is_symlink_or_reparse, join_relative, locale_compare,
    },
    types::{ParseSkillResult, SkillDiagnostic, SkillDiagnosticKind},
};

const UTF8_BOM: [u8; 3] = [0xef, 0xbb, 0xbf];

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SkillBundleFile {
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InspectedSkillBundle {
    pub name: String,
    pub body_sha256: String,
    pub bundle_sha256: String,
    pub version: String,
    pub files: Vec<SkillBundleFile>,
    pub diagnostics: Vec<SkillDiagnostic>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkillBundleErrorCode {
    BundleUnavailable,
    BundleInvalid,
}

impl SkillBundleErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BundleUnavailable => "bundle-unavailable",
            Self::BundleInvalid => "bundle-invalid",
        }
    }
}

#[derive(Clone, Debug)]
pub struct SkillBundleError {
    pub code: SkillBundleErrorCode,
    pub diagnostics: Vec<SkillDiagnostic>,
    pub message: String,
}

impl SkillBundleError {
    pub fn new(
        code: SkillBundleErrorCode,
        diagnostics: Vec<SkillDiagnostic>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code,
            diagnostics,
            message: message.into(),
        }
    }
}

impl fmt::Display for SkillBundleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SkillBundleError {}

/// Deterministic SHA-256 over a `localeCompare`-sorted `path\0sha256` inventory.
/// Byte-compatible with TypeScript `computeBundleHash`.
pub fn compute_bundle_hash(inventory: &[SkillBundleFile]) -> String {
    let mut sorted = inventory.to_vec();
    sorted.sort_by(|left, right| locale_compare(&left.path, &right.path));
    let payload = sorted
        .into_iter()
        .map(|file| format!("{}\0{}", file.path, file.sha256))
        .collect::<Vec<_>>()
        .join("\n");
    sha256_hex(payload.as_bytes())
}

/// Inspect one Skill source directory: validate real directory, parse `SKILL.md`,
/// enumerate complete bundle under path guards, reject blocking diagnostics, hash
/// every file, and derive content-addressed version `sha-<bundle[0..12]>`.
pub fn inspect_skill_bundle(
    source_directory: &Path,
) -> Result<InspectedSkillBundle, SkillBundleError> {
    let expected_name = source_directory
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default();

    let root_info = fs::symlink_metadata(source_directory).map_err(|error| {
        SkillBundleError::new(
            SkillBundleErrorCode::BundleUnavailable,
            Vec::new(),
            format!(
                "Cannot access skill source directory: {}",
                io_error_code(&error)
            ),
        )
    })?;
    if is_symlink_or_reparse(&root_info) || !root_info.is_dir() {
        return Err(SkillBundleError::new(
            SkillBundleErrorCode::BundleUnavailable,
            Vec::new(),
            "Skill source must be a real directory, not a file or symbolic link.",
        ));
    }

    let skill_file = source_directory.join(SKILL_FILE_NAME);
    let skill_meta = fs::symlink_metadata(&skill_file).map_err(|error| {
        SkillBundleError::new(
            SkillBundleErrorCode::BundleUnavailable,
            Vec::new(),
            format!("Cannot read {SKILL_FILE_NAME}: {}", io_error_code(&error)),
        )
    })?;
    if is_symlink_or_reparse(&skill_meta) || !skill_meta.is_file() {
        return Err(SkillBundleError::new(
            SkillBundleErrorCode::BundleInvalid,
            vec![SkillDiagnostic::new(
                SkillDiagnosticKind::NotARegularFile,
                format!("{SKILL_FILE_NAME} is not a regular file."),
            )],
            format!("{SKILL_FILE_NAME} is not a regular file."),
        ));
    }
    let raw = fs::read(&skill_file).map_err(|error| {
        SkillBundleError::new(
            SkillBundleErrorCode::BundleUnavailable,
            Vec::new(),
            format!("Cannot read {SKILL_FILE_NAME}: {}", io_error_code(&error)),
        )
    })?;
    let stripped = raw.strip_prefix(&UTF8_BOM).unwrap_or(&raw);
    let content = std::str::from_utf8(stripped).map_err(|_| {
        SkillBundleError::new(
            SkillBundleErrorCode::BundleUnavailable,
            Vec::new(),
            format!("{SKILL_FILE_NAME} is not valid UTF-8."),
        )
    })?;

    let parsed = match parse_skill_markdown(content, Some(expected_name)) {
        ParseSkillResult::Ok(parsed) => parsed,
        ParseSkillResult::Err { diagnostics } => {
            let summary = diagnostics
                .iter()
                .map(|diagnostic| diagnostic.message.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            return Err(SkillBundleError::new(
                SkillBundleErrorCode::BundleInvalid,
                diagnostics,
                format!("Skill \"{expected_name}\" failed validation: {summary}"),
            ));
        }
    };

    let bundle = enumerate_skill_bundle(source_directory, SKILL_FILE_NAME);
    let mut diagnostics = parsed.diagnostics;
    diagnostics.extend(bundle.diagnostics.iter().cloned());
    let blocking: Vec<&SkillDiagnostic> = bundle
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.kind != SkillDiagnosticKind::ResourceOversized)
        .collect();
    if !blocking.is_empty() {
        let summary = blocking
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        return Err(SkillBundleError::new(
            SkillBundleErrorCode::BundleInvalid,
            diagnostics,
            format!(
                "Skill \"{}\" cannot be stored: {summary}",
                parsed.metadata.name
            ),
        ));
    }

    let file_paths: Vec<String> = bundle.files.into_iter().map(|entry| entry.path).collect();
    let inventory = hash_files(source_directory, &file_paths)?;
    let bundle_sha256 = compute_bundle_hash(&inventory);
    let version = format!("sha-{}", &bundle_sha256[..12]);
    Ok(InspectedSkillBundle {
        name: parsed.metadata.name,
        body_sha256: parsed.body_sha256,
        bundle_sha256,
        version,
        files: inventory,
        diagnostics,
    })
}

/// Copy only the inspected inventory into `destination_directory` and re-hash
/// the staged tree to prove byte-exact fidelity.
pub fn stage_skill_bundle(
    source_directory: &Path,
    destination_directory: &Path,
    expected: &InspectedSkillBundle,
) -> Result<(), SkillBundleError> {
    copy_bundle_files(source_directory, destination_directory, &expected.files)?;
    let staged = hash_bundle_directory(destination_directory)?;
    if compute_bundle_hash(&staged) != expected.bundle_sha256 {
        return Err(SkillBundleError::new(
            SkillBundleErrorCode::BundleInvalid,
            Vec::new(),
            "Skill snapshot verification failed after staging; refusing to install.",
        ));
    }
    Ok(())
}

/// Enumerate and hash every file in a Skill bundle directory.
pub fn hash_bundle_directory(directory: &Path) -> Result<Vec<SkillBundleFile>, SkillBundleError> {
    let bundle = enumerate_skill_bundle(directory, SKILL_FILE_NAME);
    let paths: Vec<String> = bundle.files.into_iter().map(|entry| entry.path).collect();
    hash_files(directory, &paths)
}

fn hash_files(
    source_directory: &Path,
    paths: &[String],
) -> Result<Vec<SkillBundleFile>, SkillBundleError> {
    let mut inventory = Vec::with_capacity(paths.len());
    for rel_path in paths {
        let absolute_path = join_relative(source_directory, rel_path);
        let bytes = fs::read(&absolute_path).map_err(|error| {
            SkillBundleError::new(
                SkillBundleErrorCode::BundleUnavailable,
                Vec::new(),
                format!("Cannot read {rel_path}: {}", io_error_code(&error)),
            )
        })?;
        inventory.push(SkillBundleFile {
            path: rel_path.clone(),
            sha256: sha256_hex(&bytes),
            bytes: bytes.len() as u64,
        });
    }
    Ok(inventory)
}

fn copy_bundle_files(
    source_directory: &Path,
    destination_directory: &Path,
    inventory: &[SkillBundleFile],
) -> Result<(), SkillBundleError> {
    fs::create_dir_all(destination_directory).map_err(|error| {
        SkillBundleError::new(
            SkillBundleErrorCode::BundleUnavailable,
            Vec::new(),
            format!("Cannot create staging directory: {error}"),
        )
    })?;
    for file in inventory {
        let src = join_relative(source_directory, &file.path);
        let dst = join_relative(destination_directory, &file.path);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                SkillBundleError::new(
                    SkillBundleErrorCode::BundleUnavailable,
                    Vec::new(),
                    format!("Cannot create parent directory for {}: {error}", file.path),
                )
            })?;
        }
        fs::copy(&src, &dst).map_err(|error| {
            SkillBundleError::new(
                SkillBundleErrorCode::BundleUnavailable,
                Vec::new(),
                format!("Cannot copy {}: {error}", file.path),
            )
        })?;
    }
    Ok(())
}
