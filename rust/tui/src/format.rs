use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Scroll window over a folded prompt body: clamps the offset to the real extent
/// and reports the slice to render plus whether a position indicator row is needed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodyScrollWindow {
    pub start: usize,
    pub end: usize,
    pub folded: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptBodyWindow {
    pub lines: Vec<String>,
    pub visible: usize,
    pub start: usize,
    pub end: usize,
    pub folded: bool,
    pub show_indicator: bool,
}

/// Drop order for single-line status bars is `Low` -> `Medium` -> `High`;
/// `Critical` is never dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusPriority {
    Critical,
    High,
    Medium,
    Low,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusSegment {
    pub text: String,
    pub priority: StatusPriority,
    /// Middle-truncate rather than drop under width pressure (e.g. paths/targets).
    pub shrink: bool,
}

impl StatusSegment {
    pub fn new(text: impl Into<String>, priority: StatusPriority) -> Self {
        Self {
            text: text.into(),
            priority,
            shrink: false,
        }
    }

    pub fn shrinkable(mut self) -> Self {
        self.shrink = true;
        self
    }
}

pub fn segment_graphemes(value: &str) -> Vec<&str> {
    value.graphemes(true).collect()
}

pub fn display_width(value: &str) -> usize {
    UnicodeWidthStr::width(value)
}

pub fn body_scroll_max_offset(total: usize, visible: usize) -> usize {
    total.saturating_sub(visible.max(1))
}

pub fn body_scroll_window(total: usize, visible: usize, offset: usize) -> BodyScrollWindow {
    let shown = visible.max(1);
    let start = offset.min(body_scroll_max_offset(total, shown));
    BodyScrollWindow {
        start,
        end: total.min(start + shown),
        folded: total > shown,
    }
}

pub fn prompt_body_window(lines: Vec<String>, budget: usize, offset: usize) -> PromptBodyWindow {
    let capped = budget.max(1);
    let show_indicator = capped > 1 && lines.len() > capped;
    let visible = capped - usize::from(show_indicator);
    let window = body_scroll_window(lines.len(), visible, offset);
    PromptBodyWindow {
        lines,
        visible,
        start: window.start,
        end: window.end,
        folded: window.folded,
        show_indicator,
    }
}

pub fn body_scroll_indicator(start: usize, end: usize, total: usize, width: usize) -> String {
    truncate_line(&format!("▾ lines {}-{end} of {total}", start + 1), width)
}

pub fn body_read_affordance(hidden: usize, width: usize) -> String {
    let suffix = if hidden == 1 { "" } else { "s" };
    truncate_line(
        &format!("▸ {hidden} line{suffix} folded · Tab to read"),
        width,
    )
}

pub fn truncate_line(value: &str, width: usize) -> String {
    let limit = width.max(8);
    if display_width(value) <= limit {
        return value.to_owned();
    }
    format!("{}...", take_display_prefix(value, limit - 3))
}

pub fn truncate_middle(value: &str, width: usize) -> String {
    let limit = width.max(8);
    if display_width(value) <= limit {
        return value.to_owned();
    }
    let head = (limit - 3).div_ceil(2);
    let tail = (limit - 3) / 2;
    format!(
        "{}...{}",
        take_display_prefix(value, head),
        take_display_suffix(value, tail)
    )
}

pub fn pad_display_end(value: &str, width: usize) -> String {
    let pad = width.saturating_sub(display_width(value));
    if pad == 0 {
        return value.to_owned();
    }
    let mut out = String::with_capacity(value.len() + pad);
    out.push_str(value);
    for _ in 0..pad {
        out.push(' ');
    }
    out
}

pub fn wrap_display_lines(value: &str, width: usize) -> Vec<String> {
    let limit = width.max(1);
    let normalized = value.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines = Vec::new();

    for raw_line in normalized.split('\n') {
        if raw_line.is_empty() {
            lines.push(String::new());
            continue;
        }

        let mut line = String::new();
        let mut line_width = 0;
        for grapheme in raw_line.graphemes(true) {
            let char_width = display_width(grapheme);
            if !line.is_empty() && line_width + char_width > limit {
                if let Some(break_at) = line.rfind(' ').filter(|&pos| pos > 0) {
                    let tail = format!("{}{}", &line[break_at + 1..], grapheme);
                    lines.push(line[..break_at].to_owned());
                    line = tail.trim_start().to_owned();
                    line_width = display_width(&line);
                } else {
                    lines.push(line);
                    line = grapheme.trim_start().to_owned();
                    line_width = display_width(&line);
                }
            } else {
                line.push_str(grapheme);
                line_width += char_width;
            }
        }
        lines.push(line);
    }

    if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    }
}

