//! User-facing `prism-vesicle` (`vesicle`) production CLI entry point.
//!
//! Owns top-level startup argument parsing, bare / explicit project-path TUI
//! launch validation, bilingual help, and clean user-facing error presentation
//! while delegating all domain work to the shared Rust CLI handlers.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use vesicle_i18n::{Locale, MessageKey, t_for};
use vesicle_session::InspectError;
use vesicle_tui::theme::ThemeMode;

use crate::{
    doctor, harness_inventory, harness_lifecycle, locale, mcp_cmd, process, prompt, quality_cmd,
    runtime_paths, session, session_compaction, setup_cmd, skills_cmd, stage_cmd, subagent_cmd,
    tui_cmd::{self, TuiLaunchOptions},
    workbench,
};

const PRODUCT_VERSION: &str = concat!(env!("VESICLE_PRODUCT_VERSION"), "\n");

const ASSETS_USAGE: &str = "Usage:
  vesicle assets status [--json]
  vesicle assets verify <extracted-pack-directory>
  vesicle assets verify-inventory <directory> [--bundled]
  vesicle assets install <extracted-pack-directory>
  vesicle assets use <pack-id>@<version>
  vesicle assets rollback
  vesicle assets init [--global]
  vesicle assets materialize <assets/path> [--global]";

const DEBUG_USAGE: &str = "Usage:
  vesicle debug markdown-runtime
  vesicle debug tui-bootstrap";

const DOCTOR_USAGE: &str = "Usage:
  vesicle doctor [--json]";

const PROMPT_USAGE: &str = "Usage: vesicle prompt dump|shape --engine <id>
Engines: etl, runtime, evaluate, weaver, weaver-orch, dyad, stage";

const CONFIG_USAGE: &str = "Usage:
  vesicle config path
  vesicle config show <providers|env|permissions|mcp|quality|settings|preferences>
  vesicle config validate
  vesicle config discover-models <provider>
  vesicle config set <file> <key> <value>
  vesicle config unset <file> <key>
  vesicle config add-provider --json <entry> | remove-provider <id>
  vesicle config add-model <provider> --json <entry> | remove-model <provider> <id>
  vesicle config add-mcp --json <entry> | remove-mcp <id>
  vesicle config env-set-empty <key> | env-set-proxy <url> | env-remove <key>";

#[derive(Default)]
struct LaunchFlags {
    engine: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    resume_session_id: Option<String>,
    open_resume_picker: bool,
    dark: bool,
    light: bool,
    dangerously_skip_permissions: bool,
}

impl LaunchFlags {
    fn validate_theme(&self) -> Result<Option<ThemeMode>, String> {
        if self.dark && self.light {
            return Err("`--dark` and `--light` are mutually exclusive; pick one.".to_owned());
        }
        Ok(if self.dark {
            Some(ThemeMode::Dark)
        } else if self.light {
            Some(ThemeMode::Light)
        } else {
            None
        })
    }

    fn has_any(&self) -> bool {
        self.engine.is_some()
            || self.provider.is_some()
            || self.model.is_some()
            || self.resume_session_id.is_some()
            || self.open_resume_picker
            || self.dark
            || self.light
            || self.dangerously_skip_permissions
    }
}

enum Invocation {
    Version,
    Help,
    Launch {
        project_path: Option<OsString>,
        flags: LaunchFlags,
    },
    Command {
        name: String,
        args: Vec<OsString>,
        flags: LaunchFlags,
    },
}

const KNOWN_COMMANDS: &[&str] = &[
    "setup",
    "tui",
    "launch",
    "dev",
    "doctor",
    "assets",
    "skills",
    "debug",
    "prompt",
    "config",
    "instructions",
    "artifact",
    "validate",
    "quality",
    "stage",
    "agents",
    "mcp",
    "session",
    "process",
];

fn is_known_command(token: &str) -> bool {
    KNOWN_COMMANDS.contains(&token)
}

