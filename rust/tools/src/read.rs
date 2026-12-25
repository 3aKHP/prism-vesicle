use std::{
    io::{Read, Seek, SeekFrom},
    path::Path,
};

use chrono::SecondsFormat;
use serde::Deserialize;
use serde_json::json;
use vesicle_attachments::{MAX_FILE_BYTES, detect_media_type, store_attachment};
use vesicle_harness::AssetStack;

use crate::{
    Error, PathArgs, Result, ToolExecutionResult,
    path_policy::{Directory, EntryInfo, ReadPath, SKILL_READ},
    skill_mount::{SkillMount, SkillMountKind, is_skill_path},
};

pub(crate) fn require_skill_mount(skill_mount: Option<&dyn SkillMount>) -> Result<&dyn SkillMount> {
    skill_mount.ok_or_else(|| SKILL_READ.into())
}

pub(crate) fn stat(
    root: &Directory,
    assets: &AssetStack<'_>,
    skill_mount: Option<&dyn SkillMount>,
    args: PathArgs,
) -> Result<ToolExecutionResult> {
    match ReadPath::resolve(root, &args.path)? {
        ReadPath::Skill(path) => {
            let mount = require_skill_mount(skill_mount)?;
            let Some(info) = mount.stat(&path)? else {
                return Ok(ToolExecutionResult::success(
                    json!({"path": path, "type": "not_found"}).to_string(),
                    "stat",
                    false,
                    json!({"path": path}),
                ));
            };
            let modified = info
                .modified_at
                .to_rfc3339_opts(SecondsFormat::Millis, true);
            let mut body = json!({
                "path": path,
                "type": info.kind.label(),
                "modifiedAt": modified,
            });
            let mut event = json!({"path": path});
            if let Some(size) = info.size {
                body["size"] = json!(size);
                event["bytes"] = json!(size);
            }
            Ok(ToolExecutionResult::success(
                body.to_string(),
                "stat",
                false,
                event,
            ))
        }
        ReadPath::Project(target) => stat_entry(target.logical, target.info),
        ReadPath::Asset(path) => {
            let info = asset_stat(assets, &path)?;
            stat_entry(path, info)
        }
    }
}

