use std::{
    collections::{HashMap, VecDeque},
    ffi::{OsStr, OsString},
    fs,
    path::Path,
};

use crate::session_compaction::ScriptedSummary;
use serde::Deserialize;
use serde_json::{Value, json};
use vesicle_agent_loop::{
    AgentLoop, AgentLoopEvent, AutoCompactOptions, LoopOptions, ResolveEngineSwitchResult,
    executor::{
        GuardedFsToolExecutor, HostProcessToolExecutor, ToolExecutionContext, ToolExecutor,
        filesystem_tool_definitions,
    },
    interactions::{ENGINE_IDS, GateDecision, GateResolution, interaction_tool_definitions},
    provider::{
        ModelRef, ProviderAdapter, ProviderStream, ProviderStreamEvent, ToolCall, ToolDefinition,
        VesicleRequest, VesicleResponse,
    },
    types::LoopResult,
};
use vesicle_compact::{Cancellation, CompactionBackend, GenerationDefaults, ModelLimits};
use vesicle_config::user_directory;
use vesicle_harness::{AssetStack, bundled_root, load_selection};
use vesicle_permissions::{
    PermissionResolution, PermissionRuntimeOptions, ProcessExecutionPlan, ShellCommand,
    ShellPlanResolver, timestamp,
};
use vesicle_process::{
    delivery::track_background_process_completion,
    runtime::ProcessCancellation,
    shell_profile::{HostShellPlanResolver, resolve_shell_profile},
    tools::{
        create_shell_exec_tool_definition, shell_output_tool_definition, shell_stop_tool_definition,
    },
};
use vesicle_session::{SessionError, SessionStore, SnapshotOptions, load_session_snapshot};
use vesicle_tools::ToolExecutionResult;

pub(super) const USAGE: &str = "\
Usage: vesicle-rust-dev loop run PROJECT --script FILE --engine ENGINE --prompt TEXT [--session ID] [--auto-compact-json FILE]
       vesicle-rust-dev loop resolve-permission PROJECT SESSION_ID --script FILE --request-id ID --decision allow_once|reject [--plan-hash HASH] [--feedback TEXT]
       vesicle-rust-dev loop resolve-gate PROJECT SESSION_ID --script FILE --tool-call-id ID --decision confirm|reject [--feedback TEXT]
       vesicle-rust-dev loop resolve-question PROJECT SESSION_ID --script FILE --tool-call-id ID --answer-json JSON
       vesicle-rust-dev loop resolve-engine-switch PROJECT SESSION_ID --script FILE --tool-call-id ID --decision confirm|reject [--feedback TEXT]
       vesicle-rust-dev loop regenerate PROJECT SESSION_ID USER_UUID --script FILE