/// Entry point for the production `prism-vesicle` (`vesicle`) binary.
pub fn run_product_cli() -> ExitCode {
    let raw_args: Vec<OsString> = env::args_os().skip(1).collect();
    let default_locale = locale::init_startup_locale(None);

    let (cli_locale, invocation) = match parse_invocation(&raw_args, default_locale) {
        Ok(parsed) => parsed,
        Err((message, code)) => {
            let _ = writeln!(io::stderr(), "{message}");
            return code;
        }
    };

    let active_locale = locale::init_startup_locale(cli_locale);

    match invocation {
        Invocation::Version => write_stdout_bytes(PRODUCT_VERSION.as_bytes()),
        Invocation::Help => {
            write_stdout_bytes(locale::localized_product_help(active_locale).as_bytes())
        }
        Invocation::Launch {
            project_path,
            flags,
        } => launch_tui(project_path.as_deref(), flags, active_locale),
        Invocation::Command { name, args, flags } => {
            dispatch_command(&name, &args, flags, active_locale)
        }
    }
}

fn parse_invocation(
    raw_args: &[OsString],
    fallback_locale: Locale,
) -> Result<(Option<Locale>, Invocation), (String, ExitCode)> {
    let mut cli_locale: Option<Locale> = None;
    let mut version = false;
    let mut help = false;
    let mut flags = LaunchFlags::default();
    let mut i = 0;

    // Scan top-level flags before the first positional or `--` terminator.
    while i < raw_args.len() {
        let Some(token) = raw_args[i].to_str() else {
            break;
        };
        if token == "--" {
            if version || help {
                return Err((terminal_action_error(version), ExitCode::from(2)));
            }
            flags.validate_theme().map_err(|m| (m, ExitCode::from(2)))?;
            let after = &raw_args[i + 1..];
            if after.len() > 1 {
                return Err((
                    "Usage: vesicle [flags] -- [project-directory]".to_owned(),
                    ExitCode::from(2),
                ));
            }
            return Ok((
                cli_locale,
                Invocation::Launch {
                    project_path: after.first().cloned(),
                    flags,
                },
            ));
        }

        if let Some(consumed) = parse_lang_option(raw_args, i, &mut cli_locale, fallback_locale)? {
            i += consumed;
            continue;
        }

        match token {
            "--version" => {
                version = true;
                i += 1;
            }
            "--help" => {
                help = true;
                i += 1;
            }
            "--dark" => {
                flags.dark = true;
                i += 1;
            }
            "--light" => {
                flags.light = true;
                i += 1;
            }
            "--dangerously-skip-permissions" => {
                flags.dangerously_skip_permissions = true;
                i += 1;
            }
            "--resume" => {
                flags.open_resume_picker = true;
                i += 1;
            }
            "--engine" | "--provider" | "--model" => {
                i += parse_launch_value_option(raw_args, i, &mut flags)?;
            }
            t if t.starts_with("--engine=")
                || t.starts_with("--provider=")
                || t.starts_with("--model=")
                || t.starts_with("--resume=") =>
            {
                parse_launch_equals_option(t, &mut flags)?;
                i += 1;
            }
            t if t.starts_with("--") => {
                return Err((format!("Unknown option: {t}"), ExitCode::from(2)));
            }
            t if t.len() > 1 && t.starts_with('-') => {
                for ch in t[1..].chars() {
                    match ch {
                        'v' | 'V' => version = true,
                        'h' => help = true,
                        'r' => flags.open_resume_picker = true,
                        other => {
                            return Err((format!("Unknown option: -{other}"), ExitCode::from(2)));
                        }
                    }
                }
                i += 1;
            }
            _ => break,
        }
    }

    if version || help {
        if flags.has_any() || i < raw_args.len() {
            return Err((terminal_action_error(version), ExitCode::from(2)));
        }
        return Ok((
            cli_locale,
            if version {
                Invocation::Version
            } else {
                Invocation::Help
            },
        ));
    }

    if let Some(first) = raw_args.get(i).and_then(|arg| arg.to_str())
        && is_known_command(first)
    {
        let mut sub_args = raw_args[i + 1..].to_vec();
        if matches!(first, "setup" | "tui" | "launch" | "dev") {
            sub_args = extract_subcommand_lang(&sub_args, &mut cli_locale, fallback_locale)?;
        }
        return Ok((
            cli_locale,
            Invocation::Command {
                name: first.to_owned(),
                args: sub_args,
                flags,
            },
        ));
    }

    // Bare or project-directory launch: collect optional single positional and trailing launch flags.
    let mut project_path: Option<OsString> = None;
    let mut extra_positionals: Vec<OsString> = Vec::new();
    while i < raw_args.len() {
        let Some(token) = raw_args[i].to_str() else {
            if project_path.is_none() {
                project_path = Some(raw_args[i].clone());
            } else {
                extra_positionals.push(raw_args[i].clone());
            }
            i += 1;
            continue;
        };
        if token == "--" {
            let after = &raw_args[i + 1..];
            if project_path.is_some() || after.len() > 1 {
                return Err((
                    "Usage: vesicle [flags] -- [project-directory]".to_owned(),
                    ExitCode::from(2),
                ));
            }
            project_path = after.first().cloned();
            break;
        }
        if let Some(consumed) = parse_lang_option(raw_args, i, &mut cli_locale, fallback_locale)? {
            i += consumed;
            continue;
        }
        match token {
            "--dark" => {
                flags.dark = true;
                i += 1;
            }
            "--light" => {
                flags.light = true;
                i += 1;
            }
            "--dangerously-skip-permissions" => {
                flags.dangerously_skip_permissions = true;
                i += 1;
            }
            "--resume" => {
                flags.open_resume_picker = true;
                i += 1;
            }
            "--engine" | "--provider" | "--model" => {
                i += parse_launch_value_option(raw_args, i, &mut flags)?;
            }
            t if t.starts_with("--engine=")
                || t.starts_with("--provider=")
                || t.starts_with("--model=")
                || t.starts_with("--resume=") =>
            {
                parse_launch_equals_option(t, &mut flags)?;
                i += 1;
            }
            t if t.starts_with("--") => {
                return Err((format!("Unknown option: {t}"), ExitCode::from(2)));
            }
            t if t.len() > 1 && t.starts_with('-') => {
                for ch in t[1..].chars() {
                    if ch == 'r' {
                        flags.open_resume_picker = true;
                    } else {
                        return Err((format!("Unknown option: -{ch}"), ExitCode::from(2)));
                    }
                }
                i += 1;
            }
            _ => {
                if project_path.is_none() {
                    project_path = Some(raw_args[i].clone());
                } else {
                    extra_positionals.push(raw_args[i].clone());
                }
                i += 1;
            }
        }
    }

    flags.validate_theme().map_err(|m| (m, ExitCode::from(2)))?;
    if !extra_positionals.is_empty() {
        let first = project_path
            .as_deref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        return Err((
            format!("Unknown command or project directory: {first}"),
            ExitCode::from(2),
        ));
    }

    Ok((
        cli_locale,
        Invocation::Launch {
            project_path,
            flags,
        },
    ))
}

