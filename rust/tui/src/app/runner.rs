//! Live Crossterm terminal runner for `TuiApp`, with panic-safe RAII terminal
//! teardown, dedicated input-reader thread, 800ms tick cadence, and clean
//! suspend/resume handoff for B5 external editor (`Ctrl+X`).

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
/// `disable_raw_mode`, clear title) even on early return or panic.
pub struct TerminalSessionGuard {
    active: bool,
}

impl TerminalSessionGuard {
    pub fn enter() -> io::Result<(Self, Terminal<CrosstermBackend<Stdout>>)> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        ) {
            let _ = disable_raw_mode();
            return Err(err);
        }
        let backend = CrosstermBackend::new(stdout);
        let terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(err) => {
                restore_terminal_state();
                return Err(err);
            }
        };
        Ok((Self { active: true }, terminal))
    }

    /// Temporarily restore cooked terminal mode for B5 external editor handoff.
    pub fn suspend(&mut self) {
        if self.active {
            restore_terminal_state();
            self.active = false;
        }
    }

    /// Re-enter raw mode + alternate screen + paste/mouse capture after external editor exit.
    pub fn resume(&mut self) -> io::Result<()> {
        if !self.active {
            enable_raw_mode()?;
            let mut stdout = io::stdout();
            execute!(
                stdout,
                EnterAlternateScreen,
                EnableBracketedPaste,
                EnableMouseCapture
            )?;
            self.active = true;
        }
        Ok(())
    }

    pub fn restore(&mut self) {
        if self.active {
            restore_terminal_state();
            self.active = false;
        }
    }
}

impl Drop for TerminalSessionGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

fn restore_terminal_state() {
    let mut stdout = io::stdout();
    let _ = execute!(
        stdout,
        Show,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen,
        SetTitle("")
    );
    let _ = stdout.flush();
    let _ = disable_raw_mode();
}

struct InputReaderHandle {
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    in_pause: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl InputReaderHandle {
    fn spawn() -> io::Result<(Self, mpsc::Receiver<io::Result<Event>>)> {
        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let in_pause = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();

        let stop_bg = Arc::clone(&stop);
        let paused_bg = Arc::clone(&paused);
        let in_pause_bg = Arc::clone(&in_pause);

        let join = thread::Builder::new()
            .name("vesicle-tui-input".to_owned())
            .spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    if paused_bg.load(Ordering::Acquire) {
                        in_pause_bg.store(true, Ordering::Release);
                        thread::sleep(INPUT_POLL_INTERVAL);
                        continue;
                    }
                    in_pause_bg.store(false, Ordering::Release);
                    match event::poll(INPUT_POLL_INTERVAL) {
                        Ok(true) => {
                            if paused_bg.load(Ordering::Acquire) {
                                continue;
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

        Ok((
            Self {
                stop,
                paused,
                in_pause,
                join: Some(join),
            },
            rx,
        ))
    }

    fn pause(&self) {
        self.paused.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_millis(200);
        while !self.in_pause.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn resume(&self) {
        self.paused.store(false, Ordering::Release);
    }
}

impl Drop for InputReaderHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

struct LiveExternalEditorHooks<'a> {
    guard: &'a mut TerminalSessionGuard,
    terminal: &'a mut Terminal<CrosstermBackend<Stdout>>,
    input: &'a InputReaderHandle,
}

impl ExternalEditorHooks for LiveExternalEditorHooks<'_> {
    fn suspend_renderer(&mut self) {
        self.input.pause();
        self.guard.suspend();
    }

    fn resume_renderer(&mut self) {
        let _ = self.guard.resume();
        let _ = self.terminal.clear();
        self.input.resume();
    }

    fn reproject_terminal_title(&mut self) {}

    fn reload_and_revalidate(&mut self, _rel_path: &str, _disk_state: ExternalDiskState) {}
}

/// Run the full interactive `TuiApp` against a live `TuiHostBridge` on the
/// current terminal.
pub fn run_tui_app(mut config: TuiAppConfig, bridge: &mut dyn TuiHostBridge) -> io::Result<()> {
    let is_tty = io::stdout().is_terminal();
    config.is_tty = is_tty;
    config.title_config = TerminalTitleConfig::from_env(is_tty);
    if config.env_theme_raw.is_none() {
        config.env_theme_raw = std::env::var("VESICLE_THEME").ok();
    }
    config.reduced_motion = config.title_config.reduced_motion;

    let snapshot = bridge.initial_snapshot().map_err(io::Error::other)?;

    let (mut guard, mut terminal) = TerminalSessionGuard::enter()?;
    let (input, input_rx) = InputReaderHandle::spawn()?;
    let mut app = TuiApp::new(
        config,
        snapshot,
        Some(DynTitleWriter::new(CrosstermTitleWriter)),
    );

    let mut last_tick = Instant::now();
    let result = (|| -> io::Result<()> {
        draw_frame(&mut terminal, &mut app)?;

        while !app.should_quit() {
            let mut dirty = false;

            // 1. Drain any pending terminal events cleanly.
            match input_rx.recv_timeout(LOOP_WAKE_INTERVAL) {
                Ok(Ok(ev)) => {
                    app.handle_event(ev, bridge);
                    dirty = true;
                    while let Ok(Ok(extra)) = input_rx.try_recv() {
                        app.handle_event(extra, bridge);
                    }
                }
                Ok(Err(err)) => return Err(err),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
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

            // 4. Handle pending B5 external editor handoff with suspend -> launch -> resume.
            if let Some(req) = app.take_pending_external_edit() {
                let mut hooks = LiveExternalEditorHooks {
                    guard: &mut guard,
                    terminal: &mut terminal,
                    input: &input,
                };
                let mut launcher = SystemEditorLauncher;
                let _ = app.run_external_editor(req, &mut launcher, &mut hooks);
                dirty = true;
            }

            if dirty {
                draw_frame(&mut terminal, &mut app)?;
            }
        }
        Ok(())
    })();

    app.teardown();
    drop(input);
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
