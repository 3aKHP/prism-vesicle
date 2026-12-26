use std::env;
use std::ffi::OsString;
use std::io::{self, Write};
use std::process::ExitCode;

use vesicle_config::{
    ConfigError, ConfigView, Dotenv, EnvEdit, ProviderRegistry, add_mcp, add_model, add_provider,
    discover_openai_models, edit_environment, remove_mcp, remove_model, remove_provider,
    set_config, show_config, unset_config, user_directory, validate_configuration,
};
use vesicle_session::InspectError;

mod candidate_recovery;
mod checkpoints;
mod doctor;
mod harness_inventory;
mod harness_lifecycle;
pub mod host_runtime;
pub mod locale;
mod mcp_cmd;
mod migration;
mod process;
mod product_cli;
mod prompt;
mod provider_cmd;
mod quality_cmd;
pub mod runtime_paths;
mod scripted_loop;
mod session;
mod session_compaction;
mod session_inspection;
mod setup_cmd;
mod skills_cmd;
mod stage_cmd;
mod subagent_cmd;
mod tools;
pub mod tui_cmd;
mod workbench;

pub use product_cli::run_product_cli;
pub use runtime_paths::resolve_host_assets_dir;

const VERSION: &str = concat!("vesicle-rust-dev ", env!("CARGO_PKG_VERSION"), "\n");

pub(crate) fn config_dispatch(args: &[OsString]) -> Option<Result<String, ConfigError>> {
    config(args)
}

fn config(args: &[OsString]) -> Option<Result<String, ConfigError>> {
    let edit = match args {
        [action] if action == "path" => {
            return Some(
                user_directory()
                    .map(|directory| format!("{directory}\n"))
                    .map_err(Into::into),
            );
        }
        [action, target] if action == "show" => {
            return Some(show_config(ConfigView::from_target(target.to_str()?)?));
        }
        [action, file, key, values @ ..] if action == "set" && !values.is_empty() => {
            let value = values
                .iter()
                .map(|value| value.to_str())
                .collect::<Option<Vec<_>>>()?
                .join(" ");
            return Some(set_config(file.to_str()?, key.to_str()?, &value).and_then(json_output));
        }
        [action, file, key] if action == "unset" => {
            return Some(unset_config(file.to_str()?, key.to_str()?).and_then(json_output));
        }
        [action, flag, value] if action == "add-provider" && flag == "--json" => {
            return Some(add_provider(value.to_str()?).and_then(json_output));
        }
        [action, provider, flag, value] if action == "add-model" && flag == "--json" => {
            return Some(add_model(provider.to_str()?, value.to_str()?).and_then(json_output));
        }
        [action, flag, value] if action == "add-mcp" && flag == "--json" => {
            return Some(add_mcp(value.to_str()?).and_then(json_output));
        }
        [action, provider] if action == "remove-provider" => {
            return Some(remove_provider(provider.to_str()?).and_then(json_output));
        }
        [action, provider, model] if action == "remove-model" => {
            return Some(remove_model(provider.to_str()?, model.to_str()?).and_then(json_output));
        }
        [action, id] if action == "remove-mcp" => {
            return Some(remove_mcp(id.to_str()?).and_then(json_output));
        }
        [action, provider] if action == "discover-models" => {
            return Some(discover_models(provider.to_str()?));
        }
        [action, key] if action == "env-set-empty" => EnvEdit::SetEmpty(key.to_str()?),
        [action, proxy] if action == "env-set-proxy" => EnvEdit::SetProxy(proxy.to_str()?),
        [action, key] if action == "env-remove" => EnvEdit::Remove(key.to_str()?),
        _ => return None,
    };
    Some(edit_environment(edit).and_then(|result| {
        if !result.restart_required {
            let _ = writeln!(io::stderr(), "{}", result.summary);
        }
        json_output(result)
    }))
}

fn json_output(value: impl serde::Serialize) -> Result<String, ConfigError> {
    serde_json::to_string_pretty(&value)
        .map(|json| format!("{json}\n"))
        .map_err(|_| "config.output_failed".into())
}

fn discover_models(provider: &str) -> Result<String, ConfigError> {
    let registry = ProviderRegistry::load()?;
    let selected = registry.select(Some(provider), None)?;
    if !matches!(
        selected.profile.protocol.as_str(),
        "openai-chat-compatible" | "openai-responses"
    ) {
        return Err("discovery.unsupported_protocol".into());
    }
    let environment = Dotenv::load()?;
    let key = selected
        .credential(&environment)
        .ok_or("discovery.missing_key")?;
    let proxy = environment.explicit_provider_proxy();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "discovery.runtime_failed")?;
    let models = runtime.block_on(discover_openai_models(
        selected.base_url,
        &key,
        proxy.as_deref(),
        selected.profile.auth_method.as_deref(),
    ))?;
    json_output(models)
}

