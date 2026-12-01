mod editor;
mod i18n;
mod markdown;
#[cfg(windows)]
mod process_tree;

use std::{
    io::{self, IsTerminal, Write},
    time::{Duration, Instant},
};

#[cfg(unix)]
use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use i18n::{Key, Locale};
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Layout},
    widgets::{Block, Paragraph, Wrap},
};
use ratatui_textarea::{TextArea, WrapMode};
use unicode_segmentation::UnicodeSegmentation;

struct TerminalMode;

impl TerminalMode {
    fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let mode = Self;
        execute!(io::stdout(), EnterAlternateScreen)?;
        #[cfg(unix)]
        execute!(io::stdout(), EnableBracketedPaste)?;
        Ok(mode)
    }
}

impl Drop for TerminalMode {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        let _ = execute!(io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
        let _ = terminal::disable_raw_mode();
    }
}

fn run(locale: &Locale) -> io::Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other("terminal streams required"));
    }
    #[cfg(unix)]
    let interrupted = {
        use std::sync::{Arc, atomic::AtomicBool};
        let interrupted = Arc::new(AtomicBool::new(false));
        for signal in [
            signal_hook::consts::SIGTERM,
            signal_hook::consts::SIGINT,
            signal_hook::consts::SIGHUP,
        ] {
            signal_hook::flag::register(signal, Arc::clone(&interrupted))?;
        }
        interrupted
    };
    let mut mode = TerminalMode::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut draft = TextArea::default();
    draft.set_wrap_mode(WrapMode::WordOrGlyph);
    draft.set_block(Block::bordered().title(locale.text(Key::Draft)));
    let mut output = String::new();
    let mut scroll = 0u16;
    let start = Instant::now();
    let fragments = [
        "中文输出开始。\n\n",
        "~保留~ 与 ~~等待",
        "确认~~。\n\n",
        "终端可以同时继续输入。",
    ];
    let arrival_ms = [0, 450, 900, 3500];
    let mut emitted = 0;
    let mut streaming = true;
    loop {
        #[cfg(unix)]
        if interrupted.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        if streaming
            && emitted < fragments.len()
            && start.elapsed() >= Duration::from_millis(arrival_ms[emitted])
        {
            output.push_str(fragments[emitted]);
            emitted += 1;
        }
        terminal.draw(|frame| {
            let [transcript, input, status] = Layout::vertical([
                Constraint::Fill(2),
                Constraint::Fill(1),
                Constraint::Length(1),
            ])
            .areas(frame.area());
            frame.render_widget(
                Paragraph::new(markdown::render(&output))
                    .block(Block::bordered().title(locale.text(Key::Transcript)))
                    .wrap(Wrap { trim: false })
                    .scroll((scroll, 0)),
                transcript,
            );
            frame.render_widget(&draft, input);
            let count = draft
                .lines()
                .iter()
                .map(|line| line.graphemes(true).count())
                .sum();
            frame.render_widget(
                Paragraph::new(format!(
                    "{}  {}",
                    locale.text(Key::Graphemes(count)),
                    locale.text(Key::Controls)
                )),
                status,
            );
        })?;
        if !event::poll(Duration::from_millis(35))? {
            continue;
        }
        match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                match (key.code, key.modifiers) {
                    (KeyCode::Char('s'), KeyModifiers::CONTROL) => {
                        drop(mode);
                        writeln!(io::stdout(), "{}", locale.text(Key::Paused))?;
                        let mut line = String::new();
                        if io::stdin().read_line(&mut line)? == 0 {
                            return Ok(());
                        }
                        mode = TerminalMode::enter()?;
                        terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
                    }
                    (KeyCode::Char('q' | 'c'), KeyModifiers::CONTROL) => break,
                    (KeyCode::Esc, _) => streaming = false,
                    (KeyCode::PageUp, _) => scroll = scroll.saturating_sub(1),
                    (KeyCode::PageDown, _) => {
                        scroll = scroll
                            .saturating_add(1)
                            .min(output.lines().count().saturating_sub(1) as u16)
                    }
                    _ => editor::key(&mut draft, key),
                }
            }
            Event::Paste(text) => editor::paste(&mut draft, &text),
            _ => (),
        }
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    let argument = std::env::args().nth(1).unwrap_or_else(|| "en".into());
    #[cfg(windows)]
    if let Some(result) = process_check(&argument) {
        return match result {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("Windows process probe failed: {error}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    if argument == "--version" {
        println!("vesicle-terminal-probe {}", env!("CARGO_PKG_VERSION"));
        return std::process::ExitCode::SUCCESS;
    }
    let locale = Locale::resolve(&argument);
    if run(&locale).is_err() {
        let _ = writeln!(io::stderr(), "{}", locale.text(Key::TerminalError));
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

#[cfg(windows)]
fn process_check(argument: &str) -> Option<io::Result<()>> {
    if argument == "--windows-process-probe" {
        return Some(process_tree::run());
    }
    let execute = match argument {
        "--fixture-parent" => process_tree::parent,
        "--fixture-descendant" => process_tree::descendant,
        _ => return None,
    };
    Some(
        std::env::args_os()
            .nth(2)
            .ok_or_else(|| io::Error::other("missing fixture path"))
            .and_then(|path| execute(std::path::Path::new(&path))),
    )
}
