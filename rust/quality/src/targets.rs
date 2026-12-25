use std::{collections::BTreeSet, io::Read, path::Path};

use serde_json::Value;
use vesicle_tools::{
    guarded_fs::{Directory, Kind, valid_native_component},
    roots::{MODEL_WRITABLE_ROOTS, is_scratch_project_path},
};

use crate::types::{
    DurableQualityArtifactTarget, QualityArtifactOperation, QualityArtifactReadResult,
    QualityArtifactTarget, QualityCandidateType, QualityTargetWarningReason, is_sha256_hex,
    sha256_hex,
};

pub const MAX_QUALITY_ARTIFACT_BYTES: usize = 1024 * 1024;

pub fn quality_candidate_type_for_producer(producer: &str) -> Option<QualityCandidateType> {
    match producer {
        "runtime" => Some(QualityCandidateType::RuntimeProse),
        "stage" => Some(QualityCandidateType::StageProse),
        "dyad" => Some(QualityCandidateType::DyadCharacterResponse),
        "weaver" | "scene-writer" => Some(QualityCandidateType::SceneProse),
        "weaver-orch" => Some(QualityCandidateType::OrchestratorAuthoredProse),
        _ => None,
    }
}

pub fn quality_artifact_target_from_event(
    producer: &str,
    call_id: &str,
    ok: bool,
    file_event: Option<&Value>,
) -> Option<QualityArtifactTarget> {
    if !ok {
        return None;
    }
    let candidate_type = quality_candidate_type_for_producer(producer)?;
    let event = file_event?;
    if event["kind"] != "file_operation" || event["changed"] != true {
        return None;
    }
    let operation = QualityArtifactOperation::parse(event["operation"].as_str()?)?;
    let path = event["path"].as_str()?;
    let bytes = event["bytes"]
        .as_u64()
        .and_then(|b| usize::try_from(b).ok())?;
    let sha256 = event["sha256"].as_str()?;
    if !is_sha256_hex(sha256)
        || is_scratch_project_path(path)
        || !target_applies_to_producer(producer, path)
    {
        return None;
    }
    Some(QualityArtifactTarget {
        id: format!("artifact:{path}"),
        kind: "artifact-post-image".into(),
        candidate_type,
        path: path.to_owned(),
        operation,
        mutation_call_ids: vec![call_id.to_owned()],
        post_image_hash: sha256.to_owned(),
        bytes,
        rejected_hashes: BTreeSet::new(),
    })
}

pub fn upsert_quality_artifact_target(
    targets: &mut Vec<QualityArtifactTarget>,
    next: QualityArtifactTarget,
) {
    if let Some(previous) = targets.iter_mut().find(|t| t.path == next.path) {
        let mut call_ids = previous.mutation_call_ids.clone();
        for id in next.mutation_call_ids {
            if !call_ids.contains(&id) {
                call_ids.push(id);
            }
        }
        let rejected = previous.rejected_hashes.clone();
        *previous = QualityArtifactTarget {
            mutation_call_ids: call_ids,
            rejected_hashes: rejected,
            ..next
        };
    } else {
        targets.push(next);
    }
}

pub fn durable_quality_targets(
    targets: &[QualityArtifactTarget],
) -> Vec<DurableQualityArtifactTarget> {
    targets
        .iter()
        .map(|target| DurableQualityArtifactTarget {
            id: target.id.clone(),
            kind: target.kind.clone(),
            candidate_type: target.candidate_type,
            path: target.path.clone(),
            operation: target.operation,
            mutation_call_ids: target.mutation_call_ids.clone(),
            post_image_hash: target.post_image_hash.clone(),
            bytes: target.bytes,
            rejected_hashes: target.rejected_hashes.iter().cloned().collect(),
        })
        .collect()
}

pub fn hydrate_quality_targets(
    targets: &[DurableQualityArtifactTarget],
) -> Vec<QualityArtifactTarget> {
    targets
        .iter()
        .map(|target| QualityArtifactTarget {
            id: target.id.clone(),
            kind: target.kind.clone(),
            candidate_type: target.candidate_type,
            path: target.path.clone(),
            operation: target.operation,
            mutation_call_ids: target.mutation_call_ids.clone(),
            post_image_hash: target.post_image_hash.clone(),
            bytes: target.bytes,
            rejected_hashes: target.rejected_hashes.iter().cloned().collect(),
        })
        .collect()
}

pub fn is_quality_artifact_mutation_call(name: &str, arguments: &str, producer: &str) -> bool {
    if !matches!(
        name,
        "create_file" | "write_file" | "replace_in_file" | "append_file"
    ) || producer == "weaver-orch"
    {
        return false;
    }
    let path = serde_json::from_str::<Value>(arguments)
        .ok()
        .and_then(|v| v["path"].as_str().map(|s| s.replace('\\', "/")));
    if path.as_deref().is_some_and(is_scratch_project_path) {
        return false;
    }
    if producer != "weaver" && producer != "scene-writer" {
        return true;
    }
    path.as_deref()
        .is_some_and(|p| target_applies_to_producer(producer, p))
}

