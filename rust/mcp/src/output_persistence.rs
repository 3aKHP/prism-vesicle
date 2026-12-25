use std::{
    fs::{self, Metadata},
    io::{Error, ErrorKind},
    path::{Path, PathBuf},
};

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Inline hard cap for a single MCP text result (UTF-8 bytes): at or above this
/// size, auto-truncate replaces the inline body with a bounded preview plus a
/// reference to the persisted full copy under `tmp/mcp-output/<sessionId>/`.
pub const MCP_INLINE_TRUNCATE_THRESHOLD_BYTES: usize = 32 * 1024;
pub const MCP_INLINE_PREVIEW_BYTES: usize = 4 * 1024;

const MAX_ARG_SLUG_CHARS: usize = 40;
const MAX_BASE_NAME_CHARS: usize = 80;
const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

#[derive(Clone, Debug)]
pub struct McpOutputPersistenceTarget {
    pub session_id: String,
    pub tool_call_id: String,
    pub server_id: String,
    pub tool_name: String,
    pub arguments: String,
}

#[derive(Clone, Debug)]
pub struct PersistableMcpImage {
    pub bytes: Vec<u8>,
    pub media_type: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PersistedMcpOutput {
    pub text_path: Option<String>,
    pub image_paths: Vec<String>,
}

/// Relative directory (under the project scratch root) for one session's spills.
pub fn mcp_output_session_dir(session_id: &str) -> String {
    format!("tmp/mcp-output/{session_id}")
}

fn validate_session_id(session_id: &str) -> Result<(), Error> {
    if session_id.is_empty()
        || session_id == "."
        || session_id == ".."
        || session_id.contains("..")
        || session_id.ends_with(['.', ' '])
        || session_id.chars().any(|ch| {
            ch.is_control() || matches!(ch, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*')
        })
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid MCP output persistence session id",
        ));
    }
    let stem = session_id
        .split('.')
        .next()
        .unwrap_or(session_id)
        .to_ascii_uppercase();
    if WINDOWS_RESERVED_NAMES.contains(&stem.as_str()) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "reserved Windows device name cannot be used as session id",
        ));
    }
    Ok(())
}

fn is_redirected(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn ensure_safe_dirs(root_dir: &Path, session_id: &str) -> Result<(PathBuf, PathBuf), Error> {
    let root = fs::canonicalize(root_dir)?;
    if !root.is_dir() {
        return Err(Error::new(
            ErrorKind::NotADirectory,
            "project root is not a directory",
        ));
    }
    let mut current = root.clone();
    let mut session_dir = PathBuf::new();
    for (idx, component) in ["tmp", "mcp-output", session_id, "blob"].iter().enumerate() {
        current.push(component);
        match fs::create_dir(&current) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        let meta = fs::symlink_metadata(&current)?;
        if is_redirected(&meta) || !meta.is_dir() {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "refused redirected or non-directory scratch path component",
            ));
        }
        let canonical = fs::canonicalize(&current)?;
        if !canonical.starts_with(&root) {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "scratch path escaped project root",
            ));
        }
        if idx == 2 {
            session_dir = current.clone();
        }
    }
    Ok((session_dir, current))
}