fn parse_lang_option(
    args: &[OsString],
    index: usize,
    cli_locale: &mut Option<Locale>,
    fallback_locale: Locale,
) -> Result<Option<usize>, (String, ExitCode)> {
    let Some(token) = args[index].to_str() else {
        return Ok(None);
    };
    let error_locale = cli_locale.unwrap_or(fallback_locale);
    if token == "--lang" {
        let val = args
            .get(index + 1)
            .and_then(|v| v.to_str())
            .unwrap_or_default();
        let parsed = Locale::parse(val).ok_or_else(|| {
            (
                t_for(
                    error_locale,
                    MessageKey::ErrorConfigInvalidLanguage,
                    &[("value", val.into())],
                ),
                ExitCode::from(2),
            )
        })?;
        *cli_locale = Some(parsed);
        return Ok(Some(2));
    }
    if let Some(val) = token.strip_prefix("--lang=") {
        let parsed = Locale::parse(val).ok_or_else(|| {
            (
                t_for(
                    error_locale,
                    MessageKey::ErrorConfigInvalidLanguage,
                    &[("value", val.into())],
                ),
                ExitCode::from(2),
            )
        })?;
        *cli_locale = Some(parsed);
        return Ok(Some(1));
    }
    Ok(None)
}

fn extract_subcommand_lang(
    args: &[OsString],
    cli_locale: &mut Option<Locale>,
    fallback_locale: Locale,
) -> Result<Vec<OsString>, (String, ExitCode)> {
    let mut filtered = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--" {
            filtered.extend_from_slice(&args[i..]);
            break;
        }
        if let Some(consumed) = parse_lang_option(args, i, cli_locale, fallback_locale)? {
            i += consumed;
            continue;
        }
        filtered.push(args[i].clone());
        i += 1;
    }
    Ok(filtered)
}

fn parse_launch_value_option(
    args: &[OsString],
    index: usize,
    flags: &mut LaunchFlags,
) -> Result<usize, (String, ExitCode)> {
    let flag = args[index].to_str().unwrap_or("");
    let val = args
        .get(index + 1)
        .and_then(|v| v.to_str())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| (format!("{flag} requires a value."), ExitCode::from(2)))?;
    match flag {
        "--engine" => flags.engine = Some(val.to_owned()),
        "--provider" => flags.provider = Some(val.to_owned()),
        "--model" => flags.model = Some(val.to_owned()),
        _ => {}
    }
    Ok(2)
}

