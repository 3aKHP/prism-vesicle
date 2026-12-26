//! Structured transcript display model, Stage prose-first packet projection,
//! role spectrum lane rendering, and scrollable viewport with text selection.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

use crate::format::{display_width, truncate_line, wrap_display_lines};
use crate::markdown::render_markdown;
use crate::theme::{ThemePalette, engine_display_name};

/// Speaker / record role governing the 1-cell spectrum lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptRole {
    User,
    Assistant,
    System,
    Tool,
}

/// Display density for model thinking/reasoning blocks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReasoningMode {
    #[default]
    Collapsed,
    Expanded,
    Hidden,
}

impl ReasoningMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Collapsed => "preview",
            Self::Expanded => "expanded",
            Self::Hidden => "hidden",
        }
    }
}

/// Structured thinking/reasoning view rendered separately before assistant prose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReasoningView {
    pub content: String,
    pub streaming: bool,
}

/// Image badge attached to a user message or tool result card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageBadge {
    pub index: usize,
    pub label: String,
    pub bytes: usize,
}

/// Structured token usage counters for turn / session telemetry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UsageSummary {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub context_input_tokens: u64,
}

impl UsageSummary {
    pub const fn is_empty(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.cached_input_tokens == 0
            && self.context_input_tokens == 0
    }

    pub fn format_turn_line(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let pair = format!(
            "turn ↑{} ↓{}",
            format_token_count(self.input_tokens),
            format_token_count(self.output_tokens)
        );
        if self.cached_input_tokens > 0 {
            Some(format!(
                "{pair} ↻ {}",
                format_token_count(self.cached_input_tokens)
            ))
        } else {
            Some(pair)
        }
    }

    pub fn format_session_line(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        Some(format!(
            "session ↑{} ↓{} ↻ {}",
            format_token_count(self.input_tokens),
            format_token_count(self.output_tokens),
            format_token_count(self.cached_input_tokens)
        ))
    }

    pub fn format_context_line(&self, context_window: u64) -> Option<String> {
        if context_window == 0 || self.context_input_tokens == 0 {
            return None;
        }
        let pct = format_context_percent(self.context_input_tokens, context_window);
        Some(format!(
            "ctx {}/{} {}",
            format_token_count(self.context_input_tokens),
            format_token_count(context_window),
            pct
        ))
    }
}

pub fn format_token_count(value: u64) -> String {
    if value >= 1_000_000 {
        format!("{:.1}M", value as f64 / 1_000_000.0)
    } else if value >= 1_000 {
        format!("{:.1}k", value as f64 / 1_000.0)
    } else {
        value.to_string()
    }
}

pub fn format_context_percent(used: u64, total: u64) -> String {
    if total == 0 || used == 0 {
        return "0%".to_owned();
    }
    let percent = (used as f64 / total as f64) * 100.0;
    if percent > 0.0 && percent < 1.0 {
        "<1%".to_owned()
    } else {
        format!("{}%", percent.round() as u64)
    }
}

/// Lifecycle stage of an inline tool card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolStage {
    Call,
    Result,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolDiffKind {
    Context,
    Add,
    Del,
    Elide,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolDiffLine {
    pub kind: ToolDiffKind,
    pub text: String,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessPreviewLine {
    pub text: String,
    pub stderr: bool,
}

/// Structured tool outcome payload — rendered directly without parsing tool prose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolOutcomeSummary {
    File {
        operation: String,
        bytes: Option<u64>,
        delta_bytes: Option<u64>,
        lines: Option<usize>,
        occurrences: Option<usize>,
        match_lines: Vec<usize>,
        matches: Option<usize>,
        file_count: Option<usize>,
        entry_count: Option<usize>,
        truncated: bool,
    },
    Web {
        kind: String,
        result_count: Option<usize>,
        page_count: Option<usize>,
        source_count: Option<usize>,
        chars: Option<usize>,
        hosts: Vec<String>,
        truncated: bool,
    },
    Mcp {
        server_id: String,
        tool_name: String,
    },
    Process {
        status: String,
        shell: String,
        duration_ms: u64,
        exit_code: Option<i32>,
        timed_out: bool,
        aborted: bool,
        task_id: Option<String>,
        background: bool,
        stdout_bytes: usize,
        stderr_bytes: usize,
        truncated: bool,
        preview_lines: Vec<ProcessPreviewLine>,
    },
    Generic {
        summary: String,
    },
}

/// Structured inline tool call/result card view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCardView {
    pub stage: ToolStage,
    pub name: String,
    pub target: String,
    pub ok: bool,
    pub hunk_header: Option<String>,
    pub diff_lines: Vec<ToolDiffLine>,
    pub outcome: Option<ToolOutcomeSummary>,
    pub error_summary: Option<String>,
    pub images: Vec<ImageBadge>,
}

impl ToolCardView {
    pub fn footer_text(&self) -> String {
        if let Some(ToolOutcomeSummary::Process {
            status,
            shell,
            duration_ms,
            exit_code,
            timed_out,
            aborted,
            task_id,
            background,
            stdout_bytes,
            stderr_bytes,
            truncated,
            ..
        }) = &self.outcome
        {
            let mut parts = Vec::new();
            if status == "running" {
                if *background && let Some(id) = task_id {
                    parts.push(format!("background {id}"));
                } else {
                    parts.push("running".to_owned());
                }
                parts.push(shell.clone());
                parts.push(format_duration(*duration_ms));
                let total_bytes = stdout_bytes + stderr_bytes;
                if total_bytes > 0 {
                    parts.push(format!("{total_bytes} bytes"));
                }
            } else {
                let lead = if status == "interrupted" {
                    "interrupted".to_owned()
                } else if *timed_out {
                    "timed out".to_owned()
                } else if *aborted {
                    "cancelled".to_owned()
                } else if let Some(code) = exit_code {
                    format!("exit {code}")
                } else {
                    "exit unknown".to_owned()
                };
                parts.push(lead);
                parts.push(shell.clone());
                parts.push(format_duration(*duration_ms));
                if *background && let Some(id) = task_id {
                    parts.push(id.clone());
                }
                if *truncated {
                    parts.push("truncated".to_owned());
                }
            }
            return parts.join(" · ");
        }

        if !self.ok {
            let mut parts = vec!["failed".to_owned()];
            if let Some(err) = self.error_summary.as_deref()
                && !err.trim().is_empty()
            {
                parts.push(truncate_line(err.trim(), 120));
            }
            return parts.join(" · ");
        }

        match &self.outcome {
            Some(ToolOutcomeSummary::File {
                operation,
                bytes,
                delta_bytes,
                lines,
                occurrences,
                match_lines,
                matches,
                file_count,
                entry_count,
                truncated,
            }) => {
                let mut parts = Vec::new();
                match operation.as_str() {
                    "create" => parts.push("created".to_owned()),
                    "write" => parts.push("wrote".to_owned()),
                    "replace" => {
                        if let Some(occ) = occurrences {
                            parts.push(format!("replaced {occ}×"));
                        } else {
                            parts.push("replaced".to_owned());
                        }
                        if match_lines.len() >= 2 {
                            let shown: Vec<String> = match_lines
                                .iter()
                                .take(5)
                                .map(ToString::to_string)
                                .collect();
                            let more = if match_lines.len() > 5 {
                                format!(" +{} more", match_lines.len() - 5)
                            } else {
                                String::new()
                            };
                            parts.push(format!("at lines {}{more}", shown.join(", ")));
                        }
                    }
                    "append" => {
                        parts.push("appended".to_owned());
                        if let Some(delta) = delta_bytes {
                            parts.push(format!("+{}", format_bytes(*delta)));
                        }
                    }
                    "delete" => parts.push("deleted".to_owned()),
                    "read" => {
                        parts.push("read".to_owned());
                        if let Some(line_count) = lines {
                            parts.push(format!("{line_count} lines"));
                        }
                    }
                    "view" => parts.push("viewed image".to_owned()),
                    "grep" => {
                        if let Some(files) = file_count {
                            parts.push(format!(
                                "{files} file{}",
                                if *files == 1 { "" } else { "s" }
                            ));
                        } else if let Some(m) = matches {
                            parts.push(format!("{m} match{}", if *m == 1 { "" } else { "es" }));
                        } else {
                            parts.push("grep".to_owned());
                        }
                    }
                    "list" | "list_directory" => {
                        if let Some(count) = entry_count {
                            parts.push(format!("{count} entries"));
                        } else {
                            parts.push("listed".to_owned());
                        }
                    }
                    other => parts.push(other.to_owned()),
                }
                if let Some(b) = bytes
                    && !matches!(
                        operation.as_str(),
                        "append" | "read" | "grep" | "list" | "list_directory"
                    )
                {
                    parts.push(format_bytes(*b));
                }
                if *truncated {
                    parts.push("truncated".to_owned());
                }
                parts.join(" · ")
            }
            Some(ToolOutcomeSummary::Web {
                kind,
                result_count,
                page_count,
                source_count,
                chars,
                hosts,
                truncated,
            }) => {
                let mut parts = Vec::new();
                match kind.as_str() {
                    "web_fetch" => {
                        if let Some(c) = chars {
                            parts.push(format!("fetched {c} chars"));
                        }
                    }
                    "web_map" => {
                        if let Some(n) = result_count {
                            parts.push(format!("{n} url{}", if *n == 1 { "" } else { "s" }));
                        }
                    }
                    "web_crawl" => {
                        if let Some(n) = page_count {
                            parts.push(format!("{n} page{}", if *n == 1 { "" } else { "s" }));
                        }
                        if let Some(c) = chars {
                            parts.push(format!("{c} chars"));
                        }
                    }
                    "web_research" => {
                        if let Some(n) = source_count {
                            parts.push(format!("{n} source{}", if *n == 1 { "" } else { "s" }));
                        }
                        if let Some(c) = chars {
                            parts.push(format!("{c} chars"));
                        }
                    }
                    _ => {
                        if let Some(n) = result_count {
                            parts.push(format!("{n} result{}", if *n == 1 { "" } else { "s" }));
                        }
                    }
                }
                if *truncated {
                    parts.push("truncated".to_owned());
                }
                if !hosts.is_empty() {
                    parts.push(hosts.iter().take(3).cloned().collect::<Vec<_>>().join(", "));
                }
                if parts.is_empty() {
                    "ok".to_owned()
                } else {
                    parts.join(" · ")
                }
            }
            Some(ToolOutcomeSummary::Mcp {
                server_id,
                tool_name,
            }) => format!("mcp · {server_id}/{tool_name}"),
            Some(ToolOutcomeSummary::Generic { summary }) => {
                if summary.trim().is_empty() {
                    "ok".to_owned()
                } else {
                    summary.clone()
                }
            }
            Some(ToolOutcomeSummary::Process { .. }) => unreachable!(),
            None => self.name.clone(),
        }
    }
}

