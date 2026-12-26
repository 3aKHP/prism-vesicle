//! Chat-page Ratatui widgets, Splash & Empty Hero, Host Sidebar,
//! Alt+A Artifact Focus strip, Header/Footer bars, and complete frame composition.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Widget};
use vesicle_i18n::{Locale, MessageKey, t_for};

use crate::brand::{
    COMPACT_MARK, SplashMode, render_mark_lines, resolve_splash_mode, select_mark_variant,
    traveling_light_cell, traveling_light_phase,
};
use crate::composer::{
    ComposerRenderOptions, ComposerState, adaptive_composer_height, render_composer,
};
use crate::format::{
    StatusPriority, StatusSegment, compose_priority_line, display_width, truncate_line,
    truncate_middle, wrap_display_lines,
};
use crate::layout::{LayoutInput, LayoutMetrics, compute_areas};
use crate::theme::{ThemeMode, ThemePalette, engine_display_name, scale_color};
use crate::transcript::{
    AgentCardView, ReasoningMode, TranscriptBody, TranscriptItem, TranscriptRenderOptions,
    TranscriptViewport, UsageSummary, build_transcript_lines, format_context_percent,
};

/// Approved artifact roots in display order (matching `core/artifacts/workbench`).
pub const ARTIFACT_ROOTS: &[&str] = &[
    "source_materials",
    "workspace",
    "test_runs",
    "novels",
    "reports",
    "tmp",
];

/// Active top-level TUI page indicator.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActivePage {
    #[default]
    Chat,
    Workspace,
}

impl ActivePage {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Chat => "Chat",
            Self::Workspace => "Workspace",
        }
    }
}

/// Header bar display state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeaderViewState {
    pub engine_id: String,
    pub provider_id: String,
    pub model_id: String,
    pub permission_mode: String,
    pub dangerously_skip_permissions: bool,
    pub web_search_enabled: bool,
    pub context_used_tokens: u64,
    pub context_window_tokens: u64,
    pub page: ActivePage,
    pub workspace_root: Option<String>,
    pub active_agents: usize,
    pub running_processes: usize,
}

impl Default for HeaderViewState {
    fn default() -> Self {
        Self {
            engine_id: "etl".to_owned(),
            provider_id: "default".to_owned(),
            model_id: "unconfigured".to_owned(),
            permission_mode: "default".to_owned(),
            dangerously_skip_permissions: false,
            web_search_enabled: false,
            context_used_tokens: 0,
            context_window_tokens: 0,
            page: ActivePage::Chat,
            workspace_root: None,
            active_agents: 0,
            running_processes: 0,
        }
    }
}

/// Render the top header bar with engine refraction accent, provider/model,
/// permission badge, web-search indicator, context %, and page indicator.
pub fn render_header(
    state: &HeaderViewState,
    area: Rect,
    buf: &mut Buffer,
    palette: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let inner_budget = usize::from(area.width).saturating_sub(2).max(8);
    let accent = if state.page == ActivePage::Workspace {
        palette.brand
    } else {
        palette.engine_accent(&state.engine_id)
    };

    let brand_segment = match (state.page, state.workspace_root.as_deref()) {
        (ActivePage::Workspace, Some(root)) => format!("Prism Vesicle · Workspace · {root}"),
        (ActivePage::Workspace, None) => "Prism Vesicle · Workspace".to_owned(),
        (ActivePage::Chat, _) => {
            format!("Prism Vesicle · {}", engine_display_name(&state.engine_id))
        }
    };

    let is_yolo = state.permission_mode.eq_ignore_ascii_case("yolo");
    let yolo_badge = if is_yolo {
        if state.dangerously_skip_permissions {
            Some("YOLO · CLI OVERRIDE")
        } else {
            Some("YOLO")
        }
    } else {
        None
    };

    let mut segments = vec![
        StatusSegment::new(brand_segment, StatusPriority::Critical).shrinkable(),
        StatusSegment::new(
            format!("[{}]", state.page.label()),
            StatusPriority::Critical,
        ),
    ];

    if let Some(badge) = yolo_badge {
        segments.push(StatusSegment::new(badge, StatusPriority::Critical));
    } else if !state.permission_mode.is_empty() && state.permission_mode != "default" {
        segments.push(StatusSegment::new(
            format!("perm:{}", state.permission_mode),
            StatusPriority::High,
        ));
    }

    if state.web_search_enabled {
        segments.push(StatusSegment::new("web:on", StatusPriority::High));
    }

    if state.context_window_tokens > 0 && state.context_used_tokens > 0 {
        let pct = format_context_percent(state.context_used_tokens, state.context_window_tokens);
        segments.push(StatusSegment::new(
            format!("ctx {pct}"),
            StatusPriority::High,
        ));
    }

    segments.push(
        StatusSegment::new(
            format!("{}/{}", state.provider_id, state.model_id),
            StatusPriority::Medium,
        )
        .shrinkable(),
    );

    if state.active_agents > 0 {
        segments.push(StatusSegment::new(
            format!("Agents {}", state.active_agents),
            StatusPriority::Low,
        ));
    }
    if state.running_processes > 0 {
        segments.push(StatusSegment::new(
            format!("Shell {} running", state.running_processes),
            StatusPriority::Low,
        ));
    }

    let composed = compose_priority_line(&segments, inner_budget);

    // Paint background bar cleanly across the entire header row.
    for x in area.x..area.x.saturating_add(area.width) {
        if let Some(cell) = buf.cell_mut((x, area.y)) {
            cell.set_char(' ');
            cell.set_bg(palette.bg);
        }
    }

    // Highlight YOLO badge in error color if present; keep main brand text in engine accent.
    let line = if let Some(badge) = yolo_badge
        && let Some(pos) = composed.find(badge)
    {
        let before = &composed[..pos];
        let after = &composed[pos + badge.len()..];
        Line::from(vec![
            Span::raw(" "),
            Span::styled(
                before.to_owned(),
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                badge.to_owned(),
                Style::default()
                    .fg(palette.error)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                after.to_owned(),
                Style::default().fg(palette.text_secondary),
            ),
        ])
    } else {
        Line::from(vec![
            Span::raw(" "),
            Span::styled(
                composed,
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            ),
        ])
    };

    buf.set_line(area.x, area.y, &line, area.width);
}

