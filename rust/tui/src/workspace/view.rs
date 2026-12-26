use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Widget};

use super::WorkspaceController;
use super::buffer::{EditorBuffer, find_cursor_visual_row, normalize_grapheme_cursor};
use super::types::{
    EditorStatusTone, ViewMode, WorkspaceDialog, WorkspaceEntryKind, WorkspaceFocusRegion,
};
use super::viewer::{WorkspaceFilePreview, render_preview_lines};
use crate::composer::wrap_composer_text;
use crate::format::{
    StatusPriority, StatusSegment, compose_priority_line, display_width, truncate_line,
    truncate_middle,
};
use crate::theme::ThemePalette;

/// Rendering configuration for `render_workspace_page`.
#[derive(Clone, Copy, Debug)]
pub struct WorkspaceRenderOptions<'a> {
    pub palette: &'a ThemePalette,
    /// Optional one-row pending decision strip (permission/gate/question/quality)
    /// rendered at the bottom of the Workspace page when a mid-turn decision is pending.
    pub pending_strip: Option<&'a str>,
    /// Optional path-bound validation summary `(target_rel_path, summary, tone)`
    /// injected by Slice 7's validation owner.
    pub validation_summary: Option<(&'a str, &'a str, EditorStatusTone)>,
    /// True when an overlay or bottom-surface reading modal suspends editor cursor focus.
    pub input_suspended: bool,
}

impl<'a> WorkspaceRenderOptions<'a> {
    pub const fn new(palette: &'a ThemePalette) -> Self {
        Self {
            palette,
            pending_strip: None,
            validation_summary: None,
            input_suspended: false,
        }
    }
}

/// Output metrics from rendering the Workspace page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceRenderResult {
    /// 0-based terminal cursor `(x, y)` when the B3 editor owns cursor focus.
    pub cursor: Option<(u16, u16)>,
    /// Inner `(text_wrap_width, viewport_height)` of the B3 editor pane when visible.
    pub editor_inner_size: Option<(usize, usize)>,
}

/// Render the Workspace page into `area` (operational at both `80x24` and `140x40`).
pub fn render_workspace_page(
    controller: &WorkspaceController,
    area: Rect,
    buf: &mut Buffer,
    options: WorkspaceRenderOptions<'_>,
) -> WorkspaceRenderResult {
    if area.width == 0 || area.height == 0 {
        return WorkspaceRenderResult::default();
    }

    let palette = options.palette;
    let bg_style = Style::default().bg(palette.bg);
    Block::default().style(bg_style).render(area, buf);

    let strip_rows = u16::from(options.pending_strip.is_some() && area.height >= 3);
    let status_rows = u16::from(area.height > strip_rows);
    let main_height = area.height.saturating_sub(strip_rows + status_rows);

    let main_area = Rect::new(area.x, area.y, area.width, main_height);
    let status_area = Rect::new(
        area.x,
        area.y.saturating_add(main_height),
        area.width,
        status_rows,
    );
    let strip_area = Rect::new(
        area.x,
        area.y.saturating_add(main_height + status_rows),
        area.width,
        strip_rows,
    );

    let mut result = WorkspaceRenderResult::default();

    if main_area.height > 0 {
        let compact = main_area.width < 96;
        let focus_editor_with_file = controller.focus_region() == WorkspaceFocusRegion::Editor
            && controller.open_file().is_some();
        let show_tree = !compact || !focus_editor_with_file;
        let show_viewer = !compact || focus_editor_with_file;

        let tree_width = if !show_tree {
            0
        } else if compact {
            main_area.width
        } else if main_area.width >= 118 {
            30
        } else {
            24
        }
        .min(main_area.width);

        if show_tree && tree_width > 0 {
            let tree_rect = Rect::new(main_area.x, main_area.y, tree_width, main_area.height);
            render_file_tree(controller, tree_rect, buf, palette);
        }

        if show_viewer {
            let viewer_x = main_area.x.saturating_add(tree_width);
            let viewer_w = main_area.width.saturating_sub(tree_width);
            if viewer_w > 0 {
                let viewer_rect = Rect::new(viewer_x, main_area.y, viewer_w, main_area.height);
                result = render_viewer_or_editor(controller, viewer_rect, buf, options);
            }
        }
    }

    if status_area.height > 0 {
        render_status_bar(controller, status_area, buf, options);
    }

    if let Some(strip) = options.pending_strip
        && strip_area.height > 0
    {
        render_pending_strip(strip, strip_area, buf, palette);
    }

    if controller.tree.quick_open.active {
        render_quick_open_overlay(controller, area, buf, palette);
        result.cursor = None;
    }

    result
}

