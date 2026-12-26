use chrono::{DateTime, Days, Local, NaiveDateTime, NaiveTime, TimeZone, Timelike};
use ratatui::style::Color;

/// Rendered theme mode: dark (neutral graphite night) or light (warm off-white day).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
}

impl ThemeMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
}

/// Four-value user theme preference:
/// - `Dark` / `Light`: forced mode
/// - `Default`: follow terminal-reported mode, falling back to dark
/// - `Auto`: local daytime `[07:00, 19:00)` light, dark otherwise
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ThemePreference {
    Dark,
    Light,
    #[default]
    Default,
    Auto,
}

impl ThemePreference {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::Default => "default",
            Self::Auto => "auto",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            "default" => Some(Self::Default),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

/// Effective preference source in strict precedence order:
/// `Session > Cli > Project > Env > Builtin`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ThemePreferenceSource {
    Session,
    Cli,
    Project,
    Env,
    #[default]
    Builtin,
}

impl ThemePreferenceSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Cli => "cli",
            Self::Project => "project",
            Self::Env => "env",
            Self::Builtin => "builtin",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvThemeParse {
    pub value: Option<ThemePreference>,
    pub valid: bool,
    pub present: bool,
    pub raw: Option<String>,
}

pub fn parse_env_theme(raw: Option<&str>) -> EnvThemeParse {
    let Some(raw) = raw else {
        return EnvThemeParse {
            value: None,
            valid: true,
            present: false,
            raw: None,
        };
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return EnvThemeParse {
            value: None,
            valid: true,
            present: false,
            raw: Some(raw.to_owned()),
        };
    }
    match ThemePreference::parse(trimmed) {
        Some(value) => EnvThemeParse {
            value: Some(value),
            valid: true,
            present: true,
            raw: Some(raw.to_owned()),
        },
        None => EnvThemeParse {
            value: None,
            valid: false,
            present: true,
            raw: Some(raw.to_owned()),
        },
    }
}

/// Local-time day window for `auto`: light over `[07:00, 19:00)`, dark otherwise.
pub const fn is_local_daytime(local_hour: u32, local_minute: u32) -> bool {
    let minutes = local_hour * 60 + local_minute;
    minutes >= 7 * 60 && minutes < 19 * 60
}

/// Pure preference-to-mode resolution given terminal report and local clock.
pub const fn resolve_theme_mode(
    preference: ThemePreference,
    terminal_mode: Option<ThemeMode>,
    local_hour: u32,
    local_minute: u32,
) -> ThemeMode {
    match preference {
        ThemePreference::Dark => ThemeMode::Dark,
        ThemePreference::Light => ThemeMode::Light,
        ThemePreference::Default => match terminal_mode {
            Some(mode) => mode,
            None => ThemeMode::Dark,
        },
        ThemePreference::Auto => {
            if is_local_daytime(local_hour, local_minute) {
                ThemeMode::Light
            } else {
                ThemeMode::Dark
            }
        }
    }
}

/// Pure calendar boundary calculation: next 07:00 or 19:00 strictly after `now`.
pub fn next_auto_theme_boundary_naive(now: NaiveDateTime) -> NaiveDateTime {
    let date = now.date();
    let seven = date.and_time(NaiveTime::from_hms_opt(7, 0, 0).expect("valid 07:00"));
    if now < seven {
        return seven;
    }
    let nineteen = date.and_time(NaiveTime::from_hms_opt(19, 0, 0).expect("valid 19:00"));
    if now < nineteen {
        return nineteen;
    }
    let tomorrow = date
        .checked_add_days(Days::new(1))
        .expect("date within calendar range");
    tomorrow.and_time(NaiveTime::from_hms_opt(7, 0, 0).expect("valid 07:00"))
}

/// DST-safe next local 07:00 or 19:00 strictly after `now`.
pub fn next_auto_theme_boundary(now: DateTime<Local>) -> DateTime<Local> {
    let target = next_auto_theme_boundary_naive(now.naive_local());
    let mapped = Local.from_local_datetime(&target);
    if let Some(resolved) = mapped
        .earliest()
        .filter(|&dt| dt > now)
        .or_else(|| mapped.latest().filter(|&dt| dt > now))
    {
        return resolved;
    }
    // If a pathological DST gap falls directly on 07:00 or 19:00, step forward
    // by one hour to the first valid local wall-clock instant.
    let shifted = target + chrono::TimeDelta::hours(1);
    Local
        .from_local_datetime(&shifted)
        .earliest()
        .unwrap_or_else(|| now + chrono::TimeDelta::hours(12))
}

