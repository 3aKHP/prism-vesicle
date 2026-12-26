use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::paths::{
    assert_project_relative_path, has_symlink_ancestor, is_symlink_or_reparse_meta,
};
use super::tree::classify_file;
use super::types::{FileStamp, ViewMode, WorkspaceFileKind};
use crate::markdown::render_markdown;
use crate::theme::ThemePalette;

/// Files larger than 512 KiB are read-only and truncated in preview.
pub const OVERSIZED_BYTES: u64 = 512 * 1024;

/// Text previews cap at 2,000 lines regardless of byte size.
pub const PREVIEW_LINE_CAP: usize = 2000;

const NUL_SNIFF_WINDOW: usize = 4096;
const IMAGE_HEADER_READ_CAP: u64 = 64 * 1024;

/// Image file format inferred from header magic bytes or extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Gif,
    Webp,
    Bmp,
    Ico,
    Unknown,
}

impl ImageFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Jpeg => "JPEG",
            Self::Gif => "GIF",
            Self::Webp => "WebP",
            Self::Bmp => "BMP",
            Self::Ico => "ICO",
            Self::Unknown => "Image",
        }
    }
}

/// Pixel dimensions parsed from an image file header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageDimensions {
    pub width: u32,
    pub height: u32,
}

/// Bounded read-only preview model for the Workspace viewer pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceFilePreview {
    Text {
        path: String,
        content: String,
        lines: Vec<String>,
        line_count: usize,
        byte_len: u64,
        truncated: bool,
        oversized: bool,
        readonly: bool,
        stamp: FileStamp,
        is_markdown: bool,
    },
    Symlink {
        path: String,
        target_display: String,
    },
    Image {
        path: String,
        format: ImageFormat,
        byte_len: u64,
        dimensions: Option<ImageDimensions>,
        readonly: bool,
    },
    Binary {
        path: String,
        byte_len: u64,
        readonly: bool,
    },
}

impl WorkspaceFilePreview {
    pub fn path(&self) -> &str {
        match self {
            Self::Text { path, .. }
            | Self::Symlink { path, .. }
            | Self::Image { path, .. }
            | Self::Binary { path, .. } => path,
        }
    }

    pub fn kind(&self) -> WorkspaceFileKind {
        match self {
            Self::Text {
                is_markdown: true, ..
            } => WorkspaceFileKind::Markdown,
            Self::Text {
                is_markdown: false, ..
            } => WorkspaceFileKind::Text,
            Self::Image { .. } => WorkspaceFileKind::Image,
            Self::Binary { .. } => WorkspaceFileKind::Binary,
            Self::Symlink { path, .. } => {
                let name = path.rsplit('/').next().unwrap_or(path);
                classify_file(name)
            }
        }
    }

    pub fn is_markdown(&self) -> bool {
        matches!(
            self,
            Self::Text {
                is_markdown: true,
                ..
            }
        )
    }

    /// Mirrors TS `isEditablePreview`: only in-bounds, writable, regular text
    /// or Markdown files are eligible for the B3 editor pool.
    pub fn is_editable(&self) -> bool {
        matches!(
            self,
            Self::Text {
                truncated: false,
                oversized: false,
                readonly: false,
                ..
            }
        )
    }

    pub fn is_symlink(&self) -> bool {
        matches!(self, Self::Symlink { .. })
    }

    pub fn is_readonly(&self) -> bool {
        match self {
            Self::Text { readonly, .. }
            | Self::Image { readonly, .. }
            | Self::Binary { readonly, .. } => *readonly,
            Self::Symlink { .. } => true,
        }
    }

    pub fn is_truncated(&self) -> bool {
        matches!(
            self,
            Self::Text {
                truncated: true,
                ..
            }
        )
    }

    pub fn byte_len(&self) -> u64 {
        match self {
            Self::Text { byte_len, .. }
            | Self::Image { byte_len, .. }
            | Self::Binary { byte_len, .. } => *byte_len,
            Self::Symlink { .. } => 0,
        }
    }

    pub fn lines(&self) -> Option<&[String]> {
        match self {
            Self::Text { lines, .. } => Some(lines.as_slice()),
            _ => None,
        }
    }

    pub fn content(&self) -> Option<&str> {
        match self {
            Self::Text { content, .. } => Some(content.as_str()),
            _ => None,
        }
    }

