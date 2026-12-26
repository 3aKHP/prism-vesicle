use std::io::{self, Write};

use crossterm::{execute, terminal::SetTitle};
use unicode_segmentation::UnicodeSegmentation;

use crate::format::display_width;

pub const IDLE_MARKER: &str = "■";
pub const WORKING_FRAMES: [&str; 4] = ["◰", "◳", "◲", "◱"];
pub const INPUT_REQUIRED_MARKER: &str = "▣";
pub const TERMINAL_TITLE_FRAME_INTERVAL_MS: u64 = 800;
pub const DEFAULT_MAX_TITLE_WIDTH: usize = 120;
pub const SETUP_TITLE: &str = "Prism Vesicle Setup";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TerminalTitleMode {
    #[default]
    Auto,
    On,
    Off,
}

impl TerminalTitleMode {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw {
            None => Self::Auto,
            Some("auto") => Self::Auto,
            Some("on") => Self::On,
            Some("off") => Self::Off,
            // Invalid mode fails closed.
            Some(_) => Self::Off,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TerminalTitlePhase {
    #[default]
    Idle,
    Working,
    InputRequired,
}

pub const fn resolve_terminal_title_phase(
    input_required: bool,
    busy: bool,
    restoring: bool,
) -> TerminalTitlePhase {
    if input_required {
        TerminalTitlePhase::InputRequired
    } else if busy || restoring {
        TerminalTitlePhase::Working
    } else {
        TerminalTitlePhase::Idle
    }
}

pub trait TerminalTitleWriter {
    fn set_terminal_title(&mut self, title: &str);
}

/// Crossterm stdout OSC title writer.
#[derive(Default)]
pub struct CrosstermTitleWriter;

impl TerminalTitleWriter for CrosstermTitleWriter {
    fn set_terminal_title(&mut self, title: &str) {
        let mut stdout = io::stdout();
        let _ = execute!(stdout, SetTitle(title));
        let _ = stdout.flush();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalTitleConfig {
    pub mode: TerminalTitleMode,
    pub disabled: bool,
    pub reduced_motion: bool,
    pub is_tty: bool,
}

impl TerminalTitleConfig {
    pub fn from_lookup(is_tty: bool, env: &dyn Fn(&str) -> Option<String>) -> Self {
        Self {
            mode: TerminalTitleMode::parse(env("VESICLE_TERMINAL_TITLE").as_deref()),
            disabled: env("VESICLE_DISABLE_TERMINAL_TITLE").as_deref() == Some("1"),
            reduced_motion: env("VESICLE_REDUCED_MOTION").as_deref() == Some("1"),
            is_tty,
        }
    }

    pub fn from_env(is_tty: bool) -> Self {
        Self::from_lookup(is_tty, &|key| std::env::var(key).ok())
    }

    pub const fn enabled(&self) -> bool {
        !self.disabled
            && match self.mode {
                TerminalTitleMode::On => true,
                TerminalTitleMode::Auto => self.is_tty,
                TerminalTitleMode::Off => false,
            }
    }
}

/// Strip OSC sequences, control characters, and Unicode format (`Cf`) characters,
/// collapse whitespace to single spaces, and cap by terminal display width per grapheme.
pub fn sanitize_terminal_title(value: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let without_osc = strip_osc_sequences(value);
    let mut normalized = String::with_capacity(without_osc.len());
    let mut prev_space = true;

    for ch in without_osc.chars() {
        if matches!(ch, '\r' | '\n' | '\u{000b}' | '\u{000c}' | '\t') || ch.is_whitespace() {
            if !prev_space {
                normalized.push(' ');
                prev_space = true;
            }
            continue;
        }
        if is_control_char(ch) || is_unicode_format_char(ch) {
            continue;
        }
        normalized.push(ch);
        prev_space = false;
    }

    let trimmed = normalized.trim();
    let mut width = 0;
    let mut output = String::with_capacity(trimmed.len());
    for grapheme in trimmed.graphemes(true) {
        let next_width = display_width(grapheme);
        if width + next_width > max_width {
            break;
        }
        output.push_str(grapheme);
        width += next_width;
    }
    output
}

fn strip_osc_sequences(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b']' {
            let mut j = i + 2;
            let mut found_end = None;
            while j < bytes.len() {
                if bytes[j] == 0x07 {
                    found_end = Some(j + 1);
                    break;
                }
                if bytes[j] == 0x1b && j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                    found_end = Some(j + 2);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found_end {
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

const fn is_control_char(ch: char) -> bool {
    let code = ch as u32;
    (code <= 0x08)
        || code == 0x0b
        || (code >= 0x0e && code <= 0x1f)
        || (code >= 0x7f && code <= 0x9f)
}

const fn is_unicode_format_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x00ad
            | 0x0600..=0x0605
            | 0x061c
            | 0x06dd
            | 0x070f
            | 0x0890..=0x0891
            | 0x08e2
            | 0x180e
            | 0x200b..=0x200f
            | 0x202a..=0x202e
            | 0x2060..=0x2064
            | 0x2066..=0x206f
            | 0xfeff
            | 0xfff9..=0xfffb
            | 0x110bd
            | 0x110cd
            | 0x13430..=0x1343f
            | 0x1bca0..=0x1bca3
            | 0x1d173..=0x1d17a
            | 0xe0001
            | 0xe0020..=0xe007f
    )
}

fn safe_project_basename(value: Option<&str>) -> String {
    let segment = value
        .and_then(|raw| raw.split(['/', '\\']).rfind(|part| !part.is_empty()))
        .unwrap_or("");
    sanitize_terminal_title(segment, DEFAULT_MAX_TITLE_WIDTH)
}

pub struct TerminalTitleController<W: TerminalTitleWriter> {
    writer: Option<W>,
    enabled: bool,
    reduced_motion: bool,
    base_title: Option<String>,
    setup_title: bool,
    phase: TerminalTitlePhase,
    frame_index: usize,
    current_title: Option<String>,
    disposed: bool,
}

impl<W: TerminalTitleWriter> TerminalTitleController<W> {
    pub fn new(writer: Option<W>, config: TerminalTitleConfig) -> Self {
        Self {
            writer,
            enabled: config.enabled(),
            reduced_motion: config.reduced_motion,
            base_title: None,
            setup_title: false,
            phase: TerminalTitlePhase::Idle,
            frame_index: 0,
            current_title: None,
            disposed: false,
        }
    }

    pub fn attach(&mut self, writer: W) {
        if self.disposed {
            return;
        }
        self.writer = Some(writer);
        self.current_title = None;
        self.render(true);
    }

    pub fn set(&mut self, title: &str) {
        if self.disposed {
            return;
        }
        self.setup_title = false;
        let sanitized = sanitize_terminal_title(title, DEFAULT_MAX_TITLE_WIDTH);
        self.base_title = (!sanitized.is_empty()).then_some(sanitized);
        self.render(false);
    }

    pub fn set_setup(&mut self) {
        if self.disposed {
            return;
        }
        self.setup_title = true;
        self.base_title = None;
        self.phase = TerminalTitlePhase::Idle;
        self.frame_index = 0;
        self.render(false);
    }

    pub fn set_session(
        &mut self,
        engine: &str,
        session_title: Option<&str>,
        project_basename: Option<&str>,
    ) {
        if self.disposed {
            return;
        }
        self.setup_title = false;
        let title = session_title
            .map(|raw| sanitize_terminal_title(raw, DEFAULT_MAX_TITLE_WIDTH))
            .unwrap_or_default();
        if !title.is_empty() {
            self.base_title = Some(title);
        } else {
            let project = safe_project_basename(project_basename);
            let fallback = if !project.is_empty() {
                project
            } else {
                let eng = sanitize_terminal_title(engine, DEFAULT_MAX_TITLE_WIDTH);
                if !eng.is_empty() {
                    eng
                } else {
                    "project".to_owned()
                }
            };
            self.base_title = Some(format!("Prism Vesicle · {fallback}"));
        }
        self.render(false);
    }

    pub fn set_phase(&mut self, next_phase: TerminalTitlePhase) {
        if self.disposed {
            return;
        }
        let changed = next_phase != self.phase;
        self.phase = next_phase;
        if changed {
            self.frame_index = 0;
        }
        self.render(changed);
    }

    /// True while the event loop should schedule 800ms animation ticks.
    pub fn is_animating(&self) -> bool {
        !self.disposed
            && self.enabled
            && !self.reduced_motion
            && !self.setup_title
            && self.phase == TerminalTitlePhase::Working
            && self.base_title.is_some()
    }

    /// Advance one 800ms working pulse frame if animating. Returns `true` when advanced.
    pub fn tick_animation(&mut self) -> bool {
        if !self.is_animating() {
            return false;
        }
        self.frame_index = (self.frame_index + 1) % WORKING_FRAMES.len();
        self.render(true);
        true
    }

    pub fn reproject(&mut self) {
        if self.disposed {
            return;
        }
        self.render(true);
    }

    pub fn clear(&mut self) {
        if self.disposed {
            return;
        }
        self.disposed = true;
        if self.enabled
            && self.current_title.is_some()
            && let Some(writer) = self.writer.as_mut()
        {
            writer.set_terminal_title("");
        }
        self.current_title = None;
        self.base_title = None;
        self.setup_title = false;
    }

    pub fn current(&self) -> Option<&str> {
        self.current_title.as_deref()
    }

    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn writer(&self) -> Option<&W> {
        self.writer.as_ref()
    }

    fn composed_title(&self) -> Option<String> {
        if self.setup_title {
            return Some(SETUP_TITLE.to_owned());
        }
        let base = self.base_title.as_deref()?;
        let marker = match self.phase {
            TerminalTitlePhase::Idle => IDLE_MARKER,
            TerminalTitlePhase::InputRequired => INPUT_REQUIRED_MARKER,
            TerminalTitlePhase::Working => {
                if self.reduced_motion {
                    WORKING_FRAMES[0]
                } else {
                    WORKING_FRAMES[self.frame_index]
                }
            }
        };
        Some(sanitize_terminal_title(
            &format!("{marker} {base}"),
            DEFAULT_MAX_TITLE_WIDTH,
        ))
    }

    fn render(&mut self, force: bool) {
        if self.disposed || !self.enabled || self.writer.is_none() {
            return;
        }
        let Some(title) = self.composed_title() else {
            return;
        };
        if !force && self.current_title.as_deref() == Some(title.as_str()) {
            return;
        }
        if let Some(writer) = self.writer.as_mut() {
            writer.set_terminal_title(&title);
        }
        self.current_title = Some(title);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockWriter {
        titles: Vec<String>,
    }

    impl TerminalTitleWriter for MockWriter {
        fn set_terminal_title(&mut self, title: &str) {
            self.titles.push(title.to_owned());
        }
    }

    fn tty_config() -> TerminalTitleConfig {
        TerminalTitleConfig {
            mode: TerminalTitleMode::Auto,
            disabled: false,
            reduced_motion: false,
            is_tty: true,
        }
    }

    #[test]
    fn phase_markers_have_one_column_advance_and_priority_order() {
        for glyph in [
            IDLE_MARKER,
            INPUT_REQUIRED_MARKER,
            WORKING_FRAMES[0],
            WORKING_FRAMES[1],
            WORKING_FRAMES[2],
            WORKING_FRAMES[3],
        ] {
            assert_eq!(display_width(glyph), 1, "marker {glyph} must be 1 column");
        }
        assert_eq!(
            resolve_terminal_title_phase(true, true, true),
            TerminalTitlePhase::InputRequired
        );
        assert_eq!(
            resolve_terminal_title_phase(false, true, false),
            TerminalTitlePhase::Working
        );
        assert_eq!(
            resolve_terminal_title_phase(false, false, true),
            TerminalTitlePhase::Working
        );
        assert_eq!(
            resolve_terminal_title_phase(false, false, false),
            TerminalTitlePhase::Idle
        );
    }

    #[test]
    fn sanitize_strips_osc_controls_format_chars_and_caps_grapheme_width() {
        assert_eq!(
            sanitize_terminal_title("a\u{001b}]0;bad\u{0007}\u{061c}\u{200b}中e\u{0301}", 3),
            "a中"
        );
        assert_eq!(
            sanitize_terminal_title("first\n\tsecond", DEFAULT_MAX_TITLE_WIDTH),
            "first second"
        );
        assert_eq!(
            sanitize_terminal_title(
                "ok\u{001b}]2;injected\u{001b}\\tail",
                DEFAULT_MAX_TITLE_WIDTH
            ),
            "oktail"
        );
        // Unterminated OSC must still strip the ESC control byte so no raw
        // escape sequence leaks to the terminal.
        assert_eq!(
            sanitize_terminal_title("a\u{001b}]0;unterminated", DEFAULT_MAX_TITLE_WIDTH),
            "a]0;unterminated"
        );
        // Wide CJK titles stay strictly within the 120-column display-width cap.
        let wide_cjk = "中".repeat(80);
        let capped = sanitize_terminal_title(&wide_cjk, DEFAULT_MAX_TITLE_WIDTH);
        assert_eq!(display_width(&capped), DEFAULT_MAX_TITLE_WIDTH);
        assert_eq!(capped.chars().count(), 60);
    }

    #[test]
    fn session_fallback_chain_and_pulse_lifecycle() {
        let mut controller =
            TerminalTitleController::new(Some(MockWriter::default()), tty_config());
        controller.set_session("etl", Some("Demo"), Some("/home/alice/my-project"));
        assert_eq!(controller.writer().unwrap().titles, vec!["■ Demo"]);

        controller.set_session("etl", None, Some(r"C:\Users\alice\my-project"));
        assert_eq!(
            controller.writer().unwrap().titles.last().unwrap(),
            "■ Prism Vesicle · my-project"
        );

        controller.set_session("stage", None, None);
        assert_eq!(
            controller.writer().unwrap().titles.last().unwrap(),
            "■ Prism Vesicle · stage"
        );

        controller.set_session("etl", Some("Demo"), None);
        controller.set_phase(TerminalTitlePhase::Working);
        assert!(controller.is_animating());
        assert_eq!(controller.current(), Some("◰ Demo"));

        assert!(controller.tick_animation());
        assert_eq!(controller.current(), Some("◳ Demo"));
        assert!(controller.tick_animation());
        assert_eq!(controller.current(), Some("◲ Demo"));
        assert!(controller.tick_animation());
        assert_eq!(controller.current(), Some("◱ Demo"));
        assert!(controller.tick_animation());
        assert_eq!(controller.current(), Some("◰ Demo"));

        controller.set_phase(TerminalTitlePhase::InputRequired);
        assert!(!controller.is_animating());
        assert_eq!(controller.current(), Some("▣ Demo"));

        controller.reproject();
        let len = controller.writer().unwrap().titles.len();
        assert_eq!(
            &controller.writer().unwrap().titles[len - 2..],
            ["▣ Demo", "▣ Demo"]
        );

        controller.clear();
        controller.set_session("etl", Some("Stale"), None);
        assert_eq!(controller.writer().unwrap().titles.last().unwrap(), "");
    }

    #[test]
    fn reduced_motion_disable_and_non_tty_suppression() {
        let reduced = TerminalTitleConfig {
            reduced_motion: true,
            ..tty_config()
        };
        let mut ctrl = TerminalTitleController::new(Some(MockWriter::default()), reduced);
        ctrl.set_session("etl", Some("Demo"), None);
        ctrl.set_phase(TerminalTitlePhase::Working);
        assert_eq!(ctrl.current(), Some("◰ Demo"));
        assert!(!ctrl.is_animating());
        assert!(!ctrl.tick_animation());

        let disabled = TerminalTitleConfig {
            disabled: true,
            ..tty_config()
        };
        let mut ctrl = TerminalTitleController::new(Some(MockWriter::default()), disabled);
        ctrl.set_session("etl", Some("Demo"), None);
        ctrl.clear();
        assert!(!ctrl.enabled());
        assert!(ctrl.writer().unwrap().titles.is_empty());

        let non_tty = TerminalTitleConfig {
            is_tty: false,
            ..tty_config()
        };
        let mut ctrl = TerminalTitleController::new(Some(MockWriter::default()), non_tty);
        ctrl.set_setup();
        assert!(!ctrl.enabled());
        assert!(ctrl.writer().unwrap().titles.is_empty());

        let invalid_mode = TerminalTitleConfig::from_lookup(true, &|k| {
            (k == "VESICLE_TERMINAL_TITLE").then(|| "unexpected".into())
        });
        assert!(!invalid_mode.enabled());
    }
}