/// Compute a line-level LCS diff for mutation tool cards (`replace_in_file`).
pub fn diff_text(old_text: &str, new_text: &str) -> Vec<ToolDiffLine> {
    let a: Vec<&str> = if old_text.is_empty() {
        Vec::new()
    } else {
        old_text
            .split('\n')
            .map(|s| s.trim_end_matches('\r'))
            .collect()
    };
    let b: Vec<&str> = if new_text.is_empty() {
        Vec::new()
    } else {
        new_text
            .split('\n')
            .map(|s| s.trim_end_matches('\r'))
            .collect()
    };
    let n = a.len();
    let m = b.len();
    if n == 0 {
        return b
            .into_iter()
            .map(|t| ToolDiffLine {
                kind: ToolDiffKind::Add,
                text: t.to_owned(),
                old_line: None,
                new_line: None,
            })
            .collect();
    }
    if m == 0 {
        return a
            .into_iter()
            .map(|t| ToolDiffLine {
                kind: ToolDiffKind::Del,
                text: t.to_owned(),
                old_line: None,
                new_line: None,
            })
            .collect();
    }
    if (n + 1) * (m + 1) > 60_000 {
        let mut out = Vec::with_capacity(n + m);
        out.extend(a.into_iter().map(|t| ToolDiffLine {
            kind: ToolDiffKind::Del,
            text: t.to_owned(),
            old_line: None,
            new_line: None,
        }));
        out.extend(b.into_iter().map(|t| ToolDiffLine {
            kind: ToolDiffKind::Add,
            text: t.to_owned(),
            old_line: None,
            new_line: None,
        }));
        return out;
    }

    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if a[i] == b[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if a[i] == b[j] {
            out.push(ToolDiffLine {
                kind: ToolDiffKind::Context,
                text: a[i].to_owned(),
                old_line: None,
                new_line: None,
            });
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            out.push(ToolDiffLine {
                kind: ToolDiffKind::Del,
                text: a[i].to_owned(),
                old_line: None,
                new_line: None,
            });
            i += 1;
        } else {
            out.push(ToolDiffLine {
                kind: ToolDiffKind::Add,
                text: b[j].to_owned(),
                old_line: None,
                new_line: None,
            });
            j += 1;
        }
    }
    while i < n {
        out.push(ToolDiffLine {
            kind: ToolDiffKind::Del,
            text: a[i].to_owned(),
            old_line: None,
            new_line: None,
        });
        i += 1;
    }
    while j < m {
        out.push(ToolDiffLine {
            kind: ToolDiffKind::Add,
            text: b[j].to_owned(),
            old_line: None,
            new_line: None,
        });
        j += 1;
    }
    out
}

/// Annotate diff lines with 1-based old/new file line numbers before folding.
pub fn annotate_diff_lines(mut lines: Vec<ToolDiffLine>, start_line: usize) -> Vec<ToolDiffLine> {
    let mut old_line = start_line;
    let mut new_line = start_line;
    for line in &mut lines {
        match line.kind {
            ToolDiffKind::Del => {
                line.old_line = Some(old_line);
                old_line += 1;
            }
            ToolDiffKind::Add => {
                line.new_line = Some(new_line);
                new_line += 1;
            }
            ToolDiffKind::Context => {
                line.old_line = Some(old_line);
                line.new_line = Some(new_line);
                old_line += 1;
                new_line += 1;
            }
            ToolDiffKind::Elide => {}
        }
    }
    lines
}

/// Fold a diff exceeding `max` lines into head + elision marker + tail.
pub fn fold_diff_lines(lines: &[ToolDiffLine], max: usize) -> Vec<ToolDiffLine> {
    if lines.len() <= max {
        return lines.to_vec();
    }
    let head = max.div_ceil(2);
    let tail = max / 2;
    let hidden = lines.len().saturating_sub(head + tail);
    let mut out = Vec::with_capacity(head + 1 + tail);
    out.extend_from_slice(&lines[..head]);
    out.push(ToolDiffLine {
        kind: ToolDiffKind::Elide,
        text: format!("{hidden} more line{}", if hidden == 1 { "" } else { "s" }),
        old_line: None,
        new_line: None,
    });
    if tail > 0 {
        out.extend_from_slice(&lines[lines.len() - tail..]);
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentCardStatus {
    Queued,
    Running,
    Ready,
    Integrating,
    Integrated,
    Completed,
    Failed,
    Cancelled,
}

impl AgentCardStatus {
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Queued => "○",
            Self::Running => "●",
            Self::Ready => "◆",
            Self::Integrating => "◈",
            Self::Integrated | Self::Completed => "✓",
            Self::Failed => "×",
            Self::Cancelled => "■",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Ready => "ready",
            Self::Integrating => "integrating",
            Self::Integrated => "integrated",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub const fn default_progress(self) -> &'static str {
        match self {
            Self::Queued => "waiting for a concurrency slot",
            Self::Running => "working",
            Self::Ready => "result ready for parent integration",
            Self::Integrating => "integrating result into parent",
            Self::Integrated => "result integrated",
            Self::Completed => "returned to parent",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub const fn is_terminal_for_preview(self) -> bool {
        matches!(
            self,
            Self::Ready | Self::Integrating | Self::Integrated | Self::Completed | Self::Failed
        )
    }

    pub fn color(self, palette: &ThemePalette) -> Color {
        match self {
            Self::Queued | Self::Cancelled => palette.text_muted,
            Self::Running => palette.warn,
            Self::Ready => palette.brand,
            Self::Integrating => palette.gate_accent,
            Self::Integrated | Self::Completed => palette.success,
            Self::Failed => palette.error,
        }
    }
}

/// Structured subagent activity card in the transcript and sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentCardView {
    pub run_id: String,
    pub handle: String,
    pub profile_id: String,
    pub mode: String,
    pub description: String,
    pub status: AgentCardStatus,
    pub delivery: Option<String>,
    pub progress: Option<String>,
    pub result_preview: Option<String>,
    pub tool_uses: Option<usize>,
    pub total_tokens: Option<u64>,
    pub elapsed_ms: Option<u64>,
    pub parent_session_id: Option<String>,
}

/// Bounded, structure-preserving artifact preview embedded in the transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactCardView {
    pub path: String,
    pub content: String,
    pub truncated: bool,
}

/// Action-free structured validation summary (per `docs/dev/TUI.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationView {
    pub path: Option<String>,
    pub passed: bool,
    pub error_count: usize,
    pub warning_count: usize,
    pub stale: bool,
    pub summary: String,
    pub findings: Vec<String>,
}