    pub fn stamp(&self) -> Option<FileStamp> {
        match self {
            Self::Text { stamp, .. } => Some(*stamp),
            _ => None,
        }
    }

    pub fn with_path(&self, new_path: String) -> Self {
        let mut next = self.clone();
        match &mut next {
            Self::Text {
                path, is_markdown, ..
            } => {
                let name = new_path.rsplit('/').next().unwrap_or(&new_path);
                *is_markdown = classify_file(name) == WorkspaceFileKind::Markdown;
                *path = new_path;
            }
            Self::Symlink { path, .. } | Self::Image { path, .. } | Self::Binary { path, .. } => {
                *path = new_path;
            }
        }
        next
    }
}

/// Read a bounded, project-root-guarded preview of `rel_path`.
///
/// - Rejects invalid/escaping paths and symlinked ancestor directories.
/// - Returns metadata-only `Symlink` for symlinks/reparse points (never reads target).
/// - Returns header-only `Image` metadata for image extensions.
/// - Enforces 512 KiB byte cap (without splitting UTF-8 characters) and 2,000-line cap.
/// - Reclassifies files containing NUL bytes or invalid UTF-8 as `Binary`.
pub fn read_file_preview(root_dir: &Path, rel_path: &str) -> Option<WorkspaceFilePreview> {
    let normalized = assert_project_relative_path(root_dir, rel_path).ok()?;
    if has_symlink_ancestor(root_dir, &normalized.rel_path) {
        return None;
    }
    let meta = fs::symlink_metadata(&normalized.abs_path).ok()?;
    if is_symlink_or_reparse_meta(&meta) {
        let target_display = fs::read_link(&normalized.abs_path)
            .map(|p| sanitize_display_text(&p.to_string_lossy()))
            .unwrap_or_else(|_| "(unreadable link)".to_owned());
        return Some(WorkspaceFilePreview::Symlink {
            path: normalized.rel_path,
            target_display,
        });
    }
    if !meta.is_file() {
        return None;
    }

    let name = normalized
        .rel_path
        .rsplit('/')
        .next()
        .unwrap_or(&normalized.rel_path);
    let kind = classify_file(name);
    let byte_len = meta.len();
    let readonly = meta.permissions().readonly();

    match kind {
        WorkspaceFileKind::Image => {
            let mut header = Vec::new();
            if let Ok(file) = File::open(&normalized.abs_path) {
                let _ = file.take(IMAGE_HEADER_READ_CAP).read_to_end(&mut header);
            }
            let (format, dimensions) = parse_image_metadata(&header, name);
            Some(WorkspaceFilePreview::Image {
                path: normalized.rel_path,
                format,
                byte_len,
                dimensions,
                readonly,
            })
        }
        WorkspaceFileKind::Binary => Some(WorkspaceFilePreview::Binary {
            path: normalized.rel_path,
            byte_len,
            readonly,
        }),
        WorkspaceFileKind::Text | WorkspaceFileKind::Markdown => {
            let oversized = byte_len > OVERSIZED_BYTES;
            let file = File::open(&normalized.abs_path).ok()?;
            let mut bytes = Vec::with_capacity(byte_len.min(OVERSIZED_BYTES) as usize);
            file.take(OVERSIZED_BYTES).read_to_end(&mut bytes).ok()?;

            if bytes[..bytes.len().min(NUL_SNIFF_WINDOW)].contains(&0) {
                return Some(WorkspaceFilePreview::Binary {
                    path: normalized.rel_path,
                    byte_len,
                    readonly,
                });
            }

            let text = match std::str::from_utf8(&bytes) {
                Ok(valid) => valid.to_owned(),
                Err(err) if oversized && err.error_len().is_none() => {
                    // Bounded 512 KiB slice landed mid-character; back up cleanly.
                    std::str::from_utf8(&bytes[..err.valid_up_to()])
                        .ok()?
                        .to_owned()
                }
                Err(_) => {
                    return Some(WorkspaceFilePreview::Binary {
                        path: normalized.rel_path,
                        byte_len,
                        readonly,
                    });
                }
            };

            let all_lines: Vec<String> = text
                .split('\n')
                .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
                .collect();
            let over_line_cap = all_lines.len() > PREVIEW_LINE_CAP;
            let truncated = oversized || over_line_cap;
            let lines = if over_line_cap {
                all_lines.into_iter().take(PREVIEW_LINE_CAP).collect()
            } else {
                all_lines
            };
            let line_count = lines.len();
            let content = if truncated { lines.join("\n") } else { text };

            Some(WorkspaceFilePreview::Text {
                path: normalized.rel_path,
                content,
                lines,
                line_count,
                byte_len,
                truncated,
                oversized,
                readonly,
                stamp: FileStamp::from_metadata(&meta),
                is_markdown: kind == WorkspaceFileKind::Markdown,
            })
        }
    }
}

