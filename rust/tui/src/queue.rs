//! Busy-turn shared FIFO input queue, command boundary scheduler, prompt-level
//! Escape head takeover, double-press detector, and Ratatui FIFO queue preview.

use std::path::Path;

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use serde_json::Value;
use vesicle_session::{SnapshotHead, SnapshotOptions, load_session_snapshot};

use crate::{
    commands::{
        CommandBusyBehavior, CommandQueueBoundary, CommandSpec, resolve_command_busy_behavior,
        resolve_command_invocation,
    },
    format::truncate_line,
    theme::ThemePalette,
};

/// Bounded double-press timeout for prompt-level Escape (draft clear / rewind).
pub const DOUBLE_PRESS_TIMEOUT_MS: u64 = 800;

/// Bounded double-press timeout for `Ctrl+C` exit confirmation.
pub const CTRL_C_EXIT_WINDOW_MS: u64 = 3_000;

/// Ordinary user prompt queued while the Agent Loop is busy.
#[derive(Clone, Debug, PartialEq)]
pub struct QueuedUserMessage {
    pub id: u64,
    pub value: String,
    pub images: Vec<Value>,
}

/// Deferred slash command queued while the Agent Loop is busy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedCommand {
    pub id: u64,
    pub raw: String,
    pub command_name: String,
    pub args: String,
    pub boundary: CommandQueueBoundary,
}

/// One entry in the shared FIFO composer queue.
#[derive(Clone, Debug, PartialEq)]
pub enum QueuedInput {
    Message(QueuedUserMessage),
    Command(QueuedCommand),
}

impl QueuedInput {
    pub fn id(&self) -> u64 {
        match self {
            Self::Message(msg) => msg.id,
            Self::Command(cmd) => cmd.id,
        }
    }

    pub fn display_text(&self) -> &str {
        match self {
            Self::Message(msg) => &msg.value,
            Self::Command(cmd) => &cmd.raw,
        }
    }
}

/// Shared in-memory FIFO queue holding both queued user messages and deferred
/// slash commands.
#[derive(Clone, Debug)]
pub struct InputQueue {
    items: Vec<QueuedInput>,
    next_id: u64,
}

impl Default for InputQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl InputQueue {
    pub fn new() -> Self {
        Self {
            items: Vec::new(),
            next_id: 1,
        }
    }

    pub fn items(&self) -> &[QueuedInput] {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Append a user message to the FIFO tail and return its assigned id.
    pub fn enqueue_message(&mut self, value: impl Into<String>, images: Vec<Value>) -> u64 {
        let id = self.allocate_id();
        self.items.push(QueuedInput::Message(QueuedUserMessage {
            id,
            value: value.into(),
            images,
        }));
        id
    }

    /// Append a deferred slash command to the FIFO tail and return its assigned id.
    pub fn enqueue_command(
        &mut self,
        raw: impl Into<String>,
        command_name: impl Into<String>,
        args: impl Into<String>,
        boundary: CommandQueueBoundary,
    ) -> u64 {
        let id = self.allocate_id();
        self.items.push(QueuedInput::Command(QueuedCommand {
            id,
            raw: raw.into(),
            command_name: command_name.into(),
            args: args.into(),
            boundary,
        }));
        id
    }

    /// Inspect the FIFO head without removing it.
    pub fn peek_next(&self) -> Option<&QueuedInput> {
        self.items.first()
    }

    /// Remove and return the FIFO head.
    pub fn take_next(&mut self) -> Option<QueuedInput> {
        if self.items.is_empty() {
            None
        } else {
            Some(self.items.remove(0))
        }
    }

    /// Remove and return the most recently queued item (`Up` on empty busy composer).
    pub fn recall_last(&mut self) -> Option<QueuedInput> {
        self.items.pop()
    }

    /// Dequeue all queued user messages while preserving their relative order
    /// and leaving queued commands in place.
    pub fn take_messages(&mut self) -> Vec<QueuedUserMessage> {
        let mut messages = Vec::new();
        let mut remaining = Vec::with_capacity(self.items.len());
        for item in self.items.drain(..) {
            match item {
                QueuedInput::Message(msg) => messages.push(msg),
                other @ QueuedInput::Command(_) => remaining.push(other),
            }
        }
        self.items = remaining;
        messages
    }

    /// Dequeue contiguous leading `ToolRound`-boundary commands.
    ///
    /// Strict command FIFO: the first `AgentLoop`-boundary command blocks any
    /// later `ToolRound` commands from overtaking it.
    pub fn take_tool_boundary_commands(&mut self) -> Vec<QueuedCommand> {
        let mut eligible_ids = Vec::new();
        for item in &self.items {
            if let QueuedInput::Command(cmd) = item {
                if cmd.boundary != CommandQueueBoundary::ToolRound {
                    break;
                }
                eligible_ids.push(cmd.id);
            }
        }
        if eligible_ids.is_empty() {
            return Vec::new();
        }
        let mut taken = Vec::with_capacity(eligible_ids.len());
        let mut remaining = Vec::with_capacity(self.items.len());
        for item in self.items.drain(..) {
            match item {
                QueuedInput::Command(cmd) if eligible_ids.contains(&cmd.id) => taken.push(cmd),
                other => remaining.push(other),
            }
        }
        self.items = remaining;
        taken
    }

    /// Restore an item to the FIFO head (e.g. unattempted batch suffix on failure).
    pub fn restore_next(&mut self, item: QueuedInput) {
        self.items.insert(0, item);
    }

    /// Discard all queued inputs (e.g. on session reset or switch).
    pub fn clear(&mut self) {
        self.items.clear();
    }

    fn allocate_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }
}