impl ValidationView {
    /// Produce an action-free semantic verdict string (`✓ passed`, `✗ N · ⚠ M`,
    /// `validation stale`). Never embeds keyboard instructions.
    pub fn verdict_line(&self) -> String {
        if self.stale {
            return "validation stale".to_owned();
        }
        if self.passed && self.error_count == 0 && self.warning_count == 0 {
            return "✓ passed".to_owned();
        }
        let mut parts = Vec::new();
        if self.error_count > 0 {
            parts.push(format!("✗ {}", self.error_count));
        }
        if self.warning_count > 0 {
            parts.push(format!("⚠ {}", self.warning_count));
        }
        if parts.is_empty() {
            "✓ passed".to_owned()
        } else {
            parts.join(" · ")
        }
    }
}

/// Structured provider-failure display card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderFailureView {
    pub title: String,
    pub hint: Option<String>,
    pub status: Option<u16>,
    pub provider_id: Option<String>,
    pub retryable: bool,
    pub message: String,
}

/// Stage 3-part packet projection: Hidden Neural Chain, Dynamic HUD, and prose,
/// with a per-message `show_details` toggle (`Ctrl+Alt+S` / click target).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagePacketView {
    pub neural_chain: Option<String>,
    pub hud_summary: Option<String>,
    pub prose: String,
    pub raw_source: String,
    pub is_bootstrap_opening: bool,
    pub show_details: bool,
}

impl StagePacketView {
    /// Parse a Stage assistant message into its 3-part packet structure without
    /// mutating the unchanged source text. Returns `None` if the message has
    /// neither Stage packet structure nor bootstrap-opening hidden comments.
    pub fn parse(content: &str, is_bootstrap_opening: bool, streaming: bool) -> Option<Self> {
        let scan = scan_html_comments(content);
        let neural_seg = scan
            .segments
            .iter()
            .find(|seg| seg.is_comment && seg.raw.contains("[!Neural Chain]"));

        if let Some(neural) = neural_seg {
            let hud_start = skip_whitespace(content, neural.end);
            let (hud_summary, hide_start, hide_end) =
                if content[hud_start..].starts_with("【Status】") {
                    if let Some(hud) = read_stage_hud(content, hud_start) {
                        let prose_start = skip_blank_lines(content, hud.end);
                        (Some(hud.summary), Some(neural.end), Some(prose_start))
                    } else if streaming {
                        (None, Some(neural.end), None)
                    } else {
                        (None, None, None)
                    }
                } else {
                    (None, None, None)
                };

            let prose = collect_visible_stage_prose(
                &scan.segments,
                hide_start,
                hide_end,
                scan.pending_comment_start.filter(|_| streaming),
            );
            return Some(Self {
                neural_chain: Some(neural.raw.clone()),
                hud_summary,
                prose,
                raw_source: content.to_owned(),
                is_bootstrap_opening,
                show_details: false,
            });
        }

        let has_any_comment = scan.segments.iter().any(|s| s.is_comment);
        if is_bootstrap_opening && has_any_comment {
            let hidden = scan
                .segments
                .iter()
                .filter(|s| s.is_comment)
                .map(|s| s.raw.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let prose = collect_visible_stage_prose(
                &scan.segments,
                None,
                None,
                scan.pending_comment_start.filter(|_| streaming),
            );
            return Some(Self {
                neural_chain: (!hidden.is_empty()).then_some(hidden),
                hud_summary: None,
                prose,
                raw_source: content.to_owned(),
                is_bootstrap_opening: true,
                show_details: false,
            });
        }

        if streaming && scan.pending_comment_start.is_some() {
            let prose =
                collect_visible_stage_prose(&scan.segments, None, None, scan.pending_comment_start);
            return Some(Self {
                neural_chain: None,
                hud_summary: None,
                prose,
                raw_source: content.to_owned(),
                is_bootstrap_opening,
                show_details: false,
            });
        }

        None
    }

    pub fn toggle_details(&mut self) {
        self.show_details = !self.show_details;
    }

    pub fn is_toggleable(&self) -> bool {
        self.is_bootstrap_opening || self.hud_summary.is_some() || self.neural_chain.is_some()
    }
}

/// Turn-level focus anchor for transcript-wide `Alt+Up`/`Alt+Down` cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnAnchor {
    pub fork_uuid: String,
    pub user_message_id: String,
    pub assistant_message_id: Option<String>,
    pub has_candidates: bool,
}

/// Structured transcript record payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscriptBody {
    User {
        text: String,
        images: Vec<ImageBadge>,
    },
    Assistant {
        content: String,
        engine: Option<String>,
        model: Option<String>,
        reasoning: Option<ReasoningView>,
        stage: Option<StagePacketView>,
    },
    Reasoning(ReasoningView),
    Tool(ToolCardView),
    Agent(AgentCardView),
    Artifact(ArtifactCardView),
    Validation(ValidationView),
    ProviderFailure(ProviderFailureView),
    System {
        text: String,
        is_error: bool,
        is_compact_summary: bool,
    },
}

/// A single structured display entry in the Chat transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptItem {
    pub id: String,
    pub role: TranscriptRole,
    pub body: TranscriptBody,
}

impl TranscriptItem {
    /// Returns true if this item represents real conversation history (including
    /// compacted-summary markers so the Empty Hero never reappears over history).
    pub fn is_conversation_item(&self) -> bool {
        match &self.body {
            TranscriptBody::System {
                is_compact_summary, ..
            } => *is_compact_summary,
            _ => true,
        }
    }

    /// Toggle Stage prose/details mode if this item carries an eligible Stage packet.
    pub fn toggle_stage_details(&mut self) -> bool {
        if let TranscriptBody::Assistant {
            stage: Some(packet),
            ..
        } = &mut self.body
            && packet.is_toggleable()
        {
            packet.toggle_details();
            return true;
        }
        false
    }
}

/// Options controlling transcript line projection.
#[derive(Clone, Copy, Debug)]
pub struct TranscriptRenderOptions<'a> {
    pub width: usize,
    pub reasoning_mode: ReasoningMode,
    pub active_engine: Option<&'a str>,
    pub focused_message_ids: &'a [&'a str],
    pub streaming_reasoning: &'a str,
    pub streaming_assistant: &'a str,
    pub palette: &'a ThemePalette,
}

