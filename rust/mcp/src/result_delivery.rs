use std::path::PathBuf;

use base64::{Engine, engine::general_purpose::STANDARD};
use indexmap::IndexMap;
use serde_json::Value;
use vesicle_attachments::{MAX_FILE_BYTES, detect_media_type, store_attachment};

use crate::output_persistence::{
    McpOutputPersistenceTarget, PersistableMcpImage, PersistedMcpOutput,
    compose_truncated_mcp_preview, persist_mcp_output, should_truncate_mcp_output,
};
use crate::types::{
    McpCancellation, McpDeferredContentCandidate, McpError, McpToolCallResult, sanitize_tool_name,
};

const MAX_MCP_IMAGE_LABEL_CHARS: usize = 128;

#[derive(Clone, Debug)]
pub struct McpCallOutputPersistence {
    pub session_id: String,
    pub tool_call_id: String,
    pub arguments: String,
    pub auto_truncate: bool,
}

#[derive(Clone, Debug)]
pub struct McpResultDeliveryContext {
    pub root_dir: PathBuf,
    pub vision_enabled: bool,
    pub server_id: String,
    pub tool_name: String,
    pub cancel: Option<McpCancellation>,
    pub output_persistence: Option<McpCallOutputPersistence>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeliveredMcpToolResult {
    pub content: String,
    pub images: Option<Vec<Value>>,
    pub image_count: usize,
    pub omitted_content_count: usize,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum ImageOmissionReason {
    ToolError,
    VisionDisabled,
    UnsupportedMime,
    InvalidBase64,
    OverBudget,
    MimeMismatch,
    AttachmentWriteFailed,
}

enum Base64DecodeError {
    InvalidBase64,
    OverBudget,
}

pub async fn deliver_mcp_tool_result(
    result: &McpToolCallResult,
    context: &McpResultDeliveryContext,
) -> Result<DeliveredMcpToolResult, McpError> {
    check_cancelled(context.cancel.as_ref())?;

    let mut images: Vec<Value> = Vec::new();
    let mut persistable_images: Vec<PersistableMcpImage> = Vec::new();
    let mut omissions: IndexMap<ImageOmissionReason, usize> = IndexMap::new();
    let mut notices: Vec<String> = Vec::new();

    if result.is_error {
        add_omission(
            &mut omissions,
            ImageOmissionReason::ToolError,
            result.images.len(),
        );
    } else if !context.vision_enabled {
        add_omission(
            &mut omissions,
            ImageOmissionReason::VisionDisabled,
            result.images.len(),
        );
    } else {
        for candidate in &result.images {
            check_cancelled(context.cancel.as_ref())?;
            let Some(media_type) = supported_image_mime(&candidate.mime_type) else {
                add_omission(&mut omissions, ImageOmissionReason::UnsupportedMime, 1);
                continue;
            };
            let bytes = match decode_inline_base64(&candidate.data) {
                Ok(bytes) => bytes,
                Err(Base64DecodeError::InvalidBase64) => {
                    add_omission(&mut omissions, ImageOmissionReason::InvalidBase64, 1);
                    continue;
                }
                Err(Base64DecodeError::OverBudget) => {
                    add_omission(&mut omissions, ImageOmissionReason::OverBudget, 1);
                    continue;
                }
            };
            if detect_media_type(&bytes) != Some(media_type) {
                add_omission(&mut omissions, ImageOmissionReason::MimeMismatch, 1);
                continue;
            }
            check_cancelled(context.cancel.as_ref())?;
            let label = image_label(context, candidate.content_index, media_type);
            match store_attachment(&context.root_dir, &bytes, media_type, "mcp", &label) {
                Ok(stored) => {
                    check_cancelled(context.cancel.as_ref())?;
                    images.push(stored);
                    if context.output_persistence.is_some() {
                        persistable_images.push(PersistableMcpImage {
                            bytes,
                            media_type: media_type.to_owned(),
                        });
                    }
                }
                Err(_) => {
                    check_cancelled(context.cancel.as_ref())?;
                    add_omission(
                        &mut omissions,
                        ImageOmissionReason::AttachmentWriteFailed,
                        1,
                    );
                }
            }
        }
    }

    let diagnostic_count = result.diagnostics.len();
    if diagnostic_count > 0 {
        notices.push(format!(
            "MCP result omitted {}.",
            format_count(diagnostic_count, "malformed or unknown content item")
        ));
    }

    let (audio, resource, link) = count_deferred_kinds(result);
    let deferred_total = audio + resource + link;
    if deferred_total > 0 {
        let mut descriptions = Vec::new();
        if audio > 0 {
            descriptions.push(format_count(audio, "audio item"));
        }
        if resource > 0 {
            descriptions.push(format_count(resource, "resource item"));
        }
        if link > 0 {
            descriptions.push(format_count(link, "link item"));
        }
        notices.push(format!(
            "MCP result omitted unsupported content: {}.",
            descriptions.join(", ")
        ));
    }

    for (&reason, &count) in &omissions {
        if count > 0 {
            notices.push(image_omission_notice(reason, count));
        }
    }

    let safe_text = result.text.join("\n").trim().to_owned();
    let persisted = maybe_persist_mcp_output(context, &safe_text, &persistable_images).await;

    let inline_text = match (
        persisted.as_ref().and_then(|p| p.text_path.as_deref()),
        context
            .output_persistence
            .as_ref()
            .is_some_and(|cfg| cfg.auto_truncate),
    ) {
        (Some(text_path), true) if should_truncate_mcp_output(&safe_text) => {
            compose_truncated_mcp_preview(&safe_text, text_path)
        }
        _ => safe_text,
    };

    let base_content = if !inline_text.is_empty() {
        inline_text
    } else if result.structured_content.is_some() {
        "MCP tool returned structured content.".to_owned()
    } else if !images.is_empty() {
        format!("MCP tool returned {}.", format_count(images.len(), "image"))
    } else if result.is_error {
        "MCP tool returned an error with no displayable text.".to_owned()
    } else {
        "MCP tool returned no displayable content.".to_owned()
    };

    let omitted_content_count =
        diagnostic_count + deferred_total + omissions.values().copied().sum::<usize>();
    let mut parts = Vec::with_capacity(1 + notices.len());
    parts.push(base_content);
    parts.extend(notices);

    let image_count = images.len();
    Ok(DeliveredMcpToolResult {
        content: parts.join("\n"),
        images: (!images.is_empty()).then_some(images),
        image_count,
        omitted_content_count,
    })
}

async fn maybe_persist_mcp_output(
    context: &McpResultDeliveryContext,
    text: &str,
    images: &[PersistableMcpImage],
) -> Option<PersistedMcpOutput> {
    let cfg = context.output_persistence.as_ref()?;
    if context
        .cancel
        .as_ref()
        .is_some_and(McpCancellation::is_cancelled)
    {
        return None;
    }
    let target = McpOutputPersistenceTarget {
        session_id: cfg.session_id.clone(),
        tool_call_id: cfg.tool_call_id.clone(),
        server_id: context.server_id.clone(),
        tool_name: context.tool_name.clone(),
        arguments: cfg.arguments.clone(),
    };
    // Best-effort: a persistence failure must never alter the tool result.
    persist_mcp_output(&context.root_dir, &target, text, images)
        .await
        .ok()
}

fn decode_inline_base64(data: &str) -> Result<Vec<u8>, Base64DecodeError> {
    if data.is_empty() || !data.len().is_multiple_of(4) {
        return Err(Base64DecodeError::InvalidBase64);
    }
    let padding = if data.ends_with("==") {
        2
    } else if data.ends_with('=') {
        1
    } else {
        0
    };
    let body = &data[..data.len() - padding];
    if body
        .bytes()
        .any(|b| !b.is_ascii_alphanumeric() && !matches!(b, b'+' | b'/'))
    {
        return Err(Base64DecodeError::InvalidBase64);
    }
    let decoded_len = (data.len() / 4) * 3 - padding;
    if decoded_len as u64 > MAX_FILE_BYTES {
        return Err(Base64DecodeError::OverBudget);
    }
    let bytes = STANDARD
        .decode(data)
        .map_err(|_| Base64DecodeError::InvalidBase64)?;
    if STANDARD.encode(&bytes) != data {
        return Err(Base64DecodeError::InvalidBase64);
    }
    Ok(bytes)
}

fn supported_image_mime(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        _ => None,
    }
}

fn count_deferred_kinds(result: &McpToolCallResult) -> (usize, usize, usize) {
    let (mut audio, mut resource, mut link) = (0, 0, 0);
    for candidate in &result.deferred {
        match candidate {
            McpDeferredContentCandidate::Audio { .. } => audio += 1,
            McpDeferredContentCandidate::Resource { .. } => resource += 1,
            McpDeferredContentCandidate::Link { .. } => link += 1,
        }
    }
    (audio, resource, link)
}

fn add_omission(
    omissions: &mut IndexMap<ImageOmissionReason, usize>,
    reason: ImageOmissionReason,
    count: usize,
) {
    if count > 0 {
        *omissions.entry(reason).or_insert(0) += count;
    }
}

fn image_omission_notice(reason: ImageOmissionReason, count: usize) -> String {
    let cause = match reason {
        ImageOmissionReason::ToolError => "the tool returned an error".to_owned(),
        ImageOmissionReason::VisionDisabled => {
            "the selected model does not support vision".to_owned()
        }
        ImageOmissionReason::UnsupportedMime => "the declared MIME type is unsupported".to_owned(),
        ImageOmissionReason::InvalidBase64 => "the inline data is not strict base64".to_owned(),
        ImageOmissionReason::OverBudget => format!(
            "the decoded data exceeds the {} limit",
            format_image_attachment_bytes(MAX_FILE_BYTES)
        ),
        ImageOmissionReason::MimeMismatch => {
            "the declared MIME type does not match the image bytes".to_owned()
        }
        ImageOmissionReason::AttachmentWriteFailed => {
            "the attachment could not be stored".to_owned()
        }
    };
    format!(
        "MCP result omitted {}: {cause}.",
        format_count(count, "image")
    )
}

fn format_image_attachment_bytes(bytes: u64) -> String {
    if bytes.is_multiple_of(1024 * 1024) {
        format!("{} MiB", bytes / (1024 * 1024))
    } else if bytes.is_multiple_of(1024) {
        format!("{} KiB", bytes / 1024)
    } else {
        format!("{bytes} B")
    }
}

fn image_label(
    context: &McpResultDeliveryContext,
    content_index: usize,
    media_type: &str,
) -> String {
    let extension = if media_type == "image/jpeg" {
        "jpg"
    } else {
        media_type.strip_prefix("image/").unwrap_or("bin")
    };
    let suffix = format!("-image-{}.{extension}", content_index + 1);
    let base = format!(
        "{}-{}",
        sanitize_tool_name(&context.server_id),
        sanitize_tool_name(&context.tool_name)
    );
    let prefix_len = MAX_MCP_IMAGE_LABEL_CHARS.saturating_sub(suffix.len());
    format!("{}{suffix}", &base[..base.len().min(prefix_len)])
}

fn check_cancelled(cancel: Option<&McpCancellation>) -> Result<(), McpError> {
    if cancel.is_some_and(McpCancellation::is_cancelled) {
        Err(McpError::cancelled())
    } else {
        Ok(())
    }
}

fn format_count(count: usize, singular: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {singular}s")
    }
}