fn write_non_redirected_file(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_redirected(&meta) || !meta.is_file() {
                return Err(Error::new(
                    ErrorKind::PermissionDenied,
                    "refused writing to redirected or non-regular destination",
                ));
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    fs::write(path, bytes)
}

/// Persist one MCP call's text and decoded images under
/// `tmp/mcp-output/<sessionId>/` (and `.../blob/` for images).
pub async fn persist_mcp_output(
    root_dir: &Path,
    target: &McpOutputPersistenceTarget,
    text: &str,
    images: &[PersistableMcpImage],
) -> Result<PersistedMcpOutput, Error> {
    validate_session_id(&target.session_id)?;
    let session_rel = mcp_output_session_dir(&target.session_id);
    let (dir, blob_dir) = ensure_safe_dirs(root_dir, &target.session_id)?;
    let base = persistence_base_name(target);

    let mut text_path = None;
    if !text.is_empty() {
        let filename = format!("{base}.txt");
        write_non_redirected_file(&dir.join(&filename), text.as_bytes())?;
        text_path = Some(format!("{session_rel}/{filename}"));
    }

    let mut image_paths = Vec::with_capacity(images.len());
    for (index, image) in images.iter().enumerate() {
        let ext = image_extension(&image.media_type);
        let filename = format!("{base}-image-{}.{ext}", index + 1);
        write_non_redirected_file(&blob_dir.join(&filename), &image.bytes)?;
        image_paths.push(format!("{session_rel}/blob/{filename}"));
    }

    Ok(PersistedMcpOutput {
        text_path,
        image_paths,
    })
}

/// Whether an MCP text result is large enough to be auto-truncated inline.
pub fn should_truncate_mcp_output(text: &str) -> bool {
    text.len() >= MCP_INLINE_TRUNCATE_THRESHOLD_BYTES
}

/// Compose the inline replacement for a truncated MCP text result: a bounded
/// preview followed by a reference to the persisted full copy.
pub fn compose_truncated_mcp_preview(text: &str, text_path: &str) -> String {
    let total_bytes = text.len();
    let end = if text.len() <= MCP_INLINE_PREVIEW_BYTES {
        text.len()
    } else {
        text.floor_char_boundary(MCP_INLINE_PREVIEW_BYTES)
    };
    let preview = &text[..end];
    format!(
        "{preview}\n\n[MCP output truncated: {total_bytes} bytes total. Full result persisted at {text_path} — use read_file (offsetBytes/maxBytes for large files) to view it.]"
    )
}

/// Compose the system-prompt hint advertising persisted MCP output paths.
pub fn compose_mcp_output_persistence_hint(session_id: &str) -> String {
    let session_dir = mcp_output_session_dir(session_id);
    [
        "<mcp_output_persistence>".to_owned(),
        format!(
            "MCP tool outputs for this session are persisted as files under {session_dir}/ (text results) and {session_dir}/blob/ (images). Use read_file, grep_files, and view_image to consult them later instead of requesting the same data again. Filenames are derived from the tool and its arguments."
        ),
        "These files are scratch: they are not rewind-safe and are not cleaned automatically. Remove them with the file tools when no longer needed.".to_owned(),
        "</mcp_output_persistence>".to_owned(),
    ]
    .join("\n")
}

fn persistence_base_name(target: &McpOutputPersistenceTarget) -> String {
    let tool = sanitize_file_name(&format!("{}-{}", target.server_id, target.tool_name));
    let slug = arg_slug(&target.arguments);
    let call_hash = &sha256_hex(target.tool_call_id.as_bytes())[..8];
    let raw = format!("{tool}__{slug}-{call_hash}");
    raw.chars().take(MAX_BASE_NAME_CHARS).collect()
}

fn arg_slug(raw_args: &str) -> String {
    if !raw_args.is_empty()
        && let Ok(parsed) = serde_json::from_str::<Value>(raw_args)
    {
        let scalar = match &parsed {
            Value::Object(map) => map.values().find_map(scalar_string),
            other => scalar_string(other),
        };
        if let Some(value) = scalar {
            return sanitize_file_name(&value)
                .chars()
                .take(MAX_ARG_SLUG_CHARS)
                .collect();
        }
    }
    let source = if raw_args.is_empty() {
        "args"
    } else {
        raw_args
    };
    sha256_hex(source.as_bytes())[..8].to_owned()
}

fn scalar_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn image_extension(media_type: &str) -> String {
    if media_type == "image/jpeg" {
        return "jpg".to_owned();
    }
    let suffix = media_type.strip_prefix("image/").unwrap_or(media_type);
    let cleaned = sanitize_file_name(suffix);
    if cleaned.is_empty() {
        "bin".to_owned()
    } else {
        cleaned
    }
}

fn sanitize_file_name(value: &str) -> String {
    let trimmed = value.trim().to_ascii_lowercase();
    let mut out = String::with_capacity(trimmed.len());
    let mut prev_dash = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-' {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let cleaned = out.trim_matches('-');
    if cleaned.is_empty() {
        "x".to_owned()
    } else {
        cleaned.to_owned()
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
