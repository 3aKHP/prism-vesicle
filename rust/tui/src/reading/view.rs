//! Full-height Ratatui expanded read-only view (header-to-footer), hiding the
//! underlying surface while active and displaying the localized `lines X-Y of Z`
//! position indicator.

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Widget},
};
use vesicle_i18n::{Locale, MessageKey, t_for};

use crate::{format::truncate_line, theme::ThemePalette};

use super::controller::ReadingController;

/// Compute the expanded reading `Rect` spanning between app header and footer.
pub fn expanded_reading_area(total: Rect, header_height: u16, footer_height: u16) -> Rect {
    let y = total.y.saturating_add(header_height);
    let height = total
        .height
        .saturating_sub(header_height.saturating_add(footer_height));
    Rect::new(total.x, y, total.width, height)
}

/// Format the localized bottom position/hint footer for the expanded reading view.
pub fn reading_footer_line(
    start: usize,
    end: usize,
    total: usize,
    width: usize,
    locale: Locale,
) -> String {
    let display_start = if total == 0 { 0 } else { start + 1 };
    let display_end = end.min(total);
    let position = t_for(
        locale,
        MessageKey::TuiScrollPosition,
        &[
            ("start", display_start.into()),
            ("end", display_end.into()),
            ("total", total.into()),
        ],
    );
    truncate_line(
        &format!("Tab/Enter/Esc back · ↑/↓ scroll · Home/End · {position}"),
        width,
    )
}

/// Render the expanded read-only reading view into `area` (typically the
/// header-to-footer band), completely hiding any underlying panel content.
///
/// The document title lives inside the scrollable rows (never duplicated in a
/// sticky border title or header).
pub fn render_reading_view(
    area: Rect,
    buf: &mut Buffer,
    controller: &ReadingController,
    palette: &ThemePalette,
    locale: Locale,
) {
    if area.width < 4 || area.height < 3 || !controller.is_expanded() {
        return;
    }

    // Clear the region so the underlying surface is completely hidden.
    Clear.render(area, buf);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.gate_border))
        .style(Style::default().bg(palette.bg));
    let inner = block.inner(area);
    block.render(area, buf);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let padded_x = inner.x.saturating_add(1);
    let padded_w = inner.width.saturating_sub(2);
    if padded_w == 0 {
        return;
    }

    let body_height = inner.height.saturating_sub(1);
    let rows = controller.rows();
    let start = controller.start();
    let visible_cap = usize::from(body_height);
    let end = (start + visible_cap).min(rows.len());

    if body_height > 0 {
        let body_area = Rect::new(padded_x, inner.y, padded_w, body_height);
        let visible_lines: Vec<Line<'static>> = rows[start..end]
            .iter()
            .map(|row| row.line.clone())
            .collect();
        Paragraph::new(visible_lines)
            .style(Style::default().bg(palette.bg).fg(palette.text_primary))
            .render(body_area, buf);
    }

    let footer_area = Rect::new(
        padded_x,
        inner.y.saturating_add(inner.height - 1),
        padded_w,
        1,
    );
    let footer_text = reading_footer_line(start, end, rows.len(), usize::from(padded_w), locale);
    Paragraph::new(Line::from(Span::styled(
        footer_text,
        Style::default().fg(palette.text_dim),
    )))
    .style(Style::default().bg(palette.bg))
    .render(footer_area, buf);
}
