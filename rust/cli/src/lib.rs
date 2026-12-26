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
mod mcp_cmd;
mod migration;
mod process;
mod prompt;
mod provider_cmd;
mod quality_cmd;
mod scripted_loop;
mod session;
mod session_compaction;
mod session_inspection;
mod skills_cmd;
mod stage_cmd;
mod subagent_cmd;
mod tools;
mod workbench;

const CONFIG_USAGE: &str =
    "Invalid config command or arguments. Use vesicle-rust-dev --help for configuration usage.";
const HELP: &str = "vesicle-rust-dev — Rust development entry\n\nUsage: vesicle-rust-dev [--help | --version]\n       vesicle-rust-dev config path\n       vesicle-rust-dev config show <providers|env|permissions|mcp|quality|settings|preferences>\n       vesicle-rust-dev config validate\n       vesicle-rust-dev config discover-models PROVIDER\n       vesicle-rust-dev doctor\n       vesicle-rust-dev debug markdown-runtime\n       vesicle-rust-dev prompt dump|shape --engine ID\n       vesicle-rust-dev instructions read|update|resolve|init [--help]\n       vesicle-rust-dev artifact list|preview|validate [--help]\n       vesicle-rust-dev validate --validators LIST [--file FILE | --text TEXT]\n       vesicle-rust-dev quality check|benchmark|recover|settle [--help]\n       vesicle-rust-dev stage bootstrap|inspect|list-cards [--help]\n       vesicle-rust-dev config set FILE KEY VALUE | unset FILE KEY\n       vesicle-rust-dev config add-provider --json ENTRY | remove-provider ID\n       vesicle-rust-dev config add-model PROVIDER --json ENTRY | remove-model PROVIDER ID\n       vesicle-rust-dev config add-mcp --json ENTRY | remove-mcp ID\n       vesicle-rust-dev config env-set-empty KEY | env-set-proxy URL | env-remove KEY\n       vesicle-rust-dev assets verify-inventory DIRECTORY [--bundled]\n       vesicle-rust-dev assets verify DIRECTORY | install DIRECTORY | use ID@VERSION\n       vesicle-rust-dev assets status | rollback | init [--global]\n       vesicle-rust-dev assets materialize assets/PATH [--global]\n       vesicle-rust-dev skills --help\n       vesicle-rust-dev loop --help\n       vesicle-rust-dev provider --help\n       vesicle-rust-dev mcp --help\n       vesicle-rust-dev process --help\n       vesicle-rust-dev agents --help\n       vesicle-rust-dev tool schemas\n       vesicle-rust-dev tool exec PROJECT TOOL_NAME --json ARGS [--session SESSION_ID --message-id UUID]\n       vesicle-rust-dev inspect-session FILE [--head UUID]\n       vesicle-rust-dev verify-attachments PROJECT FILE [--head UUID]\n\n       vesicle-rust-dev restore-candidate SOURCE FIXTURE_COPY HEAD [--stage-only]\n\n       vesicle-rust-dev session --help\n       vesicle-rust-dev session list PROJECT [--include-subagents]\n       vesicle-rust-dev session snapshot PROJECT SESSION_ID [--head UUID] [--synthesize-dangling] [--materialize-images]\n       vesicle-rust-dev session candidate-tree PROJECT SESSION_ID\n       vesicle-rust-dev session rewind-points PROJECT SESSION_ID [--head UUID]\n       vesicle-rust-dev session rewind PROJECT SESSION_ID MESSAGE_ID --mode <conversation|code|both> [--head UUID]\n       vesicle-rust-dev session candidate-preview|candidate-switch PROJECT SESSION_ID TARGET_LEAF\n       vesicle-rust-dev session fork-baseline PROJECT SESSION_ID FORK_POINT_UUID\n       vesicle-rust-dev session init-checkpoint|taint-checkpoint PROJECT SESSION_ID MESSAGE_ID\n       vesicle-rust-dev session append PROJECT SESSION_ID --json RECORD [--parent UUID | --expected-head UUID]\n       vesicle-rust-dev session migrate-preflight PROJECT SESSION_ID\n       vesicle-rust-dev session migrate PROJECT SESSION_ID [--confirm] [--expected-head UUID] [--fault-after-archive]\n       vesicle-rust-dev session migrate-rollback PROJECT SESSION_ID ARCHIVE_PATH [--protect-path REL_PATH]...\n\nSession inspection is read-only. Restore applies to a separate candidate fixture copy.\nBy default, the scripted loop uses offline provider and shell fixtures.\nUse the existing vesicle command for supported workflows.\n";
const VERSION: &str = concat!("vesicle-rust-dev ", env!("CARGO_PKG_VERSION"), "\n");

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
    let args: Vec<_> = env::args_os().skip(1).collect();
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
        [] => Ok(HELP.to_owned()),
        [arg] if arg == "--help" || arg == "-h" => Ok(HELP.to_owned()),
        [arg] if arg == "--version" || arg == "-V" => Ok(VERSION.to_owned()),
        [command] if command == "doctor" => doctor::run(),
        [command, args @ ..] if command == "prompt" => prompt::run(args),
        [command, args @ ..] if command == "config" => {
            let Some(result) = config(args) else {
                let _ = writeln!(io::stderr(), "{CONFIG_USAGE}");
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
                "Unsupported arguments. Use --help for available commands."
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

fn write_output(output: impl std::fmt::Display) -> ExitCode {
    match writeln!(io::stdout().lock(), "{output}") {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn write_session_result(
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

fn run_debug_markdown_runtime() -> ExitCode {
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

fn run_validation() -> ExitCode {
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
