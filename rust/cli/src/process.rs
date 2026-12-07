use std::{collections::HashMap, ffi::OsString, path::Path, time::Duration};

use serde_json::{Value, json};
use vesicle_permissions::execution_plan_hash;
use vesicle_process::{
    delivery::{materialize_background_process_notifications, track_background_process_completion},
    manager::ProcessManager,
    runtime::{
        DEFAULT_PROCESS_TIMEOUT_MS, MAX_PROCESS_TIMEOUT_MS, ProcessCancellation, ProcessOptions,
        execute_process_argv, execute_process_plan,
    },
    shell_profile::{parse_shell_exec_plan, probe_nushell_profile, resolve_shell_profile},
    tools::{ShellExecOptions, execute_shell_exec, execute_shell_output, execute_shell_stop},
};
use vesicle_session::{SessionError, SessionStore};

pub(super) const USAGE: &str = "\
Usage: vesicle-rust-dev process shell-profile [--interpreter PREF]
       vesicle-rust-dev process plan --command CMD [--timeout-ms N] [--background] [--interpreter PREF]
       vesicle-rust-dev process exec-argv PROJECT [--timeout-ms N] [--env KEY=VALUE]... -- ARGV...
       vesicle-rust-dev process exec PROJECT --command CMD [--timeout-ms N] [--interpreter PREF] [--cancel-after-ms N]
       vesicle-rust-dev process bg-demo PROJECT SESSION_ID CALL_ID --command CMD [--timeout-ms N] [--interpreter PREF] [--stop-after-ms N]
       vesicle-rust-dev process list PROJECT [SESSION_ID]
       vesicle-rust-dev process materialize PROJECT SESSION_ID
       vesicle-rust-dev process probe-nushell [PROJECT]
";

pub(super) fn run(args: &[OsString]) -> Result<Value, SessionError> {
    let args = args
        .iter()
        .map(|arg| arg.to_str().ok_or_else(usage))
        .collect::<Result<Vec<_>, _>>()?;
    let (action, args) = args.split_first().ok_or_else(usage)?;
    match (*action, args) {
        ("list", [root] | [root, _]) => {
            let manager = ProcessManager::open(Path::new(root)).map_err(runtime_error)?;
            return Ok(json!(manager.list(args.get(1).copied())));
        }
        ("materialize", [root, session]) => {
            let root = Path::new(root);
            let manager = ProcessManager::open(root).map_err(runtime_error)?;
            let store = SessionStore::open(root, session)?;
            let head = store.head_uuid()?.ok_or_else(usage)?;
            let head = track_background_process_completion(&manager, &store, &head)?;
            let delivery =
                materialize_background_process_notifications(&manager, &store, &head, None)?;
            manager
                .mark_notified(&delivery.task_ids)
                .map_err(runtime_error)?;
            return Ok(json!(delivery));
        }
        ("probe-nushell", [] | [_]) => {
            let root = Path::new(args.first().copied().unwrap_or("."));
            let profile = resolve_shell_profile("nushell".parse().expect("Nushell preference"))
                .ok_or_else(|| runtime_error("Nushell is not available.".into()))?;
            runtime()?
                .block_on(probe_nushell_profile(&profile, root))
                .map_err(runtime_error)?;
            return Ok(json!({"ok": true}));
        }
        _ => {}
    }
    let (root, session, call, args) = match (*action, args) {
        ("shell-profile" | "plan", args) => (None, "", "", args),
        ("exec" | "exec-argv", [root, args @ ..]) => (Some(Path::new(root)), "", "", args),
        ("bg-demo", [root, session, call, args @ ..]) => {
            (Some(Path::new(root)), *session, *call, args)
        }
        _ => return Err(usage()),
    };
    let mut flags = HashMap::new();
    let mut env = Vec::new();
    let mut argv = Vec::new();
    let mut background = *action == "bg-demo";
    let mut remaining = args.iter().copied();
    while let Some(flag) = remaining.next() {
        match (flag, *action) {
            ("--", "exec-argv") => {
                argv = remaining.map(str::to_owned).collect();
                break;
            }
            ("--env", "exec-argv") => {
                let (key, value) = remaining
                    .next()
                    .and_then(|text| text.split_once('='))
                    .ok_or_else(usage)?;
                if key.is_empty() {
                    return Err(usage());
                }
                env.push((key.into(), value.into()));
            }
            ("--background", "plan") if !background => background = true,
            ("--interpreter", "shell-profile" | "plan" | "exec" | "bg-demo")
            | ("--command", "plan" | "exec" | "bg-demo")
            | ("--timeout-ms", "plan" | "exec" | "exec-argv" | "bg-demo")
            | ("--cancel-after-ms", "exec")
            | ("--stop-after-ms", "bg-demo") => {
                if flags
                    .insert(flag, remaining.next().ok_or_else(usage)?)
                    .is_some()
                {
                    return Err(usage());
                }
            }
            _ => return Err(usage()),
        }
    }
    let ms = |flag| -> Result<Option<u32>, SessionError> {
        flags
            .get(flag)
            .map(|value| {
                value
                    .parse::<u32>()
                    .ok()
                    .filter(|ms| *ms <= MAX_PROCESS_TIMEOUT_MS)
                    .ok_or_else(usage)
            })
            .transpose()
    };
    let interpreter = flags.get("--interpreter").copied().unwrap_or("auto");
    if *action == "shell-profile" {
        let preference = interpreter.parse().map_err(runtime_error)?;
        return Ok(json!(resolve_shell_profile(preference)));
    }
    let timeout_ms = ms("--timeout-ms")?.unwrap_or(DEFAULT_PROCESS_TIMEOUT_MS);
    if *action == "exec-argv" {
        return runtime()?.block_on(async {
            let options = ProcessOptions {
                additional_env: env,
                ..ProcessOptions::default()
            };
            execute_process_argv(root.expect("project argument"), &argv, timeout_ms, options)
                .await
                .map(|result| json!(result))
                .map_err(runtime_error)
        });
    }
    let command = flags.get("--command").ok_or_else(usage)?;
    let arguments =
        json!({"command": command, "timeoutMs": timeout_ms, "runInBackground": background})
            .to_string();
    let plan = parse_shell_exec_plan(&arguments, interpreter).map_err(runtime_error)?;
    if *action == "plan" {
        return Ok(json!({"plan": plan, "planHash": execution_plan_hash(&plan)}));
    }
    let root = root.expect("project argument");
    let cancel_after = ms("--cancel-after-ms")?;
    let stop_after = ms("--stop-after-ms")?;
    runtime()?.block_on(async {
        if background {
            return background_demo(root, session, call, &arguments, interpreter, stop_after).await;
        }
        let options = ProcessOptions::default();
        if let Some(ms) = cancel_after {
            let cancel = options.cancellation.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(u64::from(ms))).await;
                cancel.cancel();
            });
        }
        execute_process_plan(root, &plan, options)
            .await
            .map(|result| json!(result))
            .map_err(runtime_error)
    })
}

