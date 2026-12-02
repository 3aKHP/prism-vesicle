use std::env;
use std::ffi::OsString;
use std::io::{self, Write};
use std::process::ExitCode;

use vesicle_config::{
    ConfigError, ConfigView, Dotenv, EnvEdit, ProviderRegistry, discover_openai_models,
    edit_environment, show_config, user_directory, validate_configuration,
};
use vesicle_session::InspectError;

mod candidate_recovery;
mod doctor;
mod harness_inventory;
mod harness_lifecycle;
mod prompt;
mod session_inspection;

const CONFIG_USAGE: &str = "Usage: vesicle-rust-dev config path | show <providers|env|permissions|mcp|quality|settings|preferences> | validate | env-set-empty KEY | env-set-proxy URL | env-remove KEY";
const HELP: &str = "vesicle-rust-dev — Rust development entry\n\nUsage: vesicle-rust-dev [--help | --version]\n       vesicle-rust-dev config path\n       vesicle-rust-dev config show <providers|env|permissions|mcp|quality|settings|preferences>\n       vesicle-rust-dev config validate\n       vesicle-rust-dev config discover-models PROVIDER\n       vesicle-rust-dev doctor\n       vesicle-rust-dev prompt dump|shape --engine ID\n       vesicle-rust-dev config env-set-empty KEY | env-set-proxy URL | env-remove KEY\n       vesicle-rust-dev assets verify-inventory DIRECTORY [--bundled]\n       vesicle-rust-dev assets verify DIRECTORY | install DIRECTORY | use ID@VERSION\n       vesicle-rust-dev assets status | rollback | init [--global]\n       vesicle-rust-dev assets materialize assets/PATH [--global]\n       vesicle-rust-dev inspect-session FILE [--head UUID]\n       vesicle-rust-dev verify-attachments PROJECT FILE [--head UUID]\n\n       vesicle-rust-dev restore-candidate SOURCE FIXTURE_COPY HEAD [--stage-only]\n\nSession inspection is read-only. Restore applies to a separate candidate fixture copy.\nThis prototype has no interactive or provider runtime yet.\nUse the existing vesicle command for supported workflows.\n";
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
        serde_json::to_string_pretty(&result)
            .map(|json| format!("{json}\n"))
            .map_err(|_| "config.output_failed".into())
    }))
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
    serde_json::to_string_pretty(&models)
        .map(|json| format!("{json}\n"))
        .map_err(|_| "config.output_failed".into())
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if matches!(args.as_slice(), [command, action] if command == "config" && action == "validate") {
        return run_validation();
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