/// Project all structured transcript items plus optional streaming blocks into
/// styled Ratatui lines ready for the scrollable viewport.
pub fn build_transcript_lines(
    items: &[TranscriptItem],
    options: TranscriptRenderOptions<'_>,
) -> Vec<Line<'static>> {
    let width = options.width.max(16);
    let mut out = Vec::new();

    for item in items {
        let focused = options.focused_message_ids.contains(&item.id.as_str());
        render_item_lines(
            item,
            width,
            focused,
            options.reasoning_mode,
            options.palette,
            &mut out,
        );
    }

    if !options.streaming_reasoning.trim().is_empty()
        && options.reasoning_mode != ReasoningMode::Hidden
    {
        render_reasoning_lines(
            &ReasoningView {
                content: options.streaming_reasoning.to_owned(),
                streaming: true,
            },
            options.reasoning_mode,
            width,
            options.palette,
            &mut out,
        );
    }

    if !options.streaming_assistant.trim().is_empty() {
        out.push(Line::from(Span::styled(
            truncate_line("━━━━━━━━ assistant streaming", width),
            Style::default()
                .fg(options.palette.assistant)
                .add_modifier(Modifier::BOLD),
        )));
        let streaming_stage = if options.active_engine == Some("stage") {
            StagePacketView::parse(options.streaming_assistant, false, true)
        } else {
            None
        };
        let streaming_item = TranscriptItem {
            id: "stream:active".to_owned(),
            role: TranscriptRole::Assistant,
            body: TranscriptBody::Assistant {
                content: options.streaming_assistant.to_owned(),
                engine: options.active_engine.map(str::to_owned),
                model: None,
                reasoning: None,
                stage: streaming_stage,
            },
        };
        render_item_lines(
            &streaming_item,
            width,
            false,
            options.reasoning_mode,
            options.palette,
            &mut out,
        );
    }

    out
}

fn lane_span(color: Color) -> Span<'static> {
    Span::styled(" ", Style::default().bg(color))
}

fn push_laned_line(out: &mut Vec<Line<'static>>, lane_color: Color, mut content: Line<'static>) {
    let mut spans = Vec::with_capacity(content.spans.len() + 2);
    spans.push(lane_span(lane_color));
    spans.push(Span::raw(" "));
    spans.append(&mut content.spans);
    out.push(Line::from(spans));
}

fn render_item_lines(
    item: &TranscriptItem,
    width: usize,
    focused: bool,
    reasoning_mode: ReasoningMode,
    palette: &ThemePalette,
    out: &mut Vec<Line<'static>>,
) {
    let inner_width = width.saturating_sub(2).max(12);
    match &item.body {
        TranscriptBody::User { text, images } => {
            let lane = if focused {
                palette.brand
            } else {
                palette.lane_user
            };
            let border_color = if focused {
                palette.brand
            } else {
                palette.section_border
            };
            let box_inner = inner_width.saturating_sub(4).max(8);
            let border_bar = "─".repeat(box_inner + 2);
            push_laned_line(
                out,
                lane,
                Line::from(Span::styled(
                    format!("┌{border_bar}┐"),
                    Style::default().fg(border_color),
                )),
            );
            for wrapped in wrap_display_lines(text, box_inner) {
                let pad = box_inner.saturating_sub(display_width(&wrapped));
                push_laned_line(
                    out,
                    lane,
                    Line::from(vec![
                        Span::styled("│ ", Style::default().fg(border_color)),
                        Span::styled(wrapped, Style::default().fg(palette.text_primary)),
                        Span::raw(" ".repeat(pad)),
                        Span::styled(" │", Style::default().fg(border_color)),
                    ]),
                );
            }
            for img in images {
                let badge = truncate_line(
                    &format!(
                        "▧ Image #{} · {} · {}",
                        img.index,
                        img.label,
                        format_image_bytes(img.bytes)
                    ),
                    box_inner,
                );
                let pad = box_inner.saturating_sub(display_width(&badge));
                push_laned_line(
                    out,
                    lane,
                    Line::from(vec![
                        Span::styled("│ ", Style::default().fg(border_color)),
                        Span::styled(badge, Style::default().fg(palette.user)),
                        Span::raw(" ".repeat(pad)),
                        Span::styled(" │", Style::default().fg(border_color)),
                    ]),
                );
            }
            push_laned_line(
                out,
                lane,
                Line::from(Span::styled(
                    format!("└{border_bar}┘"),
                    Style::default().fg(border_color),
                )),
            );
            out.push(Line::default());
        }
        TranscriptBody::Assistant {
            content,
            engine,
            model,
            reasoning,
            stage,
        } => {
            if let Some(thinking) = reasoning
                && !thinking.content.trim().is_empty()
                && reasoning_mode != ReasoningMode::Hidden
            {
                render_reasoning_lines(thinking, reasoning_mode, width, palette, out);
            }
            let lane = if focused {
                palette.brand
            } else {
                palette.lane_assistant
            };
            if let Some(eng) = engine {
                let header = match model {
                    Some(m) if !m.is_empty() => format!("▣ {}·{m}", engine_display_name(eng)),
                    _ => format!("▣ {}", engine_display_name(eng)),
                };
                push_laned_line(
                    out,
                    lane,
                    Line::from(Span::styled(
                        truncate_line(&header, inner_width),
                        Style::default()
                            .fg(palette.engine_accent(eng))
                            .add_modifier(Modifier::BOLD),
                    )),
                );
            }

            if let Some(packet) = stage {
                if packet.show_details {
                    for raw_line in wrap_display_lines(&packet.raw_source, inner_width) {
                        push_laned_line(
                            out,
                            lane,
                            Line::from(Span::styled(
                                raw_line,
                                Style::default().fg(palette.text_primary),
                            )),
                        );
                    }
                } else {
                    if let Some(summary) = &packet.hud_summary {
                        push_laned_line(
                            out,
                            lane,
                            Line::from(Span::styled(
                                truncate_line(&format!("◇ {summary}"), inner_width),
                                Style::default().fg(palette.text_dim),
                            )),
                        );
                        push_laned_line(out, lane, Line::default());
                    }
                    let md = render_markdown(&packet.prose, palette);
                    for md_line in md.lines {
                        for wrapped in wrap_styled_line(&md_line, inner_width) {
                            push_laned_line(out, lane, wrapped);
                        }
                    }
                }
            } else {
                let md = render_markdown(content, palette);
                for md_line in md.lines {
                    for wrapped in wrap_styled_line(&md_line, inner_width) {
                        push_laned_line(out, lane, wrapped);
                    }
                }
            }
            out.push(Line::default());
        }
        TranscriptBody::Reasoning(reasoning) => {
            if reasoning_mode != ReasoningMode::Hidden && !reasoning.content.trim().is_empty() {
                render_reasoning_lines(reasoning, reasoning_mode, width, palette, out);
            }
        }
        TranscriptBody::Tool(tool) => {
            render_tool_card_lines(tool, width, palette, out);
        }
        TranscriptBody::Agent(agent) => {
            render_agent_card_lines(agent, width, palette, out);
        }
        TranscriptBody::Artifact(artifact) => {
            render_artifact_card_lines(artifact, width, palette, out);
        }
        TranscriptBody::Validation(validation) => {
            render_validation_lines(validation, width, palette, out);
        }
        TranscriptBody::ProviderFailure(failure) => {
            render_provider_failure_lines(failure, width, palette, out);
        }
        TranscriptBody::System { text, is_error, .. } => {
            let lane = if *is_error {
                palette.error
            } else if item.role == TranscriptRole::Tool {
                palette.lane_tool
            } else {
                palette.lane_system
            };
            let tag_color = if *is_error {
                palette.error
            } else if item.role == TranscriptRole::Tool {
                palette.tool
            } else {
                palette.system
            };
            let role_tag = match item.role {
                TranscriptRole::Tool => "tool",
                _ => "system",
            };
            push_laned_line(
                out,
                lane,
                Line::from(Span::styled(
                    role_tag.to_owned(),
                    Style::default().fg(tag_color).add_modifier(Modifier::BOLD),
                )),
            );
            for line in wrap_display_lines(text, inner_width) {
                push_laned_line(
                    out,
                    lane,
                    Line::from(Span::styled(
                        line,
                        Style::default().fg(palette.text_primary),
                    )),
                );
            }
            out.push(Line::default());
        }
    }
}

