use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use serde::Serialize;

use crate::format::display_width;
use crate::theme::{ThemeMode, ThemePalette};

mod preprocess;

pub use preprocess::prepare_markdown_for_display;

#[derive(Clone, Copy, Debug)]
enum ListKind {
    Unordered,
    Ordered(u64),
}

struct TableBuilder {
    alignments: Vec<Alignment>,
    header: Vec<Vec<Span<'static>>>,
    rows: Vec<Vec<Vec<Span<'static>>>>,
    in_head: bool,
    current_row: Vec<Vec<Span<'static>>>,
    current_cell: Vec<Span<'static>>,
}

impl TableBuilder {
    fn new(alignments: Vec<Alignment>) -> Self {
        Self {
            alignments,
            header: Vec::new(),
            rows: Vec::new(),
            in_head: false,
            current_row: Vec::new(),
            current_cell: Vec::new(),
        }
    }

    fn finish(self, palette: &ThemePalette) -> Vec<Line<'static>> {
        let col_count = self
            .alignments
            .len()
            .max(self.header.len())
            .max(self.rows.iter().map(Vec::len).max().unwrap_or(0));
        if col_count == 0 {
            return Vec::new();
        }

        let cell_width = |spans: &[Span<'static>]| -> usize {
            spans
                .iter()
                .map(|span| display_width(span.content.as_ref()))
                .sum()
        };

        let mut widths = vec![1usize; col_count];
        for (idx, cell) in self.header.iter().enumerate() {
            widths[idx] = widths[idx].max(cell_width(cell));
        }
        for row in &self.rows {
            for (idx, cell) in row.iter().enumerate() {
                widths[idx] = widths[idx].max(cell_width(cell));
            }
        }

        let border_style = Style::default().fg(palette.section_border);
        let header_mod = Modifier::BOLD;

        let render_row = |cells: &[Vec<Span<'static>>], is_header: bool| -> Line<'static> {
            let mut spans = Vec::new();
            for (col, &col_width) in widths.iter().enumerate().take(col_count) {
                if col > 0 {
                    spans.push(Span::styled(" │ ", border_style));
                }
                let cell = cells.get(col).map(Vec::as_slice).unwrap_or(&[]);
                let w = cell_width(cell);
                let pad = col_width.saturating_sub(w);
                let align = self.alignments.get(col).copied().unwrap_or(Alignment::None);
                let (left_pad, right_pad) = match align {
                    Alignment::Right => (pad, 0),
                    Alignment::Center => (pad / 2, pad - pad / 2),
                    Alignment::Left | Alignment::None => (0, pad),
                };
                if left_pad > 0 {
                    spans.push(Span::raw(" ".repeat(left_pad)));
                }
                for span in cell {
                    let style = if is_header {
                        span.style.add_modifier(header_mod)
                    } else {
                        span.style
                    };
                    spans.push(Span::styled(span.content.clone(), style));
                }
                if right_pad > 0 {
                    spans.push(Span::raw(" ".repeat(right_pad)));
                }
            }
            Line::from(spans)
        };

        let mut lines = Vec::new();
        if !self.header.is_empty() {
            lines.push(render_row(&self.header, true));
            let sep = widths
                .iter()
                .map(|&w| "─".repeat(w))
                .collect::<Vec<_>>()
                .join("─┼─");
            lines.push(Line::from(Span::styled(sep, border_style)));
        }
        for row in &self.rows {
            lines.push(render_row(row, false));
        }
        lines
    }
}