/// Stateful theme controller holding preference inputs in exact precedence order:
/// `Session > Cli > Project > Env > Builtin`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThemeState {
    pub cli: Option<ThemeMode>,
    pub project: Option<ThemePreference>,
    pub env: Option<ThemePreference>,
    pub session_override: Option<ThemePreference>,
    pub terminal_mode: Option<ThemeMode>,
}

impl ThemeState {
    pub fn new(
        cli: Option<ThemeMode>,
        project: Option<ThemePreference>,
        env: Option<ThemePreference>,
    ) -> Self {
        Self {
            cli,
            project,
            env,
            session_override: None,
            terminal_mode: None,
        }
    }

    pub fn effective(&self) -> (ThemePreference, ThemePreferenceSource) {
        if let Some(pref) = self.session_override {
            return (pref, ThemePreferenceSource::Session);
        }
        if let Some(cli) = self.cli {
            let pref = match cli {
                ThemeMode::Dark => ThemePreference::Dark,
                ThemeMode::Light => ThemePreference::Light,
            };
            return (pref, ThemePreferenceSource::Cli);
        }
        if let Some(project) = self.project {
            return (project, ThemePreferenceSource::Project);
        }
        if let Some(env) = self.env {
            return (env, ThemePreferenceSource::Env);
        }
        (ThemePreference::Default, ThemePreferenceSource::Builtin)
    }

    pub fn resolve_at(&self, local_hour: u32, local_minute: u32) -> ThemeMode {
        let (pref, _) = self.effective();
        resolve_theme_mode(pref, self.terminal_mode, local_hour, local_minute)
    }

    pub fn resolve_now(&self) -> ThemeMode {
        let now = Local::now();
        self.resolve_at(now.hour(), now.minute())
    }

    pub fn set_session_override(&mut self, pref: ThemePreference) {
        self.session_override = Some(pref);
    }

    pub fn clear_session_override(&mut self) {
        self.session_override = None;
    }

    pub fn set_project_preference(&mut self, pref: Option<ThemePreference>) {
        self.project = pref;
    }

