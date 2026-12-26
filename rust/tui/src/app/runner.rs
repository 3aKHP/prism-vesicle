//! Live Crossterm terminal runner for `TuiApp`, with panic-safe RAII terminal
//! teardown, dedicated input-reader thread, 800ms tick cadence, non-TTY guard,
//! and race-free suspend/resume handoff for B5 external editor (`Ctrl+X`).

use std::{
    io::{self, IsTerminal, Stdout, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossterm::{
    cursor::Show,
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event,
    },
    execute,
    terminal::{
        EnterAlternateScreen, LeaveAlternateScreen, SetTitle, disable_raw_mode, enable_raw_mode,
    },
};
use ratatui::{Terminal, backend::CrosstermBackend};
use vesicle_i18n::{MessageKey, t_for};

use crate::{
    terminal_title::{CrosstermTitleWriter, TERMINAL_TITLE_FRAME_INTERVAL_MS, TerminalTitleConfig},
    workspace_ops::{ExternalDiskState, ExternalEditorHooks, SystemEditorLauncher},
};

use super::{
    bridge::TuiHostBridge,
    state::{DynTitleWriter, TuiApp, TuiAppConfig},
};

const INPUT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const LOOP_WAKE_INTERVAL: Duration = Duration::from_millis(40);
const TICK_INTERVAL: Duration = Duration::from_millis(TERMINAL_TITLE_FRAME_INTERVAL_MS);

/// RAII terminal guard guaranteeing complete teardown (`cursor::Show`,
/// `DisableBracketedPaste`, `DisableMouseCapture`, `LeaveAlternateScreen`,
/// `disable_raw_mode`, and optional title clear) even on partial failure,
/// early return, or panic.
pub struct TerminalSessionGuard {
    active: bool,
    clear_title: bool,
}

impl TerminalSessionGuard {
    pub fn enter(clear_title: bool) -> io::Result<(Self, Terminal<CrosstermBackend<Stdout>>)> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        ) {
            restore_terminal_state(clear_title);
            return Err(err);
        }
        let backend = CrosstermBackend::new(stdout);
        let terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(err) => {
                restore_terminal_state(clear_title);
                return Err(err);
            }
        };
        Ok((
            Self {
                active: true,
                clear_title,
            },
            terminal,
        ))
    }

    /// Temporarily restore cooked terminal mode for B5 external editor handoff.
    pub fn suspend(&mut self) {
        if self.active {
            restore_terminal_state(self.clear_title);
            self.active = false;
        }
    }

    /// Re-enter raw mode + alternate screen + paste/mouse capture after external editor exit.
    pub fn resume(&mut self) -> io::Result<()> {
        if !self.active {
            enable_raw_mode()?;
            let mut stdout = io::stdout();
            if let Err(err) = execute!(
                stdout,
                EnterAlternateScreen,
                EnableBracketedPaste,
                EnableMouseCapture
            ) {
                restore_terminal_state(self.clear_title);
                return Err(err);
            }
            self.active = true;
        }
        Ok(())
    }

    pub fn restore(&mut self) {
        if self.active {
            restore_terminal_state(self.clear_title);
            self.active = false;
        }
    }
}

impl Drop for TerminalSessionGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

fn restore_terminal_state(clear_title: bool) {
    let mut stdout = io::stdout();
    if clear_title {
        let _ = execute!(
            stdout,
            Show,
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen,
            SetTitle("")
        );
    } else {
        let _ = execute!(
            stdout,
            Show,
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
    }
    let _ = stdout.flush();
    let _ = disable_raw_mode();
}

struct InputReaderHandle {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    rx: mpsc::Receiver<io::Result<Event>>,
}

impl InputReaderHandle {
    fn spawn() -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let stop_bg = Arc::clone(&stop);

        let join = thread::Builder::new()
            .name("vesicle-tui-input".to_owned())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match event::poll(INPUT_POLL_INTERVAL) {
                        Ok(true) => {
                            if stop_bg.load(Ordering::Acquire) {
                                break;
                            }
                            let res = event::read();
                            if tx.send(res).is_err() {
                                break;
                            }
                        }
                        Ok(false) => {}
                        Err(err) => {
                            let _ = tx.send(Err(err));
                            break;
                        }
                    }
                }
            })?;

        Ok(Self {
            stop,
            join: Some(join),
            rx,
        })
    }

    /// Stop and join the background input thread completely so zero threads read
    /// stdin while an external editor owns the TTY.
    fn shutdown(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for InputReaderHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

struct LiveExternalEditorHooks<'a> {
    guard: &'a mut TerminalSessionGuard,
    terminal: &'a mut Terminal<CrosstermBackend<Stdout>>,
    input: &'a mut Option<InputReaderHandle>,
    resume_error: Option<io::Error>,
}

