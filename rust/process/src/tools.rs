use std::{fmt::Write, path::Path, sync::OnceLock};

use serde_json::{Value, json};
use vesicle_permissions::{ProcessExecutionPlan, execution_plan_hash};
use vesicle_tools::ToolExecutionResult;

use crate::{
    js_trim,
    manager::{BackgroundProcessState, BackgroundProcessStatus, ProcessManager},
    runtime::{ProcessCancellation, ProcessOptions, ProcessOutput, execute_process_plan},
    shell_profile::{ResolvedShellProfile, parse_shell_exec_plan},
};

fn schemas() -> &'static [Value; 3] {
    static SCHEMAS: OnceLock<[Value; 3]> = OnceLock::new();
    SCHEMAS.get_or_init(|| {
        serde_json::from_str(include_str!("schemas.json")).expect("bundled shell schemas")
    })
}

pub fn create_shell_exec_tool_definition(shell: Option<&ResolvedShellProfile>) -> Value {
    let mut schema = schemas()[0].clone();
    let field = &mut schema["function"]["description"];
    let mut description = field.as_str().expect("shell description").to_owned();
    if let Some(shell) = shell {
        write!(
            description,
            " Commands run with {}. {}",
            shell.display_name, shell.model_guidance
        )
        .expect("write to String");
    } else {
        description.push_str(" No configured host shell is currently available.");
    }
    *field = description.into();
    schema
}

pub fn shell_output_tool_definition() -> Value {
    schemas()[1].clone()
}

pub fn shell_stop_tool_definition() -> Value {
    schemas()[2].clone()
}

pub struct ShellExecOptions<'a> {
    pub interpreter: &'a str,
    pub approved_plan: Option<&'a ProcessExecutionPlan>,
    pub manager: Option<&'a ProcessManager>,
    pub session_id: Option<&'a str>,
    pub cancellation: ProcessCancellation,
}

pub async fn execute_shell_exec(
    root: &Path,
    call_id: &str,
    arguments: &str,
    options: ShellExecOptions<'_>,
) -> ToolExecutionResult {
    let plan = match parse_shell_exec_plan(arguments, options.interpreter) {
        Ok(plan) => plan,
        Err(error) => return ToolExecutionResult::failure(error),
    };
    if options
        .approved_plan
        .is_some_and(|approved| execution_plan_hash(approved) != execution_plan_hash(&plan))
    {
        return ToolExecutionResult::failure(
            "The approved shell execution plan changed before execution; the command was not run.",
        );
    }
    if plan.run_in_background {
        let Some(session_id) = options.session_id.filter(|id| !id.is_empty()) else {
            return ToolExecutionResult::failure(
                "Background shell execution requires an active parent session.",
            );
        };
        let result = options
            .manager
            .ok_or_else(|| "No project process manager is available.".into())
            .and_then(|manager| manager.start(plan, session_id, call_id));
        return match result {
            Ok(task) => result_with_event(
                true,
                format!(
                    "Background shell task {} started. Vesicle will automatically deliver the result to the conversation when it completes. Use shell_output for current output or shell_stop to stop it.",
                    task.task_id
                ),
                process_event_from_task(&task),
            ),
            Err(error) => ToolExecutionResult::failure(format!(
                "Unable to start the configured background shell: {error}"
            )),
        };
    }
    let result = match execute_process_plan(
        root,
        &plan,
        ProcessOptions {
            cancellation: options.cancellation,
            ..ProcessOptions::default()
        },
    )
    .await
    {
        Ok(result) => result,
        Err(error) => {
            return ToolExecutionResult::failure(format!(
                "Unable to start the configured host shell: {error}"
            ));
        }
    };
    let status = BackgroundProcessStatus::from_result(&result);
    let mut event = process_event(
        &plan,
        status,
        result.exit_code,
        result.duration_ms,
        &result.output,
    );
    event["executionMode"] = json!("foreground");
    event["timedOut"] = json!(result.timed_out);
    event["aborted"] = json!(result.aborted);
    let exit = match status {
        BackgroundProcessStatus::TimedOut => "Command timed out.".into(),
        BackgroundProcessStatus::Cancelled => "Command was cancelled.".into(),
        _ => format!(
            "Exit code: {}",
            result
                .exit_code
                .map_or_else(|| "unknown".into(), |code| code.to_string())
        ),
    };
    let text = format!("{}\n\n{exit}", render_output(&result.output, false));
    result_with_event(status == BackgroundProcessStatus::Completed, text, event)
}

pub async fn execute_shell_output(
    manager: &ProcessManager,
    session_id: Option<&str>,
    arguments: &str,
    cancellation: &ProcessCancellation,
) -> ToolExecutionResult {
    let result = async {
        let args = parse_control_args("shell_output", arguments, true)?;
        let task = associated_task(
            manager,
            session_id,
            &args.id,
            "Background shell output requires an active parent session.",
        )?;
        let task = if args.wait {
            manager
                .wait(&args.id, Some(args.timeout_ms), cancellation)
                .await?
        } else {
            task
        };
        let code = task
            .exit_code
            .map_or_else(String::new, |code| format!(" (exit {code})"));
        let text = format!(
            "{}\n\nTask {}: {}{code}.",
            render_output(&task.output, true),
            task.task_id,
            task.status.as_str()
        );
        Ok::<_, String>(result_with_event(
            true,
            text,
            process_event_from_task(&task),
        ))
    };
    result.await.unwrap_or_else(ToolExecutionResult::failure)
}