fn parse_launch_equals_option(
    token: &str,
    flags: &mut LaunchFlags,
) -> Result<(), (String, ExitCode)> {
    let (flag, val) = token
        .split_once('=')
        .ok_or_else(|| (format!("Unknown option: {token}"), ExitCode::from(2)))?;
    if val.is_empty() {
        return Err((format!("{flag} requires a value."), ExitCode::from(2)));
    }
    match flag {
        "--engine" => flags.engine = Some(val.to_owned()),
        "--provider" => flags.provider = Some(val.to_owned()),
        "--model" => flags.model = Some(val.to_owned()),
        "--resume" => {
            flags.resume_session_id = Some(val.to_owned());
        }
        _ => return Err((format!("Unknown option: {token}"), ExitCode::from(2))),
    }
    Ok(())
}

fn terminal_action_error(version: bool) -> String {
    if version {
        "`vesicle --version` takes no other arguments".to_owned()
    } else {
        "`vesicle --help` takes no other arguments".to_owned()
    }
}

fn launch_tui(explicit_project: Option<&OsStr>, flags: LaunchFlags, locale: Locale) -> ExitCode {
    let theme = match flags.validate_theme() {
        Ok(theme) => theme,
        Err(message) => {
            let _ = writeln!(io::stderr(), "{message}");
            return ExitCode::from(2);
        }
    };

    let project_root = match explicit_project {
        Some(raw) => match validate_project_directory(raw) {
            Ok(path) => path,
            Err(message) => {
                let _ = writeln!(io::stderr(), "{message}");
                return ExitCode::FAILURE;
            }
        },
        None => match env::current_dir() {
            Ok(dir) => dir,
            Err(err) => {
                let _ = writeln!(io::stderr(), "Cannot determine working directory: {err}");
                return ExitCode::FAILURE;
            }
        },
    };

    let open_resume_picker = flags.open_resume_picker && flags.resume_session_id.is_none();
    let opts = TuiLaunchOptions {
        project_root,
        engine: flags.engine.unwrap_or_else(|| "etl".to_owned()),
        provider: flags.provider,
        model: flags.model,
        resume_session_id: flags.resume_session_id,
        open_resume_picker,
        theme,
        locale,
        dangerously_skip_permissions: flags.dangerously_skip_permissions,
    };

    tui_cmd::run_with_options(opts)
}

fn validate_project_directory(input: &OsStr) -> Result<PathBuf, String> {
    if input.is_empty() {
        return Err("Project directory is required.".to_owned());
    }
    let cwd =
        env::current_dir().map_err(|err| format!("Cannot determine working directory: {err}"))?;
    let candidate = Path::new(input);
    let target = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        cwd.join(candidate)
    };
    let metadata = fs::metadata(&target).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            format!("Project directory does not exist: {}", target.display())
        } else {
            format!(
                "Cannot access project directory {}: {err}",
                target.display()
            )
        }
    })?;
    if !metadata.is_dir() {
        return Err(format!(
            "Project path is not a directory: {}",
            target.display()
        ));
    }
    Ok(target)
}