fn render_reasoning_lines(
    reasoning: &ReasoningView,
    mode: ReasoningMode,
    width: usize,
    palette: &ThemePalette,
    out: &mut Vec<Line<'static>>,
) {
    let max_lines = if mode == ReasoningMode::Expanded {
        14
    } else {
        4
    };
    let cleaned = reasoning.content.replace('\t', "  ");
    let raw_lines: Vec<String> = cleaned
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .map(|l| truncate_line(if l.is_empty() { " " } else { l }, width))
        .collect();
    let total_lines = raw_lines.len();
    let mode_label = if reasoning.streaming {
        "thinking streaming"
    } else if mode == ReasoningMode::Expanded {
        "thinking expanded"
    } else {
        "thinking collapsed"
    };
    let toggle_hint = if mode == ReasoningMode::Expanded {
        "/reasoning collapse"
    } else {
        "/reasoning expand"
    };
    let header = format!(
        "━━━━━━━━ {mode_label} ({} chars, {total_lines} line{}) {toggle_hint}",
        reasoning.content.chars().count(),
        if total_lines == 1 { "" } else { "s" }
    );
    out.push(Line::from(Span::styled(
        truncate_line(&header, width),
        Style::default()
            .fg(palette.text_muted)
            .add_modifier(Modifier::BOLD),
    )));

    let shown: Vec<String> = if raw_lines.len() <= max_lines {
        raw_lines
    } else {
        let visible_tail = max_lines.saturating_sub(1);
        let hidden = raw_lines.len().saturating_sub(visible_tail);
        let mut v = vec![truncate_line(
            &format!(
                "... {hidden} earlier reasoning line{} hidden",
                if hidden == 1 { "" } else { "s" }
            ),
            width,
        )];
        v.extend_from_slice(&raw_lines[raw_lines.len() - visible_tail..]);
        v
    };
    for line in shown {
        out.push(Line::from(Span::styled(
            line,
            Style::default().fg(palette.text_dim),
        )));
    }
    out.push(Line::default());
}

fn render_tool_card_lines(
    tool: &ToolCardView,
    width: usize,
    palette: &ThemePalette,
    out: &mut Vec<Line<'static>>,
) {
    if tool.stage == ToolStage::Result {
        let footer = format!("  ⎿ {}", tool.footer_text());
        let fg = if tool.ok {
            palette.text_muted
        } else {
            palette.error
        };
        out.push(Line::from(Span::styled(
            truncate_line(&footer, width),
            Style::default().fg(fg),
        )));
        for img in &tool.images {
            out.push(Line::from(Span::styled(
                truncate_line(
                    &format!("    ▧ Image #{} · {}", img.index, img.label),
                    width,
                ),
                Style::default().fg(palette.tool),
            )));
        }
        out.push(Line::default());
        return;
    }

    let header = if tool.target.is_empty() {
        format!("● {}", tool.name)
    } else {
        format!("● {}  {}", tool.name, tool.target)
    };
    out.push(Line::from(Span::styled(
        truncate_line(&header, width),
        Style::default()
            .fg(palette.tool)
            .add_modifier(Modifier::BOLD),
    )));
    if let Some(hunk) = &tool.hunk_header {
        out.push(Line::from(Span::styled(
            truncate_line(&format!("  {hunk}"), width),
            Style::default().fg(palette.text_dim),
        )));
    }
    let numbered = tool
        .diff_lines
        .iter()
        .any(|l| l.old_line.is_some() || l.new_line.is_some());
    for line in fold_diff_lines(&tool.diff_lines, 9) {
        let is_elide = line.kind == ToolDiffKind::Elide;
        let cap = width.saturating_sub(if numbered { 7 } else { 4 }).max(20);
        let body = if is_elide {
            format!("… {}", line.text)
        } else {
            truncate_line(&line.text, cap)
        };
        let mark = match line.kind {
            ToolDiffKind::Add => "+ ",
            ToolDiffKind::Del => "- ",
            ToolDiffKind::Context | ToolDiffKind::Elide => "  ",
        };
        let fg = match line.kind {
            ToolDiffKind::Add => palette.success,
            ToolDiffKind::Del => palette.error,
            ToolDiffKind::Elide => palette.text_dim,
            ToolDiffKind::Context => palette.text_muted,
        };
        let rendered = if numbered {
            let gutter = match line.old_line.or(line.new_line) {
                Some(n) => format!("{n:>4}"),
                None => "    ".to_owned(),
            };
            format!("{gutter} {mark}{body}")
        } else {
            format!("  {mark}{body}")
        };
        out.push(Line::from(Span::styled(rendered, Style::default().fg(fg))));
    }
    if let Some(ToolOutcomeSummary::Process {
        status,
        shell,
        duration_ms,
        task_id,
        preview_lines,
        ..
    }) = &tool.outcome
    {
        for row in preview_lines.iter().take(5) {
            let fg = if row.stderr {
                palette.warn
            } else {
                palette.text_muted
            };
            out.push(Line::from(Span::styled(
                format!(
                    "  {}",
                    truncate_line(&row.text, width.saturating_sub(4).max(16))
                ),
                Style::default().fg(fg),
            )));
        }
        let status_label = if status == "running" {
            "Running…"
        } else {
            status.as_str()
        };
        let status_color = if status == "running" {
            palette.warn
        } else if status == "completed" {
            palette.success
        } else {
            palette.error
        };
        let task_part = task_id
            .as_deref()
            .map(|id| format!(" · {id}"))
            .unwrap_or_default();
        let meta = format!(
            "  {status_label}{task_part} · {shell} · {}",
            format_duration(*duration_ms)
        );
        out.push(Line::from(Span::styled(
            truncate_line(&meta, width),
            Style::default().fg(status_color),
        )));
    }
}

fn render_agent_card_lines(
    agent: &AgentCardView,
    width: usize,
    palette: &ThemePalette,
    out: &mut Vec<Line<'static>>,
) {
    let body_w = width.saturating_sub(4).max(16);
    let color = agent.status.color(palette);
    let title = format!(
        "{} {} · {} · {}",
        agent.status.symbol(),
        agent.handle,
        agent.profile_id,
        agent.mode
    );
    push_laned_line(
        out,
        palette.brand_dim,
        Line::from(Span::styled(
            truncate_line(&title, body_w),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )),
    );
    push_laned_line(
        out,
        palette.brand_dim,
        Line::from(Span::styled(
            truncate_line(&agent.description, body_w),
            Style::default().fg(palette.text_primary),
        )),
    );
    let mut detail_parts = vec![
        agent
            .progress
            .as_deref()
            .unwrap_or_else(|| agent.status.default_progress())
            .to_owned(),
    ];
    if let Some(uses) = agent.tool_uses
        && uses > 0
    {
        detail_parts.push(format!(
            "{uses} tool use{}",
            if uses == 1 { "" } else { "s" }
        ));
    }
    if let Some(tokens) = agent.total_tokens
        && tokens > 0
    {
        detail_parts.push(format!("{} tokens", format_token_count(tokens)));
    }
    if let Some(ms) = agent.elapsed_ms {
        detail_parts.push(format_duration(ms));
    }
    push_laned_line(
        out,
        palette.brand_dim,
        Line::from(Span::styled(
            truncate_line(&detail_parts.join(" · "), body_w),
            Style::default().fg(palette.text_secondary),
        )),
    );
    if let Some(preview) = &agent.result_preview
        && agent.status.is_terminal_for_preview()
    {
        push_laned_line(
            out,
            palette.brand_dim,
            Line::from(Span::styled(
                truncate_line(&format!("result · {preview}"), body_w),
                Style::default().fg(palette.text_muted),
            )),
        );
    }
    out.push(Line::default());
}