/// Routing decision for a slash command submitted at the composer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandSubmissionRoute {
    /// Execute immediately (idle, unknown command, or `CommandBusyBehavior::Immediate`).
    ExecuteNow { raw: String },
    /// Deferred onto the shared FIFO queue at the resolved boundary.
    Enqueued {
        id: u64,
        queue_len: usize,
        command: QueuedCommand,
    },
    /// Rejected while busy; caller keeps the composer draft and shows `reason`.
    Rejected { reason: &'static str },
}

/// Items dequeued together at a complete tool-round boundary: eligible
/// `ToolRound` commands always execute before queued user messages are injected.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolRoundBatch {
    pub commands: Vec<QueuedCommand>,
    pub messages: Vec<QueuedUserMessage>,
}

/// Route a slash-command submission against `commands` and busy state.
///
/// Unknown commands are never queued; they route to `ExecuteNow` so the normal
/// command handler reports its unknown-command notice immediately.
pub fn route_command_submission(
    raw: &str,
    busy: bool,
    commands: &[CommandSpec],
    queue: &mut InputQueue,
) -> CommandSubmissionRoute {
    let invocation = resolve_command_invocation(raw, commands);
    let Some(command) = invocation.command else {
        return CommandSubmissionRoute::ExecuteNow {
            raw: raw.to_owned(),
        };
    };
    if !busy {
        return CommandSubmissionRoute::ExecuteNow {
            raw: raw.to_owned(),
        };
    }
    match resolve_command_busy_behavior(command, &invocation.args) {
        CommandBusyBehavior::Immediate => CommandSubmissionRoute::ExecuteNow {
            raw: raw.to_owned(),
        },
        CommandBusyBehavior::Reject(reason) => CommandSubmissionRoute::Rejected { reason },
        CommandBusyBehavior::Queue(boundary) => {
            let id = queue.enqueue_command(raw, command.name, &invocation.args, boundary);
            let queued = QueuedCommand {
                id,
                raw: raw.to_owned(),
                command_name: command.name.to_owned(),
                args: invocation.args,
                boundary,
            };
            CommandSubmissionRoute::Enqueued {
                id,
                queue_len: queue.len(),
                command: queued,
            }
        }
    }
}

/// Dequeue a complete tool-round batch: eligible `ToolRound` commands first,
/// followed by queued user messages.
pub fn take_tool_round_batch(queue: &mut InputQueue) -> ToolRoundBatch {
    let commands = queue.take_tool_boundary_commands();
    let messages = queue.take_messages();
    ToolRoundBatch { commands, messages }
}

/// Execute eligible `ToolRound` commands in FIFO order. If one command fails,
/// restores only the unattempted suffix back to the FIFO head and returns the
/// failed command alongside its error.
pub fn drain_tool_round_commands<F, E>(
    queue: &mut InputQueue,
    mut execute: F,
) -> Result<Vec<QueuedCommand>, (QueuedCommand, E)>
where
    F: FnMut(&QueuedCommand) -> Result<(), E>,
{
    let commands = queue.take_tool_boundary_commands();
    let mut executed = Vec::with_capacity(commands.len());
    let mut iter = commands.into_iter();
    while let Some(command) = iter.next() {
        match execute(&command) {
            Ok(()) => executed.push(command),
            Err(error) => {
                let remaining: Vec<QueuedCommand> = iter.collect();
                for unattempted in remaining.into_iter().rev() {
                    queue.restore_next(QueuedInput::Command(unattempted));
                }
                return Err((command, error));
            }
        }
    }
    Ok(executed)
}

