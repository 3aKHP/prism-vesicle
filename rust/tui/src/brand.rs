use std::f64::consts::TAU;

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use crate::theme::{ThemeMode, scale_color};

pub const PRIMARY_MARK: &[&str] = &[
    "                      ..:------:..",
    "                  .-====--------====-.",
    "               .-==:.            .:-==-.",
    "              -+=:.                  .:=+-",
    "            :+=:                        :=+:",
    "           .+-.                          .-+.",
    "           +-.             ..             .-+",
    "          -+.             .==.             .+-",
    "          -+.            :=..=:            .-+",
    "          +:            :=....-:            :+.",
    "        .-#=.          -- .    ::           -+",
    "    ...:+@@#===-======#=-----::.=#         .==",
    "         .-*-.       -.      ....=-        :+.",
    "           :+:      =:........    .=      :+:",
    "            :+-.                        .-+:",
    "              ==-.                    .-==",
    "               .==-:.              .:-==.",
    "                  :-==--::....::--===:",
    "                     .:--=======-:.",
];

pub const COMPACT_MARK: &[&str] = &[
    "        :-====-:",
    "     .+**=----=**+.",
    "    -%+.        .+%-",
    "   :@-     ..     -@:",
    "   *#     .##.     #*",
    "   ::    :%@@%:    #+",
    "    #+  .******.  .:.",
    "    .*#-.      .-#=",
    "      :+**++++**+:",
    "         .::::.",
];

/// Motion constants from the visual language (slow 12s linear orbit, steps fade).
pub const SPLASH_ORBIT_MS: u64 = 12_000;
pub const SPLASH_LIGHT_TICK_MS: u64 = 80;
pub const SPLASH_FADE_STEPS: [f32; 2] = [0.55, 0.22];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkVariant {
    Primary,
    Compact,
}

impl MarkVariant {
    pub const fn lines(self) -> &'static [&'static str] {
        match self {
            Self::Primary => PRIMARY_MARK,
            Self::Compact => COMPACT_MARK,
        }
    }
}

pub const fn select_mark_variant(width: u16, height: u16) -> MarkVariant {
    if width >= 64 && height >= 26 {
        MarkVariant::Primary
    } else {
        MarkVariant::Compact
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkRun {
    pub text: String,
    pub fg: Option<Color>,
}

fn cell_color(ch: char, mode: ThemeMode) -> Option<Color> {
    match mode {
        ThemeMode::Dark => match ch {
            '@' => Some(Color::Rgb(0x34, 0xd3, 0x99)),
            '#' | '%' => Some(Color::Rgb(0x10, 0xb9, 0x81)),
            '=' | '+' | '*' => Some(Color::Rgb(0x04, 0x78, 0x57)),
            ':' | '-' | '.' => Some(Color::Rgb(0x1c, 0x21, 0x1e)),
            _ => None,
        },
        ThemeMode::Light => match ch {
            '@' => Some(Color::Rgb(0x1d, 0x57, 0x43)),
            '#' | '%' => Some(Color::Rgb(0x26, 0x6f, 0x54)),
            '=' | '+' | '*' => Some(Color::Rgb(0x43, 0xae, 0x81)),
            ':' | '-' | '.' => Some(Color::Rgb(0xe0, 0xde, 0xd4)),
            _ => None,
        },
    }
}

pub fn mark_runs(mark: &[&str], mode: ThemeMode) -> Vec<Vec<MarkRun>> {
    mark.iter()
        .map(|line| {
            let mut runs: Vec<MarkRun> = Vec::new();
            for ch in line.chars() {
                let fg = cell_color(ch, mode);
                if let Some(last) = runs.last_mut()
                    && last.fg == fg
                {
                    last.text.push(ch);
                } else {
                    runs.push(MarkRun {
                        text: ch.to_string(),
                        fg,
                    });
                }
            }
            runs
        })
        .collect()
}

pub fn faded_runs(runs: &[Vec<MarkRun>], factor: f32) -> Vec<Vec<MarkRun>> {
    if factor >= 1.0 {
        return runs.to_vec();
    }
    runs.iter()
        .map(|row| {
            row.iter()
                .map(|run| MarkRun {
                    text: run.text.clone(),
                    fg: run.fg.map(|color| scale_color(color, factor)),
                })
                .collect()
        })
        .collect()
}

pub fn render_mark_lines(mark: &[&str], mode: ThemeMode, fade: f32) -> Vec<Line<'static>> {
    let base = mark_runs(mark, mode);
    let runs = faded_runs(&base, fade);
    runs.into_iter()
        .map(|row| {
            let spans: Vec<Span<'static>> = row
                .into_iter()
                .map(|run| match run.fg {
                    Some(fg) => Span::styled(run.text, Style::default().fg(fg)),
                    None => Span::raw(run.text),
                })
                .collect();
            Line::from(spans)
        })
        .collect()
}

/// Degradation ladder for the startup splash:
/// non-TTY -> Skip; reduced motion -> Frozen; no truecolor -> Static; else Animated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplashMode {
    Animated,
    Static,
    Frozen,
    Skip,
}

