use std::{
    collections::{HashMap, VecDeque},
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use serde::Deserialize;
use serde_json::{Value, json};
use vesicle_agent_loop::{
    executor::filesystem_tool_definitions,
    provider::{
        ModelRef, ProviderAdapter, ProviderStream, ProviderStreamEvent, ToolCall, VesicleRequest,
        VesicleResponse,
    },
};
use vesicle_config::user_directory;
use vesicle_harness::{AssetStack, bundled_root, load_selection};
use vesicle_permissions::PermissionRuntimeOptions;
use vesicle_session::SessionError;
use vesicle_subagents::{
    AgentInvocationContext, AgentManager, AgentManagerOptions, AgentRuntimeEvent, AgentStore,
    agent_tool_definitions, execute_agent_tool, list_agent_profiles, load_harness_runtime_context,
};

pub(super) const USAGE: &str = "\
Usage: vesicle-rust-dev agents profiles [PROJECT]
       vesicle-rust-dev agents schemas
       vesicle-rust-dev agents list PROJECT SESSION_ID
       vesicle-rust-dev agents recover PROJECT
       vesicle-rust-dev agents run PROJECT --profile ID --prompt TEXT --script FILE [--mode foreground|background] [--session ID] [--engine ENGINE] [--description TEXT]
";

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Script {
    rounds: VecDeque<ScriptRound>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ScriptRound {
    Response(Box<VesicleResponse>),
    Events(Vec<ProviderStreamEvent>),
    Error(String),
}

struct ScriptedProvider {
    rounds: VecDeque<ScriptRound>,
}

impl ProviderAdapter for ScriptedProvider {
    fn complete(&mut self, _: &VesicleRequest<'_>) -> Result<VesicleResponse, String> {
        match self.rounds.pop_front() {
            Some(ScriptRound::Response(response)) => Ok(*response),
            Some(ScriptRound::Error(message)) => Err(message),
            Some(ScriptRound::Events(_)) => unreachable!("stream rounds are consumed by stream"),
            None => Err("Scripted SubAgent provider transcript exhausted.".into()),
        }
    }

    fn stream<'a>(&'a mut self, _: &'a VesicleRequest<'_>) -> Option<ProviderStream<'a>> {
        if !matches!(self.rounds.front(), Some(ScriptRound::Events(_))) {
            return None;
        }
        let Some(ScriptRound::Events(events)) = self.rounds.pop_front() else {
            unreachable!()
        };
        Some(Box::new(events.into_iter().map(Ok)))
    }
}

pub(super) fn run(args: &[OsString]) -> Result<Value, SessionError> {
    let args = args
        .iter()
        .map(|arg| arg.to_str().ok_or_else(usage))
        .collect::<Result<Vec<_>, _>>()?;
    let (action, rest) = args.split_first().ok_or_else(usage)?;
    match (*action, rest) {
        ("schemas", []) => Ok(json!(agent_tool_definitions())),
        ("profiles", [] | [_]) => {
            let project = match rest.first() {
                Some(path) => PathBuf::from(path),
                None => env::current_dir().map_err(io_error)?,
            };
            let user_dir = resolve_user_dir()?;
            let bundle = resolve_bundle_dir()?;
            let selection = load_selection(&project, &user_dir, &bundle)
                .map_err(|code| SessionError::new(code, "Cannot resolve Harness selection."))?;
            let assets = AssetStack::new(&selection, &project, &user_dir, &bundle);
            let profiles = list_agent_profiles(&assets).map_err(agent_error)?;
            Ok(json!({ "profiles": profiles }))
        }
        ("list", [project, session_id]) => {
            let store = AgentStore::new(Path::new(project));
            let agents = store.list_by_parent(session_id).map_err(agent_error)?;
            let inbox = store.list_inbox(session_id, None).map_err(agent_error)?;
            Ok(json!({ "agents": agents, "inbox": inbox }))
        }
        ("recover", [project]) => {
            let store = AgentStore::new(Path::new(project));
            let recovered = store.recover_interrupted().map_err(agent_error)?;
            Ok(json!({ "recovered": recovered }))
        }
        ("run", [project, flags @ ..]) => run_scripted(Path::new(project), flags),
        _ => Err(usage()),
    }
}