fn stat_entry(path: String, info: Option<EntryInfo>) -> Result<ToolExecutionResult> {
    let Some(info) = info else {
        return Ok(ToolExecutionResult::success(
            json!({"path": path, "type": "not_found"}).to_string(),
            "stat",
            false,
            json!({"path": path}),
        ));
    };
    Ok(ToolExecutionResult::success(
        json!({"path": path, "type": info.kind.label(), "size": info.bytes, "modifiedAt": modified_at(&info)})
            .to_string(),
        "stat",
        false,
        json!({"path": path, "bytes": info.bytes}),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReadArgs {
    path: String,
    start_line: Option<f64>,
    end_line: Option<f64>,
    offset_bytes: Option<f64>,
    max_bytes: Option<f64>,
}

pub(crate) fn text(
    root: &Directory,
    assets: &AssetStack<'_>,
    skill_mount: Option<&dyn SkillMount>,
    args: ReadArgs,
) -> Result<ToolExecutionResult> {
    if args.offset_bytes.is_some() && args.max_bytes.is_none() {
        return Err("read_file offsetBytes requires maxBytes; provide maxBytes for a bounded slice or use startLine/endLine for a line range.".into());
    }
    if let Some(max) = args.max_bytes {
        if is_skill_path(&args.path) {
            return Err("read_file offsetBytes/maxBytes is not supported for the skills mount; use startLine/endLine.".into());
        }
        let ReadPath::Project(target) = ReadPath::resolve(root, &args.path)? else {
            return Err("read_file offsetBytes/maxBytes is not supported for the assets namespace; use startLine/endLine.".into());
        };
        let offset = args.offset_bytes.unwrap_or(0.0);
        if offset < 0.0 || offset.fract() != 0.0 {
            return Err("offsetBytes must be a non-negative integer.".into());
        }
        let cap = positive_integer(max, "maxBytes", 1024 * 1024)?;
        let mut file = target.open_file()?;
        let total = file.metadata()?.len();
        let start = (offset as u64).min(total);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.take(cap.min(total - start)).read_to_end(&mut bytes)?;
        // Byte-range reads may deliberately split a UTF-8 code point.
        let content = String::from_utf8_lossy(&bytes).into_owned();
        return Ok(read_result(
            target.logical,
            content,
            bytes.len(),
            start + (bytes.len() as u64) < total,
        ));
    }
    match ReadPath::resolve(root, &args.path)? {
        ReadPath::Skill(path) => {
            let mount = require_skill_mount(skill_mount)?;
            let read = mount.read_text(&path)?;
            let content = slice_lines(read.text, args.start_line, args.end_line)?;
            let length = content.len();
            let line_count = if content.is_empty() {
                0
            } else {
                content.split('\n').count()
            };
            let body = match read.note {
                Some(note) => format!("{content}\n{note}"),
                None => content,
            };
            let mut event = json!({"path": path, "bytes": length, "lines": line_count});
            if read.truncated {
                event["truncated"] = json!(true);
            }
            Ok(ToolExecutionResult::success(body, "read", false, event))
        }
        ReadPath::Project(target) => {
            let mut bytes = Vec::new();
            target.open_file()?.read_to_end(&mut bytes)?;
            let content = slice_lines(
                decode_text(&bytes)?.to_owned(),
                args.start_line,
                args.end_line,
            )?;
            let length = content.len();
            Ok(read_result(target.logical, content, length, false))
        }
        ReadPath::Asset(path) => {
            let asset = assets
                .read(&path)
                .map_err(|code| asset_error(&path, code))?;
            let content = slice_lines(
                decode_text(&asset.content)?.to_owned(),
                args.start_line,
                args.end_line,
            )?;
            let length = content.len();
            Ok(read_result(path, content, length, false))
        }
    }
}

fn decode_text(bytes: &[u8]) -> Result<&str> {
    if bytes.contains(&0) {
        return Err("File is not UTF-8 text.".into());
    }
    std::str::from_utf8(bytes).map_err(|_| "File is not UTF-8 text.".into())
}

fn read_result(
    path: String,
    content: String,
    bytes: usize,
    truncated: bool,
) -> ToolExecutionResult {
    let lines = if content.is_empty() {
        0
    } else {
        content.split('\n').count()
    };
    let mut event = json!({"path": path, "bytes": bytes, "lines": lines});
    if truncated {
        event["truncated"] = json!(true);
    }
    ToolExecutionResult::success(content, "read", false, event)
}

fn slice_lines(content: String, start: Option<f64>, end: Option<f64>) -> Result<String> {
    if start.is_none() && end.is_none() {
        return Ok(content);
    }
    let start = start.unwrap_or(1.0);
    let end = end.unwrap_or(f64::INFINITY);
    if start <= 0.0 || start.fract() != 0.0 {
        return Err("startLine must be a positive integer.".into());
    }
    if end.is_finite() && end.fract() != 0.0 {
        return Err("endLine must be a positive integer.".into());
    }
    if end < start {
        return Err("endLine must be greater than or equal to startLine.".into());
    }
    Ok(lines(&content)
        .take(end as usize)
        .skip((start as usize).saturating_sub(1))
        .collect::<Vec<_>>()
        .join("\n"))
}

pub(crate) fn lines(content: &str) -> impl Iterator<Item = &str> {
    let mut split = content.split('\n').peekable();
    std::iter::from_fn(move || {
        let line = split.next()?;
        Some(if split.peek().is_some() {
            line.strip_suffix('\r').unwrap_or(line)
        } else {
            line
        })
    })
}

#[derive(Deserialize)]
pub(crate) struct ImageArgs {
    path: String,
    detail: Option<String>,
}

pub(crate) fn image(
    project: &Path,
    root: &Directory,
    assets: &AssetStack<'_>,
    skill_mount: Option<&dyn SkillMount>,
    args: ImageArgs,
) -> Result<ToolExecutionResult> {
    let detail = args.detail.as_deref().unwrap_or("auto");
    if !matches!(detail, "auto" | "high" | "original") {
        return Err("view_image.detail must be auto, high, or original.".into());
    }
    const TOO_LARGE: &str = "Image attachment exceeds the 20 MiB limit.";
    let target = ReadPath::resolve(root, &args.path)?;
    let (path, bytes) = match &target {
        ReadPath::Project(target) => {
            if target.file()?.bytes > MAX_FILE_BYTES {
                return Err(TOO_LARGE.into());
            }
            let mut bytes = Vec::new();
            target
                .open_file()?
                .take(MAX_FILE_BYTES + 1)
                .read_to_end(&mut bytes)?;
            (&target.logical, std::borrow::Cow::Owned(bytes))
        }
        ReadPath::Asset(path) => {
            let asset = assets
                .read_bounded(path, MAX_FILE_BYTES as usize)
                .map_err(|code| {
                    if code == "harness.inventory_limit" {
                        TOO_LARGE.into()
                    } else {
                        asset_error(path, code)
                    }
                })?;
            (path, asset.content)
        }
        ReadPath::Skill(path) => {
            let mount = require_skill_mount(skill_mount)?;
            if let Some(info) = mount.stat(path)?
                && info.kind == SkillMountKind::File
                && info.size.is_some_and(|size| size > MAX_FILE_BYTES)
            {
                return Err(TOO_LARGE.into());
            }
            let bytes = mount.read_bytes(path)?;
            (path, std::borrow::Cow::Owned(bytes))
        }
    };
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(TOO_LARGE.into());
    }
    if bytes.is_empty() {
        return Err("Image attachment is empty.".into());
    }
    let mime = detect_media_type(&bytes)
        .ok_or("Unsupported image format. Use PNG, JPEG, GIF, or WebP.")?;
    let mut image =
        store_attachment(project, &bytes, mime, "project", path).map_err(|error| error.code)?;
    image["detail"] = json!(detail);
    image["sourcePath"] = json!(path);
    let mut result = ToolExecutionResult::success(
        format!("Viewed {path}"),
        "view",
        false,
        json!({"path": path, "bytes": bytes.len()}),
    );
    result.images = Some(vec![image]);
    Ok(result)
}

pub(crate) fn asset_stat(assets: &AssetStack<'_>, path: &str) -> Result<Option<EntryInfo>> {
    Ok(assets
        .stat(path)
        .map_err(|code| asset_error(path, code))?
        .map(EntryInfo::from_asset))
}

pub(crate) fn asset_error(path: &str, code: &str) -> Error {
    match code {
        "harness.asset_missing" => format!("Prism asset not found: {path}."),
        "harness.asset_shadowed" => {
            format!("Asset path is shadowed by a file in a higher layer: {path}.")
        }
        "harness.asset_is_directory" => format!("Asset path is not a file: {path}."),
        "harness.redirected_entry" => format!("Asset symlinks are not supported: {path}."),
        "harness.invalid_path" if path == "assets" => {
            "Asset path must name a file below assets/.".into()
        }
        _ => format!("Cannot access Prism asset {path} ({code})."),
    }
    .into()
}

pub(crate) fn modified_at(info: &EntryInfo) -> String {
    info.modified.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn positive_integer(value: f64, name: &str, max: u64) -> Result<u64> {
    if value <= 0.0 || value.fract() != 0.0 {
        return Err(format!("{name} must be a positive integer.").into());
    }
    Ok((value as u64).min(max))
}