pub async fn execute_shell_stop(
    manager: &ProcessManager,
    session_id: Option<&str>,
    arguments: &str,
) -> ToolExecutionResult {
    let result = async {
        let args = parse_control_args("shell_stop", arguments, false)?;
        associated_task(
            manager,
            session_id,
            &args.id,
            "Stopping a background shell requires an active parent session.",
        )?;
        let task = manager.stop(&args.id).await?;
        let text = format!(
            "Background shell task {} is {}.",
            task.task_id,
            task.status.as_str()
        );
        Ok::<_, String>(result_with_event(
            true,
            text,
            process_event_from_task(&task),
        ))
    };
    result.await.unwrap_or_else(ToolExecutionResult::failure)
}

struct ControlArgs {
    id: String,
    wait: bool,
    timeout_ms: u32,
}

fn parse_control_args(name: &str, text: &str, allow_wait: bool) -> Result<ControlArgs, String> {
    let args: Value = serde_json::from_str(if text.is_empty() { "{}" } else { text })
        .map_err(|_| format!("{name} arguments must be valid JSON."))?;
    let args = args
        .as_object()
        .ok_or_else(|| format!("{name} arguments must be an object."))?;
    let id = args
        .get("taskId")
        .and_then(Value::as_str)
        .map(js_trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| format!("{name} requires a taskId."))?;
    if !allow_wait && (args.contains_key("wait") || args.contains_key("timeoutMs")) {
        return Err(format!("{name} does not accept wait options."));
    }
    let wait = args
        .get("wait")
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| format!("{name} wait must be a boolean."))
        })
        .transpose()?
        .unwrap_or(false);
    let timeout_ms = match args.get("timeoutMs") {
        None => 30_000,
        Some(value) => value
            .as_f64()
            .filter(|ms| ms.fract() == 0.0 && (1.0..=120_000.0).contains(ms))
            .ok_or_else(|| format!("{name} timeoutMs must be an integer from 1 to 120000."))?
            as u32,
    };
    Ok(ControlArgs {
        id: id.into(),
        wait,
        timeout_ms,
    })
}

fn associated_task(
    manager: &ProcessManager,
    session: Option<&str>,
    id: &str,
    missing_session: &str,
) -> Result<BackgroundProcessState, String> {
    let task = manager
        .get(id)
        .ok_or_else(|| format!("Unknown background shell task: {id}."))?;
    let session = session
        .filter(|session| !session.is_empty())
        .ok_or(missing_session)?;
    if task.parent_session_id != session {
        return Err(format!(
            "Background shell task {id} does not belong to the active session."
        ));
    }
    Ok(task)
}

pub fn process_event_from_task(task: &BackgroundProcessState) -> Value {
    let mut event = process_event(
        &task.plan,
        task.status,
        task.exit_code,
        task.duration_ms,
        &task.output,
    );
    event["taskId"] = json!(task.task_id);
    event["executionMode"] = json!("background");
    event
}

fn process_event(
    plan: &ProcessExecutionPlan,
    status: BackgroundProcessStatus,
    exit_code: Option<i32>,
    duration_ms: u64,
    output: &ProcessOutput,
) -> Value {
    let mut event = json!({
        "kind": "process_exec", "status": status, "command": plan.command,
        "cwd": plan.cwd, "shell": plan.shell, "durationMs": duration_ms,
        "timedOut": status == BackgroundProcessStatus::TimedOut,
        "aborted": matches!(status, BackgroundProcessStatus::Cancelled | BackgroundProcessStatus::Interrupted),
        "stdoutBytes": output.stdout_bytes, "stderrBytes": output.stderr_bytes,
        "stdoutTruncated": output.stdout_truncated, "stderrTruncated": output.stderr_truncated,
        "stdoutTail": output.stdout_tail, "stderrTail": output.stderr_tail,
    });
    if let Some(code) = exit_code {
        event["exitCode"] = json!(code);
    }
    event
}

fn render_output(output: &ProcessOutput, tail_fallback: bool) -> String {
    let section = |name, full: &str, tail: &str, truncated| {
        let mut text = if !full.is_empty() {
            format!("{name}:\n{full}")
        } else if tail_fallback && !tail.is_empty() {
            format!("{name} (tail):\n{tail}")
        } else {
            format!("{name}: (empty)")
        };
        if truncated {
            write!(text, "\n[{name} truncated]").expect("write to String");
        }
        text
    };
    format!(
        "{}\n\n{}",
        section(
            "stdout",
            &output.stdout,
            &output.stdout_tail,
            output.stdout_truncated
        ),
        section(
            "stderr",
            &output.stderr,
            &output.stderr_tail,
            output.stderr_truncated
        )
    )
}

fn result_with_event(ok: bool, result: String, event: Value) -> ToolExecutionResult {
    ToolExecutionResult {
        ok,
        result,
        file_event: None,
        process_event: Some(event),
        web_event: None,
        mcp_event: None,
        skill_event: None,
        agent_event: None,
        images: None,
    }
}