pub fn run_cli() -> ExitCode {
    let raw_args: Vec<_> = env::args_os().skip(1).collect();
    let parsed_locale = match locale::extract_lang_flag(&raw_args) {
        Ok(parsed) => parsed,
        Err(message) => {
            let _ = writeln!(io::stderr(), "{message}");
            return ExitCode::from(2);
        }
    };
    let active_locale = locale::init_startup_locale(parsed_locale.cli_locale);
    let args = parsed_locale.remaining_args;

    if let [command, sub_args @ ..] = args.as_slice()
        && command == "tui"
    {
        return tui_cmd::run(sub_args, active_locale);
    }
    if let [command, sub_args @ ..] = args.as_slice()
        && command == "setup"
    {
        return setup_cmd::run(sub_args, active_locale);
    }
    if matches!(args.as_slice(), [command, action] if command == "config" && action == "validate") {
        return run_validation();
    }
    if matches!(args.as_slice(), [command, subcommand] if command == "debug" && subcommand == "markdown-runtime")
    {
        return run_debug_markdown_runtime();
    }
    if let [command, args @ ..] = args.as_slice()
        && command == "session"
    {
        return run_session(args);
    }
    if let [command, args @ ..] = args.as_slice()
        && command == "skills"
    {
        return skills_cmd::run(args);
    }
    if let [command, args @ ..] = args.as_slice()
        && command == "loop"
    {
        if matches!(args, [help] if help == "--help" || help == "-h") {
            return write_output(scripted_loop::USAGE);
        }
        let mut events = Vec::new();
        let result = scripted_loop::run(args, &mut events);
        return match result {
            Ok(result) => write_output(serde_json::json!({"result": result, "events": events})),
            Err(error) => write_session_error(error, &events),
        };
    }
    if let [command, args @ ..] = args.as_slice()
        && command == "provider"
    {
        if args.is_empty() || matches!(args, [help] if help == "--help" || help == "-h") {
            return write_output(provider_cmd::USAGE);
        }
        return write_session_result(provider_cmd::run(args));
    }
    if let [command, args @ ..] = args.as_slice()
        && command == "mcp"
    {
        if args.is_empty() || matches!(args, [help] if help == "--help" || help == "-h") {
            return write_output(mcp_cmd::USAGE);
        }
        return write_session_result(mcp_cmd::run(args));
    }
    if let [command, args @ ..] = args.as_slice()
        && command == "process"
    {
        if matches!(args, [help] if help == "--help" || help == "-h") {
            return write_output(process::USAGE);
        }
        return write_session_result(process::run(args));
    }
    if let [command, args @ ..] = args.as_slice()
        && command == "agents"
    {
        if matches!(args, [help] if help == "--help" || help == "-h") {
            return write_output(subagent_cmd::USAGE);
        }
        return write_session_result(subagent_cmd::run(args));
    }
    if let [command, args @ ..] = args.as_slice()
        && let Some(command @ ("instructions" | "artifact" | "validate")) = command.to_str()
    {
        if args.iter().any(|arg| arg == "--help" || arg == "-h") {
            return write_output(workbench::USAGE);
        }
        return write_session_result(workbench::run(command, args));
    }
    if let [command, args @ ..] = args.as_slice()
        && command == "quality"
    {
        if args.is_empty() || args.iter().any(|arg| arg == "--help" || arg == "-h") {
            return write_output(quality_cmd::USAGE);
        }
        return write_session_result(quality_cmd::run(args));
    }
    if let [command, args @ ..] = args.as_slice()
        && command == "stage"
    {
        if args.is_empty() || args.iter().any(|arg| arg == "--help" || arg == "-h") {
            return write_output(stage_cmd::USAGE);
        }
        return write_session_result(stage_cmd::run(args));
    }
    let output = match args.as_slice() {
        [] => Ok(locale::localized_help(active_locale)),
        [arg] if arg == "--help" || arg == "-h" => Ok(locale::localized_help(active_locale)),
        [arg] if arg == "--version" || arg == "-V" => Ok(VERSION.to_owned()),
        [command] if command == "doctor" => doctor::run(),
        [command, args @ ..] if command == "prompt" => prompt::run(args),
        [command, args @ ..] if command == "config" => {
            let Some(result) = config(args) else {
                let _ = writeln!(
                    io::stderr(),
                    "{}",
                    locale::localized_config_usage(active_locale)
                );
                return ExitCode::FAILURE;
            };
            result.map_err(|error| InspectError {
                code: error.code,
                line: error.line,
            })
        }
        [command, action, root] if command == "assets" && action == "verify-inventory" => {
            harness_inventory::verify(root, false)
        }
        [command, action, root, flag]
            if command == "assets" && action == "verify-inventory" && flag == "--bundled" =>
        {
            harness_inventory::verify(root, true)
        }
        [command, action, source] if command == "assets" && action == "verify" => {
            harness_lifecycle::verify(source)
        }
        [command, action, source] if command == "assets" && action == "install" => {
            harness_lifecycle::install(source)
        }
        [command, action, reference] if command == "assets" && action == "use" => {
            harness_lifecycle::activate(reference)
        }
        [command, action] if command == "assets" && action == "rollback" => {
            harness_lifecycle::rollback()
        }
        [command, action] if command == "assets" && action == "status" => {
            harness_lifecycle::status()
        }
        [command, action] if command == "assets" && action == "init" => {
            harness_lifecycle::materialize(std::ffi::OsStr::new("assets"), false)
        }
        [command, action, flag]
            if command == "assets" && action == "init" && flag == "--global" =>
        {
            harness_lifecycle::materialize(std::ffi::OsStr::new("assets"), true)
        }
        [command, action, path] if command == "assets" && action == "materialize" => {
            harness_lifecycle::materialize(path, false)
        }
        [command, action, path, flag]
            if command == "assets" && action == "materialize" && flag == "--global" =>
        {
            harness_lifecycle::materialize(path, true)
        }
        [command, action] if command == "tool" && action == "schemas" => {
            Ok(vesicle_tools::schemas().to_owned())
        }
        [command, action, project, tool, flag, args]
            if command == "tool" && action == "exec" && flag == "--json" =>
        {
            tools::exec(project, tool, args, None)
        }
        [
            command,
            action,
            project,
            tool,
            json_flag,
            args,
            session_flag,
            session,
            message_flag,
            message,
        ] if command == "tool"
            && action == "exec"
            && json_flag == "--json"
            && session_flag == "--session"
            && message_flag == "--message-id" =>
        {
            tools::exec(project, tool, args, Some((session, message)))
        }
        [command, path] if command == "inspect-session" => session_inspection::read(path, None),
        [command, path, flag, head]
            if command == "inspect-session"
                && flag == "--head"
                && head.to_str().is_some_and(|head| !head.is_empty()) =>
        {
            session_inspection::read(path, head.to_str())
        }
        [command, project, path] if command == "verify-attachments" => {
            session_inspection::verify(project, path, None)
        }
        [command, project, path, flag, head]
            if command == "verify-attachments"
                && flag == "--head"
                && head.to_str().is_some_and(|head| !head.is_empty()) =>
        {
            session_inspection::verify(project, path, head.to_str())
        }
        [command, source, copy, leaf] if command == "restore-candidate" => {
            candidate_recovery::restore(source, copy, leaf, false)
        }
        [command, source, copy, leaf, stage]
            if command == "restore-candidate" && stage == "--stage-only" =>
        {
            candidate_recovery::restore(source, copy, leaf, true)
        }
        _ => {
            let _ = writeln!(
                io::stderr(),
                "{}",
                locale::localized_unsupported_args(active_locale)
            );
            return ExitCode::from(2);
        }
    };
    let output = match output {
        Ok(output) => output,
        Err(error) => {
            let _ = writeln!(
                io::stderr(),
                "{}",
                serde_json::json!({"error": error.code, "line": error.line})
            );
            return ExitCode::FAILURE;
        }
    };
    match io::stdout().lock().write_all(output.as_bytes()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn run_session(args: &[OsString]) -> ExitCode {
    if matches!(args, [help] if help == "--help" || help == "-h") {
        return write_output(session_compaction::USAGE);
    }
    write_session_result(session::run(args))
}

pub(crate) fn write_output(output: impl std::fmt::Display) -> ExitCode {
    match writeln!(io::stdout().lock(), "{output}") {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

pub(crate) fn write_session_result(
    result: Result<serde_json::Value, vesicle_session::SessionError>,
) -> ExitCode {
    match result {
        Ok(result) => write_output(result),
        Err(error) => write_session_error(error, &[]),
    }
}

fn write_session_error(
    error: vesicle_session::SessionError,
    events: &[vesicle_agent_loop::AgentLoopEvent],
) -> ExitCode {
    let mut diagnostic = serde_json::json!({
        "error": error.code, "line": error.line, "message": error.message
    });
    if let Some(phase) = error.phase {
        diagnostic["phase"] = serde_json::json!(phase);
    }
    if events.iter().any(|event| {
        matches!(
            event,
            vesicle_agent_loop::AgentLoopEvent::CompactCheck { .. }
                | vesicle_agent_loop::AgentLoopEvent::CompactDeferred { .. }
        )
    }) {
        diagnostic["events"] = serde_json::json!(events);
    }
    let _ = writeln!(io::stderr().lock(), "{diagnostic}");
    ExitCode::FAILURE
}

pub(crate) fn run_debug_markdown_runtime() -> ExitCode {
    let diagnostic = vesicle_tui::markdown::markdown_runtime_diagnostic();
    let mut stdout = io::stdout().lock();
    if serde_json::to_writer_pretty(&mut stdout, &diagnostic).is_err()
        || writeln!(stdout).is_err()
        || !diagnostic.ok
    {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

pub(crate) fn run_validation() -> ExitCode {
    let validation = match validate_configuration() {
        Ok(validation) => validation,
        Err(error) => {
            let _ = writeln!(
                io::stderr(),
                "{}",
                serde_json::json!({"error": error.code, "line": error.line})
            );
            return ExitCode::FAILURE;
        }
    };
    let mut stdout = io::stdout().lock();
    if serde_json::to_writer_pretty(&mut stdout, &validation).is_err()
        || writeln!(stdout).is_err()
        || !validation.ok
    {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
