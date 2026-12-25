use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};
use vesicle_config::user_directory;
use vesicle_harness::bundled_root;
use vesicle_permissions::PermissionMode;
use vesicle_session::SessionError;
use vesicle_stage::{
    StartStageSessionOptions, inspect_stage_session, list_stage_card_paths, start_stage_session,
};

pub const USAGE: &str = "Usage: vesicle-rust-dev stage bootstrap --character PATH --scenario PATH [--project DIR] [--provider ID] [--model ID] [--permission-mode MODE] [--session ID]\n       vesicle-rust-dev stage inspect --session SESSION_ID [--project DIR]\n       vesicle-rust-dev stage list-cards [--project DIR]\n";

pub fn run(args: &[OsString]) -> Result<Value, SessionError> {
    let Some((action, rest)) = args.split_first() else {
        return Err(err(
            "stage.invalid_arguments",
            "Missing stage subcommand (bootstrap | inspect | list-cards).",
        ));
    };
    match action.to_str() {
        Some("bootstrap") => run_bootstrap(rest),
        Some("inspect") => run_inspect(rest),
        Some("list-cards") => run_list_cards(rest),
        _ => Err(err(
            "stage.invalid_arguments",
            "Unknown stage subcommand. Expected bootstrap, inspect, or list-cards.",
        )),
    }
}

fn run_bootstrap(args: &[OsString]) -> Result<Value, SessionError> {
    let mut character: Option<String> = None;
    let mut scenario: Option<String> = None;
    let mut project: Option<PathBuf> = None;
    let mut provider = "openai-chat-compatible".to_owned();
    let mut provider_id = "default".to_owned();
    let mut model = "default-model".to_owned();
    let mut permission_mode = PermissionMode::Momentum;
    let mut session_id: Option<String> = None;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("--character") => character = Some(next_str(&mut iter, "--character")?),
            Some("--scenario") => scenario = Some(next_str(&mut iter, "--scenario")?),
            Some("--project") => project = Some(PathBuf::from(next_str(&mut iter, "--project")?)),
            Some("--provider") => {
                let value = next_str(&mut iter, "--provider")?;
                provider_id = value.clone();
                provider = value;
            }
            Some("--model") => model = next_str(&mut iter, "--model")?,
            Some("--permission-mode") => {
                let raw = next_str(&mut iter, "--permission-mode")?;
                permission_mode = parse_permission_mode(&raw)?;
            }
            Some("--session") => session_id = Some(next_str(&mut iter, "--session")?),
            _ => {
                return Err(err(
                    "stage.invalid_arguments",
                    "Unexpected argument for stage bootstrap.",
                ));
            }
        }
    }

    let character_path =
        character.ok_or_else(|| err("stage.missing_flag", "Missing --character."))?;
    let scenario_path = scenario.ok_or_else(|| err("stage.missing_flag", "Missing --scenario."))?;
    let project_dir = resolve_project(project)?;
    let user_dir =
        user_directory().map_err(|code| err(code, "User config directory unavailable."))?;
    let bundle_dir = resolve_bundle_root(&project_dir)?;

    let started = start_stage_session(&StartStageSessionOptions {
        root_dir: &project_dir,
        user_config_dir: Path::new(&user_dir),
        bundle_root: &bundle_dir,
        character_path: &character_path,
        scenario_path: &scenario_path,
        provider: &provider,
        provider_id: &provider_id,
        model: &model,
        permission_mode,
        reasoning_tier: None,
        session_id: session_id.as_deref(),
    })
    .map_err(|e| err(e.code, e.message))?;

    serde_json::to_value(&started).map_err(|e| err("stage.serialize_failed", e.to_string()))
}

fn run_inspect(args: &[OsString]) -> Result<Value, SessionError> {
    let mut session_id: Option<String> = None;
    let mut project: Option<PathBuf> = None;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("--session") => session_id = Some(next_str(&mut iter, "--session")?),
            Some("--project") => project = Some(PathBuf::from(next_str(&mut iter, "--project")?)),
            _ => {
                return Err(err(
                    "stage.invalid_arguments",
                    "Unexpected argument for stage inspect.",
                ));
            }
        }
    }

    let session_id = session_id.ok_or_else(|| err("stage.missing_flag", "Missing --session."))?;
    let project_dir = resolve_project(project)?;
    let inspected =
        inspect_stage_session(&project_dir, &session_id).map_err(|e| err(e.code, e.message))?;
    serde_json::to_value(&inspected).map_err(|e| err("stage.serialize_failed", e.to_string()))
}

fn run_list_cards(args: &[OsString]) -> Result<Value, SessionError> {
    let mut project: Option<PathBuf> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("--project") => project = Some(PathBuf::from(next_str(&mut iter, "--project")?)),
            _ => {
                return Err(err(
                    "stage.invalid_arguments",
                    "Unexpected argument for stage list-cards.",
                ));
            }
        }
    }
    let project_dir = resolve_project(project)?;
    let cards = list_stage_card_paths(&project_dir).map_err(|e| err(e.code, e.message))?;
    Ok(json!({ "cards": cards }))
}

fn resolve_bundle_root(project: &Path) -> Result<PathBuf, SessionError> {
    if project.join("harness-manifest.json").is_file() {
        return Ok(project.to_path_buf());
    }
    bundled_root().map_err(|code| err(code, "Bundled Harness root is unavailable."))
}

fn resolve_project(explicit: Option<PathBuf>) -> Result<PathBuf, SessionError> {
    match explicit {
        Some(dir) => Ok(dir),
        None => env::current_dir().map_err(|e| err("stage.io_error", e.to_string())),
    }
}

fn parse_permission_mode(raw: &str) -> Result<PermissionMode, SessionError> {
    match raw.to_ascii_uppercase().as_str() {
        "MANUAL" => Ok(PermissionMode::Manual),
        "INERTIA" => Ok(PermissionMode::Inertia),
        "MOMENTUM" => Ok(PermissionMode::Momentum),
        "YOLO" => Ok(PermissionMode::Yolo),
        _ => Err(err(
            "stage.invalid_permission_mode",
            format!("Unsupported permission mode: {raw}."),
        )),
    }
}

fn next_str(iter: &mut std::slice::Iter<'_, OsString>, flag: &str) -> Result<String, SessionError> {
    iter.next()
        .and_then(|v| v.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| err("stage.missing_value", format!("Missing value for {flag}.")))
}

fn err(code: &'static str, message: impl Into<String>) -> SessionError {
    SessionError::new(code, message)
}