fn render_file_tree(
    controller: &WorkspaceController,
    area: Rect,
    buf: &mut Buffer,
    palette: &ThemePalette,
) {
    let focused = controller.focus_region() == WorkspaceFocusRegion::Tree;
    let border_color = if focused {
        palette.brand
    } else {
        palette.panel_border
    };
    let title = if controller.tree.show_hidden() {
        " Files · hidden "
    } else {
        " Files "
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .style(Style::default().bg(palette.bg))
        .title(Span::styled(
            truncate_line(title, usize::from(area.width.saturating_sub(2))),
            Style::default()
                .fg(if focused {
                    palette.brand
                } else {
                    palette.text_secondary
                })
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    block.render(area, buf);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let rows = controller.tree.rows();
    if rows.is_empty() {
        Paragraph::new(Line::from(Span::styled(
            "(empty project)",
            Style::default().fg(palette.text_dim),
        )))
        .style(Style::default().bg(palette.bg))
        .render(inner, buf);
        return;
    }

    let capacity = usize::from(inner.height);
    let selected = controller.tree.selected_index();
    let max_start = rows.len().saturating_sub(capacity);
    let start = selected.saturating_sub(capacity / 2).min(max_start);
    let end = (start + capacity).min(rows.len());
    let width = usize::from(inner.width);

    let lines: Vec<Line<'static>> = rows[start..end]
        .iter()
        .enumerate()
        .map(|(offset, row)| {
            let is_selected = start + offset == selected;
            let indent = "  ".repeat(row.depth);
            let marker = if row.node.kind == WorkspaceEntryKind::Directory {
                if row.expanded { "▾ " } else { "▸ " }
            } else {
                "  "
            };
            let mut suffix = String::new();
            if row.node.symlink {
                suffix.push_str(" @");
            }
            if row.node.readonly {
                suffix.push_str(" RO");
            }
            let raw = format!("{indent}{marker}{}{suffix}", row.node.name);
            let text = if display_width(&raw) > width {
                truncate_middle(&raw, width)
            } else {
                raw
            };
            let fg = if is_selected {
                if focused {
                    palette.brand
                } else {
                    palette.text_primary
                }
            } else if row.node.kind == WorkspaceEntryKind::Directory {
                palette.text_secondary
            } else {
                palette.text_primary
            };
            let mut style = Style::default().fg(fg);
            if is_selected {
                style = style.add_modifier(Modifier::BOLD);
            }
            Line::from(Span::styled(text, style))
        })
        .collect();

    Paragraph::new(lines)
        .style(Style::default().bg(palette.bg))
        .render(inner, buf);
}

fn render_viewer_or_editor(
    controller: &WorkspaceController,
    area: Rect,
    buf: &mut Buffer,
    options: WorkspaceRenderOptions<'_>,
) -> WorkspaceRenderResult {
    let palette = options.palette;
    let focused = controller.focus_region() == WorkspaceFocusRegion::Editor;
    let border_color = if focused {
        palette.brand
    } else {
        palette.panel_border
    };

    let title = format_viewer_title(controller);
    let title_budget = usize::from(area.width.saturating_sub(2)).max(8);
    let title_display = if display_width(&title) > title_budget {
        truncate_middle(&title, title_budget)
    } else {
        title
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .style(Style::default().bg(palette.bg))
        .title(Span::styled(
            title_display,
            Style::default()
                .fg(if focused {
                    palette.brand
                } else {
                    palette.text_secondary
                })
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    block.render(area, buf);

    if inner.width == 0 || inner.height == 0 {
        return WorkspaceRenderResult::default();
    }

    let Some(file) = controller.open_file() else {
        let msg = "No file open — Enter opens the selection, Ctrl+P quick open";
        let display = truncate_line(msg, usize::from(inner.width));
        let y = inner.y.saturating_add(inner.height / 2);
        let row_rect = Rect::new(inner.x, y, inner.width, 1);
        Paragraph::new(Line::from(Span::styled(
            display,
            Style::default().fg(palette.text_dim),
        )))
        .style(Style::default().bg(palette.bg))
        .render(row_rect, buf);
        return WorkspaceRenderResult::default();
    };

    if controller.is_editing()
        && let Some(editor_buf) = controller.buffers.active_buffer()
    {
        let show_cursor = focused
            && !options.input_suspended
            && !controller.tree.quick_open.active
            && controller.dialog().is_none()
            && !controller.buffers.find.active
            && !controller.buffers.goto.active
            && !controller.buffers.save_as.active;
        return render_editor_buffer(editor_buf, inner, buf, palette, show_cursor);
    }

    // Read-only viewer (numbered source / Markdown preview / symlink / image / binary).
    let lines = render_preview_lines(file, controller.view_mode(), palette);
    let capacity = usize::from(inner.height);
    let max_scroll = lines.len().saturating_sub(capacity);
    let scroll = controller.viewer_scroll().min(max_scroll);
    let visible: Vec<Line<'static>> = lines.into_iter().skip(scroll).take(capacity).collect();

    Paragraph::new(visible)
        .style(Style::default().bg(palette.bg))
        .render(inner, buf);

    WorkspaceRenderResult::default()
}

fn render_editor_buffer(
    editor_buf: &EditorBuffer,
    inner: Rect,
    buf: &mut Buffer,
    palette: &ThemePalette,
    show_cursor: bool,
) -> WorkspaceRenderResult {
    let total_logical = editor_buf.line_count().max(1);
    let digits = total_logical.to_string().len().max(3);
    let gutter_width = digits + 2; // right-aligned line number + "  "
    let inner_width = usize::from(inner.width);
    let text_width = inner_width.saturating_sub(gutter_width).max(1);
    let viewport_height = usize::from(inner.height).max(1);

    let content = editor_buf.content();
    let visual_lines = wrap_composer_text(content, text_width);
    let safe_cursor = normalize_grapheme_cursor(content, editor_buf.cursor());
    let cursor_row = find_cursor_visual_row(&visual_lines, content, safe_cursor);

    let max_scroll = visual_lines.len().saturating_sub(viewport_height);
    let mut scroll_top = editor_buf.scroll_top().min(max_scroll);
    if cursor_row < scroll_top {
        scroll_top = cursor_row;
    } else if cursor_row >= scroll_top + viewport_height {
        scroll_top = cursor_row + 1 - viewport_height;
    }

    // Track 1-based logical line numbers; soft-wrapped continuation rows leave gutter blank.
    let mut logical_line_at: Vec<Option<usize>> = Vec::with_capacity(visual_lines.len());
    let mut current_logical = 1usize;
    for (idx, row) in visual_lines.iter().enumerate() {
        let is_new_logical = idx == 0
            || row.start == 0
            || content.as_bytes().get(row.start.saturating_sub(1)) == Some(&b'\n');
        if is_new_logical {
            logical_line_at.push(Some(current_logical));
            current_logical += 1;
        } else {
            logical_line_at.push(None);
        }
    }

    let gutter_style = Style::default().fg(palette.text_dim);
    let text_style = Style::default().fg(palette.text_primary);
    let sel_style = Style::default()
        .fg(palette.selection_foreground)
        .bg(palette.selection_background)
        .add_modifier(Modifier::BOLD);
    let selection = editor_buf.selection();

    let end = (scroll_top + viewport_height).min(visual_lines.len());
    let rendered_lines: Vec<Line<'static>> = (scroll_top..end)
        .map(|row_idx| {
            let vline = &visual_lines[row_idx];
            let gutter_text = match logical_line_at[row_idx] {
                Some(num) => format!("{num:>digits$}  "),
                None => " ".repeat(gutter_width),
            };
            let mut spans = vec![Span::styled(gutter_text, gutter_style)];
            push_styled_editor_row(
                &mut spans,
                vline.start,
                &vline.text,
                selection,
                text_style,
                sel_style,
            );
            Line::from(spans)
        })
        .collect();

    Paragraph::new(rendered_lines)
        .style(Style::default().bg(palette.bg))
        .render(inner, buf);

    let cursor = if show_cursor && cursor_row >= scroll_top && cursor_row < end {
        let vline = &visual_lines[cursor_row];
        let col_offset =
            display_width(&content[vline.start..safe_cursor.clamp(vline.start, vline.end)]);
        let cursor_x = inner
            .x
            .saturating_add(u16::try_from(gutter_width + col_offset).unwrap_or(u16::MAX))
            .min(inner.x.saturating_add(inner.width.saturating_sub(1)));
        let cursor_y = inner
            .y
            .saturating_add(u16::try_from(cursor_row - scroll_top).unwrap_or(u16::MAX))
            .min(inner.y.saturating_add(inner.height.saturating_sub(1)));
        Some((cursor_x, cursor_y))
    } else {
        None
    };

    WorkspaceRenderResult {
        cursor,
        editor_inner_size: Some((text_width, viewport_height)),
    }
}

fn push_styled_editor_row(
    spans: &mut Vec<Span<'static>>,
    row_start: usize,
    row_text: &str,
    selection: Option<(usize, usize)>,
    normal: Style,
    selected: Style,
) {
    let Some((sel_start, sel_end)) = selection else {
        spans.push(Span::styled(row_text.to_owned(), normal));
        return;
    };
    let row_end = row_start + row_text.len();
    if sel_end <= row_start || sel_start >= row_end {
        spans.push(Span::styled(row_text.to_owned(), normal));
        return;
    }
    let rel_start = sel_start.max(row_start) - row_start;
    let rel_end = sel_end.min(row_end) - row_start;
    if !row_text.is_char_boundary(rel_start) || !row_text.is_char_boundary(rel_end) {
        spans.push(Span::styled(row_text.to_owned(), normal));
        return;
    }
    if rel_start > 0 {
        spans.push(Span::styled(row_text[..rel_start].to_owned(), normal));
    }
    if rel_end > rel_start {
        spans.push(Span::styled(
            row_text[rel_start..rel_end].to_owned(),
            selected,
        ));
    }
    if rel_end < row_text.len() {
        spans.push(Span::styled(row_text[rel_end..].to_owned(), normal));
    }
}

fn format_viewer_title(controller: &WorkspaceController) -> String {
    let Some(file) = controller.open_file() else {
        return " No file ".to_owned();
    };
    let editing = controller.is_editing();
    let mode_label = if editing {
        "source"
    } else if file.is_markdown() {
        match controller.view_mode() {
            ViewMode::Source => "source view",
            ViewMode::Preview => "preview",
        }
    } else {
        "viewer"
    };

    let mut flags = Vec::new();
    if editing && controller.buffers.is_dirty(file.path()) {
        flags.push("●");
    }
    if controller.buffers.external_changed().contains(file.path()) {
        flags.push("†disk");
    }
    if !editing && file.is_readonly() {
        flags.push("RO");
    }
    if !editing && file.is_symlink() {
        flags.push("link");
    }
    if !editing && file.is_truncated() {
        flags.push("truncated");
    }

    let badge = file.kind().badge();
    if flags.is_empty() {
        format!(" {} · {badge} · {mode_label} ", file.path())
    } else {
        format!(
            " {} · {badge} · {mode_label} · {} ",
            file.path(),
            flags.join(" ")
        )
    }
}

fn render_quick_open_overlay(
    controller: &WorkspaceController,
    area: Rect,
    buf: &mut Buffer,
    palette: &ThemePalette,
) {
    let popup_w = ((u32::from(area.width) * 60) / 100)
        .clamp(30, 72)
        .min(u32::from(area.width)) as u16;
    if popup_w < 10 || area.height < 5 {
        return;
    }

    let matches = controller.tree.quick_open.matches();
    let visible_matches = matches.len().clamp(1, 10);
    let popup_h = (visible_matches as u16 + 4).min(area.height.saturating_sub(1).max(4));
    let left = area
        .x
        .saturating_add(area.width.saturating_sub(popup_w) / 2);
    let top = area
        .y
        .saturating_add(1)
        .min(area.y.saturating_add(area.height.saturating_sub(popup_h)));
    let popup = Rect::new(left, top, popup_w, popup_h);

    Clear.render(popup, buf);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.brand))
        .style(Style::default().bg(palette.bg))
        .title(Span::styled(
            " Quick Open ",
            Style::default()
                .fg(palette.brand)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    block.render(popup, buf);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let content_w = usize::from(inner.width);
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(Span::styled(
        truncate_line(
            &format!("Open file: {}▌", controller.tree.quick_open.query),
            content_w,
        ),
        Style::default().fg(palette.text_primary),
    )));

    let list_capacity = usize::from(inner.height.saturating_sub(2));
    if matches.is_empty() {
        lines.push(Line::from(Span::styled(
            "(no matches)",
            Style::default().fg(palette.text_dim),
        )));
    } else if list_capacity > 0 {
        let selected = controller.tree.quick_open.selected_index;
        let max_start = matches.len().saturating_sub(list_capacity);
        let start = selected.saturating_sub(list_capacity / 2).min(max_start);
        let end = (start + list_capacity).min(matches.len());
        for (offset, path) in matches[start..end].iter().enumerate() {
            let is_selected = start + offset == selected;
            let text = if display_width(path) > content_w {
                truncate_middle(path, content_w)
            } else {
                path.clone()
            };
            let style = if is_selected {
                Style::default()
                    .fg(palette.brand)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(palette.text_secondary)
            };
            lines.push(Line::from(Span::styled(text, style)));
        }
    }

    lines.push(Line::from(Span::styled(
        truncate_line("↑↓ select · Enter open · Esc close", content_w),
        Style::default().fg(palette.text_dim),
    )));

    Paragraph::new(lines)
        .style(Style::default().bg(palette.bg))
        .render(inner, buf);
}

fn render_status_bar(
    controller: &WorkspaceController,
    area: Rect,
    buf: &mut Buffer,
    options: WorkspaceRenderOptions<'_>,
) {
    let palette = options.palette;
    let budget = usize::from(area.width.saturating_sub(1)).max(8);
    let (text, tone) = build_status_text_and_tone(controller, budget, options.validation_summary);

    let fg = match tone {
        EditorStatusTone::Error => palette.error,
        EditorStatusTone::Warning => palette.warn,
        EditorStatusTone::Success => palette.success,
        EditorStatusTone::Info => palette.text_muted,
    };
    let mut style = Style::default().fg(fg);
    if matches!(tone, EditorStatusTone::Warning | EditorStatusTone::Error) {
        style = style.add_modifier(Modifier::BOLD);
    }

    let padded = Rect::new(
        area.x.saturating_add(1),
        area.y,
        area.width.saturating_sub(1),
        1,
    );
    Paragraph::new(Line::from(Span::styled(text, style)))
        .style(Style::default().bg(palette.bg))
        .render(padded, buf);
}

fn render_pending_strip(text: &str, area: Rect, buf: &mut Buffer, palette: &ThemePalette) {
    let width = usize::from(area.width.saturating_sub(1)).max(8);
    let display = truncate_line(text, width);
    let padded = Rect::new(
        area.x.saturating_add(1),
        area.y,
        area.width.saturating_sub(1),
        1,
    );
    Paragraph::new(Line::from(Span::styled(
        display,
        Style::default()
            .fg(palette.warn)
            .add_modifier(Modifier::BOLD),
    )))
    .style(Style::default().bg(palette.bg))
    .render(padded, buf);
}

fn build_status_text_and_tone(
    controller: &WorkspaceController,
    budget: usize,
    validation: Option<(&str, &str, EditorStatusTone)>,
) -> (String, EditorStatusTone) {
    if controller.buffers.find.active {
        let count = controller.buffers.find.matches.len();
        let idx = controller.buffers.find.match_index.map_or(0, |i| i + 1);
        let text = compose_input_bar_status(
            budget,
            "find:",
            &format!("{}▌  {idx}/{count}", controller.buffers.find.query),
            "Enter next · Shift+Enter prev · Esc close",
        );
        return (text, EditorStatusTone::Info);
    }

    if controller.buffers.goto.active {
        let draft = if controller.buffers.goto.draft.is_empty() {
            " ▌".to_owned()
        } else {
            format!("{}▌", controller.buffers.goto.draft)
        };
        let text = compose_input_bar_status(budget, "goto line:", &draft, "Enter jump · Esc close");
        return (text, EditorStatusTone::Info);
    }

    if controller.buffers.save_as.active {
        let draft = if controller.buffers.save_as.draft.is_empty() {
            " ▌".to_owned()
        } else {
            format!("{}▌", controller.buffers.save_as.draft)
        };
        let text = compose_input_bar_status(budget, "save as:", &draft, "Enter save · Esc close");
        return (text, EditorStatusTone::Info);
    }

    if let Some(dialog) = controller.dialog() {
        let (lead, choices) = match dialog {
            WorkspaceDialog::DirtyConfirm { path } => (
                format!("{path} has unsaved edits"),
                "y save · n discard · Esc cancel",
            ),
            WorkspaceDialog::OverwriteConfirm { path } => (
                format!("{path} changed on disk"),
                "o overwrite · s save as · c cancel",
            ),
            WorkspaceDialog::SaveAsOverwrite { target } => {
                (format!("{target} exists"), "o overwrite · c cancel")
            }
            WorkspaceDialog::ReloadConfirm { path } => (
                format!("reload {path}? local edits lost"),
                "y reload · n cancel",
            ),
            WorkspaceDialog::DirtyEvictConfirm {
                incoming_path,
                candidate_path,
            } => (
                format!("8 dirty buffers · evict {candidate_path} for {incoming_path}?"),
                "s save & open · d discard & open · c cancel",
            ),
        };
        return (
            compose_dialog_status(budget, &lead, choices),
            EditorStatusTone::Warning,
        );
    }

    let note = controller.status_text();
    let region = controller.focus_region();

    if region == WorkspaceFocusRegion::Tree {
        let selected_file = controller
            .tree
            .selected_row()
            .filter(|row| row.node.kind == WorkspaceEntryKind::File)
            .map(|row| row.node.rel_path.as_str());
        let (val_text, val_tone) = bound_validation(selected_file, validation);
        let text = compose_tree_status(budget, selected_file.is_some(), val_text, note);
        let tone = resolve_surface_tone(controller, val_tone);
        return (text, tone);
    }

    if region == WorkspaceFocusRegion::Editor
        && let Some(file) = controller.open_file()
    {
        let (val_text, val_tone) = bound_validation(Some(file.path()), validation);
        if controller.is_editing() {
            let dirty_mark = if controller.buffers.is_dirty(file.path()) {
                "●"
            } else {
                ""
            };
            let disk_mark = if controller.buffers.external_changed().contains(file.path()) {
                "†disk"
            } else {
                ""
            };
            let (ln, col) = controller
                .buffers
                .active_buffer()
                .map_or((0, 0), EditorBuffer::cursor_line_col);
            let cursor_label = format!("Ln {}:{}", ln + 1, col + 1);
            let text = compose_editor_status(
                budget,
                file.path(),
                dirty_mark,
                disk_mark,
                &cursor_label,
                val_text,
                note,
            );
            let tone = resolve_surface_tone(controller, val_tone);
            return (text, tone);
        }

        let mut flags = Vec::new();
        if file.is_readonly() {
            flags.push("RO");
        }
        if file.is_symlink() {
            flags.push("link");
        }
        if file.is_truncated() {
            flags.push("truncated");
        }
        let mode = if file.is_markdown() {
            match controller.view_mode() {
                ViewMode::Source => "source view",
                ViewMode::Preview => "preview",
            }
        } else {
            "viewer"
        };
        let toggle_hint = viewer_toggle_hint(controller, file);
        let text = compose_viewer_status(
            budget,
            file.path(),
            mode,
            &flags.join(" "),
            val_text,
            toggle_hint,
            note,
        );
        let tone = resolve_surface_tone(controller, val_tone);
        return (text, tone);
    }

    (
        compose_priority_line(
            &[StatusSegment::new(note, StatusPriority::Critical)],
            budget,
        ),
        controller.status_tone(),
    )
}

fn bound_validation<'a>(
    target: Option<&str>,
    validation: Option<(&'a str, &'a str, EditorStatusTone)>,
) -> (&'a str, Option<EditorStatusTone>) {
    let (Some(target), Some((val_path, summary, tone))) = (target, validation) else {
        return ("", None);
    };
    if target == val_path && !summary.is_empty() {
        (summary, Some(tone))
    } else {
        ("", None)
    }
}

fn resolve_surface_tone(
    controller: &WorkspaceController,
    val_tone: Option<EditorStatusTone>,
) -> EditorStatusTone {
    if !controller.buffers.external_changed().is_empty() {
        return EditorStatusTone::Warning;
    }
    if let Some(tone) = val_tone
        && tone != EditorStatusTone::Info
    {
        return tone;
    }
    controller.status_tone()
}

fn viewer_toggle_hint(
    controller: &WorkspaceController,
    file: &WorkspaceFilePreview,
) -> &'static str {
    if !file.is_markdown() {
        return "";
    }
    match controller.view_mode() {
        ViewMode::Preview => {
            if controller.can_edit_open_file() {
                "m edit"
            } else {
                "m source"
            }
        }
        ViewMode::Source => {
            if controller.can_edit_open_file() {
                ""
            } else {
                "m preview"
            }
        }
    }
}

// —— Priority-composed status line builders (mirroring src/tui/workspace/status.ts) ——

pub fn compose_tree_status(
    budget: usize,
    selected_is_file: bool,
    validation: &str,
    note: &str,
) -> String {
    let mut segs = Vec::new();
    if !validation.is_empty() {
        segs.push(StatusSegment::new(validation, StatusPriority::Critical));
    }
    segs.push(StatusSegment::new("↑↓ nav", StatusPriority::Critical));
    segs.push(StatusSegment::new("Enter open", StatusPriority::Critical));
    if selected_is_file {
        segs.push(StatusSegment::new("v validate", StatusPriority::Critical));
    }
    segs.push(StatusSegment::new("r refresh", StatusPriority::Low));
    segs.push(StatusSegment::new(". hidden", StatusPriority::Low));
    segs.push(StatusSegment::new("Ctrl+P find", StatusPriority::Low));
    if !note.is_empty() {
        segs.push(StatusSegment::new(note, StatusPriority::Critical));
    }
    compose_priority_line(&segs, budget)
}

pub fn compose_viewer_status(
    budget: usize,
    target: &str,
    mode: &str,
    flags: &str,
    validation: &str,
    toggle_hint: &str,
    note: &str,
) -> String {
    let mut segs = Vec::new();
    if !validation.is_empty() {
        segs.push(StatusSegment::new(validation, StatusPriority::Critical));
    }
    segs.push(StatusSegment::new(target, StatusPriority::High).shrinkable());
    let mode_and_flags = if flags.is_empty() {
        mode.to_owned()
    } else {
        format!("{mode} · {flags}")
    };
    segs.push(StatusSegment::new(mode_and_flags, StatusPriority::High));
    if !toggle_hint.is_empty() {
        segs.push(StatusSegment::new(toggle_hint, StatusPriority::Medium));
    }
    segs.push(StatusSegment::new("r reload", StatusPriority::Low));
    segs.push(StatusSegment::new("Esc", StatusPriority::Critical));
    if !note.is_empty() {
        segs.push(StatusSegment::new(note, StatusPriority::Critical));
    }
    compose_priority_line(&segs, budget)
}

pub fn compose_editor_status(
    budget: usize,
    target: &str,
    dirty_mark: &str,
    disk_mark: &str,
    cursor: &str,
    validation: &str,
    note: &str,
) -> String {
    let mut segs = Vec::new();
    if !validation.is_empty() {
        segs.push(StatusSegment::new(validation, StatusPriority::Critical));
    }
    segs.push(StatusSegment::new(target, StatusPriority::High).shrinkable());
    if !dirty_mark.is_empty() {
        segs.push(StatusSegment::new(dirty_mark, StatusPriority::High));
    }
    if !disk_mark.is_empty() {
        segs.push(StatusSegment::new(disk_mark, StatusPriority::High));
    }
    segs.push(StatusSegment::new(cursor, StatusPriority::Critical));
    segs.push(StatusSegment::new("Ctrl+S save", StatusPriority::Critical));
    segs.push(StatusSegment::new("Ctrl+F find", StatusPriority::Low));
    segs.push(StatusSegment::new("Ctrl+G line", StatusPriority::Low));
    segs.push(StatusSegment::new("Esc", StatusPriority::Critical));
    if !note.is_empty() {
        segs.push(StatusSegment::new(note, StatusPriority::Critical));
    }
    compose_priority_line(&segs, budget)
}

pub fn compose_input_bar_status(budget: usize, label: &str, draft: &str, choices: &str) -> String {
    let mut segs = vec![
        StatusSegment::new(label, StatusPriority::High).shrinkable(),
        StatusSegment::new(draft, StatusPriority::Critical).shrinkable(),
    ];
    if !choices.is_empty() {
        segs.push(StatusSegment::new(choices, StatusPriority::Critical));
    }
    compose_priority_line(&segs, budget)
}

pub fn compose_dialog_status(budget: usize, lead: &str, choices: &str) -> String {
    compose_priority_line(
        &[
            StatusSegment::new(lead, StatusPriority::High).shrinkable(),
            StatusSegment::new(choices, StatusPriority::Critical),
        ],
        budget,
    )
}
