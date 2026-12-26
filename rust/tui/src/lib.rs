pub mod app;
pub mod brand;
pub mod chat_view;
pub mod clipboard;
pub mod commands;
pub mod composer;
pub mod format;
pub mod layout;
pub mod markdown;
pub mod panels;
pub mod queue;
pub mod reading;
pub mod side_question;
pub mod terminal_title;
pub mod theme;
pub mod transcript;
pub mod turn_focus;
pub mod workspace;
pub mod workspace_ops;

pub use brand::{
    COMPACT_MARK, LightCell, MarkRun, MarkVariant, PRIMARY_MARK, SPLASH_FADE_STEPS,
    SPLASH_LIGHT_TICK_MS, SPLASH_ORBIT_MS, SplashMode, faded_runs, mark_runs, render_mark_lines,
    resolve_splash_mode, select_mark_variant, traveling_light_cell, traveling_light_phase,
};
pub use format::{
    BodyScrollWindow, PromptBodyWindow, StatusPriority, StatusSegment, body_read_affordance,
    body_scroll_indicator, body_scroll_max_offset, body_scroll_window, compose_priority_line,
    display_width, pad_display_end, prompt_body_window, segment_graphemes, truncate_line,
    truncate_middle, visible_display_lines, wrap_display_lines,
};
pub use layout::{LayoutAreas, LayoutInput, LayoutMetrics, LayoutMode, compute_areas};
pub use markdown::{
    MarkdownRuntimeDiagnostic, markdown_runtime_diagnostic, prepare_markdown_for_display,
    render_markdown, render_markdown_plain_text,
};
pub use terminal_title::{
    CrosstermTitleWriter, DEFAULT_MAX_TITLE_WIDTH, IDLE_MARKER, INPUT_REQUIRED_MARKER, SETUP_TITLE,
    TERMINAL_TITLE_FRAME_INTERVAL_MS, TerminalTitleConfig, TerminalTitleController,
    TerminalTitleMode, TerminalTitlePhase, TerminalTitleWriter, WORKING_FRAMES,
    resolve_terminal_title_phase, sanitize_terminal_title,
};
pub use theme::{
    EnvThemeParse, MarkdownPalette, ThemeMode, ThemePalette, ThemePreference,
    ThemePreferenceSource, ThemeState, engine_accent, engine_display_name, is_local_daytime,
    next_auto_theme_boundary, next_auto_theme_boundary_naive, parse_env_theme, resolve_theme_mode,
    scale_color,
};