/// Startup splash state. Non-blocking: any input immediately dismisses it.
#[derive(Clone, Debug, PartialEq)]
pub struct SplashViewState {
    pub mode: SplashMode,
    pub elapsed_ms: u64,
    pub fade_factor: f32,
    pub done: bool,
}

impl SplashViewState {
    pub fn from_capabilities(is_tty: bool, truecolor: bool, reduced_motion: bool) -> Self {
        let mode = resolve_splash_mode(is_tty, truecolor, reduced_motion);
        Self {
            mode,
            elapsed_ms: 0,
            fade_factor: 1.0,
            done: mode == SplashMode::Skip,
        }
    }

    pub fn is_visible(&self) -> bool {
        !self.done && self.mode != SplashMode::Skip
    }

    pub fn tick(&mut self, delta_ms: u64) {
        if self.mode == SplashMode::Animated && !self.done {
            self.elapsed_ms = self.elapsed_ms.saturating_add(delta_ms);
        }
    }

    /// Any keypress ends the splash immediately so startup never blocks input.
    pub fn dismiss_on_input(&mut self) {
        self.done = true;
    }
}

/// Render the startup splash overlay using `brand::PRIMARY_MARK` / `COMPACT_MARK`
/// and the traveling light orbit (honoring `SplashMode` degradation).
pub fn render_splash(
    state: &SplashViewState,
    area: Rect,
    buf: &mut Buffer,
    palette: &ThemePalette,
) {
    if !state.is_visible() || area.width == 0 || area.height == 0 {
        return;
    }

    Clear.render(area, buf);
    for y in area.y..area.y.saturating_add(area.height) {
        for x in area.x..area.x.saturating_add(area.width) {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_char(' ');
                cell.set_bg(palette.bg);
            }
        }
    }

    let variant = select_mark_variant(area.width, area.height);
    let mark = variant.lines();
    let mark_width = mark.iter().map(|l| display_width(l)).max().unwrap_or(0) as u16;
    let content_height = (mark.len() as u16).saturating_add(3);
    let origin_x = area
        .x
        .saturating_add(area.width.saturating_sub(mark_width) / 2);
    let origin_y = area
        .y
        .saturating_add(area.height.saturating_sub(content_height) / 2);

    let mark_lines = render_mark_lines(mark, palette.mode, state.fade_factor);
    for (idx, line) in mark_lines.iter().enumerate() {
        let y = origin_y.saturating_add(idx as u16);
        if y >= area.y.saturating_add(area.height) {
            break;
        }
        buf.set_line(
            origin_x,
            y,
            line,
            area.x.saturating_add(area.width).saturating_sub(origin_x),
        );
    }

    // Wordmark below the mark.
    let wordmark = "PRISM VESICLE";
    let wm_y = origin_y.saturating_add(mark.len() as u16 + 1);
    if wm_y < area.y.saturating_add(area.height) {
        let wm_w = display_width(wordmark) as u16;
        let wm_x = area.x.saturating_add(area.width.saturating_sub(wm_w) / 2);
        let fg = scale_color(palette.brand, state.fade_factor);
        buf.set_line(
            wm_x,
            wm_y,
            &Line::from(Span::styled(
                wordmark,
                Style::default().fg(fg).add_modifier(Modifier::BOLD),
            )),
            area.x.saturating_add(area.width).saturating_sub(wm_x),
        );
    }

    // Traveling light highlight (Animated orbits; Frozen parks at 0.15; Static omits).
    if let Some(phase) = traveling_light_phase(state.elapsed_ms, state.mode) {
        let cell_pos = traveling_light_cell(variant, phase);
        let lx = origin_x.saturating_add(cell_pos.col);
        let ly = origin_y.saturating_add(cell_pos.row);
        if lx >= area.x
            && lx < area.x.saturating_add(area.width)
            && ly >= area.y
            && ly < area.y.saturating_add(area.height)
            && let Some(cell) = buf.cell_mut((lx, ly))
        {
            let light_fg = match palette.mode {
                ThemeMode::Light => Color::Rgb(0x43, 0xae, 0x81),
                ThemeMode::Dark => Color::Rgb(0x34, 0xd3, 0x99),
            };
            cell.set_char('@');
            cell.set_fg(scale_color(light_fg, state.fade_factor));
            cell.modifier.insert(Modifier::BOLD);
        }
    }
}

/// Returns `true` only while the transcript has no conversation items, no
/// multiline command output (such as `/help` or `/context`), and no in-flight
/// stream. Single-line startup notices stay above the hero; compacted history
/// retains `is_compact_summary`, ensuring the empty hero never reappears over
/// compacted transcripts.
pub fn should_show_empty_hero(
    items: &[TranscriptItem],
    streaming_reasoning: &str,
    streaming_assistant: &str,
) -> bool {
    if !streaming_reasoning.trim().is_empty() || !streaming_assistant.trim().is_empty() {
        return false;
    }
    !items.iter().any(|item| {
        item.is_conversation_item()
            || matches!(
                &item.body,
                TranscriptBody::System { text, .. } if text.contains('\n')
            )
    })
}

