//! Unified read-only reading document model, styled row layout with logical
//! anchors, and pure projection of all 13 non-composer `BottomSurfaceMode`
//! variants from existing display data only.

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;
use vesicle_config::ProviderRegistry;

use crate::{
    commands::OptionItem,
    format::{display_width, wrap_display_lines},
    markdown::render_markdown,
    panels::{
        BottomSurfaceKind, BottomSurfaceMode, BranchBundleStatus, BranchConfirmKind, BranchRow,
        GateFocusTarget, MigrationFindingSeverity, branch_confirm_options,
        gate_summary_line_budget, process_shell_display, quality_decision_items,
        render_gate_summary_text, rewind_restore_options, wrap_gate_summary,
    },
    theme::ThemePalette,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReadingTone {
    #[default]
    Normal,
    Muted,
    Warning,
    Danger,
    Title,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadingBlock {
    Heading(String),
    Markdown(String),
    Literal(String),
    KeyValue { label: String, value: String },
    Notice(String),
    Warning(String),
    Danger(String),
}

impl ReadingBlock {
    fn plain_text_for_budget(&self) -> String {
        match self {
            Self::Heading(text)
            | Self::Markdown(text)
            | Self::Literal(text)
            | Self::Notice(text)
            | Self::Warning(text)
            | Self::Danger(text) => text.clone(),
            Self::KeyValue { label, value } => format!("{label}: {value}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadingDocument {
    pub kind: BottomSurfaceKind,
    pub identity: String,
    pub key: String,
    pub title: String,
    pub blocks: Vec<ReadingBlock>,
    pub hidden: bool,
    pub enabled: bool,
}

impl ReadingDocument {
    /// Construct a reading document with `title` placed ONCE at `blocks[0]` as
    /// a `ReadingBlock::Heading` (wrapped inside the scrollable body, never
    /// duplicated in a sticky header).
    pub fn new(
        kind: BottomSurfaceKind,
        identity: impl Into<String>,
        key: impl Into<String>,
        title: impl Into<String>,
        body: Vec<ReadingBlock>,
        hidden: bool,
        enabled: bool,
    ) -> Self {
        let title = title.into();
        let mut blocks = Vec::with_capacity(body.len() + 1);
        blocks.push(ReadingBlock::Heading(title.clone()));
        blocks.extend(body);
        Self {
            kind,
            identity: identity.into(),
            key: key.into(),
            title,
            blocks,
            hidden,
            enabled,
        }
    }
}

/// Logical anchor identifying a rendered row across terminal width changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadingAnchor {
    pub block: usize,
    pub node: Option<String>,
    pub line: Option<usize>,
    pub offset: usize,
    pub gap: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadingRow {
    pub anchor: ReadingAnchor,
    pub line: Line<'static>,
}

/// Sanitize text for read-only display: normalize line endings, strip ANSI CSI
/// escapes, expand tabs to 4 spaces, and drop control characters.
pub fn reading_text(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    let mut chars = normalized.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for seq_ch in chars.by_ref() {
                if ('@'..='~').contains(&seq_ch) {
                    break;
                }
            }
            continue;
        }
        if ch == '\t' {
            out.push_str("    ");
            continue;
        }
        if ch == '\n' {
            out.push('\n');
            continue;
        }
        let code = ch as u32;
        if code <= 0x1f || (0x7f..=0x9f).contains(&code) {
            continue;
        }
        out.push(ch);
    }
    out
}

/// Lay out a `ReadingDocument` into styled Ratatui `Line<'static>` rows with
/// exact `(block, node, line, offset, gap)` anchors.
///
/// - `Markdown` blocks render through `vesicle_tui::markdown::render_markdown`
///   and preserve styled spans across soft-wrap boundaries.
/// - `Literal` blocks render verbatim without Markdown interpretation.
/// - The document title appears ONCE inside the scrollable rows (never
///   duplicated in a sticky header).
pub fn build_reading_rows(
    doc: &ReadingDocument,
    width: usize,
    palette: &ThemePalette,
) -> Vec<ReadingRow> {
    let columns = width.max(1);
    let mut rows = Vec::new();

    if doc.blocks.is_empty() && !doc.title.is_empty() {
        let style = Style::default()
            .fg(palette.brand)
            .add_modifier(Modifier::BOLD);
        push_wrapped_plain_block(&mut rows, 0, "heading", &doc.title, style, columns);
        return rows;
    }

    for (block_idx, block) in doc.blocks.iter().enumerate() {
        match block {
            ReadingBlock::Heading(text) => {
                let style = Style::default()
                    .fg(palette.brand)
                    .add_modifier(Modifier::BOLD);
                push_wrapped_plain_block(&mut rows, block_idx, "heading", text, style, columns);
            }
            ReadingBlock::Markdown(source) => {
                let clean = reading_text(source);
                let rendered = render_markdown(&clean, palette);
                for (logical_line, styled_line) in rendered.lines.into_iter().enumerate() {
                    push_wrapped_styled_line(
                        &mut rows,
                        block_idx,
                        "md",
                        logical_line,
                        styled_line,
                        columns,
                    );
                }
            }
            ReadingBlock::Literal(text) => {
                let style = Style::default().fg(palette.text_primary);
                push_wrapped_plain_block(&mut rows, block_idx, "literal", text, style, columns);
            }
            ReadingBlock::KeyValue { label, value } => {
                let clean_label = reading_text(label);
                let clean_value = reading_text(value);
                let combined = Line::from(vec![
                    Span::styled(
                        format!("{clean_label}: "),
                        Style::default()
                            .fg(palette.text_muted)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(clean_value, Style::default().fg(palette.text_primary)),
                ]);
                push_wrapped_styled_line(&mut rows, block_idx, "kv", 0, combined, columns);
            }
            ReadingBlock::Notice(text) => {
                push_wrapped_plain_block(
                    &mut rows,
                    block_idx,
                    "notice",
                    text,
                    tone_style(ReadingTone::Muted, palette),
                    columns,
                );
            }
            ReadingBlock::Warning(text) => {
                push_wrapped_plain_block(
                    &mut rows,
                    block_idx,
                    "warning",
                    text,
                    tone_style(ReadingTone::Warning, palette),
                    columns,
                );
            }
            ReadingBlock::Danger(text) => {
                push_wrapped_plain_block(
                    &mut rows,
                    block_idx,
                    "danger",
                    text,
                    tone_style(ReadingTone::Danger, palette),
                    columns,
                );
            }
        }
    }

    rows
}

fn tone_style(tone: ReadingTone, palette: &ThemePalette) -> Style {
    let fg: Color = match tone {
        ReadingTone::Danger => palette.error,
        ReadingTone::Warning => palette.warn,
        ReadingTone::Muted => palette.text_dim,
        ReadingTone::Title => palette.brand,
        ReadingTone::Normal => palette.text_primary,
    };
    let mut style = Style::default().fg(fg);
    if tone == ReadingTone::Title {
        style = style.add_modifier(Modifier::BOLD);
    }
    style
}

fn push_wrapped_plain_block(
    rows: &mut Vec<ReadingRow>,
    block_idx: usize,
    node: &str,
    raw: &str,
    style: Style,
    columns: usize,
) {
    let source = reading_text(raw);
    for (logical_line, line_text) in source.split('\n').enumerate() {
        if line_text.is_empty() {
            rows.push(ReadingRow {
                anchor: ReadingAnchor {
                    block: block_idx,
                    node: Some(node.to_owned()),
                    line: Some(logical_line),
                    offset: 0,
                    gap: Some(0),
                },
                line: Line::default(),
            });
            continue;
        }
        let mut current = String::new();
        let mut current_width = 0usize;
        let mut start_offset = 0usize;
        let mut char_col = 0usize;
        for grapheme in line_text.graphemes(true) {
            let gw = display_width(grapheme);
            if !current.is_empty() && current_width + gw > columns {
                rows.push(ReadingRow {
                    anchor: ReadingAnchor {
                        block: block_idx,
                        node: Some(node.to_owned()),
                        line: Some(logical_line),
                        offset: start_offset,
                        gap: Some(0),
                    },
                    line: Line::from(Span::styled(std::mem::take(&mut current), style)),
                });
                current_width = 0;
                start_offset = char_col;
            }
            current.push_str(grapheme);
            current_width += gw;
            char_col += grapheme.chars().count();
        }
        rows.push(ReadingRow {
            anchor: ReadingAnchor {
                block: block_idx,
                node: Some(node.to_owned()),
                line: Some(logical_line),
                offset: start_offset,
                gap: Some(0),
            },
            line: Line::from(Span::styled(current, style)),
        });
    }
}

fn push_wrapped_styled_line(
    rows: &mut Vec<ReadingRow>,
    block_idx: usize,
    node: &str,
    logical_line: usize,
    styled_line: Line<'static>,
    columns: usize,
) {
    if styled_line.spans.is_empty() || styled_line.spans.iter().all(|s| s.content.is_empty()) {
        rows.push(ReadingRow {
            anchor: ReadingAnchor {
                block: block_idx,
                node: Some(node.to_owned()),
                line: Some(logical_line),
                offset: 0,
                gap: Some(0),
            },
            line: Line::default(),
        });
        return;
    }

    let mut current_spans: Vec<Span<'static>> = Vec::new();
    let mut current_width = 0usize;
    let mut start_offset = 0usize;
    let mut char_col = 0usize;

    let flush_row =
        |rows: &mut Vec<ReadingRow>, spans: &mut Vec<Span<'static>>, start_offset: usize| {
            rows.push(ReadingRow {
                anchor: ReadingAnchor {
                    block: block_idx,
                    node: Some(node.to_owned()),
                    line: Some(logical_line),
                    offset: start_offset,
                    gap: Some(0),
                },
                line: Line::from(std::mem::take(spans)),
            });
        };

    for span in styled_line.spans {
        let style = span.style;
        let text = span.content.into_owned();
        let mut span_buf = String::new();
        for grapheme in text.graphemes(true) {
            if grapheme == "\n" {
                if !span_buf.is_empty() {
                    current_spans.push(Span::styled(std::mem::take(&mut span_buf), style));
                }
                flush_row(rows, &mut current_spans, start_offset);
                current_width = 0;
                char_col += 1;
                start_offset = char_col;
                continue;
            }
            let gw = display_width(grapheme);
            if current_width > 0 && current_width + gw > columns {
                if !span_buf.is_empty() {
                    current_spans.push(Span::styled(std::mem::take(&mut span_buf), style));
                }
                flush_row(rows, &mut current_spans, start_offset);
                current_width = 0;
                start_offset = char_col;
            }
            span_buf.push_str(grapheme);
            current_width += gw;
            char_col += grapheme.chars().count();
        }
        if !span_buf.is_empty() {
            current_spans.push(Span::styled(span_buf, style));
        }
    }

    if !current_spans.is_empty() {
        flush_row(rows, &mut current_spans, start_offset);
    }
}

/// Resolve the row index matching `anchor` in `rows`, matching TS
/// `readingAnchorIndex` semantics so resizing preserves logical position.
pub fn reading_anchor_index(rows: &[ReadingRow], anchor: &ReadingAnchor) -> usize {
    if rows.is_empty() {
        return 0;
    }
    if anchor.node.is_some() {
        let mut matched: Option<usize> = None;
        for (idx, row) in rows.iter().enumerate() {
            if row.anchor.block != anchor.block || row.anchor.node != anchor.node {
                continue;
            }
            let row_line = row.anchor.line.unwrap_or(0);
            let target_line = anchor.line.unwrap_or(0);
            if row_line > target_line {
                continue;
            }
            if row_line == target_line && row.anchor.offset > anchor.offset {
                continue;
            }
            if row_line == target_line
                && row.anchor.offset == anchor.offset
                && row.anchor.gap.unwrap_or(0) > anchor.gap.unwrap_or(0)
            {
                continue;
            }
            matched = Some(idx);
        }
        if let Some(idx) = matched {
            return idx;
        }
        return rows
            .iter()
            .position(|row| row.anchor.block == anchor.block)
            .unwrap_or(0);
    }

    let mut result = 0usize;
    for (idx, row) in rows.iter().enumerate() {
        if row.anchor.block > anchor.block
            || (row.anchor.block == anchor.block && row.anchor.offset > anchor.offset)
        {
            break;
        }
        result = idx;
    }
    result
}

pub struct ReadingProjectionOptions<'a> {
    pub width: u16,
    pub height: u16,
    pub registry: Option<&'a ProviderRegistry>,
}

/// Pure projection of all 13 non-composer `BottomSurfaceMode` variants using
/// already loaded display state only (zero disk/provider fetches).
pub fn project_reading_document(
    mode: &BottomSurfaceMode<'_>,
    options: &ReadingProjectionOptions<'_>,
) -> Option<ReadingDocument> {
    let total_width = usize::from(options.width);
    let inner_width = total_width.saturating_sub(4).max(1);
    let total_height = usize::from(options.height);

    let make = |kind: BottomSurfaceKind,
                identity: String,
                key: String,
                title: String,
                blocks: Vec<ReadingBlock>,
                reserved: usize,
                enabled: bool|
     -> ReadingDocument {
        let wrapped_count: usize = blocks
            .iter()
            .map(|block| wrap_display_lines(&block.plain_text_for_budget(), inner_width).len())
            .sum();
        let hidden = display_width(&title) > inner_width
            || wrapped_count > total_height.saturating_sub(reserved).max(1);
        ReadingDocument::new(kind, identity, key, title, blocks, hidden, enabled)
    };

    let item_doc = |kind: BottomSurfaceKind,
                    identity: &str,
                    title: String,
                    item: Option<&OptionItem>,
                    key: String,
                    busy: bool|
     -> Option<ReadingDocument> {
        let item = item?;
        let detail = item.detail.as_deref().unwrap_or("");
        let mut doc = make(
            kind,
            identity.to_owned(),
            key,
            title.clone(),
            vec![
                ReadingBlock::Literal(item.label.clone()),
                ReadingBlock::Literal(detail.to_owned()),
            ],
            3,
            !busy,
        );
        doc.hidden |= display_width(&item.label) > 22
            || display_width(detail) > total_width.saturating_sub(27).max(8)
            || display_width(&title) > inner_width.saturating_sub(39)
            || item.label.contains(['\r', '\n'])
            || detail.contains(['\r', '\n']);
        Some(doc)
    };

    let error_doc = |kind: BottomSurfaceKind,
                     identity: &str,
                     title: &str,
                     error: &str,
                     busy: bool|
     -> ReadingDocument {
        let mut doc = make(
            kind,
            identity.to_owned(),
            error.to_owned(),
            title.to_owned(),
            vec![ReadingBlock::Danger(error.to_owned())],
            total_height,
            !busy,
        );
        doc.hidden =
            error.contains(['\r', '\n']) || display_width(error) > total_width.saturating_sub(11);
        doc
    };

    match mode {
        BottomSurfaceMode::Composer => None,

        BottomSurfaceMode::Yolo(state) => Some(make(
            BottomSurfaceKind::Yolo,
            "yolo".to_owned(),
            state.stage.number().to_string(),
            format!("DANGER · Enable YOLO ({}/2)", state.stage.number()),
            vec![ReadingBlock::Danger(state.description().to_owned())],
            6,
            true,
        )),

        BottomSurfaceMode::SessionMigration(state) => {
            let title = if state.is_blocking() {
                "BLOCKED · Session Harness migration".to_owned()
            } else {
                format!(
                    "DANGER · Migrate session Harness baseline ({}/2)",
                    state.stage.number()
                )
            };
            let identity_line = state.identity_line();
            let mut blocks = vec![
                ReadingBlock::KeyValue {
                    label: "Baseline".to_owned(),
                    value: identity_line.clone(),
                },
                ReadingBlock::Warning(state.description().to_owned()),
            ];
            for finding in state.ordered_findings() {
                let text = format!(
                    "{}: {}",
                    match finding.severity {
                        MigrationFindingSeverity::Blocking => "blocking",
                        MigrationFindingSeverity::Warning => "warning",
                    },
                    finding.message
                );
                blocks.push(match finding.severity {
                    MigrationFindingSeverity::Blocking => ReadingBlock::Danger(text),
                    MigrationFindingSeverity::Warning => ReadingBlock::Warning(text),
                });
            }
            if state.is_blocking() {
                blocks.push(ReadingBlock::Warning(
                    "Resolve the findings or start a new session; migration is refused.".to_owned(),
                ));
            }
            let mut doc = make(
                BottomSurfaceKind::SessionMigration,
                format!("migration:{}", state.report.session_id),
                state.stage.number().to_string(),
                title,
                blocks,
                6,
                !state.busy,
            );
            doc.hidden |= display_width(&identity_line) > inner_width;
            Some(doc)
        }

        BottomSurfaceMode::Permission(state) => {
            let mut blocks = vec![ReadingBlock::Literal(state.metadata_line())];
            if let Some(plan) = &state.request.execution_plan {
                let bg = if plan.run_in_background {
                    " · background"
                } else {
                    ""
                };
                blocks.push(ReadingBlock::KeyValue {
                    label: "Shell".to_owned(),
                    value: format!("{}{bg}", process_shell_display(plan)),
                });
                if !plan.executable_path.is_empty() {
                    blocks.push(ReadingBlock::KeyValue {
                        label: "Interpreter".to_owned(),
                        value: plan.executable_path.clone(),
                    });
                }
            }
            if let Some(warn) = state.authority_warning() {
                if state.request.permission_class
                    == vesicle_permissions::PermissionClass::ArbitraryExec
                {
                    blocks.push(ReadingBlock::Danger(warn.to_owned()));
                } else {
                    blocks.push(ReadingBlock::Warning(warn.to_owned()));
                }
            }
            let detail = state.formatted_detail();
            // Permission commands and JSON MUST remain literal — never Markdown!
            blocks.push(ReadingBlock::Literal(detail.clone()));

            let mut doc = make(
                BottomSurfaceKind::Permission,
                state.request.id.clone(),
                "permission".to_owned(),
                "Permission required".to_owned(),
                blocks,
                6,
                state.is_reading_enabled(),
            );
            let has_interp = state
                .request
                .execution_plan
                .as_ref()
                .is_some_and(|p| !p.executable_path.is_empty());
            let reject_rows = usize::from(state.focused == GateFocusTarget::Reject) * 2;
            let flexible = total_height
                .saturating_sub(7 + usize::from(has_interp) + reject_rows)
                .max(1);
            let warn_rows = state
                .authority_warning()
                .map_or(0, |w| wrap_display_lines(w, inner_width).len());
            let shown_warn = warn_rows.min(flexible.saturating_sub(1));
            doc.hidden = warn_rows > shown_warn
                || wrap_display_lines(&detail, inner_width.saturating_sub(1).max(1)).len()
                    > flexible.saturating_sub(shown_warn)
                || state.request.execution_plan.as_ref().is_some_and(|p| {
                    !p.executable_path.is_empty()
                        && display_width(&format!("Interpreter: {}", p.executable_path))
                            > inner_width
                })
                || display_width(&state.metadata_line()) > inner_width;
            Some(doc)
        }

        BottomSurfaceMode::Quality(state) => {
            let decision = &state.decision;
            let title = match decision.reason {
                crate::panels::QualityDecisionReason::Interrupted => {
                    "Revision interrupted".to_owned()
                }
                crate::panels::QualityDecisionReason::Exhausted => "Revision exhausted".to_owned(),
            };
            let mut blocks = vec![
                ReadingBlock::Warning("Current version is not confirmed clean".to_owned()),
                ReadingBlock::KeyValue {
                    label: "Summary".to_owned(),
                    value: format!(
                        "{} findings · {}",
                        decision.finding_count, decision.producer
                    ),
                },
            ];
            for target in &decision.targets {
                blocks.push(ReadingBlock::Literal(
                    target
                        .path
                        .clone()
                        .unwrap_or_else(|| "assistant response".to_owned()),
                ));
            }
            for item in quality_decision_items(decision) {
                blocks.push(ReadingBlock::KeyValue {
                    label: item.label,
                    value: item.detail.unwrap_or_default(),
                });
            }
            let mut doc = make(
                BottomSurfaceKind::Quality,
                decision.id.clone(),
                "quality".to_owned(),
                title,
                blocks,
                6,
                !state.busy,
            );
            // Target and producer details are not all present in the compact list.
            doc.hidden = true;
            Some(doc)
        }

        BottomSurfaceMode::Question(state) => {
            let q = &state.request;
            let mut blocks = vec![ReadingBlock::Markdown(q.question.clone())];
            for (idx, opt) in q.options.iter().enumerate() {
                blocks.push(ReadingBlock::Markdown(format!(
                    "{}. {} - {}",
                    idx + 1,
                    opt.label,
                    opt.description
                )));
            }
            let mut doc = make(
                BottomSurfaceKind::Question,
                format!("question:{}:{}", q.header, q.question),
                "question".to_owned(),
                q.header.clone(),
                blocks,
                4,
                !state.busy,
            );
            let composer = if state.composer_is_active() { 2 } else { 0 };
            let shown_options = total_height
                .saturating_sub(4 + composer)
                .min(q.options.len())
                .max(1);
            let question_budget = total_height
                .saturating_sub(3 + shown_options + composer)
                .max(1);
            doc.hidden = shown_options < q.options.len()
                || wrap_display_lines(&q.question, inner_width.saturating_sub(1).max(1)).len()
                    > question_budget
                || q.options.iter().enumerate().any(|(i, opt)| {
                    opt.label.contains(['\r', '\n'])
                        || opt.description.contains(['\r', '\n'])
                        || display_width(&format!("{}. {} - {}", i + 1, opt.label, opt.description))
                            > inner_width.saturating_sub(1)
                })
                || q.header.contains(['\r', '\n'])
                || display_width(&q.header) > inner_width.saturating_sub(48).max(8);
            Some(doc)
        }

        BottomSurfaceMode::Gate(state) => {
            let mut blocks = vec![ReadingBlock::Markdown(state.gate.summary.clone())];
            if let Some(opts) = &state.gate.options {
                for opt in opts {
                    blocks.push(ReadingBlock::KeyValue {
                        label: opt.decision.as_str().to_owned(),
                        value: opt.label.clone(),
                    });
                }
            }
            let title = format!("Stop Gate: {}", state.gate.gate);
            let mut doc = make(
                BottomSurfaceKind::Gate,
                format!("gate:{}:{}", state.gate.gate, state.gate.summary),
                "gate".to_owned(),
                title.clone(),
                blocks,
                6,
                !state.busy,
            );
            let compact_budget = gate_summary_line_budget(
                total_height.saturating_sub(6).max(1),
                state.composer_is_active(),
                usize::from(state.engine_switch_pending),
            );
            doc.hidden = display_width(&title) > inner_width
                || wrap_gate_summary(
                    &render_gate_summary_text(&state.gate.summary),
                    inner_width.saturating_sub(1).max(31),
                )
                .len()
                    > compact_budget
                || state.gate.options.as_ref().is_some_and(|opts| {
                    opts.iter()
                        .any(|opt| display_width(&opt.label) > inner_width.saturating_sub(4))
                });
            Some(doc)
        }

        BottomSurfaceMode::Rewind(state) => {
            if let Some(err) = &state.error {
                return Some(error_doc(
                    BottomSurfaceKind::Rewind,
                    "rewind",
                    "Rewind error",
                    err,
                    state.busy,
                ));
            }
            let point = state.selected_point()?;
            let mut blocks = vec![
                ReadingBlock::Literal(point.content.clone()),
                ReadingBlock::KeyValue {
                    label: "Timestamp".to_owned(),
                    value: point.timestamp.clone(),
                },
            ];
            if state.target.is_some() {
                for opt in rewind_restore_options(point) {
                    blocks.push(ReadingBlock::Literal(opt.label().to_owned()));
                }
            }
            if let Some(stats) = &point.diff_stats {
                blocks.push(ReadingBlock::KeyValue {
                    label: "Files".to_owned(),
                    value: format!(
                        "{} · +{} -{}",
                        stats.files_changed.len(),
                        stats.insertions,
                        stats.deletions
                    ),
                });
                for file in &stats.files_changed {
                    blocks.push(ReadingBlock::Literal(file.clone()));
                }
                if !stats.files_changed.is_empty() {
                    blocks.push(ReadingBlock::Warning(
                        "Rewinding does not affect files edited manually outside Vesicle tools."
                            .to_owned(),
                    ));
                }
            }
            if point.checkpoint_tainted {
                blocks.push(ReadingBlock::Warning(
                    "This turn ran a host process; its file changes may not be restored."
                        .to_owned(),
                ));
            }
            if point.failed_turn {
                blocks.push(ReadingBlock::Warning(
                    "This turn failed before a reply; its prompt was not delivered to the provider."
                        .to_owned(),
                ));
            }
            if state.target.is_some() {
                blocks.push(ReadingBlock::Notice(
                    "Restore applies to the point before this message. Conversation restore forks the conversation; code restore changes files. Summarize summarizes messages after this point.".to_owned(),
                ));
            }
            let stage = if state.target.is_some() {
                "confirm"
            } else {
                "list"
            };
            Some(make(
                BottomSurfaceKind::Rewind,
                format!("rewind:{}", state.points.len()),
                format!("{stage}:{}", state.selected),
                "Rewind".to_owned(),
                blocks,
                total_height,
                !state.busy,
            ))
        }

        BottomSurfaceMode::Branch(state) => {
            if let Some(err) = &state.error {
                return Some(error_doc(
                    BottomSurfaceKind::Branch,
                    "branch",
                    "Candidate tree error",
                    err,
                    state.busy,
                ));
            }
            let rows = state.rows();
            let selected = rows.get(state.selected);
            let confirm = state.confirm.as_ref();
            let candidate = confirm
                .and_then(|c| c.candidate.as_ref())
                .or(match selected {
                    Some(BranchRow::Candidate { candidate, .. }) => Some(candidate),
                    _ => None,
                });
            let fork = confirm.map(|c| &c.fork).or(match selected {
                Some(BranchRow::Fork { fork, .. }) => Some(fork),
                _ => None,
            });
            if candidate.is_none() && fork.is_none() {
                return None;
            }
            let excerpt = candidate
                .map(|c| c.excerpt.clone())
                .or_else(|| fork.map(|f| f.prompt_excerpt.clone()))
                .unwrap_or_default();
            let mut blocks = vec![ReadingBlock::Literal(excerpt)];
            if let Some(c) = candidate {
                blocks.push(ReadingBlock::KeyValue {
                    label: "Candidate".to_owned(),
                    value: format!(
                        "{} turns · {} · {}",
                        c.authored_turn_count,
                        c.bundle_status.as_str(),
                        c.ts
                    ),
                });
            }
            if let Some(c) = confirm {
                blocks.push(ReadingBlock::Notice(
                    match c.kind {
                        BranchConfirmKind::Regenerate => {
                            "A new candidate re-runs the turn; later turns leave the active branch."
                        }
                        BranchConfirmKind::Switch => {
                            "The active branch moves to this candidate; later turns on the current path are kept but hidden."
                        }
                    }
                    .to_owned(),
                ));
                for (_, label) in branch_confirm_options(c) {
                    blocks.push(ReadingBlock::Literal(label.to_owned()));
                }
                if let Some(stats) = &c.diff_stats {
                    blocks.push(ReadingBlock::KeyValue {
                        label: "Files".to_owned(),
                        value: format!(
                            "{} · +{} -{}",
                            stats.files_changed.len(),
                            stats.insertions,
                            stats.deletions
                        ),
                    });
                    for file in &stats.files_changed {
                        blocks.push(ReadingBlock::Literal(file.clone()));
                    }
                }
            }
            if candidate.is_some_and(|c| c.tainted) {
                blocks.push(ReadingBlock::Warning(
                    "This branch ran a host process; some file changes may be incomplete."
                        .to_owned(),
                ));
            }
            if candidate.is_some_and(|c| c.bundle_status != BranchBundleStatus::Bundled) {
                blocks.push(ReadingBlock::Warning(
                    "No saved file state for this candidate: files will not switch.".to_owned(),
                ));
            }
            let stage = match confirm.map(|c| c.kind) {
                Some(BranchConfirmKind::Switch) => "switch",
                Some(BranchConfirmKind::Regenerate) => "regenerate",
                None => "list",
            };
            let item_key = candidate
                .map(|c| c.root_uuid.as_str())
                .or_else(|| fork.map(|f| f.fork_record_uuid.as_str()))
                .unwrap_or("none");
            Some(make(
                BottomSurfaceKind::Branch,
                format!("branch:{}", state.forks.len()),
                format!("{stage}:{item_key}"),
                "Candidate tree".to_owned(),
                blocks,
                total_height,
                !state.busy,
            ))
        }

        BottomSurfaceMode::Session(state) => {
            let item = state.selected_session()?;
            let mut blocks = vec![
                ReadingBlock::Literal(
                    item.title
                        .clone()
                        .unwrap_or_else(|| item.session_id.clone()),
                ),
                ReadingBlock::KeyValue {
                    label: "Session".to_owned(),
                    value: item.session_id.clone(),
                },
                ReadingBlock::KeyValue {
                    label: "Preview".to_owned(),
                    value: item.preview.clone(),
                },
                ReadingBlock::KeyValue {
                    label: "History".to_owned(),
                    value: format!("{} records · {}", item.record_count, item.updated_at),
                },
            ];
            if let Some(gate) = &item.pending_gate {
                blocks.push(ReadingBlock::KeyValue {
                    label: format!("Gate ({})", gate.gate),
                    value: gate.summary.clone(),
                });
            }
            if let Some(eng) = &item.pending_engine_switch {
                blocks.push(ReadingBlock::KeyValue {
                    label: format!("Engine ({})", eng.target_engine),
                    value: eng.reason.clone(),
                });
            }
            if let Some(q) = &item.pending_user_question {
                blocks.push(ReadingBlock::KeyValue {
                    label: q.header.clone(),
                    value: q.question.clone(),
                });
            }
            if let Some(p) = &item.pending_permission {
                blocks.push(ReadingBlock::KeyValue {
                    label: format!("Permission ({})", p.tool),
                    value: p.command.clone().unwrap_or_default(),
                });
            }
            if let Some(qual) = &item.pending_quality {
                blocks.push(ReadingBlock::Warning(format!(
                    "Quality: {} · {} findings",
                    qual.state, qual.finding_count
                )));
            }
            Some(make(
                BottomSurfaceKind::Session,
                format!("session:{}", state.sessions.len()),
                item.session_id.clone(),
                "Resume Session".to_owned(),
                blocks,
                total_height,
                !state.busy,
            ))
        }

        BottomSurfaceMode::SkillPicker(state) => {
            let items = state.option_items();
            let selected = items.get(state.selected);
            let key = selected
                .map(|i| i.id.clone())
                .unwrap_or_else(|| "empty".to_owned());
            let mut doc = item_doc(
                BottomSurfaceKind::SkillPicker,
                "skill",
                state.title(),
                selected,
                key,
                state.busy,
            )?;
            if !state.task.value.trim().is_empty() {
                doc.blocks.push(ReadingBlock::KeyValue {
                    label: "Task".to_owned(),
                    value: state.task.value.clone(),
                });
            }
            Some(doc)
        }

        BottomSurfaceMode::QualityRewriteConfirm(state) => {
            let judge_line = state.judge_line();
            let mut doc = make(
                BottomSurfaceKind::QualityRewriteConfirm,
                format!(
                    "quality-rewrite:{}/{}:{}",
                    state.candidate.provider_alias,
                    state.candidate.model_id,
                    state.candidate.judge_timeout_ms
                ),
                state.stage.number().to_string(),
                format!(
                    "CONFIRM · Enable Review and Rewrite ({}/2)",
                    state.stage.number()
                ),
                vec![
                    ReadingBlock::Literal(judge_line.clone()),
                    ReadingBlock::Danger(state.description().to_owned()),
                ],
                6,
                !state.busy,
            );
            doc.hidden |= display_width(&judge_line) > inner_width;
            Some(doc)
        }

        BottomSurfaceMode::QualityPicker(state) => {
            let items = state.items(options.registry);
            let selected = items.get(state.selected);
            let key = format!(
                "{:?}:{}",
                state.step,
                selected.map(|i| i.id.as_str()).unwrap_or("")
            );
            item_doc(
                BottomSurfaceKind::QualityPicker,
                "quality-picker",
                state.title(),
                selected,
                key,
                state.busy,
            )
        }

        BottomSurfaceMode::Model(state) => {
            let items = options
                .registry
                .map(|reg| state.items(reg))
                .unwrap_or_default();
            let selected = items.get(state.selected);
            let key = format!(
                "{:?}:{}",
                state.step,
                selected.map(|i| i.id.as_str()).unwrap_or("")
            );
            item_doc(
                BottomSurfaceKind::Model,
                "model",
                state.title(),
                selected,
                key,
                state.busy,
            )
        }
    }
}