fn dispatch_command(
    name: &str,
    args: &[OsString],
    top_flags: LaunchFlags,
    locale: Locale,
) -> ExitCode {
    if !matches!(name, "tui" | "launch" | "dev") {
        if top_flags.open_resume_picker || top_flags.resume_session_id.is_some() {
            let _ = writeln!(
                io::stderr(),
                "`--resume`/`-r` only applies to launching the TUI."
            );
            return ExitCode::from(2);
        }
        if top_flags.engine.is_some() || top_flags.provider.is_some() || top_flags.model.is_some() {
            let _ = writeln!(
                io::stderr(),
                "`--engine`, `--provider`, and `--model` apply only to launching the TUI."
            );
            return ExitCode::from(2);
        }
        if name != "setup" && (top_flags.dark || top_flags.light) {
            let _ = writeln!(
                io::stderr(),
                "`--dark`/`--light` apply only to launching the TUI or Guided Setup; `{name}` does not open a themed interactive UI."
            );
            return ExitCode::from(2);
        }
    }

    match name {
        "setup" => {
            if args.iter().any(|arg| arg == "--help" || arg == "-h") {
                return write_stdout_bytes(locale::localized_product_setup_help(locale).as_bytes());
            }
            let mut forwarded = Vec::with_capacity(args.len() + 3);
            if top_flags.dark {
                forwarded.push(OsString::from("--dark"));
            }
            if top_flags.light {
                forwarded.push(OsString::from("--light"));
            }
            if top_flags.dangerously_skip_permissions {
                forwarded.push(OsString::from("--dangerously-skip-permissions"));
            }
            forwarded.extend(args.iter().cloned());
            setup_cmd::run(&forwarded, locale)
        }
        "tui" | "launch" | "dev" => run_tui_subcommand(args, top_flags, locale),
        "doctor" => run_doctor_product(args),
        "assets" => run_assets_product(args),
        "skills" => skills_cmd::run_for_product(args),
        "debug" => run_debug_product(args),
        "prompt" => run_prompt_product(args),
        "config" => run_config_product(args, locale),
        "instructions" | "artifact" | "validate" => {
            if args.iter().any(|arg| arg == "--help" || arg == "-h") {
                return crate::write_output(product_usage(workbench::USAGE));
            }
            crate::write_session_result(workbench::run(name, args))
        }
        "quality" => {
            if args.is_empty() || args.iter().any(|arg| arg == "--help" || arg == "-h") {
                return crate::write_output(product_usage(quality_cmd::USAGE));
            }
            crate::write_session_result(quality_cmd::run(args))
        }
        "stage" => {
            if args.is_empty() || args.iter().any(|arg| arg == "--help" || arg == "-h") {
                return crate::write_output(product_usage(stage_cmd::USAGE));
            }
            crate::write_session_result(stage_cmd::run(args))
        }
        "agents" => {
            if args.is_empty() || args.iter().any(|arg| arg == "--help" || arg == "-h") {
                return crate::write_output(product_usage(subagent_cmd::USAGE));
            }
            crate::write_session_result(subagent_cmd::run(args))
        }
        "mcp" => {
            if args.is_empty() || args.iter().any(|arg| arg == "--help" || arg == "-h") {
                return crate::write_output(product_usage(mcp_cmd::USAGE));
            }
            crate::write_session_result(mcp_cmd::run(args))
        }
        "session" => {
            if args.is_empty() || matches!(args, [help] if help == "--help" || help == "-h") {
                return crate::write_output(product_usage(session_compaction::USAGE));
            }
            crate::write_session_result(session::run(args))
        }
        "process" => {
            if args.is_empty() || matches!(args, [help] if help == "--help" || help == "-h") {
                return crate::write_output(product_usage(process::USAGE));
            }
            crate::write_session_result(process::run(args))
        }
        _ => {
            let _ = writeln!(io::stderr(), "Unknown command: {name}");
            ExitCode::from(2)
        }
    }
}

fn run_tui_subcommand(args: &[OsString], mut flags: LaunchFlags, locale: Locale) -> ExitCode {
    let mut project_path: Option<OsString> = None;
    let mut i = 0;
    while i < args.len() {
        let Some(token) = args[i].to_str() else {
            if project_path.is_none() {
                project_path = Some(args[i].clone());
                i += 1;
                continue;
            }
            let _ = writeln!(
                io::stderr(),
                "{}",
                locale::localized_product_tui_help(locale)
            );
            return ExitCode::from(2);
        };
        if token == "--help" || token == "-h" {
            return write_stdout_bytes(locale::localized_product_tui_help(locale).as_bytes());
        }
        if token == "--" {
            let after = &args[i + 1..];
            if project_path.is_some() || after.len() > 1 {
                let _ = writeln!(
                    io::stderr(),
                    "Usage: vesicle tui [flags] -- [project-directory]"
                );
                return ExitCode::from(2);
            }
            project_path = after.first().cloned();
            break;
        }
        match token {
            "--dark" => {
                flags.dark = true;
                i += 1;
            }
            "--light" => {
                flags.light = true;
                i += 1;
            }
            "--dangerously-skip-permissions" => {
                flags.dangerously_skip_permissions = true;
                i += 1;
            }
            "--resume" | "-r" => {
                flags.open_resume_picker = true;
                i += 1;
            }
            "--engine" | "--provider" | "--model" => {
                match parse_launch_value_option(args, i, &mut flags) {
                    Ok(consumed) => i += consumed,
                    Err((msg, code)) => {
                        let _ = writeln!(io::stderr(), "{msg}");
                        return code;
                    }
                }
            }
            t if t.starts_with("--engine=")
                || t.starts_with("--provider=")
                || t.starts_with("--model=")
                || t.starts_with("--resume=") =>
            {
                if let Err((msg, code)) = parse_launch_equals_option(t, &mut flags) {
                    let _ = writeln!(io::stderr(), "{msg}");
                    return code;
                }
                i += 1;
            }
            t if t.starts_with('-') => {
                let _ = writeln!(io::stderr(), "Unknown option: {t}");
                return ExitCode::from(2);
            }
            _ => {
                if project_path.is_none() {
                    project_path = Some(args[i].clone());
                    i += 1;
                } else {
                    let _ = writeln!(io::stderr(), "Unexpected argument: {token}");
                    return ExitCode::from(2);
                }
            }
        }
    }
    launch_tui(project_path.as_deref(), flags, locale)
}

