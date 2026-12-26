use ratatui::layout::Rect;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutMode {
    Compact,
    Balanced,
    Wide,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutInput {
    pub width: u16,
    pub height: u16,
    pub has_gate: bool,
    pub has_picker: bool,
    pub has_pending_strip: bool,
    pub decision_min_height: u16,
    pub picker_min_height: u16,
    pub picker_max_height: u16,
}

impl LayoutInput {
    pub const fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            has_gate: false,
            has_picker: false,
            has_pending_strip: false,
            decision_min_height: 9,
            picker_min_height: 8,
            picker_max_height: 12,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutMetrics {
    pub width: u16,
    pub height: u16,
    pub mode: LayoutMode,
    pub show_sidebar: bool,
    pub sidebar_width: u16,
    pub main_width: u16,
    pub header_height: u16,
    pub body_height: u16,
    pub pending_strip_height: u16,
    pub bottom_height: u16,
    pub summary_lines: u16,
    pub footer_height: u16,
}

impl LayoutMetrics {
    pub fn resolve(input: LayoutInput) -> Self {
        let mode = if input.width >= 118 {
            LayoutMode::Wide
        } else if input.width >= 96 {
            LayoutMode::Balanced
        } else {
            LayoutMode::Compact
        };

        let gate_min = input.decision_min_height.clamp(9, 14);
        let picker_min = input.picker_min_height.clamp(8, 14);
        let picker_max = input
            .picker_max_height
            .max(picker_min)
            .clamp(picker_min, 14);

        let desired_bottom = if input.has_gate {
            ((u32::from(input.height) * 38) / 100).clamp(u32::from(gate_min), 14) as u16
        } else if input.has_picker {
            ((u32::from(input.height) * 34) / 100)
                .clamp(u32::from(picker_min), u32::from(picker_max)) as u16
        } else {
            3
        };
        let header_height = u16::from(input.height > 0);
        let max_bottom = input.height.saturating_sub(4).max(3);
        let bottom_height = desired_bottom
            .min(max_bottom)
            .min(input.height.saturating_sub(header_height));

        let show_sidebar = mode != LayoutMode::Compact && !input.has_gate && !input.has_picker;
        let sidebar_width = if !show_sidebar {
            0
        } else if mode == LayoutMode::Wide {
            30
        } else {
            24
        };
        let main_width = input.width.saturating_sub(sidebar_width);

        let footer_height = u16::from(input.height > header_height + bottom_height);
        let remaining_for_main = input
            .height
            .saturating_sub(header_height + bottom_height + footer_height);
        // Pending decision strip is paid from the main-row budget, never from bottom_height.
        let pending_strip_height = u16::from(input.has_pending_strip && remaining_for_main > 1);
        let body_height = remaining_for_main.saturating_sub(pending_strip_height);

        Self {
            width: input.width,
            height: input.height,
            mode,
            show_sidebar,
            sidebar_width,
            main_width,
            header_height,
            body_height,
            pending_strip_height,
            bottom_height,
            summary_lines: bottom_height.saturating_sub(6).max(3),
            footer_height,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutAreas {
    pub header: Rect,
    pub sidebar: Option<Rect>,
    pub main_stream: Rect,
    pub pending_strip: Option<Rect>,
    pub bottom_surface: Rect,
    pub footer: Rect,
}

pub fn compute_areas(area: Rect, metrics: &LayoutMetrics) -> LayoutAreas {
    let mut y = area.y;
    let max_y = area.y.saturating_add(area.height);

    let take_rows = |cursor: &mut u16, count: u16| -> u16 {
        let available = max_y.saturating_sub(*cursor);
        let used = count.min(available);
        *cursor = cursor.saturating_add(used);
        used
    };

    let header_y = y;
    let header_h = take_rows(&mut y, metrics.header_height);
    let header = Rect::new(area.x, header_y, area.width, header_h);

    let body_y = y;
    let body_h = take_rows(&mut y, metrics.body_height);
    let (sidebar, main_stream) = if metrics.show_sidebar && metrics.sidebar_width < area.width {
        let side_w = metrics.sidebar_width.min(area.width);
        let side = Rect::new(area.x, body_y, side_w, body_h);
        let main = Rect::new(
            area.x.saturating_add(side_w),
            body_y,
            area.width.saturating_sub(side_w),
            body_h,
        );
        (Some(side), main)
    } else {
        (None, Rect::new(area.x, body_y, area.width, body_h))
    };

    let pending_strip = if metrics.pending_strip_height > 0 {
        let strip_y = y;
        let strip_h = take_rows(&mut y, metrics.pending_strip_height);
        Some(Rect::new(area.x, strip_y, area.width, strip_h))
    } else {
        None
    };

    let bottom_y = y;
    let bottom_h = take_rows(&mut y, metrics.bottom_height);
    let bottom_surface = Rect::new(area.x, bottom_y, area.width, bottom_h);

    let footer_y = y;
    let footer_h = take_rows(&mut y, metrics.footer_height);
    let footer = Rect::new(area.x, footer_y, area.width, footer_h);

    LayoutAreas {
        header,
        sidebar,
        main_stream,
        pending_strip,
        bottom_surface,
        footer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eighty_column_layout_hides_sidebar_and_keeps_full_stream_width() {
        let metrics = LayoutMetrics::resolve(LayoutInput::new(80, 24));
        assert_eq!(metrics.mode, LayoutMode::Compact);
        assert!(!metrics.show_sidebar);
        assert_eq!(metrics.sidebar_width, 0);
        assert_eq!(metrics.main_width, 80);

        let areas = compute_areas(Rect::new(0, 0, 80, 24), &metrics);
        assert!(areas.sidebar.is_none());
        assert_eq!(areas.main_stream.width, 80);
        assert_eq!(
            areas.header.height
                + areas.main_stream.height
                + areas.bottom_surface.height
                + areas.footer.height,
            24
        );
    }

    #[test]
    fn wide_layout_shows_sidebar_unless_gate_or_picker_owns_bottom() {
        let normal = LayoutMetrics::resolve(LayoutInput::new(120, 36));
        assert_eq!(normal.mode, LayoutMode::Wide);
        assert!(normal.show_sidebar);
        assert_eq!(normal.sidebar_width, 30);
        assert_eq!(normal.main_width, 90);

        let mut with_gate = LayoutInput::new(120, 36);
        with_gate.has_gate = true;
        let gated = LayoutMetrics::resolve(with_gate);
        assert!(!gated.show_sidebar);
        assert!(gated.bottom_height >= 9 && gated.bottom_height <= 14);
    }

    #[test]
    fn pending_strip_is_paid_from_body_never_from_bottom_height() {
        let base = LayoutMetrics::resolve(LayoutInput::new(80, 24));
        let mut stripped_input = LayoutInput::new(80, 24);
        stripped_input.has_pending_strip = true;
        let with_strip = LayoutMetrics::resolve(stripped_input);

        assert_eq!(with_strip.bottom_height, base.bottom_height);
        assert_eq!(with_strip.pending_strip_height, 1);
        assert_eq!(with_strip.body_height, base.body_height - 1);

        let areas = compute_areas(Rect::new(0, 0, 80, 24), &with_strip);
        assert_eq!(areas.pending_strip.map(|r| r.height), Some(1));
    }

    #[test]
    fn degenerate_and_tiny_viewports_conserve_height_without_overflow() {
        for (width, height) in [(0, 0), (10, 5), (80, 1), (80, 2), (80, 3), (80, 4)] {
            for has_pending_strip in [false, true] {
                let mut input = LayoutInput::new(width, height);
                input.has_pending_strip = has_pending_strip;
                let metrics = LayoutMetrics::resolve(input);
                assert_eq!(
                    metrics.header_height
                        + metrics.body_height
                        + metrics.pending_strip_height
                        + metrics.bottom_height
                        + metrics.footer_height,
                    height,
                    "height conservation failed for {width}x{height} (strip={has_pending_strip})"
                );

                let area = Rect::new(0, 0, width, height);
                let areas = compute_areas(area, &metrics);
                assert_eq!(areas.header.height, metrics.header_height);
                assert_eq!(areas.main_stream.height, metrics.body_height);
                assert_eq!(
                    areas.pending_strip.map_or(0, |r| r.height),
                    metrics.pending_strip_height
                );
                assert_eq!(areas.bottom_surface.height, metrics.bottom_height);
                assert_eq!(areas.footer.height, metrics.footer_height);
                assert!(areas.footer.y.saturating_add(areas.footer.height) <= height);
            }
        }
    }
}