fn run_scripted(project: &Path, args: &[&str]) -> Result<Value, SessionError> {
    let mut flags = HashMap::new();
    let mut iter = args.iter().copied();
    while let Some(flag) = iter.next() {
        match flag {
            "--profile" | "--prompt" | "--script" | "--mode" | "--session" | "--engine"
            | "--description" => {
                let value = iter.next().ok_or_else(usage)?;
                if flags.insert(flag, value).is_some() {
                    return Err(usage());
                }
            }
            _ => return Err(usage()),
        }
    }
    let profile = flags.get("--profile").copied().ok_or_else(usage)?;
    let prompt = flags.get("--prompt").copied().ok_or_else(usage)?;
    let script_path = flags.get("--script").copied().ok_or_else(usage)?;
    let mode = flags.get("--mode").copied();
    let parent_session = flags.get("--session").copied().unwrap_or("cli-parent");
    let parent_engine = flags.get("--engine").copied().unwrap_or("etl");
    let description = flags
        .get("--description")
        .copied()
        .unwrap_or("Scripted SubAgent run");

    let script_source = fs::read_to_string(script_path).map_err(io_error)?;
    let script: Script = serde_json::from_str(&script_source)
        .map_err(|error| SessionError::new("subagent.invalid_script", error.to_string()))?;

    let user_dir = resolve_user_dir()?;
    let bundle = resolve_bundle_dir()?;
    let selection = load_selection(project, &user_dir, &bundle)
        .map_err(|code| SessionError::new(code, "Cannot resolve Harness selection."))?;
    let harness = Arc::new(load_harness_runtime_context(&selection).map_err(agent_error)?);

    let events: Arc<Mutex<Vec<AgentRuntimeEvent>>> = Arc::default();
    let events_sink = Arc::clone(&events);
    let store = AgentStore::new(project);
    let manager = AgentManager::with_default_runner(
        store,
        AgentManagerOptions {
            on_event: Some(Arc::new(move |event| {
                events_sink.lock().expect("events lock").push(event);
            })),
            ..AgentManagerOptions::default()
        },
    )
    .map_err(agent_error)?;

    let invocation = AgentInvocationContext {
        root_dir: project.to_path_buf(),
        user_config_dir: user_dir,
        bundle_dir: bundle,
        parent_engine: parent_engine.to_owned(),
        model: ModelRef {
            provider: "scripted".into(),
            model: "scripted-model".into(),
        },
        provider_protocol: "openai-chat-compatible".into(),
        vision_enabled: false,
        built_in_search_enabled: false,
        generation: None,
        parent_tool_definitions: filesystem_tool_definitions(),
        parent_system_prompt: "parent system prompt".into(),
        parent_messages: Vec::new(),
        parent_signal: None,
        before_mutation: None,
        permission: PermissionRuntimeOptions::default(),
        permission_broker: None,
        harness: Some(harness),
        extra_tools: None,
        provider_factory: Some(Arc::new(move |_session_id| {
            Ok(Box::new(ScriptedProvider {
                rounds: script.rounds.clone(),
            }))
        })),
    };

    let mut spawn_args = json!({
        "profile": profile,
        "description": description,
        "prompt": prompt,
    });
    if let Some(mode) = mode {
        spawn_args["mode"] = json!(mode);
    }
    let call = ToolCall {
        id: "call-cli-spawn".into(),
        name: "spawn_agent".into(),
        arguments: spawn_args.to_string(),
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| SessionError::new("subagent.runtime_failed", error.to_string()))?;
    let result = runtime.block_on(async {
        let tool_result = execute_agent_tool(&call, &manager, parent_session, invocation).await;
        if tool_result.ok
            && let Ok(parsed) = serde_json::from_str::<Value>(&tool_result.content)
            && (parsed["mode"] == "background" || parsed["status"] == "accepted")
            && let Some(handle) = parsed["agent_id"].as_str()
        {
            let terminal = manager.wait(handle, parent_session).await.ok().flatten();
            return json!({
                "toolResult": tool_result,
                "terminal": terminal,
            });
        }
        json!({ "toolResult": tool_result })
    });

    let recorded_events = events.lock().expect("events lock").clone();
    Ok(json!({
        "result": result,
        "events": recorded_events,
    }))
}

fn resolve_user_dir() -> Result<PathBuf, SessionError> {
    user_directory()
        .map(PathBuf::from)
        .map_err(|code| SessionError::new(code, "Cannot locate user configuration directory."))
}

fn resolve_bundle_dir() -> Result<PathBuf, SessionError> {
    if let Ok(root) = bundled_root() {
        return Ok(root);
    }
    let cwd = env::current_dir().map_err(io_error)?;
    if cwd.join("harness-manifest.json").exists() {
        return Ok(cwd);
    }
    Err(SessionError::new(
        "harness.bundle_unavailable",
        "Cannot locate bundled Harness root.",
    ))
}

fn io_error(error: std::io::Error) -> SessionError {
    SessionError::new("subagent.io_failed", error.to_string())
}

fn agent_error(message: String) -> SessionError {
    SessionError::new("subagent.error", message)
}

fn usage() -> SessionError {
    SessionError::new("cli.usage", USAGE.trim())
}