pub fn visible_display_lines(value: &str, width: usize, max_lines: usize) -> Vec<String> {
    let lines = wrap_display_lines(value, width);
    let limit = max_lines.max(1);
    if lines.len() <= limit {
        return lines;
    }
    if limit == 1 {
        return vec![truncate_line(&format!("... {} lines", lines.len()), width)];
    }
    if limit == 2 {
        return vec![
            lines[0].clone(),
            truncate_line(&format!("... {} more lines", lines.len() - 1), width),
        ];
    }
    let leading_count = limit - 2;
    let hidden = lines.len() - leading_count - 1;
    let mut out = Vec::with_capacity(limit);
    out.extend_from_slice(&lines[..leading_count]);
    out.push(truncate_line(&format!("... {hidden} hidden lines"), width));
    if let Some(last) = lines.last() {
        out.push(last.clone());
    }
    out
}

/// Compose a single-line status bar by display-width priority rather than tail
/// clipping: drops whole low-priority segments first, middle-truncating
/// `shrink` segments after each drop tier so a long or CJK path compresses
/// before crowding out higher-priority actions at 80 columns.
pub fn compose_priority_line(segments: &[StatusSegment], budget: usize) -> String {
    const SEP: &str = " · ";
    const MIN_BUDGET: usize = 8;
    const DROP_ORDER: [StatusPriority; 3] = [
        StatusPriority::Low,
        StatusPriority::Medium,
        StatusPriority::High,
    ];

    let sep_width = display_width(SEP);
    let limit = budget.max(MIN_BUDGET);

    #[derive(Clone)]
    struct Item {
        seg: StatusSegment,
        width: usize,
    }

    let items_width = |items: &[Item]| -> usize {
        if items.is_empty() {
            return 0;
        }
        let sum: usize = items.iter().map(|it| it.width).sum();
        sum + sep_width * (items.len() - 1)
    };

    let join_items = |items: &[Item]| -> String {
        items
            .iter()
            .map(|it| it.seg.text.as_str())
            .collect::<Vec<_>>()
            .join(SEP)
    };

    let shrink_to_fit = |mut items: Vec<Item>| -> Vec<Item> {
        for _ in 0..256 {
            let total = items_width(&items);
            if total <= limit {
                break;
            }
            let over = (total - limit).max(1);
            let mut target = None;
            let mut widest = 0;

            for (idx, item) in items.iter().enumerate() {
                if !item.seg.shrink {
                    continue;
                }
                let next = item.width.saturating_sub(over).max(MIN_BUDGET);
                if next >= item.width {
                    continue;
                }
                if item.width > widest {
                    widest = item.width;
                    target = Some(idx);
                }
            }

            if target.is_none() {
                for (idx, item) in items.iter().enumerate() {
                    let next = item.width.saturating_sub(over).max(MIN_BUDGET);
                    if next >= item.width {
                        continue;
                    }
                    if item.width > widest {
                        widest = item.width;
                        target = Some(idx);
                    }
                }
            }

            let Some(idx) = target else {
                break;
            };
            let new_width = items[idx].width.saturating_sub(over).max(MIN_BUDGET);
            items[idx].seg.text = truncate_middle(&items[idx].seg.text, new_width);
            items[idx].width = display_width(&items[idx].seg.text);
        }
        items
    };

    let mut items: Vec<Item> = segments
        .iter()
        .filter(|seg| !seg.text.is_empty())
        .map(|seg| Item {
            width: display_width(&seg.text),
            seg: seg.clone(),
        })
        .collect();

    if items_width(&items) <= limit {
        return join_items(&items);
    }

    for prio in DROP_ORDER {
        items.retain(|it| it.seg.priority != prio || it.seg.shrink);
        if items_width(&items) <= limit {
            return join_items(&items);
        }
        items = shrink_to_fit(items);
        if items_width(&items) <= limit {
            return join_items(&items);
        }
    }

    let joined = join_items(&items);
    if display_width(&joined) <= limit {
        joined
    } else {
        truncate_middle(&joined, limit)
    }
}