/// Format byte sizes in human-readable IEC units matching TS `formatSize`.
pub fn format_byte_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", (bytes as f64) / 1024.0)
    } else {
        format!("{:.1} MiB", (bytes as f64) / (1024.0 * 1024.0))
    }
}

/// Render numbered source lines for the read-only viewer.
pub fn render_numbered_source(lines: &[String], palette: &ThemePalette) -> Vec<Line<'static>> {
    let gutter = lines.len().max(1).to_string().len();
    let num_style = Style::default().fg(palette.text_dim);
    let text_style = Style::default().fg(palette.text_primary);

    lines
        .iter()
        .enumerate()
        .map(|(idx, line)| {
            Line::from(vec![
                Span::styled(format!("{:>width$}  ", idx + 1, width = gutter), num_style),
                Span::styled(line.clone(), text_style),
            ])
        })
        .collect()
}

/// Render a `WorkspaceFilePreview` into styled Ratatui lines for the viewer pane.
pub fn render_preview_lines(
    preview: &WorkspaceFilePreview,
    view_mode: ViewMode,
    palette: &ThemePalette,
) -> Vec<Line<'static>> {
    match preview {
        WorkspaceFilePreview::Text {
            content,
            lines,
            is_markdown,
            ..
        } => {
            if *is_markdown && view_mode == ViewMode::Preview {
                render_markdown(content, palette).lines
            } else {
                render_numbered_source(lines, palette)
            }
        }
        WorkspaceFilePreview::Symlink { target_display, .. } => vec![
            Line::from(Span::styled(
                "symbolic link (metadata only)",
                Style::default().fg(palette.warn),
            )),
            Line::from(Span::styled(
                format!("target: {target_display}"),
                Style::default().fg(palette.text_secondary),
            )),
            Line::default(),
            Line::from(Span::styled(
                "Symbolic-link targets are not loaded; press Ctrl+X to open in your external editor.",
                Style::default().fg(palette.text_dim),
            )),
        ],
        WorkspaceFilePreview::Image {
            format,
            byte_len,
            dimensions,
            readonly,
            ..
        } => {
            let mut out = vec![Line::from(Span::styled(
                match dimensions {
                    Some(dim) => format!(
                        "{} image · {}×{} · {}",
                        format.as_str(),
                        dim.width,
                        dim.height,
                        format_byte_size(*byte_len)
                    ),
                    None => format!(
                        "{} image · {}",
                        format.as_str(),
                        format_byte_size(*byte_len)
                    ),
                },
                Style::default().fg(palette.text_secondary),
            ))];
            if *readonly {
                out.push(Line::from(Span::styled(
                    "read-only",
                    Style::default().fg(palette.warn),
                )));
            }
            out.push(Line::default());
            out.push(Line::from(Span::styled(
                "Image preview is not inline-renderable in the terminal; press Ctrl+X to open in your external editor.",
                Style::default().fg(palette.text_dim),
            )));
            out
        }
        WorkspaceFilePreview::Binary {
            byte_len, readonly, ..
        } => {
            let mut out = vec![Line::from(Span::styled(
                format!("bin file · {}", format_byte_size(*byte_len)),
                Style::default().fg(palette.text_secondary),
            ))];
            if *readonly {
                out.push(Line::from(Span::styled(
                    "read-only",
                    Style::default().fg(palette.warn),
                )));
            }
            out.push(Line::default());
            out.push(Line::from(Span::styled(
                "Binary file — editing is not supported; press Ctrl+X to open in your external editor.",
                Style::default().fg(palette.text_dim),
            )));
            out
        }
    }
}