fn run_doctor_product(args: &[OsString]) -> ExitCode {
    match args {
        [] => write_inspect_result(doctor::run(), false),
        [flag] if flag == "--json" => write_inspect_result(doctor::run_json(), true),
        [flag] if flag == "--help" || flag == "-h" => {
            write_stdout_bytes(format!("{DOCTOR_USAGE}\n").as_bytes())
        }
        [other, ..] => {
            let text = other.to_string_lossy();
            if text.starts_with('-') {
                let _ = writeln!(io::stderr(), "Unknown option: {text}");
            } else {
                let _ = writeln!(io::stderr(), "{DOCTOR_USAGE}");
            }
            ExitCode::from(2)
        }
    }
}

fn run_assets_product(args: &[OsString]) -> ExitCode {
    match args {
        [] => {
            let _ = writeln!(io::stderr(), "{ASSETS_USAGE}");
            ExitCode::from(2)
        }
        [flag] if flag == "--help" || flag == "-h" => {
            write_stdout_bytes(format!("{ASSETS_USAGE}\n").as_bytes())
        }
        [action] if action == "status" => write_inspect_result(harness_lifecycle::status(), false),
        [action, flag] if action == "status" && flag == "--json" => {
            write_inspect_result(harness_lifecycle::status_json(), true)
        }
        [action, root] if action == "verify-inventory" => {
            write_inspect_result(harness_inventory::verify(root, false), true)
        }
        [action, root, flag] if action == "verify-inventory" && flag == "--bundled" => {
            write_inspect_result(harness_inventory::verify(root, true), true)
        }
        [action, source] if action == "verify" => {
            write_inspect_result(harness_lifecycle::verify(source), false)
        }
        [action, source] if action == "install" => {
            write_inspect_result(harness_lifecycle::install(source), false)
        }
        [action, reference] if action == "use" => {
            write_inspect_result(harness_lifecycle::activate(reference), false)
        }
        [action] if action == "rollback" => {
            write_inspect_result(harness_lifecycle::rollback(), false)
        }
        [action] if action == "init" => write_inspect_result(
            harness_lifecycle::materialize(OsStr::new("assets"), false),
            false,
        ),
        [action, flag] if action == "init" && flag == "--global" => write_inspect_result(
            harness_lifecycle::materialize(OsStr::new("assets"), true),
            false,
        ),
        [action, path] if action == "materialize" => {
            write_inspect_result(harness_lifecycle::materialize(path, false), false)
        }
        [action, path, flag] if action == "materialize" && flag == "--global" => {
            write_inspect_result(harness_lifecycle::materialize(path, true), false)
        }
        _ => {
            let _ = writeln!(io::stderr(), "{ASSETS_USAGE}");
            ExitCode::from(2)
        }
    }
}