fn render_artifact_card_lines(
    artifact: &ArtifactCardView,
    width: usize,
    palette: &ThemePalette,
    out: &mut Vec<Line<'static>>,
) {
    let inner_w = width.saturating_sub(6).max(12);
    let bar = "─".repeat(inner_w + 2);
    push_laned_line(
        out,
        palette.lane_system,
        Line::from(Span::styled(
            format!("┌{bar}┐"),
            Style::default().fg(palette.section_border),
        )),
    );
    let title = truncate_line(&format!("▤ {}", artifact.path), inner_w);
    let title_pad = inner_w.saturating_sub(display_width(&title));
    push_laned_line(
        out,
        palette.lane_system,
        Line::from(vec![
            Span::styled("│ ", Style::default().fg(palette.section_border)),
            Span::styled(
                title,
                Style::default()
                    .fg(palette.brand)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" ".repeat(title_pad)),
            Span::styled(" │", Style::default().fg(palette.section_border)),
        ]),
    );
    let rendered = render_markdown(&artifact.content, palette);
    for line in rendered.lines {
        for wrapped in wrap_styled_line(&line, inner_w) {
            let line_w: usize = wrapped
                .spans
                .iter()
                .map(|s| display_width(s.content.as_ref()))
                .sum();
            let pad = inner_w.saturating_sub(line_w);
            let mut spans = vec![Span::styled(
                "│ ",
                Style::default().fg(palette.section_border),
            )];
            spans.extend(wrapped.spans);
            spans.push(Span::raw(" ".repeat(pad)));
            spans.push(Span::styled(
                " │",
                Style::default().fg(palette.section_border),
            ));
            push_laned_line(out, palette.lane_system, Line::from(spans));
        }
    }
    if artifact.truncated {
        let note = truncate_line("Preview truncated to 80 lines / 6000 characters.", inner_w);
        let pad = inner_w.saturating_sub(display_width(&note));
        push_laned_line(
            out,
            palette.lane_system,
            Line::from(vec![
                Span::styled("│ ", Style::default().fg(palette.section_border)),
                Span::styled(note, Style::default().fg(palette.text_dim)),
                Span::raw(" ".repeat(pad)),
                Span::styled(" │", Style::default().fg(palette.section_border)),
            ]),
        );
    }
    push_laned_line(
        out,
        palette.lane_system,
        Line::from(Span::styled(
            format!("└{bar}┘"),
            Style::default().fg(palette.section_border),
        )),
    );
    out.push(Line::default());
}

fn render_validation_lines(
    validation: &ValidationView,
    width: usize,
    palette: &ThemePalette,
    out: &mut Vec<Line<'static>>,
) {
    let body_w = width.saturating_sub(4).max(16);
    let color = if validation.stale {
        palette.text_muted
    } else if validation.error_count > 0 {
        palette.error
    } else if validation.warning_count > 0 {
        palette.warn
    } else {
        palette.success
    };
    let head = match &validation.path {
        Some(path) => format!("{} · {path}", validation.verdict_line()),
        None => validation.verdict_line(),
    };
    push_laned_line(
        out,
        palette.lane_system,
        Line::from(Span::styled(
            truncate_line(&head, body_w),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )),
    );
    if !validation.summary.trim().is_empty() {
        for line in wrap_display_lines(&validation.summary, body_w) {
            push_laned_line(
                out,
                palette.lane_system,
                Line::from(Span::styled(
                    line,
                    Style::default().fg(palette.text_secondary),
                )),
            );
        }
    }
    for finding in &validation.findings {
        for line in wrap_display_lines(&format!("• {finding}"), body_w) {
            push_laned_line(
                out,
                palette.lane_system,
                Line::from(Span::styled(line, Style::default().fg(palette.text_muted))),
            );
        }
    }
    out.push(Line::default());
}

fn render_provider_failure_lines(
    failure: &ProviderFailureView,
    width: usize,
    palette: &ThemePalette,
    out: &mut Vec<Line<'static>>,
) {
    let body_w = width.saturating_sub(4).max(16);
    let mut parts = vec!["⨂".to_owned(), failure.title.clone()];
    if let Some(status) = failure.status {
        parts.push(format!("HTTP {status}"));
    }
    if let Some(provider_id) = &failure.provider_id {
        parts.push(provider_id.clone());
    }
    push_laned_line(
        out,
        palette.error,
        Line::from(Span::styled(
            truncate_line(&parts.join(" · "), body_w),
            Style::default()
                .fg(palette.error)
                .add_modifier(Modifier::BOLD),
        )),
    );
    if let Some(hint) = &failure.hint {
        for line in wrap_display_lines(hint, body_w) {
            push_laned_line(
                out,
                palette.error,
                Line::from(Span::styled(line, Style::default().fg(palette.warn))),
            );
        }
    }
    for line in wrap_display_lines(&failure.message, body_w) {
        push_laned_line(
            out,
            palette.error,
            Line::from(Span::styled(
                line,
                Style::default().fg(palette.text_primary),
            )),
        );
    }
    out.push(Line::default());
}

/// Selection range in rendered transcript coordinates `(line_index, display_col)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TranscriptSelection {
    pub anchor: (usize, usize),
    pub focus: (usize, usize),
}

impl TranscriptSelection {
    pub fn normalized(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }
}

/// Scrollable transcript viewport with auto-follow-tail and copyable selection.
#[derive(Clone, Debug)]
pub struct TranscriptViewport {
    scroll_offset: usize,
    follow_tail: bool,
    last_total_lines: usize,
    last_visible_height: usize,
    selection: Option<TranscriptSelection>,
}

impl Default for TranscriptViewport {
    fn default() -> Self {
        Self::new()
    }
}

impl TranscriptViewport {
    pub const fn new() -> Self {
        Self {
            scroll_offset: 0,
            follow_tail: true,
            last_total_lines: 0,
            last_visible_height: 1,
            selection: None,
        }
    }

    pub const fn scroll_offset(&self) -> usize {
        self.scroll_offset
    }

    pub const fn is_following_tail(&self) -> bool {
        self.follow_tail
    }

    pub const fn selection(&self) -> Option<TranscriptSelection> {
        self.selection
    }

    pub fn set_selection(&mut self, anchor: (usize, usize), focus: (usize, usize)) {
        self.selection = Some(TranscriptSelection { anchor, focus });
    }

    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    pub fn max_offset(&self) -> usize {
        self.last_total_lines
            .saturating_sub(self.last_visible_height.max(1))
    }

    pub fn sync_bounds(&mut self, total_lines: usize, visible_height: usize) {
        self.last_total_lines = total_lines;
        self.last_visible_height = visible_height.max(1);
        let max = self.max_offset();
        if self.follow_tail {
            self.scroll_offset = max;
        } else if self.scroll_offset >= max {
            self.scroll_offset = max;
            self.follow_tail = true;
        }
    }

    pub fn scroll_up(&mut self, lines: usize) {
        if lines == 0 {
            return;
        }
        let next = self.scroll_offset.saturating_sub(lines);
        if next < self.max_offset() {
            self.follow_tail = false;
        }
        self.scroll_offset = next;
    }

    pub fn scroll_down(&mut self, lines: usize) {
        let max = self.max_offset();
        self.scroll_offset = self.scroll_offset.saturating_add(lines).min(max);
        if self.scroll_offset >= max {
            self.follow_tail = true;
        }
    }

    pub fn page_up(&mut self) {
        let step = self.last_visible_height.saturating_sub(1).max(1);
        self.scroll_up(step);
    }

    pub fn page_down(&mut self) {
        let step = self.last_visible_height.saturating_sub(1).max(1);
        self.scroll_down(step);
    }