/// Parse image format and dimensions from header bytes (PNG, GIF, WebP, JPEG, BMP).
pub fn parse_image_metadata(
    bytes: &[u8],
    filename: &str,
) -> (ImageFormat, Option<ImageDimensions>) {
    // PNG: 8-byte signature + 4-byte length + "IHDR" + 4-byte BE width + 4-byte BE height.
    if bytes.len() >= 24 && bytes[0..8] == [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a] {
        let dims = if &bytes[12..16] == b"IHDR" {
            let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
            let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            Some(ImageDimensions { width, height })
        } else {
            None
        };
        return (ImageFormat::Png, dims);
    }

    // GIF: "GIF87a" or "GIF89a" + 2-byte LE width + 2-byte LE height.
    if bytes.len() >= 10 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        let width = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        let height = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
        return (ImageFormat::Gif, Some(ImageDimensions { width, height }));
    }

    // WebP: "RIFF" + 4 bytes + "WEBP" + chunk header ("VP8 ", "VP8L", or "VP8X").
    if bytes.len() >= 16 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return (ImageFormat::Webp, parse_webp_dimensions(bytes));
    }

    // JPEG: starts with 0xFF 0xD8, scan segments for SOF0/SOF1/SOF2.
    if bytes.len() >= 4 && bytes[0] == 0xff && bytes[1] == 0xd8 {
        return (ImageFormat::Jpeg, parse_jpeg_dimensions(bytes));
    }

    // BMP: "BM" + header; DIB BITMAPINFOHEADER width/height at offsets 18..26.
    if bytes.len() >= 26 && &bytes[0..2] == b"BM" {
        let w = i32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]);
        let h = i32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]);
        let dims = if w > 0 && h != 0 {
            Some(ImageDimensions {
                width: w as u32,
                height: h.unsigned_abs(),
            })
        } else {
            None
        };
        return (ImageFormat::Bmp, dims);
    }

    // Extension fallback when header is truncated or unrecognized.
    let lower = filename.to_ascii_lowercase();
    let format = if lower.ends_with(".png") {
        ImageFormat::Png
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        ImageFormat::Jpeg
    } else if lower.ends_with(".gif") {
        ImageFormat::Gif
    } else if lower.ends_with(".webp") {
        ImageFormat::Webp
    } else if lower.ends_with(".bmp") {
        ImageFormat::Bmp
    } else if lower.ends_with(".ico") {
        ImageFormat::Ico
    } else {
        ImageFormat::Unknown
    };
    (format, None)
}

fn parse_webp_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    let chunk = &bytes[12..16];
    if chunk == b"VP8X" && bytes.len() >= 30 {
        let width = 1 + u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]);
        let height = 1 + u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]);
        return Some(ImageDimensions { width, height });
    }
    if chunk == b"VP8L" && bytes.len() >= 25 && bytes[20] == 0x2f {
        let b0 = u32::from(bytes[21]);
        let b1 = u32::from(bytes[22]);
        let b2 = u32::from(bytes[23]);
        let b3 = u32::from(bytes[24]);
        let width = 1 + (b0 | ((b1 & 0x3f) << 8));
        let height = 1 + (((b1 & 0xc0) >> 6) | (b2 << 2) | ((b3 & 0x0f) << 10));
        return Some(ImageDimensions { width, height });
    }
    if chunk == b"VP8 " && bytes.len() >= 30 && bytes[23..26] == [0x9d, 0x01, 0x2a] {
        let width = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff);
        let height = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff);
        return Some(ImageDimensions { width, height });
    }
    None
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    let mut i = 2usize;
    while i + 4 <= bytes.len() {
        if bytes[i] != 0xff {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i] == 0xff {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        // Standalone markers (SOI/EOI/RST0..RST7) have no length field.
        if marker == 0xd8 || marker == 0xd9 || (0xd0..=0xd7).contains(&marker) {
            continue;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let seg_len = usize::from(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        // SOF0 (0xC0), SOF1 (0xC1), SOF2 (0xC2), SOF3 (0xC3)
        if matches!(marker, 0xc0..=0xc3) && seg_len >= 7 {
            let height = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
            let width = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
            return Some(ImageDimensions { width, height });
        }
        i += seg_len;
    }
    None
}

fn sanitize_display_text(input: &str) -> String {
    input
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}