/// Render Markdown into styled Ratatui `Text<'static>` using the active palette.
///
/// Enforces Prism Vesicle's strict double-tilde strikethrough rule (`~literal~`
/// stays literal with visible tildes; `~~struck~~` applies `Modifier::CROSSED_OUT`
/// and conceals delimiters) and runs display-only preprocessing (subscripts,
/// LaTeX cleanup, formatting extensions) outside fenced and inline code.
pub fn render_markdown(source: &str, palette: &ThemePalette) -> Text<'static> {
    let prepared = prepare_markdown_for_display(source);
    let md = palette.markdown;
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut current_spans: Vec<Span<'static>> = Vec::new();
    let mut line_started = false;

    let mut heading_level: Option<HeadingLevel> = None;
    let mut bold_depth = 0usize;
    let mut italic_depth = 0usize;
    let mut strike_stack: Vec<bool> = Vec::new();
    let mut quote_depth = 0usize;
    let mut list_stack: Vec<ListKind> = Vec::new();
    let mut link_stack: Vec<String> = Vec::new();
    let mut in_code_block = false;
    let mut pending_item_prefix: Option<Vec<Span<'static>>> = None;
    let mut table: Option<TableBuilder> = None;

    let active_style = |heading_level: Option<HeadingLevel>,
                        bold_depth: usize,
                        italic_depth: usize,
                        strike_stack: &[bool],
                        quote_depth: usize,
                        link_depth: usize|
     -> Style {
        let mut style = Style::default().fg(md.default_fg);
        if let Some(level) = heading_level {
            let color = match level {
                HeadingLevel::H1 => md.heading_1,
                HeadingLevel::H2 => md.heading_2,
                HeadingLevel::H3 => md.heading_3,
                HeadingLevel::H4 | HeadingLevel::H5 | HeadingLevel::H6 => md.heading_4,
            };
            style = style.fg(color).add_modifier(Modifier::BOLD);
        }
        if quote_depth > 0 && heading_level.is_none() {
            style = style.fg(md.quote).add_modifier(Modifier::ITALIC);
        }
        if bold_depth > 0 {
            style = style.fg(md.strong).add_modifier(Modifier::BOLD);
        }
        if italic_depth > 0 {
            if bold_depth == 0 && heading_level.is_none() && quote_depth == 0 {
                style = style.fg(md.italic);
            }
            style = style.add_modifier(Modifier::ITALIC);
        }
        if link_depth > 0 {
            style = style.fg(md.link).add_modifier(Modifier::UNDERLINED);
        }
        if strike_stack.contains(&true) {
            style = style
                .fg(md.strikethrough)
                .add_modifier(Modifier::CROSSED_OUT | Modifier::DIM);
        }
        style
    };

    let flush_line = |lines: &mut Vec<Line<'static>>,
                      current_spans: &mut Vec<Span<'static>>,
                      line_started: &mut bool| {
        if *line_started || !current_spans.is_empty() {
            lines.push(Line::from(std::mem::take(current_spans)));
            *line_started = false;
        }
    };

    let push_blank_separator = |lines: &mut Vec<Line<'static>>| {
        if let Some(last) = lines.last()
            && !last.spans.is_empty()
        {
            lines.push(Line::default());
        }
    };

    let ensure_line_prefix =
        |current_spans: &mut Vec<Span<'static>>,
         line_started: &mut bool,
         quote_depth: usize,
         pending_item_prefix: &mut Option<Vec<Span<'static>>>| {
            if *line_started {
                return;
            }
            *line_started = true;
            if quote_depth > 0 {
                current_spans.push(Span::styled(
                    "› ".repeat(quote_depth),
                    Style::default().fg(md.quote),
                ));
            }
            if let Some(prefix) = pending_item_prefix.take() {
                current_spans.extend(prefix);
            }
        };

    for (event, range) in Parser::new_ext(&prepared, options).into_offset_iter() {
        match event {
            Event::Start(Tag::Paragraph) => {}
            Event::End(TagEnd::Paragraph) => {
                flush_line(&mut lines, &mut current_spans, &mut line_started);
                if list_stack.is_empty() {
                    push_blank_separator(&mut lines);
                }
            }
            Event::Start(Tag::Heading { level, .. }) => {
                flush_line(&mut lines, &mut current_spans, &mut line_started);
                push_blank_separator(&mut lines);
                heading_level = Some(level);
            }
            Event::End(TagEnd::Heading(_)) => {
                heading_level = None;
                flush_line(&mut lines, &mut current_spans, &mut line_started);
                push_blank_separator(&mut lines);
            }
            Event::Start(Tag::BlockQuote(_)) => {
                flush_line(&mut lines, &mut current_spans, &mut line_started);
                quote_depth += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                flush_line(&mut lines, &mut current_spans, &mut line_started);
                quote_depth = quote_depth.saturating_sub(1);
                if quote_depth == 0 {
                    push_blank_separator(&mut lines);
                }
            }
            Event::Start(Tag::List(first)) => {
                flush_line(&mut lines, &mut current_spans, &mut line_started);
                let kind = match first {
                    Some(start) => ListKind::Ordered(start),
                    None => ListKind::Unordered,
                };
                list_stack.push(kind);
            }
            Event::End(TagEnd::List(_)) => {
                flush_line(&mut lines, &mut current_spans, &mut line_started);
                list_stack.pop();
                if list_stack.is_empty() {
                    push_blank_separator(&mut lines);
                }
            }
            Event::Start(Tag::Item) => {
                flush_line(&mut lines, &mut current_spans, &mut line_started);
                let indent = "  ".repeat(list_stack.len().saturating_sub(1));
                let marker = match list_stack.last_mut() {
                    Some(ListKind::Ordered(next)) => {
                        let current = *next;
                        *next += 1;
                        format!("{current}. ")
                    }
                    _ => "• ".to_owned(),
                };
                let mut prefix = Vec::new();
                if !indent.is_empty() {
                    prefix.push(Span::raw(indent));
                }
                prefix.push(Span::styled(
                    marker,
                    Style::default()
                        .fg(md.list_marker)
                        .add_modifier(Modifier::BOLD),
                ));
                pending_item_prefix = Some(prefix);
            }
            Event::End(TagEnd::Item) => {
                flush_line(&mut lines, &mut current_spans, &mut line_started);
                pending_item_prefix = None;
            }
            Event::TaskListMarker(checked) => {
                let indent = "  ".repeat(list_stack.len().saturating_sub(1));
                let mut prefix = Vec::new();
                if !indent.is_empty() {
                    prefix.push(Span::raw(indent));
                }
                if checked {
                    prefix.push(Span::styled(
                        "☑ ",
                        Style::default()
                            .fg(md.list_checked)
                            .add_modifier(Modifier::BOLD),
                    ));
                } else {
                    prefix.push(Span::styled("☐ ", Style::default().fg(md.list_unchecked)));
                }
                pending_item_prefix = Some(prefix);
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                flush_line(&mut lines, &mut current_spans, &mut line_started);
                push_blank_separator(&mut lines);
                in_code_block = true;
                let lang = match kind {
                    CodeBlockKind::Fenced(lang) => lang.trim().to_owned(),
                    CodeBlockKind::Indented => String::new(),
                };
                let header = if lang.is_empty() {
                    "┌─ code ─".to_owned()
                } else {
                    format!("┌─ {lang} ─")
                };
                lines.push(Line::from(Span::styled(
                    header,
                    Style::default().fg(palette.text_muted),
                )));
            }
            Event::End(TagEnd::CodeBlock) => {
                in_code_block = false;
                lines.push(Line::from(Span::styled(
                    "└─",
                    Style::default().fg(palette.text_muted),
                )));
                push_blank_separator(&mut lines);
            }
            Event::Start(Tag::Strong) => bold_depth += 1,
            Event::End(TagEnd::Strong) => bold_depth = bold_depth.saturating_sub(1),
            Event::Start(Tag::Emphasis) => italic_depth += 1,
            Event::End(TagEnd::Emphasis) => italic_depth = italic_depth.saturating_sub(1),
            Event::Start(Tag::Strikethrough) => {
                let raw = &prepared[range];
                let is_double = raw.starts_with("~~") && raw.ends_with("~~");
                strike_stack.push(is_double);
                if !is_double {
                    let style = active_style(
                        heading_level,
                        bold_depth,
                        italic_depth,
                        &strike_stack,
                        quote_depth,
                        link_stack.len(),
                    );
                    if let Some(tb) = table.as_mut() {
                        tb.current_cell.push(Span::styled("~", style));
                    } else {
                        ensure_line_prefix(
                            &mut current_spans,
                            &mut line_started,
                            quote_depth,
                            &mut pending_item_prefix,
                        );
                        current_spans.push(Span::styled("~", style));
                    }
                }
            }
            Event::End(TagEnd::Strikethrough) => {
                if let Some(false) = strike_stack.pop() {
                    let style = active_style(
                        heading_level,
                        bold_depth,
                        italic_depth,
                        &strike_stack,
                        quote_depth,
                        link_stack.len(),
                    );
                    if let Some(tb) = table.as_mut() {
                        tb.current_cell.push(Span::styled("~", style));
                    } else {
                        ensure_line_prefix(
                            &mut current_spans,
                            &mut line_started,
                            quote_depth,
                            &mut pending_item_prefix,
                        );
                        current_spans.push(Span::styled("~", style));
                    }
                }
            }
            Event::Start(Tag::Link { dest_url, .. }) => {
                link_stack.push(dest_url.into_string());
            }
            Event::End(TagEnd::Link) => {
                if let Some(url) = link_stack.pop()
                    && !url.is_empty()
                {
                    let span = Span::styled(format!(" ({url})"), Style::default().fg(md.link));
                    if let Some(tb) = table.as_mut() {
                        tb.current_cell.push(span);
                    } else {
                        ensure_line_prefix(
                            &mut current_spans,
                            &mut line_started,
                            quote_depth,
                            &mut pending_item_prefix,
                        );
                        current_spans.push(span);
                    }
                }
            }
            Event::Start(Tag::Table(alignments)) => {
                flush_line(&mut lines, &mut current_spans, &mut line_started);
                push_blank_separator(&mut lines);
                table = Some(TableBuilder::new(alignments));
            }
            Event::Start(Tag::TableHead) => {
                if let Some(tb) = table.as_mut() {
                    tb.in_head = true;
                    tb.current_row.clear();
                }
            }
            Event::End(TagEnd::TableHead) => {
                if let Some(tb) = table.as_mut() {
                    tb.header = std::mem::take(&mut tb.current_row);
                    tb.in_head = false;
                }
            }
            Event::Start(Tag::TableRow) => {
                if let Some(tb) = table.as_mut() {
                    tb.current_row.clear();
                }
            }
            Event::End(TagEnd::TableRow) => {
                if let Some(tb) = table.as_mut() {
                    let row = std::mem::take(&mut tb.current_row);
                    if tb.in_head {
                        tb.header = row;
                    } else {
                        tb.rows.push(row);
                    }
                }
            }
            Event::Start(Tag::TableCell) => {
                if let Some(tb) = table.as_mut() {
                    tb.current_cell.clear();
                }
            }
            Event::End(TagEnd::TableCell) => {
                if let Some(tb) = table.as_mut() {
                    let cell = std::mem::take(&mut tb.current_cell);
                    tb.current_row.push(cell);
                }
            }
            Event::End(TagEnd::Table) => {
                if let Some(tb) = table.take() {
                    lines.extend(tb.finish(palette));
                    push_blank_separator(&mut lines);
                }
            }
            Event::Code(code) => {
                let mut style = Style::default().fg(md.code_inline);
                if strike_stack.contains(&true) {
                    style = style.add_modifier(Modifier::CROSSED_OUT | Modifier::DIM);
                }
                let span = Span::styled(code.into_string(), style);
                if let Some(tb) = table.as_mut() {
                    tb.current_cell.push(span);
                } else {
                    ensure_line_prefix(
                        &mut current_spans,
                        &mut line_started,
                        quote_depth,
                        &mut pending_item_prefix,
                    );
                    current_spans.push(span);
                }
            }
            Event::Text(text) => {
                if in_code_block {
                    let body = text.as_ref().strip_suffix('\n').unwrap_or(text.as_ref());
                    for code_line in body.split('\n') {
                        lines.push(Line::from(Span::styled(
                            code_line.strip_suffix('\r').unwrap_or(code_line).to_owned(),
                            Style::default().fg(md.code_block),
                        )));
                    }
                    continue;
                }
                let style = active_style(
                    heading_level,
                    bold_depth,
                    italic_depth,
                    &strike_stack,
                    quote_depth,
                    link_stack.len(),
                );
                let text_str = text.into_string();
                if let Some(tb) = table.as_mut() {
                    tb.current_cell.push(Span::styled(text_str, style));
                } else {
                    for (idx, part) in text_str.split('\n').enumerate() {
                        if idx > 0 {
                            flush_line(&mut lines, &mut current_spans, &mut line_started);
                        }
                        ensure_line_prefix(
                            &mut current_spans,
                            &mut line_started,
                            quote_depth,
                            &mut pending_item_prefix,
                        );
                        current_spans.push(Span::styled(part.to_owned(), style));
                    }
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some(tb) = table.as_mut() {
                    tb.current_cell.push(Span::raw(" "));
                } else {
                    flush_line(&mut lines, &mut current_spans, &mut line_started);
                }
            }
            Event::Rule => {
                flush_line(&mut lines, &mut current_spans, &mut line_started);
                push_blank_separator(&mut lines);
                lines.push(Line::from(Span::styled(
                    "────────────────────",
                    Style::default().fg(md.rule),
                )));
                push_blank_separator(&mut lines);
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                let raw = html.into_string();
                let style = Style::default().fg(md.default_fg);
                if let Some(tb) = table.as_mut() {
                    tb.current_cell.push(Span::styled(raw, style));
                } else {
                    for (idx, part) in raw.trim_end_matches('\n').split('\n').enumerate() {
                        if idx > 0 {
                            flush_line(&mut lines, &mut current_spans, &mut line_started);
                        }
                        ensure_line_prefix(
                            &mut current_spans,
                            &mut line_started,
                            quote_depth,
                            &mut pending_item_prefix,
                        );
                        current_spans.push(Span::styled(part.to_owned(), style));
                    }
                }
            }
            _ => {}
        }
    }

    flush_line(&mut lines, &mut current_spans, &mut line_started);
    while lines.last().is_some_and(|line| line.spans.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        lines.push(Line::default());
    }
    Text::from(lines)
}