    pub fn scroll_to_top(&mut self) {
        self.scroll_offset = 0;
        if self.max_offset() > 0 {
            self.follow_tail = false;
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        self.scroll_offset = self.max_offset();
        self.follow_tail = true;
    }

    pub fn handle_mouse_scroll(&mut self, up: bool, lines: usize) {
        let step = lines.max(1);
        if up {
            self.scroll_up(step);
        } else {
            self.scroll_down(step);
        }
    }

    pub fn handle_scroll_key(&mut self, key: KeyEvent) -> bool {
        if matches!(key.kind, KeyEventKind::Release) || key.modifiers != KeyModifiers::NONE {
            return false;
        }
        match key.code {
            KeyCode::PageUp => {
                self.page_up();
                true
            }
            KeyCode::PageDown => {
                self.page_down();
                true
            }
            KeyCode::Home => {
                self.scroll_to_top();
                true
            }
            KeyCode::End => {
                self.scroll_to_bottom();
                true
            }
            _ => false,
        }
    }

    /// Extract plain text covered by the current selection range for `Ctrl+C` copy.
    pub fn selected_text(&self, lines: &[Line<'_>]) -> Option<String> {
        let selection = self.selection?;
        if lines.is_empty() {
            return None;
        }
        let ((start_row, start_col), (end_row, end_col)) = selection.normalized();
        if start_row >= lines.len() {
            return None;
        }
        let last_row = end_row.min(lines.len() - 1);
        let mut collected = Vec::new();
        for (row_idx, line) in lines.iter().enumerate().take(last_row + 1).skip(start_row) {
            let plain = line.to_string();
            let col_from = if row_idx == start_row { start_col } else { 0 };
            let col_to = if row_idx == end_row {
                end_col
            } else {
                usize::MAX
            };
            collected.push(slice_display_cols(&plain, col_from, col_to));
        }
        let joined = collected.join("\n");
        if joined.is_empty() {
            None
        } else {
            Some(joined)
        }
    }

    /// Render the visible slice of `lines` into `area`, highlighting any active selection.
    pub fn render(
        &mut self,
        lines: &[Line<'static>],
        area: Rect,
        buf: &mut Buffer,
        palette: &ThemePalette,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        self.sync_bounds(lines.len(), usize::from(area.height));
        let start = self.scroll_offset;
        let end = (start + usize::from(area.height)).min(lines.len());
        let sel = self.selection.map(|s| s.normalized());

        for (screen_row, line_idx) in (start..end).enumerate() {
            let y = area.y + screen_row as u16;
            let line = &lines[line_idx];
            buf.set_line(area.x, y, line, area.width);

            if let Some(((s_row, s_col), (e_row, e_col))) = sel
                && line_idx >= s_row
                && line_idx <= e_row
            {
                let from_col = if line_idx == s_row { s_col } else { 0 };
                let to_col = if line_idx == e_row {
                    e_col.min(usize::from(area.width))
                } else {
                    usize::from(area.width)
                };
                for col in from_col..to_col.min(usize::from(area.width)) {
                    let x = area.x + col as u16;
                    if let Some(cell) = buf.cell_mut((x, y)) {
                        cell.set_fg(palette.selection_foreground);
                        cell.set_bg(palette.selection_background);
                    }
                }
            }
        }
    }
}

fn slice_display_cols(text: &str, col_from: usize, col_to: usize) -> String {
    if col_from >= col_to {
        return String::new();
    }
    let mut out = String::new();
    let mut col = 0usize;
    for grapheme in text.graphemes(true) {
        let w = display_width(grapheme);
        let next = col + w;
        if next > col_from && col < col_to {
            out.push_str(grapheme);
        }
        col = next;
        if col >= col_to {
            break;
        }
    }
    out
}

fn wrap_styled_line(line: &Line<'static>, max_width: usize) -> Vec<Line<'static>> {
    let limit = max_width.max(1);
    if line.spans.is_empty() {
        return vec![Line::default()];
    }
    let total_w: usize = line
        .spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    if total_w <= limit {
        return vec![line.clone()];
    }

    let mut rows: Vec<Line<'static>> = Vec::new();
    let mut current_spans: Vec<Span<'static>> = Vec::new();
    let mut current_w = 0usize;

    for span in &line.spans {
        let style = span.style;
        let mut buf = String::new();
        for grapheme in span.content.as_ref().graphemes(true) {
            let gw = display_width(grapheme);
            if current_w > 0 && current_w + gw > limit {
                if !buf.is_empty() {
                    current_spans.push(Span::styled(std::mem::take(&mut buf), style));
                }
                rows.push(Line::from(std::mem::take(&mut current_spans)));
                current_w = 0;
            }
            buf.push_str(grapheme);
            current_w += gw;
        }
        if !buf.is_empty() {
            current_spans.push(Span::styled(buf, style));
        }
    }

    if !current_spans.is_empty() || rows.is_empty() {
        rows.push(Line::from(current_spans));
    }
    rows
}

fn format_bytes(n: u64) -> String {
    if n < 1024 {
        format!("{n}B")
    } else if n < 1024 * 1024 {
        format!("{:.1}KB", n as f64 / 1024.0)
    } else {
        format!("{:.1}MB", n as f64 / (1024.0 * 1024.0))
    }
}

fn format_image_bytes(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{} KB", (bytes / 1024).max(1))
    }
}

fn format_duration(duration_ms: u64) -> String {
    if duration_ms < 1_000 {
        format!("{duration_ms}ms")
    } else if duration_ms < 10_000 {
        format!("{:.1}s", duration_ms as f64 / 1_000.0)
    } else if duration_ms < 60_000 {
        format!("{}s", duration_ms / 1_000)
    } else {
        format!(
            "{}m {}s",
            duration_ms / 60_000,
            (duration_ms % 60_000) / 1_000
        )
    }
}

// --- Stage HTML comment & HUD scanner (parity with src/tui/stage-message-content.ts) ---

struct CommentSegment {
    is_comment: bool,
    raw: String,
    start: usize,
    end: usize,
}

struct CommentScan {
    segments: Vec<CommentSegment>,
    pending_comment_start: Option<usize>,
}

struct ParsedHud {
    end: usize,
    summary: String,
}

fn scan_html_comments(content: &str) -> CommentScan {
    let bytes = content.as_bytes();
    let mut segments = Vec::new();
    let mut markdown_start = 0usize;
    let mut idx = 0usize;
    let mut inline_ticks = 0usize;
    let mut fence: Option<(u8, usize)> = None;
    let mut pending_comment_start = None;

    let push = |segs: &mut Vec<CommentSegment>, is_comment: bool, start: usize, end: usize| {
        if end > start {
            segs.push(CommentSegment {
                is_comment,
                raw: content[start..end].to_owned(),
                start,
                end,
            });
        }
    };

    while idx < bytes.len() {
        if (idx == 0 || bytes[idx - 1] == b'\n')
            && let Some((marker, len, width)) = read_fence(&content[idx..])
        {
            match fence {
                None => {
                    fence = Some((marker, len));
                    idx += width;
                    continue;
                }
                Some((f_marker, f_len)) if f_marker == marker && len >= f_len => {
                    fence = None;
                    idx += width;
                    continue;
                }
                _ => {}
            }
        }
        if fence.is_some() {
            idx += content[idx..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        if bytes[idx] == b'`' {
            let mut run = 0;
            while idx + run < bytes.len() && bytes[idx + run] == b'`' {
                run += 1;
            }
            if inline_ticks == 0 {
                inline_ticks = run;
            } else if run == inline_ticks {
                inline_ticks = 0;
            }
            idx += run;
            continue;
        }
        if inline_ticks == 0 && content[idx..].starts_with("<!--") {
            if let Some(rel_close) = content[idx + 4..].find("-->") {
                push(&mut segments, false, markdown_start, idx);
                let end = idx + 4 + rel_close + 3;
                push(&mut segments, true, idx, end);
                markdown_start = end;
                idx = end;
                continue;
            }
            pending_comment_start = Some(idx);
            break;
        }
        idx += content[idx..].chars().next().map_or(1, char::len_utf8);
    }

    push(&mut segments, false, markdown_start, content.len());
    CommentScan {
        segments,
        pending_comment_start,
    }
}

fn read_fence(slice: &str) -> Option<(u8, usize, usize)> {
    let bytes = slice.as_bytes();
    let mut spaces = 0;
    while spaces < 3 && spaces < bytes.len() && bytes[spaces] == b' ' {
        spaces += 1;
    }
    let marker = *bytes.get(spaces)?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let mut count = 0;
    while spaces + count < bytes.len() && bytes[spaces + count] == marker {
        count += 1;
    }
    if count >= 3 {
        Some((marker, count, spaces + count))
    } else {
        None
    }
}

fn read_stage_hud(content: &str, start: usize) -> Option<ParsedHud> {
    const EXPECTED: [&str; 6] = [
        "【Status】",
        "[Space-Time]",
        "[Physical]",
        "[Psychology]",
        "[Beat]",
        "[Impression]",
    ];
    let mut cursor = start;
    let mut lines = Vec::with_capacity(6);
    for marker in EXPECTED {
        let (text, next) = read_line(content, cursor)?;
        if !text.starts_with(marker) {
            return None;
        }
        lines.push(text);
        cursor = next;
    }
    let prose_start = skip_whitespace(content, cursor);
    if prose_start >= content.len() {
        return None;
    }
    let beat = lines[4].strip_prefix("[Beat]").unwrap_or("").trim();
    let psychology = lines[3].strip_prefix("[Psychology]").unwrap_or("").trim();
    let detail: Vec<&str> = [beat, psychology]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    let summary = if detail.is_empty() {
        "Status".to_owned()
    } else {
        format!("Status: {}", detail.join(" | "))
    };
    Some(ParsedHud {
        end: cursor,
        summary,
    })
}

fn read_line(content: &str, start: usize) -> Option<(&str, usize)> {
    if start >= content.len() {
        return None;
    }
    if let Some(rel) = content[start..].find('\n') {
        let end = start + rel;
        Some((content[start..end].trim_end_matches('\r'), end + 1))
    } else {
        Some((content[start..].trim_end_matches('\r'), content.len()))
    }
}

fn skip_whitespace(content: &str, mut idx: usize) -> usize {
    for (rel, ch) in content[idx..].char_indices() {
        if !ch.is_whitespace() {
            return idx + rel;
        }
    }
    idx = content.len();
    idx
}

fn skip_blank_lines(content: &str, mut idx: usize) -> usize {
    while idx < content.len() {
        if let Some(rel) = content[idx..].find('\n') {
            let line = content[idx..idx + rel].trim_end_matches('\r');
            if !line.trim().is_empty() {
                return idx;
            }
            idx += rel + 1;
        } else {
            return idx;
        }
    }
    idx
}

fn collect_visible_stage_prose(
    segments: &[CommentSegment],
    hide_start: Option<usize>,
    hide_end: Option<usize>,
    pending_comment_start: Option<usize>,
) -> String {
    let hidden_start = hide_start.or(pending_comment_start);
    let mut out = String::new();
    for seg in segments {
        if seg.is_comment {
            continue;
        }
        let Some(h_start) = hidden_start else {
            out.push_str(&seg.raw);
            continue;
        };
        if seg.end <= h_start {
            out.push_str(&seg.raw);
            continue;
        }
        let Some(h_end) = hide_end else {
            if seg.start < h_start {
                out.push_str(&seg.raw[..(h_start - seg.start)]);
            }
            continue;
        };
        if seg.start >= h_end {
            out.push_str(&seg.raw);
            continue;
        }
        if seg.start < h_start {
            out.push_str(&seg.raw[..(h_start - seg.start)]);
        }
        if seg.end > h_end {
            out.push_str(&seg.raw[(h_end - seg.start)..]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemeMode;

    #[test]
    fn stage_packet_hides_neural_chain_and_hud_by_default_and_toggles_to_source() {
        let raw = [
            "<!--",
            "[!Neural Chain]",
            "Perception: rain",
            "-->",
            "【Status】",
            "[Space-Time] night | station",
            "[Physical] cold hands",
            "[Psychology] Tension: 30 | Lens: wary",
            "[Beat] Arrival | Boundary: safe",
            "[Impression] familiar",
            "",
            "She held the umbrella closer.",
        ]
        .join("\n");

        let mut packet = StagePacketView::parse(&raw, false, false).expect("stage packet");
        assert!(!packet.show_details);
        assert_eq!(
            packet.hud_summary.as_deref(),
            Some("Status: Arrival | Boundary: safe | Tension: 30 | Lens: wary")
        );
        assert_eq!(packet.prose.trim(), "She held the umbrella closer.");

        let palette = ThemePalette::for_mode(ThemeMode::Dark);
        let item_prose = TranscriptItem {
            id: "stage-1".to_owned(),
            role: TranscriptRole::Assistant,
            body: TranscriptBody::Assistant {
                content: raw.clone(),
                engine: Some("stage".to_owned()),
                model: None,
                reasoning: None,
                stage: Some(packet.clone()),
            },
        };
        let prose_lines = build_transcript_lines(
            &[item_prose],
            TranscriptRenderOptions {
                width: 80,
                reasoning_mode: ReasoningMode::Collapsed,
                active_engine: Some("stage"),
                focused_message_ids: &[],
                streaming_reasoning: "",
                streaming_assistant: "",
                palette,
            },
        );
        let prose_text: String = prose_lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(prose_text.contains("She held the umbrella closer."));
        assert!(prose_text.contains("◇ Status:"));
        assert!(!prose_text.contains("[!Neural Chain]"));
        assert!(!prose_text.contains("[Space-Time]"));

        packet.toggle_details();
        let item_details = TranscriptItem {
            id: "stage-1".to_owned(),
            role: TranscriptRole::Assistant,
            body: TranscriptBody::Assistant {
                content: raw,
                engine: Some("stage".to_owned()),
                model: None,
                reasoning: None,
                stage: Some(packet),
            },
        };
        let detail_lines = build_transcript_lines(
            &[item_details],
            TranscriptRenderOptions {
                width: 80,
                reasoning_mode: ReasoningMode::Collapsed,
                active_engine: Some("stage"),
                focused_message_ids: &[],
                streaming_reasoning: "",
                streaming_assistant: "",
                palette,
            },
        );
        let detail_text: String = detail_lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(detail_text.contains("[!Neural Chain]"));
        assert!(detail_text.contains("[Space-Time]"));
    }

    #[test]
    fn viewport_follow_tail_pauses_on_scroll_up_resumes_at_bottom_and_extracts_selection() {
        let lines: Vec<Line<'static>> = (0..20)
            .map(|i| Line::from(format!("line {i:02} 中文内容")))
            .collect();
        let mut vp = TranscriptViewport::new();
        vp.sync_bounds(lines.len(), 5);
        assert!(vp.is_following_tail());
        assert_eq!(vp.scroll_offset(), 15);

        vp.scroll_up(4);
        assert!(!vp.is_following_tail());
        assert_eq!(vp.scroll_offset(), 11);

        // Appending new lines keeps paused offset when not following tail.
        vp.sync_bounds(25, 5);
        assert!(!vp.is_following_tail());
        assert_eq!(vp.scroll_offset(), 11);

        vp.scroll_to_bottom();
        assert!(vp.is_following_tail());
        assert_eq!(vp.scroll_offset(), 20);

        vp.set_selection((1, 8), (2, 12));
        assert_eq!(
            vp.selected_text(&lines).as_deref(),
            Some("中文内容\nline 02 中文")
        );

        // KeyEventKind::Release must never scroll the viewport.
        let offset_before = vp.scroll_offset();
        assert!(!vp.handle_scroll_key(KeyEvent::new_with_kind(
            KeyCode::PageUp,
            KeyModifiers::NONE,
            KeyEventKind::Release,
        )));
        assert_eq!(vp.scroll_offset(), offset_before);

        // Inverted selection, mid-CJK column boundary, and end_row past EOF.
        vp.set_selection((2, 11), (1, 9));
        assert_eq!(
            vp.selected_text(&lines).as_deref(),
            Some("中文内容\nline 02 中文")
        );
        vp.set_selection((19, 0), (99, 2));
        assert_eq!(
            vp.selected_text(&lines).as_deref(),
            Some("line 19 中文内容")
        );
        vp.set_selection((99, 0), (105, 4));
        assert_eq!(vp.selected_text(&lines), None);
    }

    #[test]
    fn stage_parser_conceals_streaming_unclosed_comment_and_ignores_code_blocks() {
        // Streaming unclosed HTML comment is concealed before `-->` arrives.
        let partial = "Opening line.\n<!--\n[!Neural Chain]\nPerception: rain";
        let streaming_pkt =
            StagePacketView::parse(partial, false, true).expect("streaming unclosed comment");
        assert_eq!(streaming_pkt.prose.trim(), "Opening line.");
        assert!(!streaming_pkt.prose.contains("Neural Chain"));
        assert!(!streaming_pkt.prose.contains("<!--"));

        // Non-streaming unclosed comment does not trigger Stage packet parsing.
        assert!(StagePacketView::parse(partial, false, false).is_none());

        // Comments inside fenced backticks, fenced tildes, and inline code stay literal.
        let fenced_backticks = "```html\n<!-- [!Neural Chain] -->\n```\nVisible prose.";
        assert!(StagePacketView::parse(fenced_backticks, false, false).is_none());

        let fenced_tildes = "~~~\n<!-- [!Neural Chain] -->\n~~~\nVisible prose.";
        assert!(StagePacketView::parse(fenced_tildes, false, false).is_none());

        let inline_code = "Show literal `<!-- [!Neural Chain] -->` in prose.";
        assert!(StagePacketView::parse(inline_code, false, false).is_none());
    }
}
