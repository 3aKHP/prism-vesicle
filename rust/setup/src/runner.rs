use std::{
    io::{self, IsTerminal, Stdout},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle as ThreadJoinHandle},
    time::Duration,
};

use crossterm::{
    cursor::Show,
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{Terminal, backend::CrosstermBackend};
use tokio::{sync::mpsc, task::JoinHandle};
use vesicle_i18n::{Locale, current_locale};
use vesicle_tui::{
    terminal_title::{
        CrosstermTitleWriter, TerminalTitleConfig, TerminalTitleController, TerminalTitleWriter,
    },
    theme::{ThemeMode, ThemePalette, ThemeState, parse_env_theme},
};

use crate::{
    effects::{EnvLookup, LiveSetupEffectExecutor, SetupEffectExecutor, process_env_lookup},
    state::{
        SetupAction, SetupCompletion, SetupEffect, SetupEffectResult, SetupState, SetupStep,
        create_initial_setup_state, is_setup_input_step, setup_is_busy, transition_setup,
    },
    views::render_setup_frame,
};

const POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Clone)]
pub struct SetupRunOptions {
    pub initial_step: SetupStep,
    pub locale: Option<Locale>,
    pub theme_preference: Option<ThemeMode>,
    pub env: Option<EnvLookup>,
}

