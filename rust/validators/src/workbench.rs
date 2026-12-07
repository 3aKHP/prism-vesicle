use std::{cmp::Ordering, path::Path};

use chrono::SecondsFormat;
use icu_collator::{Collator, CollatorBorrowed};
use serde::Serialize;
use serde_json::json;
use vesicle_harness::AssetStack;
use vesicle_tools::{
    guarded_fs::{Directory, Kind},
    roots::{ARTIFACT_ROOTS, artifact_root_index, is_writable_project_path},
};

use crate::{ValidationOutcome, structure::trim, validate_content};

pub const ARTIFACT_VALIDATOR_NAMES: [&str; 2] = ["character-card", "scenario-card"];

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactEntry {
    pub path: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize)]
pub struct PreviewContent {
    pub preview: String,
    pub truncated: bool,
}

#[derive(Debug, Serialize)]
pub struct ArtifactPreview {
    #[serde(flatten)]
    pub artifact: ArtifactEntry,
    #[serde(flatten)]
    pub content: PreviewContent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validation: Option<ValidationOutcome>,
}

pub fn scan_artifacts(project: &Path) -> Vec<ArtifactEntry> {
    let Ok(project) = project
        .canonicalize()
        .and_then(|root| Directory::open(&root))
    else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    let collator =
        Collator::try_new(Default::default(), Default::default()).expect("bundled collation data");
    for root in ARTIFACT_ROOTS {
        if let Ok(dir) = project.child(root) {
            scan_directory(&dir, root, &collator, &mut entries);
        }
    }
    entries
}

fn scan_directory(
    dir: &Directory,
    prefix: &str,
    collator: &CollatorBorrowed<'_>,
    entries: &mut Vec<ArtifactEntry>,
) {
    const LIMIT: usize = 12;
    let Ok(mut names) = dir.names() else { return };
    names.sort_by(|left, right| collator.compare(left, right));
    for name in names {
        let path = format!("{prefix}/{name}");
        if !artifact_path(&path) {
            continue;
        }
        let Ok(Some(info)) = dir.info(&name) else {
            continue;
        };
        match info.kind {
            Kind::Directory => {
                if let Ok(child) = dir.child(&name) {
                    scan_directory(&child, &path, collator, entries);
                }
            }
            Kind::File => {
                let candidate = entry(path, &info);
                let index = entries.partition_point(|existing| {
                    compare_artifacts(collator, existing, &candidate).is_le()
                });
                if index < LIMIT {
                    if entries.len() == LIMIT {
                        entries.pop();
                    }
                    entries.insert(index, candidate);
                }
            }
            _ => {}
        }
    }
}

pub fn sort_artifacts(entries: &mut [ArtifactEntry]) {
    let collator =
        Collator::try_new(Default::default(), Default::default()).expect("bundled collation data");
    entries.sort_by(|left, right| compare_artifacts(&collator, left, right));
}

fn compare_artifacts(
    collator: &CollatorBorrowed<'_>,
    left: &ArtifactEntry,
    right: &ArtifactEntry,
) -> Ordering {
    artifact_root_index(&left.path)
        .cmp(&artifact_root_index(&right.path))
        .then_with(|| right.updated_at.cmp(&left.updated_at))
        .then_with(|| collator.compare(&left.path, &right.path))
}

pub fn artifact_entry(project: &Path, path: &str) -> Result<ArtifactEntry, String> {
    if !artifact_path(path) {
        return Err("Path must identify an artifact in a workbench root.".into());
    }
    let mut dir = Directory::open(&project.canonicalize().map_err(|err| err.to_string())?)
        .map_err(|err| err.to_string())?;
    let (parent, name) = path
        .rsplit_once('/')
        .ok_or("Artifact path must include a file name.")?;
    for segment in parent.split('/') {
        dir = dir.child(segment).map_err(|err| err.to_string())?;
    }
    let info = dir
        .info(name)
        .map_err(|err| err.to_string())?
        .filter(|info| info.kind == Kind::File)
        .ok_or("Artifact must be a regular file.")?;
    Ok(entry(path.into(), &info))
}

fn artifact_path(path: &str) -> bool {
    artifact_root_index(path) < ARTIFACT_ROOTS.len()
        && is_writable_project_path(path)
        && !path.split('/').any(|part| part == ".gitkeep")
}

fn entry(path: String, info: &vesicle_tools::guarded_fs::EntryInfo) -> ArtifactEntry {
    ArtifactEntry {
        path,
        updated_at: info.modified().to_rfc3339_opts(SecondsFormat::Millis, true),
    }
}

pub fn load_artifact_preview(
    project: &Path,
    assets: &AssetStack<'_>,
    artifact: ArtifactEntry,
    validate: bool,
) -> Result<ArtifactPreview, String> {
    if !artifact_path(&artifact.path) {
        return Err("Path must identify an artifact in a workbench root.".into());
    }
    let result = vesicle_tools::execute(
        project,
        assets,
        "read_file",
        &json!({"path": artifact.path}).to_string(),
        None,
    );
    if !result.ok {
        return Err(result.result);
    }
    let validation = if validate {
        validate_content(&ARTIFACT_VALIDATOR_NAMES, &result.result)?
    } else {
        None
    };
    Ok(ArtifactPreview {
        artifact,
        content: preview_artifact_content(&result.result),
        validation,
    })
}

pub fn preview_artifact_content(content: &str) -> PreviewContent {
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines = normalized.split('\n');
    let line_bounded = lines.by_ref().take(80).collect::<Vec<_>>().join("\n");
    let mut units = line_bounded.encode_utf16();
    let preview = String::from_utf16_lossy(&units.by_ref().take(6000).collect::<Vec<_>>());
    let truncated = lines.next().is_some() || units.next().is_some();
    PreviewContent {
        preview: if trim(&preview).is_empty() {
            "(empty)".into()
        } else {
            preview
        },
        truncated,
    }
}

pub fn build_artifact_revision_prompt(artifact: &ArtifactEntry, notes: &str) -> String {
    format!(
        "Read and revise the artifact at {} using the following user feedback. Save the revised artifact at the same path.\n\n{}",
        artifact.path,
        trim(notes)
    )
}