/// One-shot prompt-level Escape head-takeover state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EscapeTakeoverState {
    #[default]
    None,
    CapturedHead {
        input_id: u64,
    },
}

/// Failure reason when Escape head takeover fails closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TakeoverFailure {
    MissingSessionId,
    RebuildFailed,
}

/// Outcome of resolving a captured Escape takeover after interruption settles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TakeoverResolution {
    /// No head was captured at the Escape keypress.
    NoTakeover,
    /// Captured head is still leading after durable rebuild; queue released for
    /// one-shot top-level dispatch of this exact head.
    ReadyToDispatch { input_id: u64 },
    /// Captured head was recalled, consumed, cleared, or replaced before
    /// interruption settled — cancelled without substituting another item.
    CancelledHeadChanged,
    /// Missing session id or durable rebuild error — failed closed without
    /// dequeuing or submitting anything.
    FailedClosed(TakeoverFailure),
}

impl EscapeTakeoverState {
    /// Snapshot the exact FIFO head id at a busy prompt-level Escape keypress.
    /// Entries added after Escape are never retroactively promoted.
    pub fn capture_head(&mut self, queue: &InputQueue) {
        *self = match queue.peek_next() {
            Some(head) => Self::CapturedHead {
                input_id: head.id(),
            },
            None => Self::None,
        };
    }

    pub fn clear(&mut self) {
        *self = Self::None;
    }

    pub fn captured_id(&self) -> Option<u64> {
        match *self {
            Self::None => None,
            Self::CapturedHead { input_id } => Some(input_id),
        }
    }

    /// Consume the one-shot takeover intent once the caller has attempted the
    /// durable session rebuild.
    pub fn resolve_after_rebuild(
        &mut self,
        session_id: Option<&str>,
        rebuild_succeeded: bool,
        queue: &InputQueue,
    ) -> TakeoverResolution {
        let captured = std::mem::replace(self, Self::None);
        let Self::CapturedHead { input_id } = captured else {
            return TakeoverResolution::NoTakeover;
        };
        if session_id.is_none_or(|id| id.trim().is_empty()) {
            return TakeoverResolution::FailedClosed(TakeoverFailure::MissingSessionId);
        }
        if !rebuild_succeeded {
            return TakeoverResolution::FailedClosed(TakeoverFailure::RebuildFailed);
        }
        match queue.peek_next() {
            Some(head) if head.id() == input_id => TakeoverResolution::ReadyToDispatch { input_id },
            _ => TakeoverResolution::CancelledHeadChanged,
        }
    }

    /// Rebuild the interrupted session from its durable JSONL projection
    /// (`synthesize_dangling_tool_results: true`) and resolve takeover.
    pub fn resolve_with_durable_rebuild(
        &mut self,
        root_dir: &Path,
        session_id: Option<&str>,
        queue: &InputQueue,
    ) -> (TakeoverResolution, Option<Value>) {
        let captured = std::mem::replace(self, Self::None);
        let Self::CapturedHead { input_id } = captured else {
            return (TakeoverResolution::NoTakeover, None);
        };
        let Some(sid) = session_id.filter(|id| !id.trim().is_empty()) else {
            return (
                TakeoverResolution::FailedClosed(TakeoverFailure::MissingSessionId),
                None,
            );
        };
        let snapshot = match load_session_snapshot(
            root_dir,
            sid,
            SnapshotOptions {
                head: SnapshotHead::Latest,
                synthesize_dangling_tool_results: true,
            },
        ) {
            Ok(snapshot) => snapshot,
            Err(_) => {
                return (
                    TakeoverResolution::FailedClosed(TakeoverFailure::RebuildFailed),
                    None,
                );
            }
        };
        match queue.peek_next() {
            Some(head) if head.id() == input_id => (
                TakeoverResolution::ReadyToDispatch { input_id },
                Some(snapshot),
            ),
            _ => (TakeoverResolution::CancelledHeadChanged, Some(snapshot)),
        }
    }
}

/// Host scheduler coordinating idle-boundary one-at-a-time draining, session
/// switch clearing, and Escape head takeover.
#[derive(Clone, Debug, Default)]
pub struct CommandScheduler {
    ready: bool,
    takeover: EscapeTakeoverState,
}