impl ExternalEditorHooks for LiveExternalEditorHooks<'_> {
    fn suspend_renderer(&mut self) {
        if let Some(handle) = self.input.take() {
            handle.shutdown();
        }
        self.guard.suspend();
    }

    fn resume_renderer(&mut self) {
        if let Err(err) = self.guard.resume() {
            self.resume_error = Some(err);
            return;
        }
        let _ = self.terminal.clear();
        match InputReaderHandle::spawn() {
            Ok(handle) => *self.input = Some(handle),
            Err(err) => self.resume_error = Some(err),
        }
    }

    fn reproject_terminal_title(&mut self) {}

    fn reload_and_revalidate(&mut self, _rel_path: &str, _disk_state: ExternalDiskState) {}
}

/// Run the full interactive `TuiApp` against a live `TuiHostBridge` on the
/// current terminal. Fails cleanly without writing ANSI escapes if stdin or
/// stdout is not a TTY.
pub fn run_tui_app(mut config: TuiAppConfig, bridge: &mut dyn TuiHostBridge) -> io::Result<()> {
    let stdin_tty = io::stdin().is_terminal();
    let stdout_tty = io::stdout().is_terminal();
    if !stdin_tty || !stdout_tty {
        return Err(io::Error::other(t_for(
            config.locale,
            MessageKey::CliInteractiveTtyRequired,
            &[],
        )));
    }

    config.is_tty = true;
    config.title_config = TerminalTitleConfig::from_env(true);
    if config.env_theme_raw.is_none() {
        config.env_theme_raw = std::env::var("VESICLE_THEME").ok();
    }
    config.reduced_motion = config.title_config.reduced_motion;

    let snapshot = bridge.initial_snapshot().map_err(io::Error::other)?;

    let clear_title = config.title_config.enabled();
    let (mut guard, mut terminal) = TerminalSessionGuard::enter(clear_title)?;
    let mut input = Some(InputReaderHandle::spawn()?);
    let mut app = TuiApp::new(
        config,
        snapshot,
        Some(DynTitleWriter::new(CrosstermTitleWriter)),
    );
    app.apply_startup_actions(bridge);

    let mut last_tick = Instant::now();
    let result = (|| -> io::Result<()> {
        draw_frame(&mut terminal, &mut app)?;

        while !app.should_quit() {
            let mut dirty = false;

            // 1. Drain pending terminal events cleanly, propagating I/O errors
            //    and breaking immediately on quit or pending external editor handoff.
            if let Some(ref handle) = input {
                match handle.rx.recv_timeout(LOOP_WAKE_INTERVAL) {
                    Ok(Ok(ev)) => {
                        app.handle_event(ev, bridge);
                        dirty = true;
                        while !app.should_quit() && !app.has_pending_external_edit() {
                            match handle.rx.try_recv() {
                                Ok(Ok(extra)) => app.handle_event(extra, bridge),
                                Ok(Err(err)) => return Err(err),
                                Err(_) => break,
                            }
                        }
                    }
                    Ok(Err(err)) => return Err(err),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }

            // 2. Drain any async Host events immediately for low-latency streaming.
            let host_events = bridge.poll_events();
            if !host_events.is_empty() {
                for ev in host_events {
                    app.handle_host_event(ev, bridge);
                }
                dirty = true;
            }

            // 3. Periodic 800ms tick for title animation, splash, auto-theme, and background agents.
            let elapsed = last_tick.elapsed();
            if elapsed >= TICK_INTERVAL {
                let delta_ms = elapsed.as_millis() as u64;
                last_tick = Instant::now();
                app.tick(delta_ms, bridge);
                dirty = true;
            }

            // 4. Handle pending B5 external editor handoff with full input-thread
            //    shutdown -> terminal suspend -> launch -> resume -> fresh input thread.
            if let Some(req) = app.take_pending_external_edit() {
                let mut hooks = LiveExternalEditorHooks {
                    guard: &mut guard,
                    terminal: &mut terminal,
                    input: &mut input,
                    resume_error: None,
                };
                let mut launcher = SystemEditorLauncher;
                let _ = app.run_external_editor(req, &mut launcher, &mut hooks);
                if let Some(err) = hooks.resume_error {
                    return Err(err);
                }
                dirty = true;
            }

            if dirty && !app.should_quit() {
                draw_frame(&mut terminal, &mut app)?;
            }
        }
        Ok(())
    })();

    app.teardown();
    if let Some(handle) = input.take() {
        handle.shutdown();
    }
    drop(terminal);
    guard.restore();
    result
}

fn draw_frame(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut TuiApp,
) -> io::Result<()> {
    terminal.draw(|frame| {
        let area = frame.area();
        let res = app.render(area, frame.buffer_mut());
        if let Some((cx, cy)) = res.cursor {
            frame.set_cursor_position((cx, cy));
        }
    })?;
    Ok(())
}