pub const fn resolve_splash_mode(
    is_tty: bool,
    truecolor: bool,
    reduced_motion: bool,
) -> SplashMode {
    if !is_tty {
        return SplashMode::Skip;
    }
    if reduced_motion {
        return SplashMode::Frozen;
    }
    if !truecolor {
        return SplashMode::Static;
    }
    SplashMode::Animated
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LightCell {
    pub col: u16,
    pub row: u16,
}

/// Linear phase in `[0.0, 1.0)` for the slow traveling light. Frozen mode parks
/// at `0.15` so the static frame still implies live light; Static and Skip omit
/// the traveling highlight.
pub fn traveling_light_phase(elapsed_ms: u64, mode: SplashMode) -> Option<f64> {
    match mode {
        SplashMode::Skip | SplashMode::Static => None,
        SplashMode::Frozen => Some(0.15),
        SplashMode::Animated => {
            Some(((elapsed_ms % SPLASH_ORBIT_MS) as f64) / (SPLASH_ORBIT_MS as f64))
        }
    }
}

pub fn traveling_light_cell(variant: MarkVariant, phase: f64) -> LightCell {
    let (cx, cy, rx, ry) = match variant {
        MarkVariant::Primary => (28.0_f64, 9.0_f64, 18.0_f64, 8.0_f64),
        MarkVariant::Compact => (12.0_f64, 4.5_f64, 8.0_f64, 4.0_f64),
    };
    let angle = phase.rem_euclid(1.0) * TAU;
    LightCell {
        col: (cx + rx * angle.cos()).round().max(0.0) as u16,
        row: (cy + ry * angle.sin()).round().max(0.0) as u16,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mark_runs_reproduce_source_lines_and_tint_only_non_spaces() {
        for mark in [PRIMARY_MARK, COMPACT_MARK] {
            for mode in [ThemeMode::Dark, ThemeMode::Light] {
                let rows = mark_runs(mark, mode);
                assert_eq!(rows.len(), mark.len());
                for (source, row) in mark.iter().zip(&rows) {
                    let joined: String = row.iter().map(|run| run.text.as_str()).collect();
                    assert_eq!(&joined, source);
                    for run in row {
                        if run.text.trim().is_empty() {
                            assert!(run.fg.is_none());
                        } else {
                            assert!(matches!(run.fg, Some(Color::Rgb(_, _, _))));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn splash_degradation_ladder_and_traveling_light_match_contract() {
        assert_eq!(resolve_splash_mode(false, true, false), SplashMode::Skip);
        assert_eq!(resolve_splash_mode(true, true, true), SplashMode::Frozen);
        assert_eq!(resolve_splash_mode(true, false, true), SplashMode::Frozen);
        assert_eq!(resolve_splash_mode(true, false, false), SplashMode::Static);
        assert_eq!(resolve_splash_mode(true, true, false), SplashMode::Animated);

        assert_eq!(traveling_light_phase(5000, SplashMode::Skip), None);
        assert_eq!(traveling_light_phase(5000, SplashMode::Static), None);
        assert_eq!(traveling_light_phase(5000, SplashMode::Frozen), Some(0.15));
        assert_eq!(traveling_light_phase(0, SplashMode::Animated), Some(0.0));
        assert_eq!(
            traveling_light_phase(6_000, SplashMode::Animated),
            Some(0.5)
        );

        let cell0 = traveling_light_cell(MarkVariant::Primary, 0.0);
        assert_eq!(cell0, LightCell { col: 46, row: 9 });
        let cell_half = traveling_light_cell(MarkVariant::Primary, 0.5);
        assert_eq!(cell_half, LightCell { col: 10, row: 9 });

        assert_eq!(
            scale_color(Color::Rgb(0x34, 0xd3, 0x99), 0.5),
            Color::Rgb(0x1a, 0x6a, 0x4d)
        );
    }
}