/// Read the real guarded UTF-8 post-image from disk for every artifact target.
/// Updates each target's normalized path, id, byte count, and SHA-256 from disk.
pub fn read_quality_artifact_targets(
    root_dir: &Path,
    targets: &mut [QualityArtifactTarget],
) -> Vec<QualityArtifactReadResult> {
    targets
        .iter_mut()
        .map(
            |target| match read_writable_project_text(root_dir, &target.path) {
                Ok(post_image) => {
                    target.path = post_image.path;
                    target.id = format!("artifact:{}", target.path);
                    target.post_image_hash = post_image.sha256;
                    target.bytes = post_image.bytes;
                    if post_image.bytes > MAX_QUALITY_ARTIFACT_BYTES {
                        QualityArtifactReadResult {
                            target: target.clone(),
                            content: None,
                            warning_reason: Some(QualityTargetWarningReason::TargetOversize),
                        }
                    } else {
                        QualityArtifactReadResult {
                            target: target.clone(),
                            content: Some(post_image.content),
                            warning_reason: None,
                        }
                    }
                }
                Err(_) => QualityArtifactReadResult {
                    target: target.clone(),
                    content: None,
                    warning_reason: Some(QualityTargetWarningReason::TargetUnreadable),
                },
            },
        )
        .collect()
}

struct PostImage {
    path: String,
    content: String,
    bytes: usize,
    sha256: String,
}

fn read_writable_project_text(root_dir: &Path, requested: &str) -> Result<PostImage, &'static str> {
    let logical = normalize_writable_path(requested)?;
    let project = root_dir.canonicalize().map_err(|_| "unreadable")?;
    let mut dir = Directory::open(&project).map_err(|_| "unreadable")?;
    let (parents, name) = logical.rsplit_once('/').ok_or("unreadable")?;
    for part in parents.split('/').filter(|p| !p.is_empty()) {
        match dir.info(part).map_err(|_| "unreadable")? {
            Some(info) if info.kind == Kind::Directory => {
                dir = dir.child(part).map_err(|_| "unreadable")?;
            }
            _ => return Err("unreadable"),
        }
    }
    match dir.info(name).map_err(|_| "unreadable")? {
        Some(info) if info.kind == Kind::File => {}
        _ => return Err("unreadable"),
    }
    let mut file = dir.read_regular(name).map_err(|_| "unreadable")?;
    let mut bytes = Vec::new();
    // Read up to MAX + 1 bytes so oversize files are detected without unbounded allocation.
    let limit = (MAX_QUALITY_ARTIFACT_BYTES + 1) as u64;
    let total_meta_bytes = file.metadata().ok().map(|m| m.len());
    (&mut file)
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|_| "unreadable")?;
    if bytes.len() > MAX_QUALITY_ARTIFACT_BYTES {
        // Compute exact hash only for readable files within limit; oversize files
        // still preserve their actual size so the caller classifies them as oversize.
        let reported_bytes = total_meta_bytes
            .and_then(|m| usize::try_from(m).ok())
            .unwrap_or(bytes.len())
            .max(bytes.len());
        return Ok(PostImage {
            path: logical,
            content: String::new(),
            bytes: reported_bytes,
            sha256: sha256_hex(&bytes),
        });
    }
    if bytes.contains(&0) {
        return Err("non_utf8");
    }
    let content = String::from_utf8(bytes).map_err(|_| "non_utf8")?;
    let sha256 = sha256_hex(content.as_bytes());
    let len = content.len();
    Ok(PostImage {
        path: logical,
        content,
        bytes: len,
        sha256,
    })
}

fn normalize_writable_path(requested: &str) -> Result<String, &'static str> {
    if requested.is_empty() || requested.contains('\0') {
        return Err("invalid_path");
    }
    let slash = requested.replace('\\', "/");
    if slash.starts_with('/')
        || (slash
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
            && slash.as_bytes().get(1) == Some(&b':'))
    {
        return Err("absolute_path");
    }
    let mut parts = Vec::new();
    for part in slash.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err("escape");
                }
            }
            _ if !valid_native_component(part) => return Err("unsafe"),
            _ => parts.push(part),
        }
    }
    let first = parts.first().copied().unwrap_or_default();
    if parts.len() < 2 || !MODEL_WRITABLE_ROOTS.contains(&first) {
        return Err("disallowed_root");
    }
    Ok(parts.join("/"))
}

fn target_applies_to_producer(producer: &str, path: &str) -> bool {
    if producer == "weaver-orch" {
        return false;
    }
    if producer != "weaver" && producer != "scene-writer" {
        return true;
    }
    is_scene_file_path(path)
}

pub(crate) fn is_scene_file_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let lower = name.to_ascii_lowercase();
    let Some(stem) = lower
        .strip_prefix("scene_")
        .and_then(|s| s.strip_suffix(".md"))
    else {
        return false;
    };
    !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit())
}
