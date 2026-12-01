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
    if let Some(column) = column {
        draft.move_cursor(CursorMove::Jump(row as u16, column as u16));
    } else {
        draft.move_cursor(if forward {
            CursorMove::Forward
        } else {
            CursorMove::Back
        });
    }
}

pub fn key(draft: &mut TextArea, key: KeyEvent) {
    match (key.code, key.modifiers) {
        (KeyCode::Left, KeyModifiers::NONE) => move_cluster(draft, false),
        (KeyCode::Right, KeyModifiers::NONE) => move_cluster(draft, true),
        (KeyCode::Backspace | KeyCode::Delete, KeyModifiers::NONE) => {
            draft.start_selection();
            move_cluster(draft, key.code == KeyCode::Delete);
            draft.cut();
            draft.cancel_selection();
        }
        (KeyCode::Char('z'), KeyModifiers::CONTROL) => {
            draft.undo();
        }
        _ => {
            draft.input(key);
        }
    }
}

pub fn paste(draft: &mut TextArea, input: &str) {
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let clean: String = normalized
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .take(16_000)
        .collect();
    draft.insert_str(clean);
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
