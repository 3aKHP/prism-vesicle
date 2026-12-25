use std::{env, ffi::OsString, path::PathBuf, sync::Arc};

use serde_json::{Value, json};
use vesicle_config::permission_settings;
use vesicle_mcp::{
    McpConfigLoadResult, McpError, McpExecutionContext, McpOutputPersistenceOptions,
    McpPermissionApprover, McpRegistry, McpRegistryOptions, McpToolCall, RedactedMcpServerSummary,
    add_mcp_server, load_mcp_config, remove_mcp_server,
};
use vesicle_permissions::{PermissionMode, PermissionRequest, PermissionResolution, timestamp};
use vesicle_session::SessionError;

pub(crate) const USAGE: &str = "\
vesicle-rust-dev mcp — MCP runtime commands

Usage:
  vesicle-rust-dev mcp list
  vesicle-rust-dev mcp validate
  vesicle-rust-dev mcp add --json ENTRY
  vesicle-rust-dev mcp remove ID
  vesicle-rust-dev mcp discover [--engine ENGINE] [--server ID]
  vesicle-rust-dev mcp call TOOL_ALIAS [--json ARGS] [--project DIR] [--engine ENGINE]
                            [--permission-mode MANUAL|INERTIA|MOMENTUM|YOLO] [--allow-once]
                            [--vision] [--session SESSION_ID] [--persist-output] [--auto-truncate]
";

struct AllowOnceApprover;

impl McpPermissionApprover for AllowOnceApprover {
    fn approve(&self, _request: &PermissionRequest) -> PermissionResolution {
        PermissionResolution::AllowOnce {
            resolved_at: timestamp(),
        }
    }
}

pub(crate) fn run(args: &[OsString]) -> Result<Value, SessionError> {
    let strs: Vec<&str> = args
        .iter()
        .map(|arg| {
            arg.to_str()
                .ok_or_else(|| err("mcp.invalid_args", "Arguments must be valid UTF-8."))
        })
        .collect::<Result<_, _>>()?;

    match strs.as_slice() {
        ["list"] => run_list(),
        ["validate"] => run_validate(),
        ["add", "--json", entry] => add_mcp_server(entry).map_err(from_mcp_error),
        ["remove", id] => remove_mcp_server(id).map_err(from_mcp_error),
        ["discover", rest @ ..] => run_discover(rest),
        ["call", alias, rest @ ..] => run_call(alias, rest),
        _ => Err(err(
            "mcp.invalid_args",
            "Invalid mcp subcommand. Use vesicle-rust-dev mcp --help for usage.",
        )),
    }
}

fn run_list() -> Result<Value, SessionError> {
    match load_mcp_config().map_err(from_mcp_error)? {
        McpConfigLoadResult::Unconfigured {
            path,
            env_path,
            has_env_file,
        } => Ok(json!({
            "configured": false,
            "path": path,
            "envPath": env_path,
            "hasEnvFile": has_env_file,
            "enabled": false,
            "servers": [],
        })),
        McpConfigLoadResult::Configured {
            config,
            env_path,
            has_env_file,
        } => {
            let servers: Vec<RedactedMcpServerSummary> = config
                .servers
                .iter()
                .map(RedactedMcpServerSummary::from)
                .collect();
            Ok(json!({
                "configured": true,
                "path": config.path,
                "envPath": env_path,
                "hasEnvFile": has_env_file,
                "enabled": config.enabled,
                "servers": servers,
            }))
        }
    }
}

fn run_validate() -> Result<Value, SessionError> {
    match load_mcp_config() {
        Ok(McpConfigLoadResult::Unconfigured {
            path,
            env_path,
            has_env_file,
        }) => Ok(json!({
            "ok": true,
            "configured": false,
            "path": path,
            "envPath": env_path,
            "hasEnvFile": has_env_file,
            "enabled": false,
            "serverCount": 0,
            "detail": "not configured",
        })),
        Ok(McpConfigLoadResult::Configured {
            config,
            env_path,
            has_env_file,
        }) => Ok(json!({
            "ok": true,
            "configured": true,
            "path": config.path,
            "envPath": env_path,
            "hasEnvFile": has_env_file,
            "enabled": config.enabled,
            "serverCount": config.servers.len(),
            "detail": format!("{} server(s)", config.servers.len()),
        })),
        Err(error) => Err(from_mcp_error(error)),
    }
}