Options: --permission-mode MANUAL|INERTIA|MOMENTUM|YOLO, --dangerously-skip-permissions, --shell-exec
--auto-compact-json FILE also applies to permission, gate, and question continuations and regeneration.
Use --real-shell [--interpreter PREF] with --shell-exec for host execution.
A script has a rounds array with response, events, or error entries. Approving the scripted shell requires --plan-hash HASH.\n";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AutoCompactScript {
    limits: ModelLimits,
    generation: Option<GenerationDefaults>,
    turn_max_tokens: Option<f64>,
    #[serde(flatten)]
    summary: ScriptedSummary,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Script {
    rounds: VecDeque<ScriptRound>,
    shell_executable_path: Option<String>,
    #[serde(default)]
    expected_requests: VecDeque<RequestExpectation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestExpectation {
    system: Option<String>,
    #[serde(default)]
    includes: Vec<String>,
    #[serde(default)]
    excludes: Vec<String>,
    #[serde(default)]
    present_tools: Vec<String>,
    #[serde(default)]
    absent_tools: Vec<String>,
}

impl RequestExpectation {
    fn matches(&self, request: &VesicleRequest<'_>) -> bool {
        let system = request.system.join("\n\n");
        let has_tool = |name: &String| request.tools.iter().any(|tool| tool.name() == name);
        self.system
            .as_ref()
            .is_none_or(|expected| *expected == system)
            && self.includes.iter().all(|text| system.contains(text))
            && self.excludes.iter().all(|text| !system.contains(text))
            && self.present_tools.iter().all(has_tool)
            && !self.absent_tools.iter().any(has_tool)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ScriptRound {
    Response(Box<VesicleResponse>),
    Events(Vec<ProviderStreamEvent>),
    Error(String),
}

impl ProviderAdapter for Script {
    fn complete(&mut self, _: &VesicleRequest<'_>) -> Result<VesicleResponse, String> {
        match self.rounds.pop_front() {
            Some(ScriptRound::Response(response)) => Ok(*response),
            Some(ScriptRound::Error(message)) => Err(message),
            Some(ScriptRound::Events(_)) => unreachable!("stream rounds are consumed by stream"),
            None => Err("Scripted provider transcript exhausted.".into()),
        }
    }

    fn stream<'a>(&'a mut self, request: &'a VesicleRequest<'_>) -> Option<ProviderStream<'a>> {
        if self
            .expected_requests
            .pop_front()
            .is_some_and(|expected| !expected.matches(request))
        {
            return Some(Box::new(std::iter::once(Err(
                "Provider request did not match the scripted system or tool expectations.".into(),
            ))));
        }
        if !matches!(self.rounds.front(), Some(ScriptRound::Events(_))) {
            return None;
        }
        let Some(ScriptRound::Events(events)) = self.rounds.pop_front() else {
            unreachable!("front is a stream round");
        };
        Some(Box::new(events.into_iter().map(Ok)))
    }
}

struct ScriptedShell;

impl ToolExecutor for ScriptedShell {
    fn execute(
        &mut self,
        call: &ToolCall,
        context: ToolExecutionContext<'_>,
    ) -> ToolExecutionResult {
        match context.shell_plan {
            Some(plan) => ToolExecutionResult {
                ok: true,
                result: format!("Scripted shell completed: {}", plan.command),
                file_event: None,
                process_event: None,
                web_event: None,
                mcp_event: None,
                skill_event: None,
                agent_event: None,
                images: None,
            },
            None => {
                ToolExecutionResult::failure(format!("No scripted executor for {}.", call.name))
            }
        }
    }
}

pub(super) fn run(args: &[OsString], events: &mut Vec<AgentLoopEvent>) -> LoopResult<Value> {
    let mut args = args.iter().map(OsString::as_os_str);
    let action = args.next().and_then(OsStr::to_str).ok_or_else(usage)?;
    let root = Path::new(args.next().ok_or_else(usage)?);
    let session_id = match action {
        "run" => None,
        "resolve-permission"
        | "resolve-gate"
        | "resolve-question"
        | "resolve-engine-switch"
        | "regenerate" => Some(args.next().and_then(OsStr::to_str).ok_or_else(usage)?),
        _ => return Err(usage()),
    };
    let fork = if action == "regenerate" {
        Some(args.next().and_then(OsStr::to_str).ok_or_else(usage)?)
    } else {
        None
    };
    let mut permission = PermissionRuntimeOptions::default();
    let mut flags = HashMap::new();
    let mut real_shell = false;
    while let Some(arg) = args.next() {
        let flag = arg.to_str().ok_or_else(usage)?;
        match flag {
            "--dangerously-skip-permissions" => permission.dangerously_skip_permissions = true,
            "--shell-exec" => permission.shell_exec_enabled = true,
            "--real-shell" => real_shell = true,
            _ if accepts_value(action, flag) => {
                if flags.insert(flag, args.next().ok_or_else(usage)?).is_some() {
                    return Err(usage());
                }
            }
            _ => return Err(usage()),
        }
    }
    let script = flags.get("--script").ok_or_else(usage)?;
    let text = fs::read_to_string(script)
        .map_err(|error| diagnostic("loop.script_read_failed", error.to_string()))?;
    let mut provider: Script = parse_json(&text)?;
    let get = |flag| flags.get(flag).and_then(|value| value.to_str());
    if let Some(interpreter) = get("--interpreter") {
        permission.shell_interpreter = interpreter.into();
    }
    let permission_mode_override = get("--permission-mode")
        .map(|value| serde_json::from_value(json!(value)).map_err(|_| usage()))
        .transpose()?;

    let run_engine = if action == "run" {
        Some(
            get("--engine")
                .filter(|engine| ENGINE_IDS.contains(engine))
                .ok_or_else(usage)?,
        )
    } else {
        None
    };
    let snapshot = if let Some(id) = session_id.or_else(|| get("--session")) {
        match load_session_snapshot(root, id, SnapshotOptions::default()) {
            Ok(snapshot) => snapshot,
            Err(error) if action == "run" && error.code == "session.not_found" => Value::Null,
            Err(error) => return Err(error),
        }
    } else {
        Value::Null
    };
    let engine = snapshot["engine"]
        .as_str()
        .or(run_engine)
        .ok_or_else(|| diagnostic("loop.engine_required", "Session has no active Engine."))?;
    let config = user_directory().map_err(|error| diagnostic(error, error))?;
    let config = Path::new(&config);
    let bundle = bundled_root().map_err(|error| diagnostic(error, error))?;
    let selection =
        load_selection(root, config, &bundle).map_err(|error| diagnostic(error, error))?;
    let assets = AssetStack::new(&selection, root, config, &bundle);
    let (profile, system, _) =
        crate::prompt::load_engine_prompt(&assets, engine).map_err(SessionError::from)?;

    let mut tools = filesystem_tool_definitions();
    tools.retain(|tool| profile.default_tools.iter().any(|name| name == tool.name()));
    tools.extend(
        interaction_tool_definitions()
            .into_iter()
            .filter(|tool| match tool.name() {
                "request_confirmation" => !profile.stop_gates.is_empty(),
                _ => engine != "stage",
            }),
    );
    if engine != "stage"
        && (permission.shell_exec_enabled || permission.dangerously_skip_permissions)
    {
        if real_shell {
            let profile = resolve_shell_profile(
                permission
                    .shell_interpreter
                    .parse()
                    .map_err(|message| diagnostic("loop.invalid_shell_interpreter", message))?,
            );
            tools.extend(
                [
                    create_shell_exec_tool_definition(profile.as_ref()),
                    shell_output_tool_definition(),
                    shell_stop_tool_definition(),
                ]
                .into_iter()
                .map(|schema| serde_json::from_value(schema).expect("host shell tool schema")),
            );
        } else {
            tools.push(shell_definition());
        }
    }

    let executable_path = provider
        .shell_executable_path
        .clone()
        .unwrap_or_else(|| "scripted-shell".into());
    let shell = |command: ShellCommand, _: &str| -> Result<ProcessExecutionPlan, String> {
        let id = if cfg!(windows) { "cmd" } else { "posix-sh" };
        Ok(command.into_plan(id.into(), executable_path.clone()))
    };
    let mut stub = ScriptedShell;
    let mut host = real_shell
        .then(|| HostProcessToolExecutor::new(root, ProcessCancellation::default()))
        .transpose()
        .map_err(|message| diagnostic("process.runtime_failed", message))?;
    let host_resolver = HostShellPlanResolver;
    let (extra, resolver): (&mut dyn ToolExecutor, &dyn ShellPlanResolver) = match host.as_mut() {
        Some(host) => (host, &host_resolver),
        None => (&mut stub, &shell),
    };
    let executor = GuardedFsToolExecutor::new(&assets, Some(extra));
    let mut auto_script: Option<AutoCompactScript> = flags
        .get("--auto-compact-json")
        .map(|path| {
            let text = fs::read_to_string(path)
                .map_err(|error| diagnostic("loop.script_read_failed", error.to_string()))?;
            parse_json(&text)
        })
        .transpose()?;
    let auto_compact = auto_script.as_mut().map(|script| AutoCompactOptions {
        limits: script.limits,
        generation: script.generation,
        turn_max_tokens: script.turn_max_tokens,
        backend: CompactionBackend {
            summarizer: &mut script.summary,
            native_hook: None,
        },
        cancellation: Cancellation::default(),
        skill_reattach: None,
    });
    let catalog = crate::prompt::catalog::resolve(engine, &assets, root, config, &bundle, None)
        .restore(&snapshot["skillCatalogSnapshot"]);
    let skill_catalog_snapshot = catalog.meaningful_snapshot();
    let system_suffix = if engine == "stage" {
        snapshot["stageBootstrap"]["renderedCharacterContext"]
            .as_str()
            .map(str::to_owned)
            .into_iter()
            .collect()
    } else {
        vec![catalog.block]
    };
    let mut runner = AgentLoop {
        options: LoopOptions {
            root,
            engine,
            stop_gates: &profile.stop_gates,
            validators: &profile.validators,
            user_config: config,
            model: ModelRef {
                provider: "scripted".into(),
                model: "fixture".into(),
            },
            system: vec![system],
            system_suffix,
            skill_catalog_snapshot,
            tools,
            permission,
            permission_mode_override,
            harness: Some(&selection.identity),
        },
        provider: &mut provider,
        prompt_cache: Default::default(),
        auto_compact,
        executor,
        shell_resolver: Some(resolver),
        on_event: &mut |event| events.push(event),
    };

    let feedback = || get("--feedback").map(str::to_owned);
    let decision = || match get("--decision") {
        Some("confirm") => Ok(GateResolution {
            decision: GateDecision::Confirm,
            feedback: feedback(),
        }),
        Some("reject") => Ok(GateResolution {
            decision: GateDecision::Reject,
            feedback: feedback(),
        }),
        _ => Err(usage()),
    };
    let id = || session_id.expect("continuation session ID");
    let result = (|| -> LoopResult<Value> {
        Ok(match action {
            "run" => {
                json!(runner.run_prompt(get("--session"), get("--prompt").ok_or_else(usage)?)?)
            }
            "resolve-permission" => {
                let resolution = match get("--decision") {
                    Some("allow_once") => PermissionResolution::AllowOnce {
                        resolved_at: timestamp(),
                    },
                    Some("reject") => PermissionResolution::Reject {
                        feedback: feedback(),
                        resolved_at: timestamp(),
                    },
                    _ => return Err(usage()),
                };
                json!(runner.resolve_permission(
                    id(),
                    get("--request-id").ok_or_else(usage)?,
                    get("--plan-hash"),
                    resolution
                )?)
            }
            "resolve-gate" => json!(runner.resolve_gate(
                id(),
                get("--tool-call-id").ok_or_else(usage)?,
                decision()?
            )?),
            "resolve-question" => {
                json!(runner.resolve_user_question(
                    id(),
                    get("--tool-call-id").ok_or_else(usage)?,
                    parse_json(get("--answer-json").ok_or_else(usage)?)?
                )?)
            }
            "resolve-engine-switch" => match runner.resolve_engine_switch(
                id(),
                get("--tool-call-id").ok_or_else(usage)?,
                decision()?,
            )? {
                ResolveEngineSwitchResult::Continued { result } => json!(result),
                switched => json!(switched),
            },
            "regenerate" => {
                json!(runner.regenerate_turn(id(), fork.expect("regenerate fork UUID"))?)
            }
            _ => unreachable!("checked command"),
        })
    })();
    if let Some(host) = &host {
        host.shutdown()
            .map_err(|message| diagnostic("process.runtime_failed", message))?;
        let active_session = result
            .as_ref()
            .ok()
            .and_then(|result| result["sessionId"].as_str());
        if let Some(id) = active_session {
            let store = SessionStore::open(root, id)?;
            if let Some(head) = store.head_uuid()? {
                track_background_process_completion(
                    host.process_manager().expect("host manager"),
                    &store,
                    &head,
                )?;
            }
        }
    }
    result
}

fn accepts_value(action: &str, flag: &str) -> bool {
    match flag {
        "--script" | "--permission-mode" | "--interpreter" => true,
        "--engine" | "--prompt" | "--session" => action == "run",
        "--auto-compact-json" => matches!(
            action,
            "run" | "resolve-permission" | "resolve-gate" | "resolve-question" | "regenerate"
        ),
        "--decision" | "--feedback" => matches!(
            action,
            "resolve-gate" | "resolve-permission" | "resolve-engine-switch"
        ),
        "--answer-json" => action == "resolve-question",
        "--request-id" | "--plan-hash" => action == "resolve-permission",
        "--tool-call-id" => matches!(
            action,
            "resolve-gate" | "resolve-question" | "resolve-engine-switch"
        ),
        _ => false,
    }
}

fn shell_definition() -> ToolDefinition {
    serde_json::from_value(json!({
        "type": "function",
        "function": {
            "name": "shell_exec",
            "description": "Exercise the scripted shell stub.",
            "parameters": {
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "timeoutMs": {"type": "integer", "minimum": 1, "maximum": 600000},
                    "runInBackground": {"type": "boolean"},
                },
                "required": ["command"],
                "additionalProperties": false,
            },
        },
    }))
    .expect("scripted shell schema")
}

fn parse_json<T: serde::de::DeserializeOwned>(text: &str) -> LoopResult<T> {
    serde_json::from_str(text).map_err(|error| diagnostic("loop.invalid_json", error.to_string()))
}

fn usage() -> SessionError {
    diagnostic("loop.invalid_arguments", USAGE)
}

fn diagnostic(code: &'static str, message: impl Into<String>) -> SessionError {
    SessionError::new(code, message)
}