/// Render the static empty-session hero (`brand::COMPACT_MARK`, wordmark,
/// tagline, localized entry hint) while preserving startup system notices above.
pub fn render_empty_hero(
    notices: &[&str],
    locale: Locale,
    area: Rect,
    buf: &mut Buffer,
    palette: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let mut y = area.y;
    let max_y = area.y.saturating_add(area.height);

    for notice in notices {
        for raw_line in notice.lines() {
            if y >= max_y {
                return;
            }
            let line = Line::from(Span::styled(
                truncate_line(raw_line, usize::from(area.width)),
                Style::default().fg(palette.system),
            ));
            buf.set_line(area.x, y, &line, area.width);
            y = y.saturating_add(1);
        }
    }
    if y > area.y && y < max_y {
        y = y.saturating_add(1);
    }

    let rem_h = max_y.saturating_sub(y);
    if rem_h == 0 {
        return;
    }

    let mark_lines = render_mark_lines(COMPACT_MARK, palette.mode, 1.0);
    let hint = t_for(locale, MessageKey::TuiEmptyHeroHint, &[]);
    let total_rows = mark_lines.len() + 5; // mark + blank + title + tagline + blank + hint
    let start_y = y.saturating_add(rem_h.saturating_sub(total_rows as u16) / 2);

    let mark_width = COMPACT_MARK
        .iter()
        .map(|l| display_width(l))
        .max()
        .unwrap_or(0) as u16;
    let mark_x = area
        .x
        .saturating_add(area.width.saturating_sub(mark_width) / 2);

    let mut row = start_y;
    for line in mark_lines {
        if row >= max_y {
            break;
        }
        buf.set_line(
            mark_x,
            row,
            &line,
            area.x.saturating_add(area.width).saturating_sub(mark_x),
        );
        row = row.saturating_add(1);
    }

    // Blank spacer
    row = row.saturating_add(1);

    let draw_centered = |buf: &mut Buffer, row: u16, text: &str, style: Style| {
        if row >= max_y {
            return;
        }
        let clipped = truncate_line(text, usize::from(area.width));
        let w = display_width(&clipped) as u16;
        let x = area.x.saturating_add(area.width.saturating_sub(w) / 2);
        buf.set_line(
            x,
            row,
            &Line::from(Span::styled(clipped, style)),
            area.x.saturating_add(area.width).saturating_sub(x),
        );
    };

    draw_centered(
        buf,
        row,
        "PRISM VESICLE",
        Style::default()
            .fg(palette.brand)
            .add_modifier(Modifier::BOLD),
    );
    row = row.saturating_add(1);
    draw_centered(
        buf,
        row,
        "one beam in, the spectrum out",
        Style::default().fg(palette.brand_dim),
    );
    row = row.saturating_add(2);
    draw_centered(buf, row, &hint, Style::default().fg(palette.text_dim));
}

/// One indexed artifact entry displayed in the Host sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarArtifact {
    pub path: String,
    pub quality_warning: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarMcpServer {
    pub id: String,
    pub enabled: bool,
    pub connected: bool,
    pub tool_count: usize,
    pub era: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SidebarMcpState {
    pub loading: bool,
    pub configured: bool,
    pub enabled: bool,
    pub servers: Vec<SidebarMcpServer>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarProcess {
    pub task_id: String,
    pub running: bool,
    pub parent_session_id: Option<String>,
}

/// Complete state projected into the left Host sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarViewState {
    pub status: String,
    pub session_path: String,
    pub session_id: Option<String>,
    pub thinking_tier: String,
    pub reasoning_mode: ReasoningMode,
    pub active_skills: Vec<String>,
    pub agents: Vec<AgentCardView>,
    pub processes: Vec<SidebarProcess>,
    pub mcp: SidebarMcpState,
    pub artifacts: Vec<SidebarArtifact>,
    pub selected_artifact_path: Option<String>,
    pub session_usage: Option<UsageSummary>,
    pub context_window_tokens: u64,
}

impl Default for SidebarViewState {
    fn default() -> Self {
        Self {
            status: "ready".to_owned(),
            session_path: "(new session)".to_owned(),
            session_id: None,
            thinking_tier: "auto".to_owned(),
            reasoning_mode: ReasoningMode::Collapsed,
            active_skills: Vec::new(),
            agents: Vec::new(),
            processes: Vec::new(),
            mcp: SidebarMcpState::default(),
            artifacts: Vec::new(),
            selected_artifact_path: None,
            session_usage: None,
            context_window_tokens: 0,
        }
    }
}

/// Transient `Alt+A` artifact focus state.
/// Clears automatically whenever the Host sidebar hides or the artifact list empties.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArtifactFocusState {
    focused_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArtifactFocusKeyResult {
    NotActive,
    Moved(String),
    OpenPreview { index: usize, path: String },
    Exited,
    Consumed,
}

impl ArtifactFocusState {
    pub const fn new() -> Self {
        Self { focused_path: None }
    }

    pub fn is_active(&self) -> bool {
        self.focused_path.is_some()
    }

    pub fn focused_path(&self) -> Option<&str> {
        self.focused_path.as_deref()
    }

    pub fn clear(&mut self) {
        self.focused_path = None;
    }

    /// Enter `Alt+A` focus only when sidebar is visible, host is not busy, and
    /// at least one artifact is available.
    pub fn enter(
        &mut self,
        sidebar_visible: bool,
        busy: bool,
        artifacts: &[SidebarArtifact],
        selected_path: Option<&str>,
    ) -> bool {
        if !sidebar_visible || busy || artifacts.is_empty() {
            return false;
        }
        let initial = selected_path
            .and_then(|sel| artifacts.iter().find(|a| a.path == sel))
            .or_else(|| artifacts.first());
        if let Some(entry) = initial {
            self.focused_path = Some(entry.path.clone());
            true
        } else {
            false
        }
    }

    /// Synchronize transient focus with layout visibility and refreshed artifacts.
    /// Automatically clears when the sidebar hides (e.g. resizing to 80 cols).
    pub fn sync_visibility(&mut self, sidebar_visible: bool, artifacts: &[SidebarArtifact]) {
        if !sidebar_visible {
            self.focused_path = None;
            return;
        }
        if let Some(current) = self.focused_path.as_deref()
            && !artifacts.iter().any(|a| a.path == current)
        {
            self.focused_path = None;
        }
    }

    /// Dispatch a key while artifact focus is active.
    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        artifacts: &[SidebarArtifact],
    ) -> ArtifactFocusKeyResult {
        let Some(current) = self.focused_path.clone() else {
            return ArtifactFocusKeyResult::NotActive;
        };

        if matches!(key.kind, KeyEventKind::Release) {
            return ArtifactFocusKeyResult::Consumed;
        }

        if key.modifiers.contains(KeyModifiers::ALT) && matches!(key.code, KeyCode::Char('a' | 'A'))
        {
            self.clear();
            return ArtifactFocusKeyResult::Exited;
        }

        match key.code {
            KeyCode::Esc => {
                self.clear();
                ArtifactFocusKeyResult::Exited
            }
            KeyCode::Up => {
                if let Some(next) = step_artifact_path(artifacts, &current, -1) {
                    self.focused_path = Some(next.clone());
                    ArtifactFocusKeyResult::Moved(next)
                } else {
                    self.clear();
                    ArtifactFocusKeyResult::Exited
                }
            }
            KeyCode::Down => {
                if let Some(next) = step_artifact_path(artifacts, &current, 1) {
                    self.focused_path = Some(next.clone());
                    ArtifactFocusKeyResult::Moved(next)
                } else {
                    self.clear();
                    ArtifactFocusKeyResult::Exited
                }
            }
            KeyCode::Enter => {
                if let Some(idx) = artifacts.iter().position(|a| a.path == current) {
                    self.clear();
                    ArtifactFocusKeyResult::OpenPreview {
                        index: idx + 1,
                        path: current,
                    }
                } else {
                    self.clear();
                    ArtifactFocusKeyResult::Exited
                }
            }
            _ => ArtifactFocusKeyResult::Consumed,
        }
    }
}