fn run_discover(args: &[&str]) -> Result<Value, SessionError> {
    let mut engine: Option<&str> = None;
    let mut server_filter: Option<&str> = None;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx] {
            "--engine" => {
                engine = Some(require_arg(args, idx + 1, "--engine")?);
                idx += 2;
            }
            "--server" => {
                server_filter = Some(require_arg(args, idx + 1, "--server")?);
                idx += 2;
            }
            other => {
                return Err(err(
                    "mcp.invalid_args",
                    format!("Unknown discover flag: {other}"),
                ));
            }
        }
    }

    let loaded = load_mcp_config().map_err(from_mcp_error)?;
    let McpConfigLoadResult::Configured { mut config, .. } = loaded else {
        return Ok(json!({
            "configured": false,
            "statuses": [],
            "tools": [],
        }));
    };
    if let Some(id) = server_filter {
        config.servers.retain(|server| server.id == id);
        if config.servers.is_empty() {
            return Err(err(
                "mcp.unknown_server",
                format!("MCP server \"{id}\" is not configured."),
            ));
        }
    }

    let runtime = build_runtime()?;
    let (statuses, definitions) = runtime.block_on(async {
        let registry = McpRegistry::from_config(&config, engine, McpRegistryOptions::default())
            .await
            .map_err(from_mcp_error)?;
        let statuses = registry.statuses().to_vec();
        let definitions = registry.definitions();
        registry.close().await;
        Ok::<_, SessionError>((statuses, definitions))
    })?;

    Ok(json!({
        "configured": true,
        "enabled": config.enabled,
        "statuses": statuses,
        "tools": definitions,
    }))
}

fn run_call(alias: &str, args: &[&str]) -> Result<Value, SessionError> {
    let mut json_args = "{}";
    let mut project: Option<PathBuf> = None;
    let mut engine: Option<&str> = None;
    let mut permission_mode: Option<PermissionMode> = None;
    let mut allow_once = false;
    let mut vision_enabled = false;
    let mut session_id = "cli-mcp".to_owned();
    let mut persist_output = false;
    let mut auto_truncate = false;

    let mut idx = 0;
    while idx < args.len() {
        match args[idx] {
            "--json" => {
                json_args = require_arg(args, idx + 1, "--json")?;
                idx += 2;
            }
            "--project" => {
                project = Some(PathBuf::from(require_arg(args, idx + 1, "--project")?));
                idx += 2;
            }
            "--engine" => {
                engine = Some(require_arg(args, idx + 1, "--engine")?);
                idx += 2;
            }
            "--permission-mode" => {
                let raw = require_arg(args, idx + 1, "--permission-mode")?;
                permission_mode = Some(parse_permission_mode(raw)?);
                idx += 2;
            }
            "--allow-once" => {
                allow_once = true;
                idx += 1;
            }
            "--vision" => {
                vision_enabled = true;
                idx += 1;
            }
            "--session" => {
                session_id = require_arg(args, idx + 1, "--session")?.to_owned();
                idx += 2;
            }
            "--persist-output" => {
                persist_output = true;
                idx += 1;
            }
            "--auto-truncate" => {
                auto_truncate = true;
                idx += 1;
            }
            other => {
                return Err(err(
                    "mcp.invalid_args",
                    format!("Unknown call flag: {other}"),
                ));
            }
        }
    }

    let root_dir = match project {
        Some(path) => path,
        None => env::current_dir()
            .map_err(|_| err("mcp.invalid_project", "Current directory is unavailable."))?,
    };
    let mode = match permission_mode {
        Some(mode) => mode,
        None => default_permission_mode()?,
    };

    let loaded = load_mcp_config().map_err(from_mcp_error)?;
    let McpConfigLoadResult::Configured { config, .. } = loaded else {
        return Err(err("mcp.not_configured", "MCP is not configured."));
    };
    if !config.enabled {
        return Err(err("mcp.disabled", "MCP is globally disabled in mcp.yaml."));
    }

    let registry_options = McpRegistryOptions {
        cancel: None,
        output_persistence: persist_output.then(|| McpOutputPersistenceOptions {
            session_id: session_id.clone(),
            auto_truncate,
        }),
    };
    let approver: Option<Arc<dyn McpPermissionApprover>> =
        allow_once.then(|| Arc::new(AllowOnceApprover) as Arc<dyn McpPermissionApprover>);
    let exec_ctx = McpExecutionContext {
        root_dir,
        vision_enabled,
        permission_mode: mode,
        session_id,
        permission_approver: approver,
        cancel: None,
        output_persistence: None,
    };
    let call = McpToolCall {
        id: "cli_call_1".to_owned(),
        name: alias.to_owned(),
        arguments: json_args.to_owned(),
    };

    let runtime = build_runtime()?;
    let result = runtime.block_on(async {
        let registry = McpRegistry::from_config(&config, engine, registry_options)
            .await
            .map_err(from_mcp_error)?;
        let res = registry
            .execute(&call, &exec_ctx)
            .await
            .map_err(from_mcp_error);
        registry.close().await;
        res
    })?;

    serde_json::to_value(result)
        .map_err(|_| err("mcp.output_failed", "Failed to serialize MCP tool result."))
}