impl Default for SetupRunOptions {
    fn default() -> Self {
        Self {
            initial_step: SetupStep::Welcome,
            locale: None,
            theme_preference: None,
            env: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupKeyOutcome {
    Exit(SetupCompletion),
    Dispatch(SetupAction),
    Ignored,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupSessionStep {
    Continue,
    RunEffect(SetupEffect),
    Completed(SetupCompletion),
}

pub fn resolve_setup_palette(
    cli_preference: Option<ThemeMode>,
    env: &dyn Fn(&str) -> Option<String>,
) -> &'static ThemePalette {
    let env_theme = parse_env_theme(env("VESICLE_THEME").as_deref()).value;
    let state = ThemeState::new(cli_preference, None, env_theme);
    ThemePalette::for_mode(state.resolve_now())
}

pub fn handle_setup_key(state: &SetupState, key: KeyEvent) -> SetupKeyOutcome {
    if matches!(key.kind, KeyEventKind::Release) {
        return SetupKeyOutcome::Ignored;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let ctrl_only = ctrl && !alt;
    if ctrl_only && matches!(key.code, KeyCode::Char('q' | 'Q' | 'c' | 'C')) {
        return SetupKeyOutcome::Exit(SetupCompletion {
            launch: false,
            project_directory: None,
            write_result: None,
        });
    }
    if setup_is_busy(state.step) {
        return SetupKeyOutcome::Ignored;
    }
    if is_setup_input_step(state.step) {
        handle_input_key(state, key)
    } else {
        handle_choice_key(state, key)
    }
}

pub fn handle_setup_paste(state: &SetupState, text: &str) -> Option<SetupAction> {
    if !is_setup_input_step(state.step) || setup_is_busy(state.step) {
        return None;
    }
    let mut input = state.input.clone();
    input.insert_str(text);
    Some(SetupAction::SetInput(input))
}

fn handle_input_key(state: &SetupState, key: KeyEvent) -> SetupKeyOutcome {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let ctrl_only = ctrl && !alt;
    match key.code {
        KeyCode::Esc => SetupKeyOutcome::Dispatch(SetupAction::Back),
        KeyCode::Enter => SetupKeyOutcome::Dispatch(SetupAction::SubmitInput(
            state.input.value.trim().to_owned(),
        )),
        KeyCode::Backspace => {
            let mut input = state.input.clone();
            input.backspace();
            SetupKeyOutcome::Dispatch(SetupAction::SetInput(input))
        }
        KeyCode::Delete => {
            let mut input = state.input.clone();
            input.delete();
            SetupKeyOutcome::Dispatch(SetupAction::SetInput(input))
        }
        KeyCode::Left => {
            let mut input = state.input.clone();
            input.move_left();
            SetupKeyOutcome::Dispatch(SetupAction::SetInput(input))
        }
        KeyCode::Right => {
            let mut input = state.input.clone();
            input.move_right();
            SetupKeyOutcome::Dispatch(SetupAction::SetInput(input))
        }
        KeyCode::Home => {
            let mut input = state.input.clone();
            input.move_home();
            SetupKeyOutcome::Dispatch(SetupAction::SetInput(input))
        }
        KeyCode::End => {
            let mut input = state.input.clone();
            input.move_end();
            SetupKeyOutcome::Dispatch(SetupAction::SetInput(input))
        }
        KeyCode::Char('a' | 'A') if ctrl_only => {
            let mut input = state.input.clone();
            input.move_home();
            SetupKeyOutcome::Dispatch(SetupAction::SetInput(input))
        }
        KeyCode::Char('e' | 'E') if ctrl_only => {
            let mut input = state.input.clone();
            input.move_end();
            SetupKeyOutcome::Dispatch(SetupAction::SetInput(input))
        }
        KeyCode::Char('u' | 'U') if ctrl_only => {
            let mut input = state.input.clone();
            input.clear();
            SetupKeyOutcome::Dispatch(SetupAction::SetInput(input))
        }
        KeyCode::Char('w' | 'W') if ctrl_only => {
            let mut input = state.input.clone();
            input.delete_word_before_cursor();
            SetupKeyOutcome::Dispatch(SetupAction::SetInput(input))
        }
        KeyCode::Char(ch) if ((!ctrl && !alt) || (ctrl && alt)) && !ch.is_control() => {
            let mut input = state.input.clone();
            input.insert_char(ch);
            SetupKeyOutcome::Dispatch(SetupAction::SetInput(input))
        }
        _ => SetupKeyOutcome::Ignored,
    }
}

fn handle_choice_key(state: &SetupState, key: KeyEvent) -> SetupKeyOutcome {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let ctrl_only = ctrl && !alt;
    let multi = matches!(state.step, SetupStep::Models | SetupStep::McpEngines);
    match key.code {
        KeyCode::Esc => SetupKeyOutcome::Dispatch(SetupAction::Back),
        KeyCode::Up => SetupKeyOutcome::Dispatch(SetupAction::MoveSelection(-1)),
        KeyCode::Down => SetupKeyOutcome::Dispatch(SetupAction::MoveSelection(1)),
        KeyCode::Char('p' | 'P') if ctrl_only => {
            SetupKeyOutcome::Dispatch(SetupAction::MoveSelection(-1))
        }
        KeyCode::Char('n' | 'N') if ctrl_only => {
            SetupKeyOutcome::Dispatch(SetupAction::MoveSelection(1))
        }
        KeyCode::Char('a' | 'A') if !ctrl && !alt && state.step == SetupStep::Models => {
            SetupKeyOutcome::Dispatch(SetupAction::AddModelInput)
        }
        KeyCode::Char(' ') if !ctrl && !alt && multi => {
            SetupKeyOutcome::Dispatch(SetupAction::ToggleMulti)
        }
        KeyCode::Enter => SetupKeyOutcome::Dispatch(if multi {
            SetupAction::ContinueMulti
        } else {
            SetupAction::Choose
        }),
        _ => SetupKeyOutcome::Ignored,
    }
}

/// Interactive Setup controller owning wizard state and the fixed host terminal
/// title (`Prism Vesicle Setup`), guaranteed to clear the title on drop.
pub struct SetupSession<W: TerminalTitleWriter> {
    state: SetupState,
    title: TerminalTitleController<W>,
    palette: &'static ThemePalette,
    locale: Locale,
    env: EnvLookup,
}

impl<W: TerminalTitleWriter> SetupSession<W> {
    pub fn new(
        options: SetupRunOptions,
        title_writer: Option<W>,
        title_config: TerminalTitleConfig,
    ) -> Self {
        let env = options.env.unwrap_or_else(process_env_lookup);
        let locale = options.locale.unwrap_or_else(current_locale);
        let palette = resolve_setup_palette(options.theme_preference, &*env);
        let state = create_initial_setup_state(&*env, options.initial_step, locale);
        let mut title = TerminalTitleController::new(title_writer, title_config);
        title.set_setup();
        Self {
            state,
            title,
            palette,
            locale,
            env,
        }
    }

    pub fn state(&self) -> &SetupState {
        &self.state
    }

    pub fn locale(&self) -> Locale {
        self.locale
    }

    pub fn palette(&self) -> &'static ThemePalette {
        self.palette
    }

    pub fn title_controller(&self) -> &TerminalTitleController<W> {
        &self.title
    }

    pub fn title_controller_mut(&mut self) -> &mut TerminalTitleController<W> {
        &mut self.title
    }

    pub fn render<B: ratatui::backend::Backend>(&self, terminal: &mut Terminal<B>) -> io::Result<()>
    where
        B::Error: Into<io::Error>,
    {
        terminal
            .draw(|frame| render_setup_frame(frame, &self.state, self.palette, self.locale))
            .map_err(Into::into)?;
        Ok(())
    }

    pub fn apply_key(&mut self, key: KeyEvent) -> SetupSessionStep {
        match handle_setup_key(&self.state, key) {
            SetupKeyOutcome::Exit(completion) => {
                self.title.clear();
                SetupSessionStep::Completed(completion)
            }
            SetupKeyOutcome::Dispatch(action) => self.dispatch(action),
            SetupKeyOutcome::Ignored => SetupSessionStep::Continue,
        }
    }

    pub fn apply_paste(&mut self, text: &str) -> SetupSessionStep {
        match handle_setup_paste(&self.state, text) {
            Some(action) => self.dispatch(action),
            None => SetupSessionStep::Continue,
        }
    }

    pub fn apply_effect_result(&mut self, result: SetupEffectResult) -> SetupSessionStep {
        self.dispatch(SetupAction::EffectResult(result))
    }

    pub fn clear_title(&mut self) {
        self.title.clear();
    }

    fn dispatch(&mut self, action: SetupAction) -> SetupSessionStep {
        let current = std::mem::replace(&mut self.state, SetupState::placeholder());
        let transition = transition_setup(current, action, &*self.env, self.locale);
        self.state = transition.state;
        if let Some(completion) = transition.completion {
            self.title.clear();
            return SetupSessionStep::Completed(completion);
        }
        if let Some(effect) = transition.effect {
            return SetupSessionStep::RunEffect(effect);
        }
        SetupSessionStep::Continue
    }
}

impl<W: TerminalTitleWriter> Drop for SetupSession<W> {
    fn drop(&mut self) {
        self.title.clear();
    }
}

struct TerminalRestoreGuard {
    active: bool,
}

impl TerminalRestoreGuard {
    fn enter() -> io::Result<(Self, Terminal<CrosstermBackend<Stdout>>)> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen, EnableBracketedPaste) {
            let _ = disable_raw_mode();
            return Err(err);
        }
        let backend = CrosstermBackend::new(stdout);
        let terminal = match Terminal::new(backend) {
            Ok(terminal) => terminal,
            Err(err) => {
                let mut out = io::stdout();
                let _ = execute!(out, Show, DisableBracketedPaste, LeaveAlternateScreen);
                let _ = disable_raw_mode();
                return Err(err);
            }
        };
        Ok((Self { active: true }, terminal))
    }

    fn restore(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut stdout = io::stdout();
        let _ = execute!(stdout, Show, DisableBracketedPaste, LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

impl Drop for TerminalRestoreGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

struct InputReaderGuard {
    stop: Arc<AtomicBool>,
    handle: Option<ThreadJoinHandle<()>>,
}

impl InputReaderGuard {
    fn spawn() -> io::Result<(Self, mpsc::UnboundedReceiver<io::Result<Event>>)> {
        let (tx, rx) = mpsc::unbounded_channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("vesicle-setup-input".into())
            .spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) {
                    match event::poll(POLL_INTERVAL) {
                        Ok(true) => {
                            let next = event::read();
                            let is_err = next.is_err();
                            if tx.send(next).is_err() || is_err {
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
                handle: Some(handle),
            },
            rx,
        ))
    }
}

impl Drop for InputReaderGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct ActiveEffectGuard {
    active: Option<(bool, JoinHandle<()>)>,
}

impl ActiveEffectGuard {
    fn new() -> Self {
        Self { active: None }
    }

    fn replace(&mut self, abortable: bool, handle: JoinHandle<()>) {
        self.abort_if_read_only();
        self.active = Some((abortable, handle));
    }

    fn clear(&mut self) {
        self.active = None;
    }

    fn abort_if_read_only(&mut self) {
        if let Some((abortable, handle)) = self.active.take()
            && abortable
        {
            handle.abort();
        }
    }
}

impl Drop for ActiveEffectGuard {
    fn drop(&mut self) {
        self.abort_if_read_only();
    }
}

pub async fn run_setup_wizard(
    options: SetupRunOptions,
    executor: Option<Arc<dyn SetupEffectExecutor>>,
) -> io::Result<SetupCompletion> {
    let env = options.env.clone().unwrap_or_else(process_env_lookup);
    let executor =
        executor.unwrap_or_else(|| Arc::new(LiveSetupEffectExecutor::new(Arc::clone(&env))));
    let is_tty = io::stdout().is_terminal();
    let title_config = TerminalTitleConfig::from_lookup(is_tty, &*env);

    let (mut guard, mut terminal) = TerminalRestoreGuard::enter()?;
    let mut session = SetupSession::new(options, Some(CrosstermTitleWriter), title_config);

    let result = run_event_loop(&mut terminal, &mut session, executor).await;
    session.clear_title();
    drop(terminal);
    guard.restore();
    result
}

async fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    session: &mut SetupSession<CrosstermTitleWriter>,
    executor: Arc<dyn SetupEffectExecutor>,
) -> io::Result<SetupCompletion> {
    let (effect_tx, mut effect_rx) = mpsc::unbounded_channel::<(u64, SetupEffectResult)>();
    let (_input_guard, mut input_rx) = InputReaderGuard::spawn()?;
    let mut active_effect = ActiveEffectGuard::new();
    let mut active_generation: u64 = 0;

    session.render(terminal)?;

    loop {
        tokio::select! {
            biased;
            maybe_result = effect_rx.recv() => {
                let Some((generation, result)) = maybe_result else {
                    continue;
                };
                if generation != active_generation {
                    continue;
                }
                active_effect.clear();
                match session.apply_effect_result(result) {
                    SetupSessionStep::Completed(completion) => return Ok(completion),
                    SetupSessionStep::RunEffect(effect) => {
                        active_generation += 1;
                        let abortable = is_abortable_effect(&effect);
                        let handle = spawn_effect(
                            Arc::clone(&executor),
                            effect,
                            active_generation,
                            effect_tx.clone(),
                        );
                        active_effect.replace(abortable, handle);
                    }
                    SetupSessionStep::Continue => {}
                }
                session.render(terminal)?;
            }
            maybe_event = input_rx.recv() => {
                let Some(next_event) = maybe_event else {
                    return Ok(SetupCompletion {
                        launch: false,
                        project_directory: None,
                        write_result: None,
                    });
                };
                match next_event? {
                    Event::Key(key) => {
                        match session.apply_key(key) {
                            SetupSessionStep::Completed(completion) => return Ok(completion),
                            SetupSessionStep::RunEffect(effect) => {
                                active_generation += 1;
                                let abortable = is_abortable_effect(&effect);
                                let handle = spawn_effect(
                                    Arc::clone(&executor),
                                    effect,
                                    active_generation,
                                    effect_tx.clone(),
                                );
                                active_effect.replace(abortable, handle);
                            }
                            SetupSessionStep::Continue => {}
                        }
                        session.render(terminal)?;
                    }
                    Event::Paste(text) => {
                        match session.apply_paste(&text) {
                            SetupSessionStep::Completed(completion) => return Ok(completion),
                            SetupSessionStep::RunEffect(effect) => {
                                active_generation += 1;
                                let abortable = is_abortable_effect(&effect);
                                let handle = spawn_effect(
                                    Arc::clone(&executor),
                                    effect,
                                    active_generation,
                                    effect_tx.clone(),
                                );
                                active_effect.replace(abortable, handle);
                            }
                            SetupSessionStep::Continue => {}
                        }
                        session.render(terminal)?;
                    }
                    Event::Resize(_, _) => {
                        session.render(terminal)?;
                    }
                    _ => {}
                }
            }
        }
    }
}

const fn is_abortable_effect(effect: &SetupEffect) -> bool {
    matches!(
        effect,
        SetupEffect::DiscoverModels { .. } | SetupEffect::TestMcp { .. }
    )
}

fn spawn_effect(
    executor: Arc<dyn SetupEffectExecutor>,
    effect: SetupEffect,
    generation: u64,
    tx: mpsc::UnboundedSender<(u64, SetupEffectResult)>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let result = executor.execute(effect).await;
        let _ = tx.send((generation, result));
    })
}