fn run_debug_product(args: &[OsString]) -> ExitCode {
    match args {
        [flag] if flag == "--help" || flag == "-h" => {
            write_stdout_bytes(format!("{DEBUG_USAGE}\n").as_bytes())
        }
        [sub] if sub == "markdown-runtime" => crate::run_debug_markdown_runtime(),
        [sub] if sub == "tui-bootstrap" => {
            let markdown = vesicle_tui::markdown::markdown_runtime_diagnostic();
            let bundle_ok = vesicle_harness::bundled_root()
                .ok()
                .filter(|root| {
                    vesicle_harness::verify_pack(root, vesicle_harness::Layout::Bundled).is_ok()
                        && runtime_paths::resolve_host_assets_dir(root).is_dir()
                })
                .is_some();
            let ok = markdown.ok && bundle_ok;
            let payload = serde_json::json!({
                "ok": ok,
                "engine": "ratatui-crossterm",
                "markdown": markdown.ok,
                "bundle": bundle_ok,
            });
            let _ = writeln!(io::stdout().lock(), "{payload}");
            if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        _ => {
            let _ = writeln!(io::stderr(), "{DEBUG_USAGE}");
            ExitCode::from(2)
        }
    }
}

fn run_prompt_product(args: &[OsString]) -> ExitCode {
    if args.is_empty() {
        let _ = writeln!(io::stderr(), "{PROMPT_USAGE}");
        return ExitCode::from(2);
    }
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return write_stdout_bytes(format!("{PROMPT_USAGE}\n").as_bytes());
    }
    write_inspect_result(prompt::run(args), false)
}

fn run_config_product(args: &[OsString], locale: Locale) -> ExitCode {
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        return write_stdout_bytes(format!("{CONFIG_USAGE}\n").as_bytes());
    }
    if matches!(args, [action] if action == "validate") {
        return crate::run_validation();
    }
    let Some(result) = crate::config_dispatch(args) else {
        let _ = writeln!(io::stderr(), "{}", locale::localized_config_usage(locale));
        return ExitCode::from(2);
    };
    match result {
        Ok(output) => write_stdout_bytes(output.as_bytes()),
        Err(error) => {
            let _ = writeln!(
                io::stderr(),
                "{}",
                format_user_error(&InspectError {
                    code: error.code,
                    line: error.line,
                })
            );
            ExitCode::FAILURE
        }
    }
}

fn product_usage(raw: &str) -> String {
    raw.replace("vesicle-rust-dev", "vesicle")
}

fn write_inspect_result(result: Result<String, InspectError>, json_errors: bool) -> ExitCode {
    match result {
        Ok(output) => write_stdout_bytes(output.as_bytes()),
        Err(error) => {
            if json_errors {
                let _ = writeln!(
                    io::stderr(),
                    "{}",
                    serde_json::json!({"error": error.code, "line": error.line})
                );
            } else {
                let _ = writeln!(io::stderr(), "{}", format_user_error(&error));
            }
            ExitCode::FAILURE
        }
    }
}

fn format_user_error(error: &InspectError) -> String {
    match error.code {
        "harness.bundle_unavailable" => {
            "Bundled Harness assets or harness-manifest.json could not be found.".to_owned()
        }
        "harness.missing_manifest" => "Harness manifest file is missing.".to_owned(),
        "harness.invalid_manifest"
        | "harness.invalid_manifest_binding"
        | "harness.invalid_quality_binding"
        | "harness.invalid_asset_inventory" => {
            format!("Harness manifest is invalid ({}).", error.code)
        }
        "harness.asset_hash_mismatch" => {
            "Harness manifest verification failed: an asset hash does not match the manifest."
                .to_owned()
        }
        "harness.missing_assets" => {
            "Harness manifest verification failed: one or more declared assets are missing."
                .to_owned()
        }
        "harness.unlisted_assets" => {
            "Harness manifest verification failed: unexpected unlisted files found in asset root."
                .to_owned()
        }
        "harness.override_exists" => {
            "Refusing to overwrite an existing asset override.".to_owned()
        }
        "harness.already_installed" => "Harness pack is already installed.".to_owned(),
        "harness.no_active_pack" => {
            "No managed Harness pack is active for this project.".to_owned()
        }
        "harness.invalid_pack_reference" => {
            "Harness reference must use <pack-id>@<version>.".to_owned()
        }
        "prompt.engine_required" => "Missing required --engine <id> argument.".to_owned(),
        "prompt.unknown_engine" => {
            "Unknown Engine id. Expected one of: etl, runtime, evaluate, weaver, weaver-orch, dyad, stage."
                .to_owned()
        }
        "prompt.invalid_arguments" => PROMPT_USAGE.to_owned(),
        code if code.starts_with("harness.") => {
            format!("Harness manifest/asset verification failed ({code}).")
        }
        code => match error.line {
            Some(line) => format!("Command failed ({code}, line {line})."),
            None => format!("Command failed ({code})."),
        },
    }
}

fn write_stdout_bytes(bytes: &[u8]) -> ExitCode {
    match io::stdout().lock().write_all(bytes) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
