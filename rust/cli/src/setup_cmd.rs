//! `vesicle-rust-dev setup` subcommand invoking `vesicle-setup` and handing off
//! into the live TUI when the user selects immediate launch.

use std::{
    ffi::OsString,
    io::{self, IsTerminal, Write},
    process::ExitCode,
};

use vesicle_i18n::{Locale, current_locale};
use vesicle_setup::{SetupRunOptions, run_setup_wizard};
use vesicle_tui::theme::ThemeMode;

use crate::{
    locale::{localized_setup_help, localized_tty_required, localized_unsupported_args},
    tui_cmd::{TuiLaunchOptions, run_with_options},
};

pub fn run(args: &[OsString], locale: Locale) -> ExitCode {
    let mut dark = false;
    let mut light = false;
    let mut dangerously_skip_permissions = false;

    for arg in args {
        match arg.to_str() {
            Some("--help" | "-h") => {
                let _ = io::stdout()
                    .lock()
                    .write_all(localized_setup_help(locale).as_bytes());
                return ExitCode::SUCCESS;
            }
            Some("--dark") => dark = true,
            Some("--light") => light = true,
            Some("--dangerously-skip-permissions") => dangerously_skip_permissions = true,
            _ => {
                let _ = writeln!(io::stderr(), "{}", localized_unsupported_args(locale));
                return ExitCode::from(2);
            }
        }
    }

    if dark && light {
        let _ = writeln!(
            io::stderr(),
            "`--dark` and `--light` are mutually exclusive; pick one."
        );
        return ExitCode::from(2);
    }
    let theme_preference = if dark {
        Some(ThemeMode::Dark)
    } else if light {
        Some(ThemeMode::Light)
    } else {
        None
    };

    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        let _ = writeln!(io::stderr(), "{}", localized_tty_required(locale));
        return ExitCode::FAILURE;
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let _ = writeln!(io::stderr(), "Setup runtime failed: {err}");
            return ExitCode::FAILURE;
        }
    };

    let options = SetupRunOptions {
        locale: Some(locale),
        theme_preference,
        ..SetupRunOptions::default()
    };

    let completion = match runtime.block_on(run_setup_wizard(options, None)) {
        Ok(c) => c,
        Err(err) => {
            let _ = writeln!(io::stderr(), "Setup failed: {err}");
            return ExitCode::FAILURE;
        }
    };
    drop(runtime);

    if completion.launch {
        // One-time handoff into the live TUI targeting the chosen project directory
        // (never persisted to host config).
        let launch_opts = TuiLaunchOptions {
            project_root: completion.project_directory.unwrap_or_else(|| {
                std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
            }),
            theme: theme_preference,
            locale: current_locale(),
            dangerously_skip_permissions,
            ..TuiLaunchOptions::default()
        };
        return run_with_options(launch_opts);
    }

    ExitCode::SUCCESS
}