impl CommandScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn takeover(&self) -> EscapeTakeoverState {
        self.takeover
    }

    pub fn block(&mut self) {
        self.ready = false;
    }

    pub fn release(&mut self) {
        self.ready = true;
    }

    /// Block draining and clear any stale Escape takeover before starting a turn.
    pub fn prepare_turn(&mut self) {
        self.ready = false;
        self.takeover.clear();
    }

    /// Clear remaining queued work and reset scheduling state on session reset/switch.
    pub fn on_session_switch(&mut self, queue: &mut InputQueue) {
        queue.clear();
        self.ready = false;
        self.takeover.clear();
    }

    /// Record a prompt-level Escape keypress while busy.
    pub fn mark_interrupt_requested(&mut self, queue: &InputQueue) {
        self.takeover.capture_head(queue);
    }

    /// Resolve Escape takeover with a caller-provided rebuild result.
    /// Releases idle draining only when the exact captured head still leads.
    pub fn handle_interruption(
        &mut self,
        session_id: Option<&str>,
        rebuild_succeeded: bool,
        queue: &InputQueue,
    ) -> TakeoverResolution {
        let resolution = self
            .takeover
            .resolve_after_rebuild(session_id, rebuild_succeeded, queue);
        if matches!(resolution, TakeoverResolution::ReadyToDispatch { .. }) {
            self.ready = true;
        }
        resolution
    }

    /// Resolve Escape takeover using the durable session snapshot loader.
    pub fn handle_interruption_durable(
        &mut self,
        root_dir: &Path,
        session_id: Option<&str>,
        queue: &InputQueue,
    ) -> (TakeoverResolution, Option<Value>) {
        let (resolution, snapshot) = self
            .takeover
            .resolve_with_durable_rebuild(root_dir, session_id, queue);
        if matches!(resolution, TakeoverResolution::ReadyToDispatch { .. }) {
            self.ready = true;
        }
        (resolution, snapshot)
    }

    /// Pop at most ONE item when idle draining is ready and no modal, picker, or
    /// active turn blocks execution. Re-blocks immediately so the caller must
    /// re-check host state and call `release()` before another item can drain.
    pub fn take_next_idle_if_ready(
        &mut self,
        queue: &mut InputQueue,
        can_drain: bool,
    ) -> Option<QueuedInput> {
        if !self.ready || !can_drain || queue.is_empty() {
            return None;
        }
        let next = queue.take_next()?;
        self.ready = false;
        Some(next)
    }
}

// —— Double-Press Detector & Prompt Escape Controller ——

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoublePressResult {
    First,
    Double,
}

/// Bounded time-window double-press detector using caller-supplied millisecond
/// timestamps so timing logic is deterministic and test-friendly.
#[derive(Clone, Copy, Debug)]
pub struct DoublePressGuard {
    timeout_ms: u64,
    last_press_ms: Option<u64>,
    pending: bool,
}

impl Default for DoublePressGuard {
    fn default() -> Self {
        Self::new(DOUBLE_PRESS_TIMEOUT_MS)
    }
}

impl DoublePressGuard {
    pub const fn new(timeout_ms: u64) -> Self {
        Self {
            timeout_ms,
            last_press_ms: None,
            pending: false,
        }
    }

    pub fn press(&mut self, now_ms: u64) -> DoublePressResult {
        let is_double = self.pending
            && self
                .last_press_ms
                .is_some_and(|prev| now_ms >= prev && now_ms - prev <= self.timeout_ms);
        self.last_press_ms = Some(now_ms);
        self.pending = !is_double;
        if is_double {
            DoublePressResult::Double
        } else {
            DoublePressResult::First
        }
    }

    pub fn reset(&mut self) {
        self.pending = false;
        self.last_press_ms = None;
    }

    pub const fn is_armed(&self) -> bool {
        self.pending
    }
}

/// Prompt-level Escape decision distinguishing busy interrupt, draft clear, and
/// empty-composer double-Esc rewind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptEscapeAction {
    Interrupt,
    ArmClear,
    Clear,
    ArmRewind,
    Rewind,
    Noop,
}

/// Prompt-level Escape state machine matching `src/tui/prompt-escape.ts`.
#[derive(Clone, Copy, Debug, Default)]
pub struct PromptEscapeController {
    empty: DoublePressGuard,
    draft: DoublePressGuard,
}

impl PromptEscapeController {
    pub const fn new() -> Self {
        Self {
            empty: DoublePressGuard::new(DOUBLE_PRESS_TIMEOUT_MS),
            draft: DoublePressGuard::new(DOUBLE_PRESS_TIMEOUT_MS),
        }
    }