fn step_artifact_path(
    artifacts: &[SidebarArtifact],
    current: &str,
    direction: i8,
) -> Option<String> {
    if artifacts.is_empty() {
        return None;
    }
    let idx = artifacts
        .iter()
        .position(|a| a.path == current)
        .unwrap_or(0);
    let next = if direction < 0 {
        idx.saturating_sub(1)
    } else {
        (idx + 1).min(artifacts.len() - 1)
    };
    Some(artifacts[next].path.clone())
}

/// Compute untruncated display-width-aware wrapped lines for the `Alt+A`
/// artifact focus preview strip (matching `ArtifactFocusPreview.tsx`).
pub fn artifact_focus_preview_lines(path: &str, width: usize) -> Vec<String> {
    wrap_display_lines(path, width.saturating_sub(4).max(20))
}

/// Height (including borders + header row) required by the transient `Alt+A`
/// artifact preview strip.
pub fn artifact_focus_preview_height(path: &str, width: usize) -> u16 {
    let body = artifact_focus_preview_lines(path, width).len() as u16;
    body.saturating_add(3) // top border + header + body + bottom border
}

/// Render the untruncated `Alt+A` artifact focus preview strip above the workspace.
pub fn render_artifact_focus_preview(
    path: &str,
    index_zero_based: usize,
    total: usize,
    area: Rect,
    buf: &mut Buffer,
    palette: &ThemePalette,
) {
    if area.width < 4 || area.height < 2 {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.brand))
        .style(Style::default().bg(palette.bg));
    let inner = block.inner(area);
    block.render(area, buf);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let mut lines = Vec::new();
    lines.push(Line::from(Span::styled(
        truncate_line(
            &format!(
                "Artifact {}/{} · Enter preview · Esc close",
                index_zero_based + 1,
                total
            ),
            usize::from(inner.width),
        ),
        Style::default()
            .fg(palette.brand)
            .add_modifier(Modifier::BOLD),
    )));
    for wrapped in artifact_focus_preview_lines(path, usize::from(area.width)) {
        lines.push(Line::from(Span::styled(
            wrapped,
            Style::default().fg(palette.text_primary),
        )));
    }
    Paragraph::new(lines)
        .style(Style::default().bg(palette.bg))
        .render(inner, buf);
}

