pub enum Locale {
    English,
    Chinese,
}

impl Locale {
    pub fn resolve(value: &str) -> Self {
        let name = value.split(['.', '@']).next().unwrap_or(value);
        match name.replace('_', "-").to_ascii_lowercase().as_str() {
            "zh" | "zh-cn" | "zh-hans" | "zh-hans-cn" => Self::Chinese,
            _ => Self::English,
        }
    }

    pub fn text(&self, key: Key) -> String {
        match (self, key) {
            (Self::Chinese, Key::Draft) => "草稿".into(),
            (Self::Chinese, Key::Transcript) => "对话".into(),
            (Self::Chinese, Key::Controls) => "Esc 停止输出 · Ctrl+S 暂停 · Ctrl+Q 退出".into(),
            (Self::Chinese, Key::Paused) => "编辑器已暂停。按 Enter 返回草稿。".into(),
            (Self::Chinese, Key::Graphemes(count)) => format!("{count} 个字素"),
            (_, Key::Draft) => "Draft".into(),
            (_, Key::Transcript) => "Transcript".into(),
            (_, Key::Controls) => "Esc stop output · Ctrl+S pause · Ctrl+Q quit".into(),
            (_, Key::Paused) => "Editor paused. Press Enter to return to the draft.".into(),
            (_, Key::Graphemes(1)) => "1 grapheme".into(),
            (_, Key::Graphemes(count)) => format!("{count} graphemes"),
            (_, Key::TerminalError) => "The terminal probe could not complete.".into(),
        }
    }
}

pub enum Key {
    Draft,
    Transcript,
    Controls,
    Paused,
    Graphemes(usize),
    // Missing zh-CN track for this key exercises per-key fallback.
    TerminalError,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_parameters_plural_and_fallback() {
        assert_eq!(
            Locale::resolve("zh_CN.UTF-8").text(Key::Graphemes(2)),
            "2 个字素"
        );
        assert_eq!(
            Locale::resolve("en-US").text(Key::Graphemes(1)),
            "1 grapheme"
        );
        assert_eq!(
            Locale::resolve("fr-FR").text(Key::Graphemes(3)),
            "3 graphemes"
        );
        assert_eq!(
            Locale::Chinese.text(Key::TerminalError),
            Locale::English.text(Key::TerminalError)
        );
    }
}