    pub fn press(
        &mut self,
        busy: bool,
        has_draft: bool,
        has_session: bool,
        now_ms: u64,
    ) -> PromptEscapeAction {
        if busy {
            return PromptEscapeAction::Interrupt;
        }
        if has_draft {
            self.empty.reset();
            return match self.draft.press(now_ms) {
                DoublePressResult::Double => PromptEscapeAction::Clear,
                DoublePressResult::First => PromptEscapeAction::ArmClear,
            };
        }
        self.draft.reset();
        if !has_session {
            return PromptEscapeAction::Noop;
        }
        match self.empty.press(now_ms) {
            DoublePressResult::Double => PromptEscapeAction::Rewind,
            DoublePressResult::First => PromptEscapeAction::ArmRewind,
        }
    }

    pub fn reset(&mut self) {
        self.empty.reset();
        self.draft.reset();
    }
}

/// Decision for double-`Ctrl+C` exit arming vs selection copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CtrlCAction {
    CopySelection,
    ArmExit,
    Exit,
}

/// Double-`Ctrl+C` exit guard (`3000 ms` window).
#[derive(Clone, Copy, Debug)]
pub struct CtrlCExitGuard {
    guard: DoublePressGuard,
}

impl Default for CtrlCExitGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl CtrlCExitGuard {
    pub const fn new() -> Self {
        Self {
            guard: DoublePressGuard::new(CTRL_C_EXIT_WINDOW_MS),
        }
    }

    pub fn press(&mut self, has_selection: bool, now_ms: u64) -> CtrlCAction {
        if has_selection {
            self.guard.reset();
            return CtrlCAction::CopySelection;
        }
        match self.guard.press(now_ms) {
            DoublePressResult::First => CtrlCAction::ArmExit,
            DoublePressResult::Double => CtrlCAction::Exit,
        }
    }

    pub fn reset(&mut self) {
        self.guard.reset();
    }
}

// —— Queue Preview Strings & Ratatui Renderer ——

/// Exact busy prompt-level Esc hint shared by the queue preview and composer.
pub const fn esc_interrupt_hint(busy: bool, queued_count: usize) -> Option<&'static str> {
    if !busy {
        return None;
    }
    if queued_count > 0 {
        Some("Esc interrupt & send next")
    } else {
        Some("Esc interrupt")
    }
}

/// Busy composer placeholder — avoids repeating the long Esc hint when the queue
/// preview header is already displaying it.
pub const fn busy_composer_placeholder(queued_count: usize) -> &'static str {
    if queued_count > 0 {
        "Type input · Enter queue"
    } else {
        "Type input · Enter queue · Esc interrupt"
    }
}

/// Format bounded FIFO queue preview lines matching `BottomSurface.tsx`.
pub fn queued_input_preview_rows(
    items: &[QueuedInput],
    width: usize,
    max_rows: usize,
    busy: bool,
) -> Vec<String> {
    if items.is_empty() || max_rows == 0 {
        return Vec::new();
    }
    let header = match esc_interrupt_hint(busy, items.len()) {
        Some(hint) => format!("Queued {} · {hint} · Up edits last", items.len()),
        None => format!("Queued {} · Up edits last", items.len()),
    };
    let mut rows = vec![truncate_line(&header, width)];
    let preview_budget = max_rows.saturating_sub(1);
    if preview_budget == 0 {
        return rows;
    }
    let visible_count = items.len().min(preview_budget);
    for (index, item) in items.iter().take(visible_count).enumerate() {
        let compact = item
            .display_text()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        rows.push(truncate_line(&format!("{}. {compact}", index + 1), width));
    }
    if items.len() > visible_count {
        let more = items.len() - visible_count + 1;
        if let Some(last) = rows.last_mut() {
            *last = truncate_line(&format!("... +{more} more queued"), width);
        }
    }
    rows
}

/// Render the FIFO queue preview into `buf` within `area`, returning the number
/// of rendered rows.
pub fn render_queue_preview(
    area: Rect,
    buf: &mut Buffer,
    items: &[QueuedInput],
    busy: bool,
    palette: &ThemePalette,
) -> usize {
    if area.width == 0 || area.height == 0 || items.is_empty() {
        return 0;
    }
    let rows = queued_input_preview_rows(
        items,
        usize::from(area.width),
        usize::from(area.height),
        busy,
    );
    let count = rows.len();
    let lines: Vec<Line<'static>> = rows
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let fg = if index == 0 {
                palette.brand
            } else {
                palette.text_dim
            };
            Line::from(Span::styled(row, Style::default().fg(fg)))
        })
        .collect();
    Paragraph::new(lines).render(area, buf);
    count
}
