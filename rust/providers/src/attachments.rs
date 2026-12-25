//! Vision capability gate and content-addressed image attachment materialization.

use std::path::Path;

use serde_json::{Value, json};
use vesicle_attachments::materialize_message_images;
use vesicle_compact::VesicleMessage;

use crate::error::{ProviderError, ProviderErrorKind};

pub const NON_VISION_MODEL_ERROR: &str = "The selected model does not declare capabilities.vision: true; image attachments were not sent.";

#[derive(Clone, Debug)]
pub struct MaterializedImagePart {
    pub id: String,
    pub media_type: String,
    pub data: String,
    pub label_source: String,
    pub detail: Option<String>,
}

/// Prepare an in-memory copy of messages for provider serialization:
/// - Rejects image attachments if the selected model does not declare `capabilities.vision: true`.
/// - Materializes durable attachment references via `vesicle-attachments` when `data` is not
///   already populated, failing explicitly on missing or corrupt attachment files.
pub fn prepare_provider_messages(
    messages: &[VesicleMessage],
    vision_enabled: bool,
    project_root: Option<&Path>,
    provider_id: &str,
) -> Result<Vec<VesicleMessage>, ProviderError> {
    let has_images = messages
        .iter()
        .any(|message| message.images.as_ref().is_some_and(|list| !list.is_empty()));
    if has_images && !vision_enabled {
        return Err(
            ProviderError::new(ProviderErrorKind::InvalidRequest, NON_VISION_MODEL_ERROR)
                .with_provider(provider_id),
        );
    }

    let mut prepared: Vec<VesicleMessage> = messages.to_vec();
    let mut pending_refs: Vec<(usize, usize, String, Value)> = Vec::new();

    for (msg_idx, message) in prepared.iter_mut().enumerate() {
        let Some(images) = message.images.as_mut() else {
            continue;
        };
        for (img_idx, image) in images.iter_mut().enumerate() {
            let object = image.as_object().ok_or_else(|| {
                ProviderError::new(
                    ProviderErrorKind::InvalidRequest,
                    "Image attachment entry must be a JSON object.",
                )
                .with_provider(provider_id)
            })?;
            let id = object
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or("unknown")
                .to_owned();

            if let Some(data) = object
                .get("data")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                validate_media_type(object, &id, provider_id)?;
                let mut copy = object.clone();
                copy.insert("data".into(), json!(data));
                *image = Value::Object(copy);
            } else {
                pending_refs.push((msg_idx, img_idx, id, image.clone()));
            }
        }
    }

    if !pending_refs.is_empty() {
        let root = project_root.ok_or_else(|| {
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                format!(
                    "Image attachment was not materialized before provider serialization: {}.",
                    pending_refs[0].2
                ),
            )
            .with_provider(provider_id)
        })?;
        let raw_values: Vec<Value> = pending_refs
            .iter()
            .map(|(_, _, _, value)| value.clone())
            .collect();
        // Batch all unmaterialized references in one call so cumulative
        // MAX_TOTAL_BYTES and MAX_REFERENCES limits are enforced across the request.
        let loaded = materialize_message_images(root, &raw_values).map_err(|err| {
            let label = if pending_refs.len() == 1 {
                pending_refs[0].2.as_str()
            } else {
                "batch"
            };
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                format!(
                    "Failed to materialize image attachment {label} ({}): {}",
                    err.code,
                    attachment_error_detail(err.code)
                ),
            )
            .with_provider(provider_id)
            .with_code(err.code)
        })?;

        if loaded.len() != pending_refs.len() {
            return Err(ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "Image attachment materialization returned an unexpected count.",
            )
            .with_provider(provider_id));
        }

        for ((msg_idx, img_idx, _, _), materialized) in pending_refs.into_iter().zip(loaded) {
            if let Some(images) = prepared[msg_idx].images.as_mut()
                && let Some(object) = images[img_idx].as_object_mut()
            {
                object.insert("data".into(), json!(materialized.base64));
            }
        }
    }

    Ok(prepared)
}

fn validate_media_type<'a>(
    object: &'a serde_json::Map<String, Value>,
    id: &str,
    provider_id: &str,
) -> Result<&'a str, ProviderError> {
    let media_type = object
        .get("mediaType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if matches!(
        media_type,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) {
        Ok(media_type)
    } else {
        Err(ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            format!("Unsupported image attachment media type for {id}: {media_type}."),
        )
        .with_provider(provider_id))
    }
}

fn attachment_error_detail(code: &str) -> &'static str {
    match code {
        "attachment.read_failed" => "attachment file is missing or unreadable on disk",
        "attachment.hash_mismatch" => "attachment contents do not match recorded SHA-256 digest",
        "attachment.size_mismatch" => "attachment size on disk does not match recorded metadata",
        "attachment.media_mismatch" => "attachment bytes do not match declared image media type",
        "attachment.unsafe_path" => "attachment path escapes the content-addressed store",
        "attachment.size_limit" | "attachment.total_limit" => "attachment exceeds byte size limit",
        _ => "attachment reference is invalid or corrupt",
    }
}

/// Extract already-materialized image fields for protocol wire serialization.
pub fn extract_materialized_images(
    images: Option<&[Value]>,
    provider_id: &str,
) -> Result<Vec<MaterializedImagePart>, ProviderError> {
    let Some(images) = images else {
        return Ok(Vec::new());
    };
    let mut parts = Vec::with_capacity(images.len());
    for image in images {
        let object = image.as_object().ok_or_else(|| {
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "Image attachment entry must be a JSON object.",
            )
            .with_provider(provider_id)
        })?;
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let media_type = validate_media_type(object, &id, provider_id)?.to_owned();
        let data = object
            .get("data")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                ProviderError::new(
                    ProviderErrorKind::InvalidRequest,
                    format!(
                        "Image attachment was not materialized before provider serialization: {id}."
                    ),
                )
                .with_provider(provider_id)
            })?
            .to_owned();
        let label_source = object
            .get("sourcePath")
            .and_then(Value::as_str)
            .or_else(|| object.get("filename").and_then(Value::as_str))
            .or_else(|| object.get("source").and_then(Value::as_str))
            .unwrap_or("image")
            .to_owned();
        let detail = object
            .get("detail")
            .and_then(Value::as_str)
            .map(str::to_owned);
        parts.push(MaterializedImagePart {
            id,
            media_type,
            data,
            label_source,
            detail,
        });
    }
    Ok(parts)
}

pub fn image_label(part: &MaterializedImagePart, index: usize) -> String {
    format!("[Image #{}: {}]", index + 1, part.label_source)
}