fn default_permission_mode() -> Result<PermissionMode, SessionError> {
    let settings = permission_settings()
        .map_err(|error| err(error.code, "Failed to read permission settings."))?;
    parse_permission_mode(&settings.mode)
}

fn parse_permission_mode(value: &str) -> Result<PermissionMode, SessionError> {
    match value.trim().to_ascii_uppercase().as_str() {
        "MANUAL" => Ok(PermissionMode::Manual),
        "INERTIA" => Ok(PermissionMode::Inertia),
        "MOMENTUM" => Ok(PermissionMode::Momentum),
        "YOLO" => Ok(PermissionMode::Yolo),
        _ => Err(err(
            "mcp.invalid_permission_mode",
            format!(
                "Invalid permission mode \"{value}\". Expected MANUAL, INERTIA, MOMENTUM, or YOLO."
            ),
        )),
    }
}

fn require_arg<'a>(args: &[&'a str], index: usize, flag: &str) -> Result<&'a str, SessionError> {
    args.get(index)
        .copied()
        .ok_or_else(|| err("mcp.invalid_args", format!("Missing value for {flag}.")))
}

fn build_runtime() -> Result<tokio::runtime::Runtime, SessionError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| {
            err(
                "mcp.runtime_failed",
                "Failed to start async runtime for MCP.",
            )
        })
}

fn from_mcp_error(error: McpError) -> SessionError {
    let code = if error.cancelled {
        "mcp.cancelled"
    } else {
        match error.failure_kind {
            Some(vesicle_mcp::McpFailureKind::Config) => "mcp.config_error",
            Some(vesicle_mcp::McpFailureKind::Auth) => "mcp.auth_error",
            Some(vesicle_mcp::McpFailureKind::Timeout) => "mcp.timeout",
            Some(vesicle_mcp::McpFailureKind::Routing) => "mcp.redirect_refused",
            Some(vesicle_mcp::McpFailureKind::ModernNegotiation) => "mcp.negotiation_failed",
            Some(vesicle_mcp::McpFailureKind::Protocol) => "mcp.protocol_error",
            _ => "mcp.error",
        }
    };
    err(code, error.message)
}

fn err(code: &'static str, message: impl Into<String>) -> SessionError {
    SessionError {
        code,
        line: None,
        phase: None,
        message: message.into(),
    }
}