/// Plain-text fallback rendering built from the same display-preprocessed parser.
pub fn render_markdown_plain_text(source: &str) -> String {
    let text = render_markdown(source, ThemePalette::for_mode(ThemeMode::Dark));
    text.lines
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EscapeDiagnostic {
    pub ok: bool,
    pub sample: String,
    pub rendered: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptDiagnostic {
    pub ok: bool,
    pub sample: String,
    pub rendered: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderCheck {
    pub name: &'static str,
    pub ok: bool,
    pub preview: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderingDiagnostic {
    pub ok: bool,
    pub line_count: usize,
    pub span_count: usize,
    pub checks: Vec<RenderCheck>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkdownRuntimeDiagnostic {
    pub ok: bool,
    pub engine: &'static str,
    pub strict_double_tilde: bool,
    pub escape: EscapeDiagnostic,
    pub subscript: SubscriptDiagnostic,
    pub rendering: RenderingDiagnostic,
}

/// Self-check of the `pulldown-cmark` + Ratatui markdown pipeline for
/// `vesicle-rust-dev debug markdown-runtime`.
pub fn markdown_runtime_diagnostic() -> MarkdownRuntimeDiagnostic {
    let palette = ThemePalette::for_mode(ThemeMode::Dark);

    // 1. Strict double-tilde strikethrough check.
    let strike_text = render_markdown("~literal~ and ~~struck~~", palette);
    let strike_rendered = strike_text.lines[0].to_string();
    let struck_spans: Vec<&str> = strike_text.lines[0]
        .spans
        .iter()
        .filter(|span| span.style.add_modifier.contains(Modifier::CROSSED_OUT))
        .map(|span| span.content.as_ref())
        .collect();
    let strict_double_tilde =
        strike_rendered == "~literal~ and struck" && struck_spans == ["struck"];

    // 2. Backslash escape check.
    let escape_sample = r"Escaped \~ and \* here";
    let escape_text = render_markdown(escape_sample, palette);
    let escape_rendered = escape_text.lines[0].to_string();
    let escape_has_no_format_mods = escape_text.lines[0].spans.iter().all(|span| {
        !span
            .style
            .add_modifier
            .intersects(Modifier::CROSSED_OUT | Modifier::ITALIC | Modifier::BOLD)
    });
    let escape = EscapeDiagnostic {
        ok: escape_rendered == "Escaped ~ and * here" && escape_has_no_format_mods,
        sample: escape_sample.to_owned(),
        rendered: escape_rendered,
    };

    // 3. Subscript transform outside inline code, untouched inside inline code.
    let subscript_sample = "H~2~O and `H~2~O`";
    let subscript_text = render_markdown(subscript_sample, palette);
    let subscript_rendered = subscript_text.lines[0].to_string();
    let subscript = SubscriptDiagnostic {
        ok: subscript_rendered == "H₂O and H~2~O",
        sample: subscript_sample.to_owned(),
        rendered: subscript_rendered,
    };

    // 4. Structured Ratatui styled span output check.
    let composite = concat!(
        "# Prism\n\n",
        "**Bold** and [docs](https://example.com) with $\\alpha + \\beta$\n\n",
        "- [x] Ready\n\n",
        "```rs\nlet x = \"$5\";\n```\n\n",
        "| Col | Val |\n",
        "| --- | --- |\n",
        "| a | 中文 |\n"
    );
    let rendered = render_markdown(composite, palette);
    let rendered_lines: Vec<String> = rendered.lines.iter().map(ToString::to_string).collect();
    let find_line = |needle: &str| -> String {
        rendered_lines
            .iter()
            .find(|line| line.contains(needle))
            .cloned()
            .unwrap_or_default()
    };
    let span_count: usize = rendered.lines.iter().map(|line| line.spans.len()).sum();

    let heading_ok = rendered.lines.first().is_some_and(|line| {
        line.to_string() == "Prism"
            && line
                .spans
                .iter()
                .any(|s| s.style.add_modifier.contains(Modifier::BOLD))
    });
    let link_line = find_line("docs (https://example.com)");
    let task_line = find_line("☑ Ready");
    let fence_line = find_line("┌─ rs ─");
    let code_line = find_line("let x = \"$5\";");
    let table_header_line = find_line("Col │ Val");
    let table_body_line = find_line("中文");

    let checks = vec![
        RenderCheck {
            name: "heading",
            ok: heading_ok,
            preview: rendered_lines.first().cloned().unwrap_or_default(),
        },
        RenderCheck {
            name: "link-and-latex",
            ok: !link_line.is_empty() && link_line.contains("α+β"),
            preview: link_line,
        },
        RenderCheck {
            name: "task-list",
            ok: !task_line.is_empty(),
            preview: task_line,
        },
        RenderCheck {
            name: "fenced-code",
            ok: !fence_line.is_empty() && !code_line.is_empty(),
            preview: fence_line,
        },
        RenderCheck {
            name: "table",
            ok: !table_header_line.is_empty() && !table_body_line.is_empty(),
            preview: table_header_line,
        },
    ];
    let rendering_ok =
        !rendered.lines.is_empty() && span_count > 0 && checks.iter().all(|check| check.ok);
    let rendering = RenderingDiagnostic {
        ok: rendering_ok,
        line_count: rendered.lines.len(),
        span_count,
        checks,
    };

    MarkdownRuntimeDiagnostic {
        ok: strict_double_tilde && escape.ok && subscript.ok && rendering.ok,
        engine: "ratatui-pulldown-cmark",
        strict_double_tilde,
        escape,
        subscript,
        rendering,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_double_tilde_keeps_single_tilde_literal_and_strikes_doubled() {
        let palette = ThemePalette::for_mode(ThemeMode::Dark);
        let rendered = render_markdown("~字面~ 和 ~~已替换~~", palette);
        assert_eq!(rendered.lines[0].to_string(), "~字面~ 和 已替换");
        let struck: Vec<&str> = rendered.lines[0]
            .spans
            .iter()
            .filter(|span| span.style.add_modifier.contains(Modifier::CROSSED_OUT))
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(struck, ["已替换"]);

        // Unclosed doubled tilde stays literal.
        assert_eq!(
            render_markdown("~~待确认", palette).lines[0].to_string(),
            "~~待确认"
        );
    }

    #[test]
    fn preprocess_transforms_latex_and_subscripts_outside_code_only() {
        assert_eq!(
            prepare_markdown_for_display("Euler: $e^{i\\pi}+1=0$."),
            "Euler: eⁱπ+1=0."
        );
        assert_eq!(
            prepare_markdown_for_display("$$\\frac{a}{b} = \\sqrt{x}$$"),
            "⟦ (a)/(b)=√(x) ⟧"
        );
        assert_eq!(
            prepare_markdown_for_display(
                "```ts\nconst price = \"$5\";\nconst f = \"$x^2$\";\n```\nOutside $x^2$."
            ),
            "```ts\nconst price = \"$5\";\nconst f = \"$x^2$\";\n```\nOutside x²."
        );
        assert_eq!(
            prepare_markdown_for_display(
                "H~2~O and `H~2~O` and `$\\alpha$` and $\\alpha \\to \\beta$"
            ),
            "H₂O and `H~2~O` and `$\\alpha$` and α → β"
        );
        assert_eq!(
            prepare_markdown_for_display(
                "==高亮== H~2~O E=mc^2^ <u>下划线</u> <kbd>Ctrl</kbd> :rocket:"
            ),
            "▰ 高亮 ▰ H₂O E=mc² ＿下划线＿ ‹Ctrl› 🚀"
        );
    }

    #[test]
    fn escaped_delimiters_and_math_parity_stay_literal() {
        assert_eq!(
            prepare_markdown_for_display("\\~5~ 是约数,\\^2^ 是上标,\\==m== 是高亮"),
            "\\~5~ 是约数,\\^2^ 是上标,\\==m== 是高亮"
        );
        assert_eq!(
            prepare_markdown_for_display("\\$$x$$ and $$y^2$$"),
            "\\$$x$$ and ⟦ y² ⟧"
        );
        assert_eq!(
            prepare_markdown_for_display("a \\\\[x^2\\\\] b"),
            "a \\\\[x^2\\\\] b"
        );
        assert_eq!(
            prepare_markdown_for_display("a \\\\~5~ tail"),
            "a \\\\₅ tail"
        );

        let palette = ThemePalette::for_mode(ThemeMode::Dark);
        let rendered = render_markdown(r"Escaped \~ and \* and \\ here", palette);
        assert_eq!(rendered.lines[0].to_string(), r"Escaped ~ and * and \ here");
    }

    #[test]
    fn tables_align_cjk_and_ascii_columns_by_display_width() {
        let palette = ThemePalette::for_mode(ThemeMode::Dark);
        let table_md = "| Name | Note |\n| :--- | ---: |\n| 角色 | ok |\n| a | 1234 |";
        let rendered = render_markdown(table_md, palette);
        let widths: Vec<usize> = rendered
            .lines
            .iter()
            .map(|line| display_width(&line.to_string()))
            .collect();
        assert_eq!(widths.len(), 4);
        assert!(widths.windows(2).all(|pair| pair[0] == pair[1]));
    }

    #[test]
    fn markdown_runtime_diagnostic_passes_all_self_checks() {
        let diag = markdown_runtime_diagnostic();
        assert!(diag.ok, "diagnostic failed: {diag:?}");
        assert_eq!(diag.engine, "ratatui-pulldown-cmark");
        assert!(diag.strict_double_tilde);
        assert!(diag.escape.ok);
        assert!(diag.subscript.ok);
        assert!(diag.rendering.ok);
    }

    #[test]
    fn edge_cases_asymmetric_tildes_unclosed_code_and_malformed_images() {
        let palette = ThemePalette::for_mode(ThemeMode::Dark);

        // Nested/asymmetric tildes: only balanced doubled tildes receive CROSSED_OUT.
        let nested = render_markdown("~a ~~b~~ c~", palette);
        assert_eq!(nested.lines[0].to_string(), "~a b c~");
        let nested_struck: Vec<&str> = nested.lines[0]
            .spans
            .iter()
            .filter(|s| s.style.add_modifier.contains(Modifier::CROSSED_OUT))
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(nested_struck, ["b"]);

        let asym1 = render_markdown("~x~~", palette);
        assert!(
            asym1.lines[0]
                .spans
                .iter()
                .all(|s| !s.style.add_modifier.contains(Modifier::CROSSED_OUT))
        );
        let asym2 = render_markdown("~~x~", palette);
        assert!(
            asym2.lines[0]
                .spans
                .iter()
                .all(|s| !s.style.add_modifier.contains(Modifier::CROSSED_OUT))
        );

        // Unmatched multi-backtick run must not be re-split into shorter runs
        // (CommonMark §6.1), so H~2~O is outside any inline code span.
        assert_eq!(prepare_markdown_for_display("``H~2~O`"), "``H₂O`");

        // Unclosed fenced code block still protects its body verbatim.
        assert_eq!(
            prepare_markdown_for_display("```ts\nconst x = $a^2$;\nH~2~O"),
            "```ts\nconst x = $a^2$;\nH~2~O"
        );

        // Malformed multi-line image or unquoted trailing tokens stay literal.
        let multiline_img = "![fig](draft\nNext (note))";
        assert_eq!(prepare_markdown_for_display(multiline_img), multiline_img);
        let extra_tokens_img = "![fig](https://example.test/a.png extra)";
        assert_eq!(
            prepare_markdown_for_display(extra_tokens_img),
            extra_tokens_img
        );
        assert_eq!(
            prepare_markdown_for_display("![fig](https://example.test/a.png \"title\")"),
            "🖼 fig (https://example.test/a.png)"
        );

        // Non-whitespace before <summary> is never silently dropped.
        let dirty_details = "<details>lead<summary>Title</summary>Body</details>";
        assert_eq!(prepare_markdown_for_display(dirty_details), dirty_details);
    }
}