pub(crate) fn take_display_prefix(value: &str, width: usize) -> String {
    let mut result = String::new();
    let mut result_width = 0;
    for grapheme in value.graphemes(true) {
        let char_width = display_width(grapheme);
        if result_width + char_width > width {
            break;
        }
        result.push_str(grapheme);
        result_width += char_width;
    }
    result
}

fn take_display_suffix(value: &str, width: usize) -> String {
    let mut parts = Vec::new();
    let mut result_width = 0;
    for grapheme in value.graphemes(true).rev() {
        let char_width = display_width(grapheme);
        if result_width + char_width > width {
            break;
        }
        parts.push(grapheme);
        result_width += char_width;
    }
    parts.reverse();
    parts.concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_and_pad_respect_cjk_display_width_and_graphemes() {
        assert_eq!(display_width("中文"), 4);
        assert_eq!(display_width("e\u{0301}"), 1);

        let truncated = truncate_line("中文角色设定文档很长", 10);
        assert!(display_width(&truncated) <= 10);
        assert!(truncated.ends_with("..."));

        let mid = truncate_middle("novels/第一章/很长的中文角色设定.md", 16);
        assert!(display_width(&mid) <= 16);
        assert!(mid.contains("..."));
        assert!(mid.ends_with(".md"));

        assert_eq!(display_width(&pad_display_end("中文", 8)), 8);
    }

    #[test]
    fn wrap_and_visible_display_lines_preserve_summary_invariants() {
        let wrapped = wrap_display_lines("alpha beta gamma delta", 11);
        assert_eq!(wrapped, vec!["alpha beta", "gamma delta"]);

        let visible = visible_display_lines("line1\nline2\nline3\nline4\nline5", 20, 4);
        assert_eq!(
            visible,
            vec!["line1", "line2", "... 2 hidden lines", "line5"]
        );
    }

    #[test]
    fn prompt_body_window_reserves_indicator_row_when_folded() {
        let lines: Vec<String> = (1..=10).map(|i| format!("line {i}")).collect();
        let window = prompt_body_window(lines, 5, 99);
        assert!(window.show_indicator);
        assert!(window.folded);
        assert_eq!(window.visible, 4);
        assert_eq!(window.start, 6);
        assert_eq!(window.end, 10);
    }

    #[test]
    fn compose_priority_line_drops_low_tiers_and_shrinks_cjk_path_before_critical_actions() {
        let segments = vec![
            StatusSegment::new("✗ 2 · ⚠ 1", StatusPriority::Critical),
            StatusSegment::new(
                "novels/第三卷/非常长而且包含中文路径的角色设定卡片.md",
                StatusPriority::High,
            )
            .shrinkable(),
            StatusSegment::new("m edit", StatusPriority::Medium),
            StatusSegment::new("r reload", StatusPriority::Low),
            StatusSegment::new("Esc", StatusPriority::Critical),
        ];

        let line = compose_priority_line(&segments, 56);
        assert!(
            display_width(&line) <= 56,
            "composed width {} exceeded budget 56: {line}",
            display_width(&line)
        );
        assert!(line.contains("✗ 2 · ⚠ 1"));
        assert!(line.contains("Esc"));
        assert!(line.contains("m edit"));
        assert!(!line.contains("r reload"));
    }

    #[test]
    fn zero_and_narrow_widths_and_overflowing_critical_segments_never_panic_or_exceed_floor() {
        for width in 0..=7 {
            let line = truncate_line("中文长标题abcdefghi", width);
            assert!(display_width(&line) <= 8);
            let mid = truncate_middle("novels/第一章/abcdefghi.md", width);
            assert!(display_width(&mid) <= 8);
            let wrapped = wrap_display_lines("中文 abc", width);
            assert!(!wrapped.is_empty());
            let visible = visible_display_lines("a\nb\nc", width, 1);
            assert_eq!(visible.len(), 1);
        }

        // Even when critical-only segments exceed budget, compose_priority_line
        // enforces the display-width bound (with minimum floor 8).
        let critical_overflow = vec![
            StatusSegment::new("CRITICAL-ALERT-LONG-MESSAGE", StatusPriority::Critical),
            StatusSegment::new("ANOTHER-CRITICAL-ACTION", StatusPriority::Critical),
        ];
        for budget in [0usize, 5, 8, 20] {
            let composed = compose_priority_line(&critical_overflow, budget);
            assert!(
                display_width(&composed) <= budget.max(8),
                "budget {budget} exceeded by width {}: {composed}",
                display_width(&composed)
            );
        }
    }
}
