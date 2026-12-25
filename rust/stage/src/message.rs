use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use vesicle_validators::{ValidationResult, validate_runtime_packet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SegmentKind {
    Markdown,
    Comment,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct MessageCommentSegment {
    pub id: String,
    pub kind: SegmentKind,
    pub raw: String,
    /// UTF-16 code-unit start offset in the unchanged source string.
    pub start: usize,
    /// UTF-16 code-unit end offset in the unchanged source string.
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct StageHud {
    pub start: usize,
    pub end: usize,
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StageMessageContent {
    pub segments: Vec<MessageCommentSegment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hud: Option<StageHud>,
    pub has_neural_chain: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_comment_start: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_hud_start: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum StageNormalRenderPart {
    Anchor { id: String },
    Markdown { segment: MessageCommentSegment },
}

/// Validate a three-part Stage turn packet using the shared `runtime-packet` validator.
pub fn validate_stage_packet(content: &str) -> ValidationResult {
    validate_runtime_packet(content)
}

/// Split complete out-of-code HTML comments without transforming the source.
/// Comments inside fenced code or inline code remain literal markdown;
/// unclosed `<!--` remains literal markdown.
pub fn split_message_comment_segments(
    content: &str,
    message_id: &str,
) -> Vec<MessageCommentSegment> {
    scan_message_comments(content, message_id).0
}

/// Recognize the Stage three-part packet (Neural Chain comment + 6-row HUD + prose).
/// Offsets are UTF-16 code units into the unchanged source string so raw content is
/// never mutated for provider history or durable sessions.
pub fn parse_stage_message_content(
    content: &str,
    message_id: &str,
    streaming: bool,
) -> StageMessageContent {
    let units: Vec<u16> = content.encode_utf16().collect();
    let (segments, pending_comment) = scan_message_comments_u16(&units, message_id);
    let Some(neural_chain) = segments
        .iter()
        .find(|s| s.kind == SegmentKind::Comment && s.raw.contains("[!Neural Chain]"))
    else {
        return StageMessageContent {
            segments,
            hud: None,
            has_neural_chain: false,
            pending_comment_start: if streaming { pending_comment } else { None },
            pending_hud_start: None,
        };
    };

    let neural_end = neural_chain.end;
    let hud_start = skip_whitespace(&units, neural_end);
    let status_marker: Vec<u16> = "【Status】".encode_utf16().collect();
    if !starts_with_u16(&units, hud_start, &status_marker) {
        return StageMessageContent {
            segments,
            hud: None,
            has_neural_chain: true,
            pending_comment_start: None,
            pending_hud_start: None,
        };
    }

    if let Some(hud) = read_stage_hud(&units, hud_start) {
        let prose_start = skip_blank_lines(&units, hud.end);
        return StageMessageContent {
            segments,
            hud: Some(StageHud {
                start: neural_end,
                end: prose_start,
                summary: hud.summary,
            }),
            has_neural_chain: true,
            pending_comment_start: None,
            pending_hud_start: None,
        };
    }

    StageMessageContent {
        segments,
        hud: None,
        has_neural_chain: true,
        pending_comment_start: None,
        pending_hud_start: streaming.then_some(neural_end),
    }
}

pub fn normal_stage_markdown_segments(parsed: &StageMessageContent) -> Vec<MessageCommentSegment> {
    let hidden_start = parsed
        .hud
        .as_ref()
        .map(|h| h.start)
        .or(parsed.pending_hud_start)
        .or(parsed.pending_comment_start);
    let hidden_end = parsed.hud.as_ref().map(|h| h.end);
    let mut visible = Vec::new();

    for segment in &parsed.segments {
        if segment.kind == SegmentKind::Comment {
            continue;
        }
        let Some(h_start) = hidden_start else {
            visible.push(segment.clone());
            continue;
        };
        if segment.end <= h_start {
            visible.push(segment.clone());
            continue;
        }
        let Some(h_end) = hidden_end else {
            if segment.start < h_start {
                visible.push(slice_segment(
                    segment,
                    segment.start,
                    h_start,
                    visible.len(),
                ));
            }
            continue;
        };
        if segment.start >= h_end {
            visible.push(segment.clone());
            continue;
        }
        if segment.start < h_start {
            visible.push(slice_segment(
                segment,
                segment.start,
                h_start,
                visible.len(),
            ));
        }
        if segment.end > h_end {
            visible.push(slice_segment(segment, h_end, segment.end, visible.len()));
        }
    }
    visible
}

pub fn normal_stage_render_parts(parsed: &StageMessageContent) -> Vec<StageNormalRenderPart> {
    let visible = normal_stage_markdown_segments(parsed);
    let visible_by_id: BTreeMap<String, MessageCommentSegment> =
        visible.iter().map(|s| (s.id.clone(), s.clone())).collect();
    let mut parts = Vec::new();
    for segment in &parsed.segments {
        if segment.kind == SegmentKind::Comment {
            parts.push(StageNormalRenderPart::Anchor {
                id: segment.id.clone(),
            });
            continue;
        }
        if let Some(direct) = visible_by_id.get(&segment.id) {
            parts.push(StageNormalRenderPart::Markdown {
                segment: direct.clone(),
            });
            continue;
        }
        let prefix = format!("{}:visible:", segment.id);
        for v in &visible {
            if v.id.starts_with(&prefix) {
                parts.push(StageNormalRenderPart::Markdown { segment: v.clone() });
            }
        }
    }
    parts
}

fn scan_message_comments(
    content: &str,
    message_id: &str,
) -> (Vec<MessageCommentSegment>, Option<usize>) {
    let units: Vec<u16> = content.encode_utf16().collect();
    scan_message_comments_u16(&units, message_id)
}

fn scan_message_comments_u16(
    units: &[u16],
    message_id: &str,
) -> (Vec<MessageCommentSegment>, Option<usize>) {
    let mut segments = Vec::new();
    let mut markdown_start = 0usize;
    let mut index = 0usize;
    let mut inline_ticks = 0usize;
    let mut fence: Option<(u16, usize)> = None;
    let mut pending_comment_start = None;

    let open_comment: [u16; 4] = ['<' as u16, '!' as u16, '-' as u16, '-' as u16];
    let close_comment: [u16; 3] = ['-' as u16, '-' as u16, '>' as u16];

    let push =
        |segments: &mut Vec<MessageCommentSegment>, kind: SegmentKind, start: usize, end: usize| {
            if end <= start {
                return;
            }
            let id = format!("stage-segment:{message_id}:{}", segments.len());
            segments.push(MessageCommentSegment {
                id,
                kind,
                raw: String::from_utf16_lossy(&units[start..end]),
                start,
                end,
            });
        };

    while index < units.len() {
        if is_line_start(units, index)
            && let Some((marker, length, width)) = read_fence(units, index)
            && fence.is_none_or(|(f_marker, f_len)| marker == f_marker && length >= f_len)
        {
            fence = if fence.is_some() {
                None
            } else {
                Some((marker, length))
            };
            index += width;
            continue;
        }

        if fence.is_some() {
            index += 1;
            continue;
        }

        if units[index] == '`' as u16 {
            let run = count_run(units, index, '`' as u16);
            if inline_ticks == 0 {
                inline_ticks = run;
            } else if run == inline_ticks {
                inline_ticks = 0;
            }
            index += run;
            continue;
        }

        if inline_ticks == 0 && starts_with_u16(units, index, &open_comment) {
            if let Some(rel_close) = find_u16_subslice(&units[index + 4..], &close_comment) {
                push(&mut segments, SegmentKind::Markdown, markdown_start, index);
                let end = index + 4 + rel_close + 3;
                push(&mut segments, SegmentKind::Comment, index, end);
                markdown_start = end;
                index = end;
                continue;
            }
            pending_comment_start = Some(index);
            break;
        }

        index += 1;
    }

    push(
        &mut segments,
        SegmentKind::Markdown,
        markdown_start,
        units.len(),
    );
    (segments, pending_comment_start)
}

fn read_stage_hud(units: &[u16], start: usize) -> Option<StageHud> {
    let expected = [
        "【Status】",
        "[Space-Time]",
        "[Physical]",
        "[Psychology]",
        "[Beat]",
        "[Impression]",
    ];
    let mut cursor = start;
    let mut lines = Vec::with_capacity(expected.len());
    for marker in expected {
        let (text, next_end) = read_line(units, cursor)?;
        if !text.starts_with(marker) {
            return None;
        }
        lines.push(text);
        cursor = next_end;
    }
    let prose_start = skip_whitespace(units, cursor);
    if prose_start >= units.len() {
        return None;
    }
    let beat = lines[4].strip_prefix("[Beat]").unwrap_or("").trim();
    let psychology = lines[3].strip_prefix("[Psychology]").unwrap_or("").trim();
    let detail: Vec<&str> = [beat, psychology]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    let summary = if detail.is_empty() {
        "Status".into()
    } else {
        format!("Status: {}", detail.join(" | "))
    };
    Some(StageHud {
        start,
        end: cursor,
        summary,
    })
}

fn read_line(units: &[u16], start: usize) -> Option<(String, usize)> {
    if start >= units.len() {
        return None;
    }
    match units[start..].iter().position(|&u| u == '\n' as u16) {
        Some(rel) => {
            let line_end = start + rel;
            let trimmed_end = if line_end > start && units[line_end - 1] == '\r' as u16 {
                line_end - 1
            } else {
                line_end
            };
            Some((
                String::from_utf16_lossy(&units[start..trimmed_end]),
                line_end + 1,
            ))
        }
        None => {
            let trimmed_end = if units.last() == Some(&('\r' as u16)) {
                units.len() - 1
            } else {
                units.len()
            };
            Some((
                String::from_utf16_lossy(&units[start..trimmed_end]),
                units.len(),
            ))
        }
    }
}

fn slice_segment(
    segment: &MessageCommentSegment,
    start: usize,
    end: usize,
    ordinal: usize,
) -> MessageCommentSegment {
    let units: Vec<u16> = segment.raw.encode_utf16().collect();
    let local_start = start.saturating_sub(segment.start).min(units.len());
    let local_end = end.saturating_sub(segment.start).min(units.len());
    MessageCommentSegment {
        id: format!("{}:visible:{ordinal}", segment.id),
        kind: segment.kind,
        raw: String::from_utf16_lossy(&units[local_start..local_end]),
        start,
        end,
    }
}

fn skip_whitespace(units: &[u16], mut index: usize) -> usize {
    while index < units.len() && is_ws(units[index]) {
        index += 1;
    }
    index
}

fn skip_blank_lines(units: &[u16], mut cursor: usize) -> usize {
    while cursor < units.len() {
        let Some(rel_nl) = units[cursor..].iter().position(|&u| u == '\n' as u16) else {
            return cursor;
        };
        let line_end = cursor + rel_nl;
        let line = &units[cursor..line_end];
        if !line.iter().all(|&u| u == '\r' as u16 || is_ws(u)) {
            return cursor;
        }
        cursor = line_end + 1;
    }
    cursor
}

fn is_ws(u: u16) -> bool {
    matches!(
        u,
        0x0009..=0x000D
            | 0x0020
            | 0x00A0
            | 0x1680
            | 0x2000..=0x200A
            | 0x2028
            | 0x2029
            | 0x202F
            | 0x205F
            | 0x3000
            | 0xFEFF
    )
}

fn is_line_start(units: &[u16], index: usize) -> bool {
    index == 0 || units[index - 1] == '\n' as u16
}

fn read_fence(units: &[u16], index: usize) -> Option<(u16, usize, usize)> {
    let mut spaces = 0usize;
    while spaces < 3 && units.get(index + spaces) == Some(&(' ' as u16)) {
        spaces += 1;
    }
    let marker = *units.get(index + spaces)?;
    if marker != '`' as u16 && marker != '~' as u16 {
        return None;
    }
    let length = count_run(units, index + spaces, marker);
    (length >= 3).then_some((marker, length, spaces + length))
}

fn count_run(units: &[u16], index: usize, marker: u16) -> usize {
    units[index..].iter().take_while(|&&u| u == marker).count()
}

fn starts_with_u16(units: &[u16], index: usize, needle: &[u16]) -> bool {
    units
        .get(index..index + needle.len())
        .is_some_and(|slice| slice == needle)
}

fn find_u16_subslice(haystack: &[u16], needle: &[u16]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}