async fn background_demo(
    root: &Path,
    session: &str,
    call: &str,
    arguments: &str,
    interpreter: &str,
    stop_after: Option<u32>,
) -> Result<Value, SessionError> {
    let manager = ProcessManager::open(root).map_err(runtime_error)?;
    let cancellation = ProcessCancellation::default();
    let started = execute_shell_exec(
        root,
        call,
        arguments,
        ShellExecOptions {
            interpreter,
            approved_plan: None,
            manager: Some(&manager),
            session_id: Some(session),
            cancellation: cancellation.clone(),
        },
    )
    .await;
    let output = if let Some(id) = started
        .process_event
        .as_ref()
        .and_then(|event| event["taskId"].as_str())
    {
        let control = json!({"taskId": id}).to_string();
        let current = execute_shell_output(&manager, Some(session), &control, &cancellation).await;
        let stopped = if let Some(ms) = stop_after {
            tokio::time::sleep(Duration::from_millis(u64::from(ms))).await;
            Some(execute_shell_stop(&manager, Some(session), &control).await)
        } else {
            manager
                .wait(id, None, &cancellation)
                .await
                .map_err(runtime_error)?;
            None
        };
        let final_output =
            execute_shell_output(&manager, Some(session), &control, &cancellation).await;
        json!({"started": started, "current": current, "stopped": stopped, "output": final_output, "task": manager.get(id)})
    } else {
        json!({"started": started})
    };
    manager.shutdown().await.map_err(runtime_error)?;
    Ok(output)
}

fn runtime() -> Result<tokio::runtime::Runtime, SessionError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| runtime_error(error.to_string()))
}

fn usage() -> SessionError {
    SessionError::new("process.invalid_arguments", USAGE)
}

fn runtime_error(error: String) -> SessionError {
    SessionError::new("process.runtime_failed", error)
}
