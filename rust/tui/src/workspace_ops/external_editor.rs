//! Workspace B5 external editor handoff (`Ctrl+X`): editor resolution
//! precedence, safe shell-free argv tokenization, dirty gate prompt, and
//! suspend -> launch -> resume + reproject title + reload/revalidate lifecycle.

use std::{
    env, fmt, fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{buffer::Buffer, layout::Rect};
use vesicle_config::{read_user_settings, user_settings};

use crate::{
    theme::ThemePalette,
    workspace_ops::{
        file_ops::{StatusNotice, is_symlink_or_reparse_point, validate_project_relative_path},
        status_bar::{DialogStatusInput, StatusTone, dialog_status, render_workspace_status_bar},
        validation::FileIdentity,
    },
};

/// Maximum file size (512 KiB, aligned with the Workspace editable bound) read
/// back into memory for pre-launch comparison or post-edit reload.
pub const MAX_EXTERNAL_RELOAD_BYTES: u64 = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorPlatform {
    Unix,
    Windows,
}

impl EditorPlatform {
    pub const fn current() -> Self {
        #[cfg(windows)]
        {
            Self::Windows
        }
        #[cfg(not(windows))]
        {
            Self::Unix
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorSource {
    VesicleEditor,
    Settings,
    Visual,
    Editor,
    Fallback,
}

impl EditorSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::VesicleEditor => "VESICLE_EDITOR",
            Self::Settings => "settings",
            Self::Visual => "VISUAL",
            Self::Editor => "EDITOR",
            Self::Fallback => "fallback",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedEditor {
    pub command: String,
    pub args: Vec<String>,
    pub source: EditorSource,
}

/// Split an editor command string into direct `argv` tokens, honouring single
/// and double quotes so paths with spaces (e.g. `"C:\Program Files\...\code.exe" --wait`)
/// parse cleanly without ever invoking a shell (`/bin/sh -c` or `cmd /c`).
pub fn split_command_line(line: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;

    for ch in line.chars() {
        if let Some(active_quote) = quote {
            if ch == active_quote {
                quote = None;
            } else {
                current.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch.is_whitespace() {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }

    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

/// Resolve the external editor using exact precedence:
/// `$VESICLE_EDITOR` > `settings.yaml` (`editor`) > `$VISUAL` > `$EDITOR` >
/// platform fallback (`vi` on Unix, `notepad.exe` on Windows).
pub fn resolve_editor_command(
    env_lookup: &dyn Fn(&str) -> Option<String>,
    settings_editor: Option<&str>,
    platform: EditorPlatform,
) -> ResolvedEditor {
    resolve_editor_command_with_probe(env_lookup, settings_editor, platform, |_| true)
}

/// Resolve the external editor with an injectable Unix command probe so fallback
/// selects `vi` when available, otherwise `nano` when available, otherwise `vi`.
pub fn resolve_editor_command_with_probe(
    env_lookup: &dyn Fn(&str) -> Option<String>,
    settings_editor: Option<&str>,
    platform: EditorPlatform,
    has_unix_command: impl Fn(&str) -> bool,
) -> ResolvedEditor {
    let vesicle_editor = env_lookup("VESICLE_EDITOR");
    let visual = env_lookup("VISUAL");
    let editor = env_lookup("EDITOR");

    let candidates: [(Option<&str>, EditorSource); 4] = [
        (vesicle_editor.as_deref(), EditorSource::VesicleEditor),
        (settings_editor, EditorSource::Settings),
        (visual.as_deref(), EditorSource::Visual),
        (editor.as_deref(), EditorSource::Editor),
    ];

    for (raw, source) in candidates {
        let Some(trimmed) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
            continue;
        };
        let parts = split_command_line(trimmed);
        if let Some((command, args)) = parts.split_first() {
            return ResolvedEditor {
                command: command.clone(),
                args: args.to_vec(),
                source,
            };
        }
    }

    let fallback = match platform {
        EditorPlatform::Windows => "notepad.exe",
        EditorPlatform::Unix => {
            if has_unix_command("vi") {
                "vi"
            } else if has_unix_command("nano") {
                "nano"
            } else {
                "vi"
            }
        }
    };

    ResolvedEditor {
        command: fallback.to_owned(),
        args: Vec::new(),
        source: EditorSource::Fallback,
    }
}

/// Parse an optional `settings.yaml` source string via `vesicle-config` and
/// return its configured `editor`, surfacing malformed YAML as an actionable error.
pub fn parse_settings_editor(settings_yaml: Option<&str>) -> Result<Option<String>, String> {
    let Some(source) = settings_yaml else {
        return Ok(None);
    };
    read_user_settings(source)
        .map(|settings| settings.editor)
        .map_err(|err| {
            format!(
                "settings.yaml is malformed ({}) — fix or remove it",
                err.code
            )
        })
}

/// Resolve the external editor from live host environment + user `settings.yaml`.
pub fn resolve_editor_command_for_host() -> Result<ResolvedEditor, String> {
    let settings = user_settings().map_err(|err| {
        format!(
            "settings.yaml is malformed ({}) — fix or remove it",
            err.code
        )
    })?;
    Ok(resolve_editor_command_with_probe(
        &|key| env::var(key).ok(),
        settings.editor.as_deref(),
        EditorPlatform::current(),
        command_on_path,
    ))
}

fn command_on_path(name: &str) -> bool {
    let Some(paths) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&paths).any(|dir| is_executable_file(&dir.join(name)))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

// ---------------------------------------------------------------------------
// Pluggable EditorLauncher + ExternalEditorHooks
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorLaunchError {
    BinaryNotFound { command: String, detail: String },
    SpawnFailed { command: String, detail: String },
}

impl fmt::Display for EditorLaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BinaryNotFound { command, detail } => {
                write!(f, "editor \"{command}\" was not found — {detail}")
            }
            Self::SpawnFailed { command, detail } => {
                write!(f, "editor \"{command}\" failed to start — {detail}")
            }
        }
    }
}

impl std::error::Error for EditorLaunchError {}

/// Pluggable process launcher so B5 orchestration can be tested without spawning
/// an interactive terminal editor, while production spawns direct argv with
/// inherited stdio (no shell).
pub trait EditorLauncher {
    fn launch(
        &mut self,
        editor: &ResolvedEditor,
        abs_path: &Path,
    ) -> Result<i32, EditorLaunchError>;
}

/// Production launcher: spawns `editor.command` with `editor.args` + `abs_path`
/// directly (never via `/bin/sh -c` or `cmd /c`) using inherited stdio.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemEditorLauncher;

impl EditorLauncher for SystemEditorLauncher {
    fn launch(
        &mut self,
        editor: &ResolvedEditor,
        abs_path: &Path,
    ) -> Result<i32, EditorLaunchError> {
        let mut child = Command::new(&editor.command)
            .args(&editor.args)
            .arg(abs_path)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|err| {
                let detail = err.to_string();
                if err.kind() == io::ErrorKind::NotFound {
                    EditorLaunchError::BinaryNotFound {
                        command: editor.command.clone(),
                        detail,
                    }
                } else {
                    EditorLaunchError::SpawnFailed {
                        command: editor.command.clone(),
                        detail,
                    }
                }
            })?;

        let status = child.wait().map_err(|err| EditorLaunchError::SpawnFailed {
            command: editor.command.clone(),
            detail: err.to_string(),
        })?;
        Ok(status.code().unwrap_or(1))
    }
}

/// Disk state observed after the external editor returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExternalDiskState {
    Unchanged,
    Modified {
        content: String,
        identity: FileIdentity,
    },
    Deleted,
    Unreadable {
        reason: String,
    },
}

/// Lifecycle hooks invoked around an external editor session.
pub trait ExternalEditorHooks {
    fn suspend_renderer(&mut self);
    fn resume_renderer(&mut self);
    fn reproject_terminal_title(&mut self);
    fn reload_and_revalidate(&mut self, rel_path: &str, disk_state: ExternalDiskState);
}

// ---------------------------------------------------------------------------
// Dirty gate + ExternalEditorOwner state machine
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirtyGateChoice {
    SaveAndOpen,
    OpenDiskVersion,
    Cancel,
}

impl DirtyGateChoice {
    fn next(self) -> Self {
        match self {
            Self::SaveAndOpen => Self::OpenDiskVersion,
            Self::OpenDiskVersion => Self::Cancel,
            Self::Cancel => Self::SaveAndOpen,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::SaveAndOpen => Self::Cancel,
            Self::OpenDiskVersion => Self::SaveAndOpen,
            Self::Cancel => Self::OpenDiskVersion,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirtyGatePrompt {
    pub rel_path: String,
    pub selected: DirtyGateChoice,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExternalEditorRequestOutcome {
    PromptDirtyGate(DirtyGatePrompt),
    ReadyToLaunch { rel_path: String, abs_path: PathBuf },
    Rejected { reason: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExternalEditorKeyOutcome {
    Ignored,
    Consumed,
    Cancelled,
    SaveAndOpen { rel_path: String },
    OpenDiskVersion { rel_path: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExternalEditorHandoffOutcome {
    Rejected {
        reason: String,
    },
    LaunchFailed {
        command: String,
        error: EditorLaunchError,
    },
    Completed {
        rel_path: String,
        exit_code: i32,
        disk_state: ExternalDiskState,
    },
}

/// Owns the B5 `Ctrl+X` external-editor handoff state machine (target
/// validation, dirty gate prompt, and suspend/launch/resume/reload/revalidate
/// orchestration).
#[derive(Clone, Debug)]
pub struct ExternalEditorOwner {
    root_dir: PathBuf,
    dirty_gate: Option<DirtyGatePrompt>,
    last_status: Option<StatusNotice>,
}

impl ExternalEditorOwner {
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
            dirty_gate: None,
            last_status: None,
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn dirty_gate(&self) -> Option<&DirtyGatePrompt> {
        self.dirty_gate.as_ref()
    }

    pub fn last_status(&self) -> Option<&StatusNotice> {
        self.last_status.as_ref()
    }

    fn set_status(&mut self, text: impl Into<String>, tone: StatusTone) {
        self.last_status = Some(StatusNotice {
            text: text.into(),
            tone,
        });
    }

    /// Initiate a `Ctrl+X` request for `rel_path`.
    ///
    /// Rejects non-file targets (directories, symlinks, missing files, escaping
    /// paths). If `is_dirty` is true, refuses immediate launch and opens the
    /// dirty-gate choice prompt (`Save & open` / `Open disk version` / `Cancel`).
    pub fn request_handoff(
        &mut self,
        rel_path: &str,
        is_dirty: bool,
    ) -> ExternalEditorRequestOutcome {
        let (normalized, abs_path) = match self.validate_regular_file_target(rel_path) {
            Ok(pair) => pair,
            Err(reason) => {
                self.set_status(&reason, StatusTone::Error);
                return ExternalEditorRequestOutcome::Rejected { reason };
            }
        };

        if is_dirty {
            let prompt = DirtyGatePrompt {
                rel_path: normalized.clone(),
                selected: DirtyGateChoice::SaveAndOpen,
            };
            self.dirty_gate = Some(prompt.clone());
            self.set_status(
                format!("{normalized} has unsaved edits — choose how to open in external editor"),
                StatusTone::Warn,
            );
            return ExternalEditorRequestOutcome::PromptDirtyGate(prompt);
        }

        ExternalEditorRequestOutcome::ReadyToLaunch {
            rel_path: normalized,
            abs_path,
        }
    }

    /// Route keyboard input while the dirty-gate prompt is open.
    /// Ignores `KeyEventKind::Release` for Windows safety.
    pub fn handle_dirty_gate_key(&mut self, key: KeyEvent) -> ExternalEditorKeyOutcome {
        if key.kind != KeyEventKind::Press {
            return ExternalEditorKeyOutcome::Ignored;
        }
        let Some(prompt) = self.dirty_gate.as_mut() else {
            return ExternalEditorKeyOutcome::Ignored;
        };
        if key.modifiers.contains(KeyModifiers::CONTROL)
            || key.modifiers.contains(KeyModifiers::ALT)
        {
            return ExternalEditorKeyOutcome::Consumed;
        }

        match key.code {
            KeyCode::Left | KeyCode::Up | KeyCode::BackTab => {
                prompt.selected = prompt.selected.prev();
                ExternalEditorKeyOutcome::Consumed
            }
            KeyCode::Right | KeyCode::Down | KeyCode::Tab => {
                prompt.selected = prompt.selected.next();
                ExternalEditorKeyOutcome::Consumed
            }
            KeyCode::Esc | KeyCode::Char('c' | 'C') => {
                self.dirty_gate = None;
                self.set_status("external editor cancelled", StatusTone::Info);
                ExternalEditorKeyOutcome::Cancelled
            }
            KeyCode::Char('s' | 'S') => {
                let rel_path = prompt.rel_path.clone();
                self.dirty_gate = None;
                ExternalEditorKeyOutcome::SaveAndOpen { rel_path }
            }
            KeyCode::Char('d' | 'D') => {
                let rel_path = prompt.rel_path.clone();
                self.dirty_gate = None;
                ExternalEditorKeyOutcome::OpenDiskVersion { rel_path }
            }
            KeyCode::Enter => {
                let choice = prompt.selected;
                let rel_path = prompt.rel_path.clone();
                self.dirty_gate = None;
                match choice {
                    DirtyGateChoice::SaveAndOpen => {
                        ExternalEditorKeyOutcome::SaveAndOpen { rel_path }
                    }
                    DirtyGateChoice::OpenDiskVersion => {
                        ExternalEditorKeyOutcome::OpenDiskVersion { rel_path }
                    }
                    DirtyGateChoice::Cancel => {
                        self.set_status("external editor cancelled", StatusTone::Info);
                        ExternalEditorKeyOutcome::Cancelled
                    }
                }
            }
            _ => ExternalEditorKeyOutcome::Consumed,
        }
    }

    /// Execute the full B5 handoff lifecycle:
    /// `suspend_renderer` -> `launcher.launch` -> `resume_renderer` ->
    /// `reproject_terminal_title` -> `reload_and_revalidate`.
    ///
    /// Guarantees `resume_renderer` and `reproject_terminal_title` always run
    /// even when the editor binary is missing or fails to spawn.
    pub fn execute_handoff(
        &mut self,
        rel_path: &str,
        editor: &ResolvedEditor,
        launcher: &mut dyn EditorLauncher,
        hooks: &mut dyn ExternalEditorHooks,
    ) -> ExternalEditorHandoffOutcome {
        let (normalized, abs_path) = match self.validate_regular_file_target(rel_path) {
            Ok(pair) => pair,
            Err(reason) => {
                self.set_status(&reason, StatusTone::Error);
                return ExternalEditorHandoffOutcome::Rejected { reason };
            }
        };

        let pre_identity = FileIdentity::from_path(&abs_path);
        let pre_bytes = pre_identity
            .filter(|id| id.len <= MAX_EXTERNAL_RELOAD_BYTES)
            .and_then(|_| fs::read(&abs_path).ok());

        self.set_status(
            format!("opening {normalized} in {}…", editor.command),
            StatusTone::Info,
        );

        let launch_result = {
            let guard = RendererSuspendGuard::suspend(hooks);
            let result = launcher.launch(editor, &abs_path);
            guard.resume_now();
            result
        };

        let exit_code = match launch_result {
            Ok(code) => code,
            Err(error) => {
                self.set_status(error.to_string(), StatusTone::Error);
                return ExternalEditorHandoffOutcome::LaunchFailed {
                    command: editor.command.clone(),
                    error,
                };
            }
        };

        let disk_state = inspect_post_edit_disk(&abs_path, pre_identity, pre_bytes.as_deref());
        hooks.reload_and_revalidate(&normalized, disk_state.clone());

        if exit_code != 0 {
            match &disk_state {
                ExternalDiskState::Deleted => {
                    self.set_status(
                        format!(
                            "editor exited with code {exit_code}; {normalized} was removed while external editor was open"
                        ),
                        StatusTone::Warn,
                    );
                }
                ExternalDiskState::Unreadable { reason } => {
                    self.set_status(
                        format!(
                            "editor exited with code {exit_code}; {normalized} is unreadable: {reason}"
                        ),
                        StatusTone::Error,
                    );
                }
                ExternalDiskState::Unchanged | ExternalDiskState::Modified { .. } => {
                    self.set_status(
                        format!("editor exited with code {exit_code}"),
                        StatusTone::Warn,
                    );
                }
            }
        } else {
            match &disk_state {
                ExternalDiskState::Unchanged => {
                    self.set_status(format!("{normalized} unchanged"), StatusTone::Info);
                }
                ExternalDiskState::Modified { .. } => {
                    self.set_status(
                        format!("reloaded {normalized} after external edit"),
                        StatusTone::Success,
                    );
                }
                ExternalDiskState::Deleted => {
                    self.set_status(
                        format!("{normalized} was removed while external editor was open"),
                        StatusTone::Warn,
                    );
                }
                ExternalDiskState::Unreadable { reason } => {
                    self.set_status(
                        format!("{normalized} is unreadable after external edit: {reason}"),
                        StatusTone::Error,
                    );
                }
            }
        }

        ExternalEditorHandoffOutcome::Completed {
            rel_path: normalized,
            exit_code,
            disk_state,
        }
    }

    fn validate_regular_file_target(&self, rel_path: &str) -> Result<(String, PathBuf), String> {
        let validated =
            validate_project_relative_path(&self.root_dir, rel_path).map_err(|e| e.to_string())?;
        // Check no symlink/reparse-point ancestors or target.
        let mut cursor = validated.canonical_root.clone();
        let mut walked = Vec::with_capacity(validated.segments.len());
        for seg in &validated.segments {
            cursor.push(seg);
            walked.push(seg.as_str());
            match fs::symlink_metadata(&cursor) {
                Ok(meta) => {
                    if is_symlink_or_reparse_point(&meta) {
                        return Err(format!(
                            "{} is a symbolic link and cannot be opened in an external editor",
                            walked.join("/")
                        ));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    return Err(format!("{} does not exist", validated.relative));
                }
                Err(err) => return Err(format!("{}: {err}", walked.join("/"))),
            }
        }

        let meta = fs::symlink_metadata(&validated.absolute)
            .map_err(|err| format!("{}: {err}", validated.relative))?;
        if is_symlink_or_reparse_point(&meta) {
            return Err(format!(
                "{} is a symbolic link and cannot be opened in an external editor",
                validated.relative
            ));
        }
        if meta.is_dir() {
            return Err(format!("{} is a directory", validated.relative));
        }
        if !meta.is_file() {
            return Err(format!("{} is not a regular file", validated.relative));
        }

        Ok((validated.relative, validated.absolute))
    }
}

/// RAII guard guaranteeing `resume_renderer()` and `reproject_terminal_title()`
/// execute exactly once on normal return, launch error, and panic unwind.
struct RendererSuspendGuard<'a> {
    hooks: &'a mut dyn ExternalEditorHooks,
    resumed: bool,
}

impl<'a> RendererSuspendGuard<'a> {
    fn suspend(hooks: &'a mut dyn ExternalEditorHooks) -> Self {
        hooks.suspend_renderer();
        Self {
            hooks,
            resumed: false,
        }
    }

    fn resume_now(mut self) {
        self.resume_once();
    }

    fn resume_once(&mut self) {
        if !self.resumed {
            self.resumed = true;
            self.hooks.resume_renderer();
            self.hooks.reproject_terminal_title();
        }
    }
}

impl Drop for RendererSuspendGuard<'_> {
    fn drop(&mut self) {
        self.resume_once();
    }
}

fn inspect_post_edit_disk(
    abs_path: &Path,
    pre_identity: Option<FileIdentity>,
    pre_bytes: Option<&[u8]>,
) -> ExternalDiskState {
    let meta = match fs::symlink_metadata(abs_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return ExternalDiskState::Deleted,
        Err(err) => {
            return ExternalDiskState::Unreadable {
                reason: err.to_string(),
            };
        }
    };
    if is_symlink_or_reparse_point(&meta) {
        return ExternalDiskState::Unreadable {
            reason: "file was replaced by a symbolic link".into(),
        };
    }
    if meta.is_dir() {
        return ExternalDiskState::Unreadable {
            reason: "file was replaced by a directory".into(),
        };
    }
    if !meta.is_file() {
        return ExternalDiskState::Unreadable {
            reason: "target is no longer a regular file".into(),
        };
    }

    let post_identity = FileIdentity::from_metadata(&meta);
    if pre_bytes.is_none() && pre_identity == Some(post_identity) {
        return ExternalDiskState::Unchanged;
    }
    if meta.len() > MAX_EXTERNAL_RELOAD_BYTES {
        return ExternalDiskState::Unreadable {
            reason: format!(
                "file exceeds {} KiB reload limit ({} bytes)",
                MAX_EXTERNAL_RELOAD_BYTES / 1024,
                meta.len()
            ),
        };
    }
    let raw_bytes = match fs::read(abs_path) {
        Ok(bytes) => bytes,
        Err(err) => {
            return ExternalDiskState::Unreadable {
                reason: err.to_string(),
            };
        }
    };

    let unchanged_by_identity = pre_identity == Some(post_identity);
    let unchanged_by_bytes = pre_bytes.is_some_and(|before| before == raw_bytes.as_slice());
    if unchanged_by_identity && unchanged_by_bytes {
        return ExternalDiskState::Unchanged;
    }

    match String::from_utf8(raw_bytes) {
        Ok(content) => ExternalDiskState::Modified {
            content,
            identity: post_identity,
        },
        Err(err) => ExternalDiskState::Unreadable {
            reason: format!("invalid UTF-8: {err}"),
        },
    }
}

/// Format the B5 dirty-gate prompt as a width-bounded single line.
pub fn format_dirty_gate_bar(prompt: &DirtyGatePrompt, budget: usize) -> String {
    let choices = match prompt.selected {
        DirtyGateChoice::SaveAndOpen => "[s Save & open] · d Open disk · Esc Cancel",
        DirtyGateChoice::OpenDiskVersion => "s Save & open · [d Open disk] · Esc Cancel",
        DirtyGateChoice::Cancel => "s Save & open · d Open disk · [Esc Cancel]",
    };
    dialog_status(&DialogStatusInput {
        budget,
        lead: &format!("{} has unsaved edits:", prompt.rel_path),
        choices,
    })
}

/// Render the B5 dirty-gate confirmation strip into `area` (one line, 80-col safe).
pub fn render_dirty_gate_bar(
    area: Rect,
    buf: &mut Buffer,
    prompt: &DirtyGatePrompt,
    palette: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let line = format_dirty_gate_bar(prompt, usize::from(area.width));
    render_workspace_status_bar(area, buf, &line, StatusTone::Warn, palette);
}