/// Render the left Host sidebar with `┌─ Title ─` ASCII-frame section headers.
pub fn render_sidebar(
    state: &SidebarViewState,
    focused_artifact_path: Option<&str>,
    area: Rect,
    buf: &mut Buffer,
    palette: &ThemePalette,
) {
    if area.width < 6 || area.height < 3 {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.section_border))
        .style(Style::default().bg(palette.bg))
        .title(Span::styled(
            " Host ",
            Style::default().fg(palette.text_secondary),
        ));
    let inner = block.inner(area);
    block.render(area, buf);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let w = usize::from(inner.width);
    let mut lines: Vec<Line<'static>> = vec![
        // Status
        section_label("Status", w, palette),
        Line::from(Span::styled(
            truncate_line(&state.status, w),
            Style::default()
                .fg(status_color(&state.status, palette))
                .add_modifier(Modifier::BOLD),
        )),
        Line::default(),
        // Session / Context / Usage
        section_label("Session", w, palette),
        Line::from(Span::styled(
            truncate_middle(&state.session_path, w),
            Style::default().fg(palette.text_primary),
        )),
    ];
    if let Some(usage) = state.session_usage {
        if let Some(ctx) = usage.format_context_line(state.context_window_tokens) {
            lines.push(Line::from(Span::styled(
                truncate_line(&ctx, w),
                Style::default().fg(palette.text_secondary),
            )));
        }
        if let Some(sess) = usage.format_session_line() {
            lines.push(Line::from(Span::styled(
                truncate_line(&sess, w),
                Style::default().fg(palette.text_muted),
            )));
        }
    }
    lines.push(Line::default());

    // Skills & Agents
    lines.push(section_label("Skills & Agents", w, palette));
    if !state.active_skills.is_empty() {
        let joined = state.active_skills.join(", ");
        lines.push(Line::from(Span::styled(
            truncate_line(&format!("skills: {joined}"), w),
            Style::default().fg(palette.brand_dim),
        )));
    }
    let active_agents: Vec<&AgentCardView> = state
        .agents
        .iter()
        .filter(|a| {
            matches!(
                a.status,
                crate::transcript::AgentCardStatus::Queued
                    | crate::transcript::AgentCardStatus::Running
                    | crate::transcript::AgentCardStatus::Ready
                    | crate::transcript::AgentCardStatus::Integrating
            ) || matches!(a.delivery.as_deref(), Some("pending" | "integrating"))
        })
        .collect();
    if active_agents.is_empty() && state.active_skills.is_empty() {
        lines.push(Line::from(Span::styled(
            "none active",
            Style::default().fg(palette.text_dim),
        )));
    } else {
        for agent in active_agents.iter().take(4) {
            let delivery_suffix = match agent.delivery.as_deref() {
                Some("pending") if agent.status != crate::transcript::AgentCardStatus::Ready => {
                    " · ready"
                }
                Some("integrating")
                    if agent.status != crate::transcript::AgentCardStatus::Integrating =>
                {
                    " · integrating"
                }
                _ => "",
            };
            let parked = state
                .session_id
                .as_deref()
                .zip(agent.parent_session_id.as_deref())
                .is_some_and(|(cur, parent)| cur != parent);
            let parked_suffix = if parked { " · parked" } else { "" };
            let text = format!(
                "{} {} · {}{delivery_suffix}{parked_suffix}",
                agent.status.symbol(),
                agent.handle,
                agent.status.label()
            );
            lines.push(Line::from(Span::styled(
                truncate_line(&text, w),
                Style::default()
                    .fg(agent.status.color(palette))
                    .add_modifier(Modifier::BOLD),
            )));
        }
        if active_agents.len() > 4 {
            lines.push(Line::from(Span::styled(
                truncate_line(&format!("+{} more · /agents", active_agents.len() - 4), w),
                Style::default().fg(palette.text_muted),
            )));
        }
    }
    lines.push(Line::default());

    // Shell
    lines.push(section_label("Shell", w, palette));
    let running: Vec<&SidebarProcess> = state.processes.iter().filter(|p| p.running).collect();
    if let Some(last) = running.last() {
        let parked = state
            .session_id
            .as_deref()
            .zip(last.parent_session_id.as_deref())
            .is_some_and(|(cur, parent)| cur != parent);
        let more = if running.len() > 1 {
            format!(" · +{} more", running.len() - 1)
        } else {
            String::new()
        };
        let text = format!(
            "● {} · running{}{more}",
            last.task_id,
            if parked { " · parked" } else { "" }
        );
        lines.push(Line::from(Span::styled(
            truncate_middle(&text, w),
            Style::default()
                .fg(palette.warn)
                .add_modifier(Modifier::BOLD),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "none active",
            Style::default().fg(palette.text_dim),
        )));
    }
    lines.push(Line::default());

    // Effort
    lines.push(section_label("Effort", w, palette));
    lines.push(Line::from(Span::styled(
        truncate_line(&format!("tier: {}", state.thinking_tier), w),
        Style::default().fg(palette.text_primary),
    )));
    lines.push(Line::from(Span::styled(
        truncate_line(&format!("reasoning: {}", state.reasoning_mode.label()), w),
        Style::default().fg(palette.text_primary),
    )));
    lines.push(Line::default());

    // MCP
    lines.push(section_label("MCP", w, palette));
    if state.mcp.loading {
        lines.push(Line::from(Span::styled(
            truncate_line("loading", w),
            Style::default().fg(palette.text_primary),
        )));
    } else if !state.mcp.configured {
        lines.push(Line::from(Span::styled(
            truncate_line("not configured", w),
            Style::default().fg(palette.text_dim),
        )));
    } else if !state.mcp.enabled {
        lines.push(Line::from(Span::styled(
            truncate_line("disabled", w),
            Style::default().fg(palette.text_dim),
        )));
    } else if state.mcp.servers.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate_line("no servers", w),
            Style::default().fg(palette.error),
        )));
    } else {
        for srv in &state.mcp.servers {
            let (text, ok) = if !srv.enabled {
                (format!("{}: disabled", srv.id), true)
            } else if !srv.connected {
                (format!("{}: error", srv.id), false)
            } else {
                let base = format!(
                    "{}: {} tool{}",
                    srv.id,
                    srv.tool_count,
                    if srv.tool_count == 1 { "" } else { "s" }
                );
                let with_era = match srv.era.as_deref() {
                    Some(era) if !era.is_empty() && era != "unknown" => {
                        let candidate = format!("{base} ({era})");
                        if display_width(&candidate) <= w.saturating_sub(1) {
                            candidate
                        } else {
                            base
                        }
                    }
                    _ => base,
                };
                (with_era, true)
            };
            lines.push(Line::from(Span::styled(
                truncate_line(&text, w),
                Style::default().fg(if ok {
                    palette.text_primary
                } else {
                    palette.error
                }),
            )));
        }
    }
    lines.push(Line::default());

    // Artifacts index (1-line middle-truncated rows grouped by approved roots)
    lines.push(section_label("Artifacts", w, palette));
    let mut focused_line_idx: Option<usize> = None;
    for root in ARTIFACT_ROOTS {
        let prefix = format!("{root}/");
        let matching: Vec<(usize, &SidebarArtifact)> = state
            .artifacts
            .iter()
            .enumerate()
            .filter(|(_, a)| a.path.starts_with(&prefix))
            .collect();
        if matching.is_empty() {
            continue;
        }
        lines.push(Line::from(Span::styled(
            truncate_line(&prefix, w),
            Style::default().fg(palette.text_dim),
        )));
        for (idx, artifact) in matching {
            let focused = focused_artifact_path == Some(artifact.path.as_str());
            let selected = state.selected_artifact_path.as_deref() == Some(artifact.path.as_str());
            let row_text =
                artifact_sidebar_line(&artifact.path, root, idx + 1, w, artifact.quality_warning);
            let fg = if focused {
                palette.brand
            } else if selected {
                palette.brand_dim
            } else if artifact.quality_warning {
                palette.warn
            } else {
                palette.text_secondary
            };
            let style = if focused || selected {
                Style::default().fg(fg).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(fg)
            };
            if focused {
                focused_line_idx = Some(lines.len());
            }
            lines.push(Line::from(Span::styled(row_text, style)));
        }
    }

    let visible_h = usize::from(inner.height);
    let scroll_y = focused_line_idx
        .filter(|&row| row >= visible_h)
        .map_or(0u16, |row| {
            u16::try_from(row.saturating_sub(visible_h.saturating_sub(1))).unwrap_or(u16::MAX)
        });

    Paragraph::new(lines)
        .scroll((scroll_y, 0))
        .style(Style::default().bg(palette.bg))
        .render(inner, buf);
}

