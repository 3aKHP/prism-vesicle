use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_textarea::{CursorMove, TextArea};
use unicode_segmentation::UnicodeSegmentation;

fn move_cluster(draft: &mut TextArea, forward: bool) {
    let cursor = draft.cursor();
    let (row, col) = (cursor.0, cursor.1);
    let boundaries = std::iter::once(0).chain(draft.lines()[row].graphemes(true).scan(
        0,
        |offset, cluster| {
            *offset += cluster.chars().count();
            Some(*offset)
        },
    ));
    let column = if forward {
        boundaries.into_iter().find(|&offset| offset > col)
    } else {
        boundaries
            .into_iter()
            .take_while(|&offset| offset < col)
            .last()
    };
    let position = column.map(|column| (row, column)).or_else(|| {
        if forward {
            (row + 1 < draft.lines().len()).then_some((row + 1, 0))
        } else {
            row.checked_sub(1)
                .map(|row| (row, draft.lines()[row].chars().count()))
        }
    });
    if let Some((row, column)) = position {
        draft.move_cursor(CursorMove::Jump(row as u16, column as u16));
    }
}

fn snap_to_boundary(draft: &mut TextArea) {
    let cursor = draft.cursor();
    let exact = std::iter::once(0)
        .chain(
            draft.lines()[cursor.0]
                .graphemes(true)
                .scan(0, |offset, cluster| {
                    *offset += cluster.chars().count();
                    Some(*offset)
                }),
        )
        .any(|column| column == cursor.1);
    if !exact {
        move_cluster(draft, true);
    }
}

fn remaining_capacity(draft: &TextArea) -> usize {
    let size: usize = draft
        .lines()
        .iter()
        .map(|line| line.chars().count() + 1)
        .sum();
    16_000usize.saturating_sub(size)
}

pub fn key(draft: &mut TextArea, key: KeyEvent) {
    match (key.code, key.modifiers) {
        (KeyCode::Left | KeyCode::Right, modifiers)
            if matches!(modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) =>
        {
            if modifiers == KeyModifiers::SHIFT {
                if !draft.is_selecting() {
                    draft.start_selection();
                }
            } else {
                draft.cancel_selection();
            }
            move_cluster(draft, key.code == KeyCode::Right);
        }
        (KeyCode::Backspace | KeyCode::Delete, KeyModifiers::NONE) => {
            if draft
                .selection_range()
                .is_none_or(|(start, end)| start == end)
            {
                draft.start_selection();
                move_cluster(draft, key.code == KeyCode::Delete);
            }
            draft.cut();
            draft.cancel_selection();
        }
        (KeyCode::Char('z'), KeyModifiers::CONTROL) => {
            draft.undo();
        }
        (KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End, _) => {
            draft.input(key);
        }
        (KeyCode::Char(ch), modifiers)
            if matches!(modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT)
                && !ch.is_control()
                && remaining_capacity(draft) > 0 =>
        {
            draft.insert_char(ch);
        }
        (KeyCode::Enter, KeyModifiers::NONE) if remaining_capacity(draft) > 0 => {
            draft.insert_newline();
        }
        _ => (),
    }
    snap_to_boundary(draft);
}

pub fn paste(draft: &mut TextArea, input: &str) {
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let clean: String = normalized
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .take(remaining_capacity(draft))
        .collect();
    draft.insert_str(clean);
    snap_to_boundary(draft);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend, layout::Rect};

    #[test]
    fn paste_move_erase_and_undo_a_combining_cluster() {
        let mut draft = TextArea::default();
        paste(&mut draft, "中文👩‍🔬e\u{301}\u{001b}");
        assert_eq!(draft.lines()[0], "中文👩‍🔬e\u{301}");
        key(&mut draft, KeyCode::Backspace.into());
        assert_eq!(draft.lines()[0], "中文👩‍🔬");
        key(&mut draft, KeyCode::Left.into());
        assert_eq!(draft.cursor(), (0, 2));
        key(
            &mut draft,
            KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL),
        );
        assert_eq!(draft.lines()[0], "中文👩‍🔬e\u{301}");
        key(
            &mut draft,
            KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL),
        );
        assert_eq!(draft.lines()[0], "");
    }

    #[test]
    fn vertical_events_and_selection_do_not_split_combining_clusters() {
        let mut draft = TextArea::from(["x", "e\u{301}中文"]);
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        terminal
            .draw(|frame| frame.render_widget(&draft, Rect::new(0, 0, 80, 8)))
            .unwrap();
        key(&mut draft, KeyCode::Right.into());
        key(&mut draft, KeyCode::Down.into());
        key(&mut draft, KeyCode::Backspace.into());
        assert_eq!(draft.lines()[1], "中文");
        key(
            &mut draft,
            KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT),
        );
        key(&mut draft, KeyCode::Backspace.into());
        assert_eq!(draft.lines()[1], "文");
    }

    #[test]
    fn joining_lines_keeps_the_preceding_combining_cluster() {
        let mut draft = TextArea::from(["e\u{301}", "中文"]);
        draft.move_cursor(CursorMove::Jump(1, 0));
        key(&mut draft, KeyCode::Backspace.into());
        assert_eq!(draft.lines(), ["e\u{301}中文"]);
        assert_eq!(draft.cursor(), (0, 2));
    }

    #[test]
    fn visual_down_moves_within_a_wrapped_cjk_line() {
        use ratatui_textarea::WrapMode;
        let mut draft = TextArea::from(["中文内容中文内容", "后续"]);
        draft.set_wrap_mode(WrapMode::Glyph);
        let mut terminal = Terminal::new(TestBackend::new(8, 4)).unwrap();
        terminal
            .draw(|frame| frame.render_widget(&draft, Rect::new(0, 0, 8, 4)))
            .unwrap();
        key(&mut draft, KeyCode::Down.into());
        assert_eq!(draft.cursor(), (0, 4));
        terminal
            .draw(|frame| frame.render_widget(&draft, Rect::new(0, 0, 16, 4)))
            .unwrap();
        draft.move_cursor(CursorMove::Jump(0, 0));
        key(&mut draft, KeyCode::Down.into());
        assert_eq!(draft.cursor(), (1, 0));
    }
}
