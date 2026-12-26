//! `vesicle-rust-dev tui` subcommand and live `HostRuntime` bridge wiring.

pub mod bridge;
pub mod projection;

use std::{
    env,
    ffi::OsString,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    process::ExitCode,
};

use vesicle_i18n::Locale;
use vesicle_tui::{
    app::{TuiAppConfig, run_tui_app},
    theme::ThemeMode,
};

use crate::locale::{localized_tty_required, localized_tui_help, localized_unsupported_args};

pub use bridge::{RealHostBridge, RealHostBridgeOptions};

/// Parsed options for `vesicle-rust-dev tui` and `prism-vesicle`.
#[derive(Clone, Debug)]
pub struct TuiLaunchOptions {
    pub project_root: PathBuf,
    pub engine: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub resume_session_id: Option<String>,
    pub open_resume_picker: bool,
    pub theme: Option<ThemeMode>,
    pub locale: Locale,
    pub dangerously_skip_permissions: bool,
}

impl Default for TuiLaunchOptions {
    fn default() -> Self {
        Self {
            project_root: env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            engine: "etl".to_owned(),
            provider: None,
            model: None,
            resume_session_id: None,
            open_resume_picker: false,
            theme: None,
            locale: Locale::En,
            dangerously_skip_permissions: false,
        }
    }
}

/// Entry point for `vesicle-rust-dev tui [args...]`.
pub fn run(args: &[OsString], locale: Locale) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        let _ = io::stdout()
            .lock()
            .write_all(localized_tui_help(locale).as_bytes());
        return ExitCode::SUCCESS;
    }

    let opts = match parse_args(args, locale) {
        Ok(opts) => opts,
        Err(msg) => {
            let _ = writeln!(io::stderr(), "{msg}");
            return ExitCode::from(2);
        }
    };

    run_with_options(opts)
}

/// Launch the interactive TUI with pre-parsed `TuiLaunchOptions` (also used by
/// `vesicle-rust-dev setup` when the user selects one-time launch).
pub fn run_with_options(opts: TuiLaunchOptions) -> ExitCode {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        let _ = writeln!(io::stderr(), "{}", localized_tty_required(opts.locale));
        return ExitCode::FAILURE;
    }

    let bridge_opts = RealHostBridgeOptions {
        project_root: opts.project_root,
        user_config_dir: None,
        bundle_dir: None,
        engine: opts.engine,
        provider_override: opts.provider,
        model_override: opts.model,
        resume_session_id: opts.resume_session_id,
        dangerously_skip_permissions: opts.dangerously_skip_permissions,
        locale: opts.locale,
    };

    let mut bridge = match RealHostBridge::new(bridge_opts) {
        Ok(b) => b,
        Err(err) => {
            let _ = writeln!(io::stderr(), "TUI startup failed: {err}");
            return ExitCode::FAILURE;
        }
    };

    let config = TuiAppConfig {
        cli_theme: opts.theme,
        locale: opts.locale,
        open_resume_picker: opts.open_resume_picker,
        ..TuiAppConfig::default()
    };

    match run_tui_app(config, &mut bridge) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(io::stderr(), "TUI error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn parse_args(args: &[OsString], locale: Locale) -> Result<TuiLaunchOptions, String> {
    let mut opts = TuiLaunchOptions {
        locale,
        ..TuiLaunchOptions::default()
    };
    let mut project_set = false;
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        let Some(text) = arg.to_str() else {
            return Err(localized_unsupported_args(locale));
        };
        match text {
            "--engine" => {
                let val = next_value(&mut iter, locale)?;
                opts.engine = val;
            }
            "--provider" => {
                let val = next_value(&mut iter, locale)?;
                opts.provider = Some(val);
            }
            "--model" => {
                let val = next_value(&mut iter, locale)?;
                opts.model = Some(val);
            }
            "--resume" => {
                let val = next_value(&mut iter, locale)?;
                opts.resume_session_id = Some(val);
            }
            "--dark" => opts.theme = Some(ThemeMode::Dark),
            "--light" => opts.theme = Some(ThemeMode::Light),
            "--dangerously-skip-permissions" => opts.dangerously_skip_permissions = true,
            other if !other.starts_with('-') && !project_set => {
                opts.project_root = PathBuf::from(other);
                project_set = true;
            }
            _ => return Err(localized_unsupported_args(locale)),
        }
    }

    Ok(opts)
}

fn next_value(iter: &mut std::slice::Iter<'_, OsString>, locale: Locale) -> Result<String, String> {
    iter.next()
        .and_then(|v| v.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| localized_unsupported_args(locale))
}