/// Format a single 1-line truncated artifact sidebar entry (`[! ]<N>. <rel>`).
pub fn artifact_sidebar_line(
    path: &str,
    root: &str,
    index: usize,
    width: usize,
    quality_warning: bool,
) -> String {
    let rel = path.strip_prefix(&format!("{root}/")).unwrap_or(path);
    let prefix = format!("{}{index}. ", if quality_warning { "! " } else { "" });
    let avail = width.saturating_sub(display_width(&prefix)).max(8);
    format!("{prefix}{}", truncate_middle(rel, avail))
}

fn section_label(title: &str, width: usize, palette: &ThemePalette) -> Line<'static> {
    Line::from(Span::styled(
        truncate_line(&format!("┌─ {title} ─"), width),
        Style::default()
            .fg(palette.brand_dim)
            .add_modifier(Modifier::BOLD),
    ))
}

fn status_color(status: &str, palette: &ThemePalette) -> Color {
    let lower = status.to_ascii_lowercase();
    if lower.contains("error") || lower.contains("missing") || lower.contains("failed") {
        palette.error
    } else if lower.contains("pending") {
        palette.gate_accent
    } else if lower.contains("sending")
        || lower.contains("generating")
        || lower.contains("calling")
        || lower.contains("resolving")
        || lower.contains("answering")
        || lower.contains("in flight")
    {
        palette.warn
    } else if lower.starts_with("complete") {
        palette.success
    } else {
        palette.text_secondary
    }
}

/// Footer telemetry and key-hint state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FooterViewState {
    pub provider_id: String,
    pub model_id: String,
    pub has_api_key: bool,
    pub turn_usage: Option<UsageSummary>,
    pub session_usage: Option<UsageSummary>,
    pub context_window_tokens: u64,
    pub busy: bool,
    pub queued_count: usize,
    pub sidebar_visible: bool,
    pub artifact_count: usize,
    pub locale: Locale,
}

/// Render the bottom status bar with de-duplicated usage counters, right-aligned
/// context occupancy, and width-safe key hints.
pub fn render_footer(
    state: &FooterViewState,
    area: Rect,
    buf: &mut Buffer,
    palette: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    for x in area.x..area.x.saturating_add(area.width) {
        if let Some(cell) = buf.cell_mut((x, area.y)) {
            cell.set_char(' ');
            cell.set_bg(palette.bg);
        }
    }

    let width = usize::from(area.width).saturating_sub(2).max(8);
    let key_status = if state.has_api_key { "ok" } else { "missing" };
    let mut left_segments = vec![
        StatusSegment::new(
            format!(
                "{}/{} · key {key_status}",
                state.provider_id, state.model_id
            ),
            StatusPriority::Critical,
        )
        .shrinkable(),
    ];

    if let Some(turn) = state.turn_usage.and_then(|u| u.format_turn_line()) {
        left_segments.push(StatusSegment::new(turn, StatusPriority::High));
    }

    // De-duplicate session usage when identical to the sole turn's usage.
    let show_session = match (state.turn_usage, state.session_usage) {
        (Some(t), Some(s)) => t != s && !s.is_empty(),
        (None, Some(s)) => !s.is_empty(),
        _ => false,
    };
    if show_session && let Some(sess) = state.session_usage.and_then(|u| u.format_session_line()) {
        left_segments.push(StatusSegment::new(sess, StatusPriority::Medium));
    }

    if state.busy {
        let esc_hint = if state.queued_count > 0 {
            t_for(state.locale, MessageKey::TuiInterruptAndSendNext, &[])
        } else {
            t_for(state.locale, MessageKey::TuiInterruptBusy, &[])
        };
        left_segments.push(StatusSegment::new(esc_hint, StatusPriority::High));
    } else {
        left_segments.push(StatusSegment::new("Ctrl+O page", StatusPriority::Low));
        if state.sidebar_visible && state.artifact_count > 0 {
            left_segments.push(StatusSegment::new("Alt+A artifacts", StatusPriority::Low));
        }
    }

    let right_ctx = state
        .turn_usage
        .or(state.session_usage)
        .and_then(|u| u.format_context_line(state.context_window_tokens));

    let rendered = match right_ctx {
        Some(right) => {
            let right_w = display_width(&right);
            let gap = 2;
            if right_w + gap >= width {
                truncate_line(&right, width)
            } else {
                let left_budget = width - right_w - gap;
                let left = compose_priority_line(&left_segments, left_budget);
                let pad = width
                    .saturating_sub(display_width(&left) + right_w)
                    .max(gap);
                format!("{left}{}{right}", " ".repeat(pad))
            }
        }
        None => compose_priority_line(&left_segments, width),
    };

    let line = Line::from(vec![
        Span::raw(" "),
        Span::styled(rendered, Style::default().fg(palette.text_muted)),
    ]);
    buf.set_line(area.x, area.y, &line, area.width);
}

/// Complete mutable state bundle rendered by `render_chat_page`.
pub struct ChatPageState<'a> {
    pub header: &'a HeaderViewState,
    pub sidebar: &'a SidebarViewState,
    pub artifact_focus: &'a mut ArtifactFocusState,
    pub items: &'a [TranscriptItem],
    pub viewport: &'a mut TranscriptViewport,
    pub streaming_reasoning: &'a str,
    pub streaming_assistant: &'a str,
    pub focused_message_ids: &'a [&'a str],
    pub composer: &'a ComposerState,
    pub composer_placeholder: &'a str,
    pub composer_focused: bool,
    pub pending_strip_text: Option<&'a str>,
    pub footer: &'a FooterViewState,
    pub splash: Option<&'a SplashViewState>,
    pub palette: &'a ThemePalette,
    pub locale: Locale,
}