    pub fn report_terminal_mode(&mut self, mode: Option<ThemeMode>) {
        self.terminal_mode = mode;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MarkdownPalette {
    pub default_fg: Color,
    pub conceal: Color,
    pub heading_1: Color,
    pub heading_2: Color,
    pub heading_3: Color,
    pub heading_4: Color,
    pub strong: Color,
    pub italic: Color,
    pub strikethrough: Color,
    pub code_inline: Color,
    pub code_block: Color,
    pub link: Color,
    pub list_marker: Color,
    pub list_checked: Color,
    pub list_unchecked: Color,
    pub quote: Color,
    pub rule: Color,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThemePalette {
    pub mode: ThemeMode,
    pub bg: Color,
    pub panel_border: Color,
    pub section_border: Color,
    pub selection_foreground: Color,
    pub selection_background: Color,
    pub editor_cursor: Color,
    pub text_primary: Color,
    pub text_secondary: Color,
    pub text_muted: Color,
    pub text_dim: Color,
    pub user: Color,
    pub assistant: Color,
    pub system: Color,
    pub tool: Color,
    pub error: Color,
    pub success: Color,
    pub warn: Color,
    pub gate_border: Color,
    pub gate_accent: Color,
    pub brand: Color,
    pub brand_dim: Color,
    pub lane_user: Color,
    pub lane_assistant: Color,
    pub lane_system: Color,
    pub lane_tool: Color,
    pub markdown: MarkdownPalette,
}

pub const DARK_PALETTE: ThemePalette = ThemePalette {
    mode: ThemeMode::Dark,
    bg: Color::Rgb(0x12, 0x14, 0x15),
    panel_border: Color::Rgb(0x27, 0x2b, 0x2d),
    section_border: Color::Rgb(0x32, 0x37, 0x3a),
    selection_foreground: Color::Rgb(0x12, 0x14, 0x15),
    selection_background: Color::Rgb(0xe3, 0xe5, 0xe6),
    editor_cursor: Color::Rgb(0x10, 0xb9, 0x81),
    text_primary: Color::Rgb(0xe3, 0xe5, 0xe6),
    text_secondary: Color::Rgb(0xae, 0xb2, 0xb4),
    text_muted: Color::Rgb(0x78, 0x7c, 0x7f),
    text_dim: Color::Rgb(0x54, 0x58, 0x5b),
    user: Color::Rgb(0x67, 0xe8, 0xf9),
    assistant: Color::Rgb(0xde, 0xd7, 0xc8),
    system: Color::Rgb(0xaa, 0xae, 0xb1),
    tool: Color::Rgb(0xa8, 0x9c, 0xd9),
    error: Color::Rgb(0xdc, 0x26, 0x26),
    success: Color::Rgb(0x34, 0xd3, 0x99),
    warn: Color::Rgb(0xd9, 0x77, 0x06),
    gate_border: Color::Rgb(0xd9, 0x77, 0x06),
    gate_accent: Color::Rgb(0xe8, 0xa9, 0x4a),
    brand: Color::Rgb(0x10, 0xb9, 0x81),
    brand_dim: Color::Rgb(0x1f, 0x93, 0x62),
    lane_user: Color::Rgb(0x2b, 0x8f, 0xa3),
    lane_assistant: Color::Rgb(0x9a, 0x91, 0x7c),
    lane_system: Color::Rgb(0x7e, 0x82, 0x85),
    lane_tool: Color::Rgb(0x6b, 0x5f, 0xa1),
    markdown: MarkdownPalette {
        default_fg: Color::Rgb(0xe3, 0xe5, 0xe6),
        conceal: Color::Rgb(0x54, 0x58, 0x5b),
        heading_1: Color::Rgb(0x10, 0xb9, 0x81),
        heading_2: Color::Rgb(0x22, 0xd3, 0xee),
        heading_3: Color::Rgb(0xe8, 0xc9, 0x7a),
        heading_4: Color::Rgb(0xae, 0xb2, 0xb4),
        strong: Color::Rgb(0xe6, 0xd4, 0xa7),
        italic: Color::Rgb(0xae, 0xb2, 0xb4),
        strikethrough: Color::Rgb(0x78, 0x7c, 0x7f),
        code_inline: Color::Rgb(0xe8, 0xc9, 0x7a),
        code_block: Color::Rgb(0xe3, 0xe5, 0xe6),
        link: Color::Rgb(0x67, 0xe8, 0xf9),
        list_marker: Color::Rgb(0x10, 0xb9, 0x81),
        list_checked: Color::Rgb(0x2d, 0xd4, 0xbf),
        list_unchecked: Color::Rgb(0x78, 0x7c, 0x7f),
        quote: Color::Rgb(0xa8, 0x9c, 0xd9),
        rule: Color::Rgb(0x32, 0x37, 0x3a),
    },
};

pub const LIGHT_PALETTE: ThemePalette = ThemePalette {
    mode: ThemeMode::Light,
    bg: Color::Rgb(0xf5, 0xf4, 0xf0),
    panel_border: Color::Rgb(0xd9, 0xd6, 0xcb),
    section_border: Color::Rgb(0xc6, 0xc3, 0xb7),
    selection_foreground: Color::Rgb(0xf5, 0xf4, 0xf0),
    selection_background: Color::Rgb(0x23, 0x26, 0x1f),
    editor_cursor: Color::Rgb(0x26, 0x6f, 0x54),
    text_primary: Color::Rgb(0x23, 0x26, 0x1f),
    text_secondary: Color::Rgb(0x4b, 0x4e, 0x45),
    text_muted: Color::Rgb(0x6b, 0x6e, 0x64),
    text_dim: Color::Rgb(0x9b, 0x9d, 0x91),
    user: Color::Rgb(0x24, 0x57, 0x69),
    assistant: Color::Rgb(0x6d, 0x62, 0x4b),
    system: Color::Rgb(0x5f, 0x63, 0x5a),
    tool: Color::Rgb(0x62, 0x31, 0x92),
    error: Color::Rgb(0xa4, 0x31, 0x2a),
    success: Color::Rgb(0x26, 0x6f, 0x54),
    warn: Color::Rgb(0xa2, 0x56, 0x28),
    gate_border: Color::Rgb(0xd9, 0x77, 0x06),
    gate_accent: Color::Rgb(0xa2, 0x56, 0x28),
    brand: Color::Rgb(0x26, 0x6f, 0x54),
    brand_dim: Color::Rgb(0x23, 0x62, 0x4c),
    lane_user: Color::Rgb(0x6e, 0xa0, 0xaa),
    lane_assistant: Color::Rgb(0x9f, 0x94, 0x7e),
    lane_system: Color::Rgb(0x95, 0x99, 0x91),
    lane_tool: Color::Rgb(0x9c, 0x90, 0xb6),
    markdown: MarkdownPalette {
        default_fg: Color::Rgb(0x23, 0x26, 0x1f),
        conceal: Color::Rgb(0x9b, 0x9d, 0x91),
        heading_1: Color::Rgb(0x26, 0x6f, 0x54),
        heading_2: Color::Rgb(0x29, 0x6c, 0x82),
        heading_3: Color::Rgb(0xa2, 0x56, 0x28),
        heading_4: Color::Rgb(0x4b, 0x4e, 0x45),
        strong: Color::Rgb(0x6d, 0x62, 0x4b),
        italic: Color::Rgb(0x4b, 0x4e, 0x45),
        strikethrough: Color::Rgb(0x6b, 0x6e, 0x64),
        code_inline: Color::Rgb(0xa2, 0x56, 0x28),
        code_block: Color::Rgb(0x23, 0x26, 0x1f),
        link: Color::Rgb(0x29, 0x6c, 0x82),
        list_marker: Color::Rgb(0x26, 0x6f, 0x54),
        list_checked: Color::Rgb(0x23, 0x62, 0x4c),
        list_unchecked: Color::Rgb(0x6b, 0x6e, 0x64),
        quote: Color::Rgb(0x62, 0x31, 0x92),
        rule: Color::Rgb(0xc6, 0xc3, 0xb7),
    },
};

impl ThemePalette {
    pub const fn for_mode(mode: ThemeMode) -> &'static Self {
        match mode {
            ThemeMode::Dark => &DARK_PALETTE,
            ThemeMode::Light => &LIGHT_PALETTE,
        }
    }

    pub fn engine_accent(&self, engine_id: &str) -> Color {
        engine_accent(self.mode, engine_id)
    }
}

pub fn engine_accent(mode: ThemeMode, engine_id: &str) -> Color {
    match mode {
        ThemeMode::Dark => match engine_id {
            "etl" => Color::Rgb(0x10, 0xb9, 0x81),
            "runtime" => Color::Rgb(0x22, 0xd3, 0xee),
            "evaluate" => Color::Rgb(0xfa, 0xcc, 0x15),
            "weaver" => Color::Rgb(0xfb, 0x92, 0x3c),
            "weaver-orch" => Color::Rgb(0xf4, 0x3f, 0x5e),
            "dyad" => Color::Rgb(0xe8, 0x79, 0xf9),
            "stage" => Color::Rgb(0x8b, 0x5c, 0xf6),
            _ => DARK_PALETTE.brand,
        },
        ThemeMode::Light => match engine_id {
            "etl" => Color::Rgb(0x26, 0x6f, 0x54),
            "runtime" => Color::Rgb(0x29, 0x6c, 0x82),
            "evaluate" => Color::Rgb(0x7e, 0x5f, 0x22),
            "weaver" => Color::Rgb(0xae, 0x4a, 0x29),
            "weaver-orch" => Color::Rgb(0xa9, 0x2e, 0x40),
            "dyad" => Color::Rgb(0x91, 0x32, 0x9b),
            "stage" => Color::Rgb(0x72, 0x47, 0xce),
            _ => LIGHT_PALETTE.brand,
        },
    }
}

pub fn engine_display_name(engine_id: &str) -> &str {
    match engine_id {
        "etl" => "ETL",
        "runtime" => "Runtime",
        "evaluate" => "Evaluate",
        "weaver" => "Weaver",
        "weaver-orch" => "Weaver-Orch",
        "dyad" => "Dyad",
        "stage" => "Stage",
        other => other,
    }
}

pub fn scale_color(color: Color, factor: f32) -> Color {
    let clamped = factor.clamp(0.0, 1.0);
    match color {
        Color::Rgb(r, g, b) => Color::Rgb(
            (f32::from(r) * clamped).round() as u8,
            (f32::from(g) * clamped).round() as u8,
            (f32::from(b) * clamped).round() as u8,
        ),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn relative_luminance(color: Color) -> f64 {
        let Color::Rgb(r, g, b) = color else {
            panic!("expected RGB color");
        };
        let channel = |c: u8| {
            let srgb = f64::from(c) / 255.0;
            if srgb <= 0.03928 {
                srgb / 12.92
            } else {
                ((srgb + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
    }

    fn contrast_ratio(fg: Color, bg: Color) -> f64 {
        let l1 = relative_luminance(fg);
        let l2 = relative_luminance(bg);
        let (lighter, darker) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (lighter + 0.05) / (darker + 0.05)
    }

    #[test]
    fn preference_resolution_and_daytime_boundaries_match_contract() {
        assert_eq!(
            resolve_theme_mode(ThemePreference::Dark, Some(ThemeMode::Light), 12, 0),
            ThemeMode::Dark
        );
        assert_eq!(
            resolve_theme_mode(ThemePreference::Light, Some(ThemeMode::Dark), 22, 0),
            ThemeMode::Light
        );
        assert_eq!(
            resolve_theme_mode(ThemePreference::Default, Some(ThemeMode::Light), 12, 0),
            ThemeMode::Light
        );
        assert_eq!(
            resolve_theme_mode(ThemePreference::Default, None, 12, 0),
            ThemeMode::Dark
        );

        assert!(!is_local_daytime(6, 59));
        assert!(is_local_daytime(7, 0));
        assert!(is_local_daytime(18, 59));
        assert!(!is_local_daytime(19, 0));
        assert_eq!(
            resolve_theme_mode(ThemePreference::Auto, Some(ThemeMode::Light), 6, 59),
            ThemeMode::Dark
        );
        assert_eq!(
            resolve_theme_mode(ThemePreference::Auto, Some(ThemeMode::Dark), 7, 0),
            ThemeMode::Light
        );
        assert_eq!(
            resolve_theme_mode(ThemePreference::Auto, Some(ThemeMode::Light), 19, 0),
            ThemeMode::Dark
        );
    }

    #[test]
    fn next_auto_theme_boundary_is_strictly_after_now_across_day_rollover() {
        let dt = |y, m, d, h, min| {
            NaiveDate::from_ymd_opt(y, m, d)
                .unwrap()
                .and_hms_opt(h, min, 0)
                .unwrap()
        };
        assert_eq!(
            next_auto_theme_boundary_naive(dt(2026, 6, 15, 3, 0)),
            dt(2026, 6, 15, 7, 0)
        );
        assert_eq!(
            next_auto_theme_boundary_naive(dt(2026, 6, 15, 7, 0)),
            dt(2026, 6, 15, 19, 0)
        );
        assert_eq!(
            next_auto_theme_boundary_naive(dt(2026, 6, 15, 19, 0)),
            dt(2026, 6, 16, 7, 0)
        );
        assert_eq!(
            next_auto_theme_boundary_naive(dt(2026, 12, 31, 23, 59)),
            dt(2027, 1, 1, 7, 0)
        );
    }

    #[test]
    fn theme_state_enforces_precedence_session_cli_project_env_builtin() {
        let mut state = ThemeState::new(
            Some(ThemeMode::Light),
            Some(ThemePreference::Auto),
            Some(ThemePreference::Dark),
        );
        assert_eq!(
            state.effective(),
            (ThemePreference::Light, ThemePreferenceSource::Cli)
        );

        state.set_session_override(ThemePreference::Dark);
        assert_eq!(
            state.effective(),
            (ThemePreference::Dark, ThemePreferenceSource::Session)
        );

        state.clear_session_override();
        assert_eq!(
            state.effective(),
            (ThemePreference::Light, ThemePreferenceSource::Cli)
        );

        state.cli = None;
        assert_eq!(
            state.effective(),
            (ThemePreference::Auto, ThemePreferenceSource::Project)
        );

        state.set_project_preference(None);
        assert_eq!(
            state.effective(),
            (ThemePreference::Dark, ThemePreferenceSource::Env)
        );

        state.env = None;
        assert_eq!(
            state.effective(),
            (ThemePreference::Default, ThemePreferenceSource::Builtin)
        );
    }

    #[test]
    fn light_palette_and_engine_accents_meet_wcag_aa_contrast() {
        let light = ThemePalette::for_mode(ThemeMode::Light);
        assert_ne!(light.bg, Color::Rgb(255, 255, 255));
        assert_eq!(light.bg, Color::Rgb(0xf5, 0xf4, 0xf0));

        for color in [
            light.text_primary,
            light.text_secondary,
            light.text_muted,
            light.user,
            light.assistant,
            light.system,
            light.tool,
            light.error,
            light.success,
            light.warn,
            light.gate_accent,
            light.brand,
            light.brand_dim,
            light.editor_cursor,
        ] {
            assert!(
                contrast_ratio(color, light.bg) >= 4.5,
                "light text color {color:?} fell below 4.5:1 contrast"
            );
        }

        assert!(
            contrast_ratio(light.selection_foreground, light.selection_background) >= 7.0,
            "selection pair must remain high contrast"
        );

        for engine in [
            "etl",
            "runtime",
            "evaluate",
            "weaver",
            "weaver-orch",
            "dyad",
            "stage",
        ] {
            let accent = engine_accent(ThemeMode::Light, engine);
            assert!(
                contrast_ratio(accent, light.bg) >= 4.5,
                "light engine accent {engine} ({accent:?}) fell below 4.5:1"
            );
        }
    }
}