/// Summary of the rendered Chat-page frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChatPageRenderResult {
    pub cursor: Option<(u16, u16)>,
    pub show_sidebar: bool,
    pub show_empty_hero: bool,
    pub artifact_focus_active: bool,
}

/// Render the complete Chat page into `area` (operational at 80x24 and adaptive
/// at wide layouts like 140x40).
pub fn render_chat_page(
    state: &mut ChatPageState<'_>,
    area: Rect,
    buf: &mut Buffer,
) -> ChatPageRenderResult {
    if area.width == 0 || area.height == 0 {
        return ChatPageRenderResult {
            cursor: None,
            show_sidebar: false,
            show_empty_hero: false,
            artifact_focus_active: false,
        };
    }

    // Paint base background.
    for y in area.y..area.y.saturating_add(area.height) {
        for x in area.x..area.x.saturating_add(area.width) {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_char(' ');
                cell.set_bg(state.palette.bg);
            }
        }
    }

    let mut layout_input = LayoutInput::new(area.width, area.height);
    layout_input.has_pending_strip = state.pending_strip_text.is_some();
    let mut metrics = LayoutMetrics::resolve(layout_input);

    // Adapt bottom composer height to multiline drafts without starving the stream.
    let composer_inner_w = usize::from(area.width.saturating_sub(2)).max(8);
    let adaptive_bottom = adaptive_composer_height(&state.composer.value, composer_inner_w, 1, 6);
    let max_bottom = area
        .height
        .saturating_sub(
            metrics.header_height + metrics.footer_height + metrics.pending_strip_height + 4,
        )
        .max(3);
    let desired_bottom = adaptive_bottom
        .min(max_bottom)
        .min(area.height.saturating_sub(metrics.header_height));
    if desired_bottom != metrics.bottom_height {
        let remaining = area
            .height
            .saturating_sub(metrics.header_height + desired_bottom + metrics.footer_height);
        metrics.bottom_height = desired_bottom;
        metrics.pending_strip_height =
            u16::from(state.pending_strip_text.is_some() && remaining > 1);
        metrics.body_height = remaining.saturating_sub(metrics.pending_strip_height);
    }

    // Transient Alt+A focus clears automatically whenever the sidebar hides.
    state
        .artifact_focus
        .sync_visibility(metrics.show_sidebar, &state.sidebar.artifacts);

    let areas = compute_areas(area, &metrics);

    // 1. Header
    render_header(state.header, areas.header, buf, state.palette);

    // 2. Optional Alt+A ArtifactFocusPreview strip carved from the top of the body row.
    let mut sidebar_area = areas.sidebar;
    let mut stream_area = areas.main_stream;
    let artifact_focus_active = if let Some(focused_path) = state.artifact_focus.focused_path()
        && metrics.show_sidebar
        && stream_area.height > 4
    {
        let strip_h = artifact_focus_preview_height(focused_path, usize::from(area.width))
            .min(stream_area.height.saturating_sub(3));
        if strip_h >= 2 {
            let strip_rect = Rect::new(area.x, stream_area.y, area.width, strip_h);
            let idx = state
                .sidebar
                .artifacts
                .iter()
                .position(|a| a.path == focused_path)
                .unwrap_or(0);
            render_artifact_focus_preview(
                focused_path,
                idx,
                state.sidebar.artifacts.len(),
                strip_rect,
                buf,
                state.palette,
            );
            stream_area = Rect::new(
                stream_area.x,
                stream_area.y.saturating_add(strip_h),
                stream_area.width,
                stream_area.height.saturating_sub(strip_h),
            );
            if let Some(side) = sidebar_area {
                sidebar_area = Some(Rect::new(
                    side.x,
                    side.y.saturating_add(strip_h),
                    side.width,
                    side.height.saturating_sub(strip_h),
                ));
            }
            true
        } else {
            false
        }
    } else {
        false
    };

    // 3. Host Sidebar (wide/balanced only)
    if let Some(side_rect) = sidebar_area {
        render_sidebar(
            state.sidebar,
            state.artifact_focus.focused_path(),
            side_rect,
            buf,
            state.palette,
        );
    }

    // 4. Messages panel (Empty Hero or scrollable Transcript)
    let show_empty_hero = should_show_empty_hero(
        state.items,
        state.streaming_reasoning,
        state.streaming_assistant,
    );
    if stream_area.width >= 3 && stream_area.height >= 2 {
        let msg_block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(state.palette.section_border))
            .style(Style::default().bg(state.palette.bg))
            .title(Span::styled(
                " Messages ",
                Style::default().fg(state.palette.text_secondary),
            ));
        let msg_inner = msg_block.inner(stream_area);
        msg_block.render(stream_area, buf);

        if msg_inner.width > 0 && msg_inner.height > 0 {
            if show_empty_hero {
                let notices: Vec<&str> = state
                    .items
                    .iter()
                    .filter_map(|item| match &item.body {
                        TranscriptBody::System {
                            text,
                            is_compact_summary: false,
                            ..
                        } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                render_empty_hero(&notices, state.locale, msg_inner, buf, state.palette);
            } else {
                let lines = build_transcript_lines(
                    state.items,
                    TranscriptRenderOptions {
                        width: usize::from(msg_inner.width),
                        reasoning_mode: state.sidebar.reasoning_mode,
                        active_engine: Some(&state.header.engine_id),
                        focused_message_ids: state.focused_message_ids,
                        streaming_reasoning: state.streaming_reasoning,
                        streaming_assistant: state.streaming_assistant,
                        palette: state.palette,
                    },
                );
                state.viewport.render(&lines, msg_inner, buf, state.palette);
            }
        }
    }

    // 5. Optional pending-decision strip
    if let (Some(strip_rect), Some(strip_text)) = (areas.pending_strip, state.pending_strip_text)
        && strip_rect.height > 0
    {
        let line = Line::from(vec![
            Span::raw(" "),
            Span::styled(
                truncate_line(strip_text, usize::from(strip_rect.width).saturating_sub(1)),
                Style::default()
                    .fg(state.palette.gate_accent)
                    .add_modifier(Modifier::BOLD),
            ),
        ]);
        buf.set_line(strip_rect.x, strip_rect.y, &line, strip_rect.width);
    }

    // 6. Bottom composer
    let splash_visible = state.splash.is_some_and(SplashViewState::is_visible);
    let cursor = render_composer(
        state.composer,
        areas.bottom_surface,
        buf,
        ComposerRenderOptions {
            placeholder: state.composer_placeholder,
            focused: state.composer_focused && !artifact_focus_active && !splash_visible,
            busy: state.footer.busy,
            queued_count: state.footer.queued_count,
            locale: state.locale,
            palette: state.palette,
        },
    );

    // 7. Footer status bar
    let mut footer_snapshot = state.footer.clone();
    footer_snapshot.sidebar_visible = metrics.show_sidebar;
    footer_snapshot.artifact_count = state.sidebar.artifacts.len();
    render_footer(&footer_snapshot, areas.footer, buf, state.palette);

    // 8. Optional Splash overlay (painted last, never blocks input)
    if let Some(splash) = state.splash
        && splash.is_visible()
    {
        render_splash(splash, area, buf, state.palette);
    }

    ChatPageRenderResult {
        cursor,
        show_sidebar: metrics.show_sidebar,
        show_empty_hero,
        artifact_focus_active,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::TranscriptRole;

    #[test]
    fn empty_hero_stays_hidden_over_compacted_history_and_shows_with_only_notices() {
        let notice = TranscriptItem {
            id: "notice-1".to_owned(),
            role: TranscriptRole::System,
            body: TranscriptBody::System {
                text: "DANGER: YOLO active".to_owned(),
                is_error: false,
                is_compact_summary: false,
            },
        };
        assert!(should_show_empty_hero(
            std::slice::from_ref(&notice),
            "",
            ""
        ));

        let help_output = TranscriptItem {
            id: "help-1".to_owned(),
            role: TranscriptRole::System,
            body: TranscriptBody::System {
                text: "Commands:\n  /help  show this help".to_owned(),
                is_error: false,
                is_compact_summary: false,
            },
        };
        assert!(!should_show_empty_hero(
            &[notice.clone(), help_output],
            "",
            ""
        ));

        let compact = TranscriptItem {
            id: "compact-1".to_owned(),
            role: TranscriptRole::System,
            body: TranscriptBody::System {
                text: "Compacted previous 12 turns.".to_owned(),
                is_error: false,
                is_compact_summary: true,
            },
        };
        assert!(!should_show_empty_hero(&[notice, compact], "", ""));
    }

    #[test]
    fn artifact_focus_enforces_entry_guards_navigation_and_auto_clears_on_hide() {
        let artifacts = vec![
            SidebarArtifact {
                path: "workspace/溪因_scenario_want_day.md".to_owned(),
                quality_warning: false,
            },
            SidebarArtifact {
                path: "workspace/溪因_字符统计报告.md".to_owned(),
                quality_warning: true,
            },
        ];
        let mut focus = ArtifactFocusState::new();
        // Refuses when sidebar hidden or busy
        assert!(!focus.enter(false, false, &artifacts, None));
        assert!(!focus.enter(true, true, &artifacts, None));
        assert!(!focus.enter(true, false, &[], None));

        // Enters on selected artifact
        assert!(focus.enter(true, false, &artifacts, Some(&artifacts[1].path)));
        assert_eq!(focus.focused_path(), Some(artifacts[1].path.as_str()));

        // KeyEventKind::Release on Alt+A / Esc must be consumed without exiting focus.
        assert_eq!(
            focus.handle_key(
                KeyEvent::new_with_kind(
                    KeyCode::Char('a'),
                    KeyModifiers::ALT,
                    KeyEventKind::Release,
                ),
                &artifacts,
            ),
            ArtifactFocusKeyResult::Consumed
        );
        assert!(focus.is_active());
        assert_eq!(
            focus.handle_key(
                KeyEvent::new_with_kind(KeyCode::Esc, KeyModifiers::NONE, KeyEventKind::Release),
                &artifacts,
            ),
            ArtifactFocusKeyResult::Consumed
        );
        assert!(focus.is_active());

        // Up moves to index 0, clamping at top
        let moved = focus.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &artifacts);
        assert_eq!(
            moved,
            ArtifactFocusKeyResult::Moved(artifacts[0].path.clone())
        );

        // Enter opens preview (1-based) and exits focus
        let preview = focus.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &artifacts,
        );
        assert_eq!(
            preview,
            ArtifactFocusKeyResult::OpenPreview {
                index: 1,
                path: artifacts[0].path.clone(),
            }
        );
        assert!(!focus.is_active());

        // Auto-clears when sidebar hides (e.g. narrow resize)
        assert!(focus.enter(true, false, &artifacts, None));
        focus.sync_visibility(false, &artifacts);
        assert!(!focus.is_active());
    }

    #[test]
    fn splash_respects_reduced_motion_and_dismisses_immediately_on_input() {
        let mut frozen = SplashViewState::from_capabilities(true, true, true);
        assert_eq!(frozen.mode, SplashMode::Frozen);
        assert!(frozen.is_visible());
        frozen.tick(500);
        assert_eq!(frozen.elapsed_ms, 0);
        frozen.dismiss_on_input();
        assert!(!frozen.is_visible());

        let skipped = SplashViewState::from_capabilities(false, true, false);
        assert_eq!(skipped.mode, SplashMode::Skip);
        assert!(!skipped.is_visible());
    }
}
