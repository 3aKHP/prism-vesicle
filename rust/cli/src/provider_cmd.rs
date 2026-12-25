//! Headless provider commands (`discover`, `complete`, `run`) wired to `vesicle-providers`.

use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    path::Path,
    str::FromStr,
};

use serde_json::{Value, json};
use vesicle_agent_loop::{
    AgentLoop, AgentLoopEvent, LoopOptions,
    executor::{
        GuardedFsToolExecutor, ToolExecutionContext, ToolExecutor, filesystem_tool_definitions,
    },
    interactions::{ENGINE_IDS, interaction_tool_definitions},
    provider::{MessageRole, ModelRef, ToolCall, VesicleMessage},
};
use vesicle_compact::GenerationDefaults;
use vesicle_config::{Dotenv, ProviderRegistry, user_directory};
use vesicle_harness::{AssetStack, bundled_root, load_selection};
use vesicle_permissions::PermissionRuntimeOptions;
use vesicle_providers::{
    AuthMethod, DiscoveryRequest, ProviderAdapterConfig, ProviderProtocol, ProviderRequest,
    ReasoningTier, WebSearchSurfaceOptions, WebToolExecutionOptions, create_core_provider_adapter,
    discover_models, execute_web_tool, filter_tavily_tools, is_tavily_tool_name,
    load_provider_proxy_policy_from_dotenv, load_tavily_api_key_from_dotenv, merge_generation,
    protocol_admits_builtin_web_search,
};
use vesicle_session::SessionError;
use vesicle_tools::ToolExecutionResult;

pub(super) const USAGE: &str = "\
Usage: vesicle-rust-dev provider discover [PROVIDER]
       vesicle-rust-dev provider complete --prompt TEXT [--provider ID] [--model ID] [--system TEXT] [--stream] [--reasoning-tier TIER] [--web-search] [--max-tokens N] [--temperature F]
       vesicle-rust-dev provider run PROJECT --engine ENGINE --prompt TEXT [--provider ID] [--model ID] [--session ID] [--stream] [--reasoning-tier TIER] [--web-search] [--permission-mode MANUAL|INERTIA|MOMENTUM|YOLO]
       vesicle-rust-dev provider web-tool TOOL --args-json JSON [--base-url URL]\n";

pub(super) fn run(args: &[OsString]) -> Result<Value, SessionError> {
    let mut iter = args.iter().map(OsString::as_os_str);
    let action = iter.next().and_then(OsStr::to_str).ok_or_else(usage)?;
    match action {
        "discover" => run_discover(iter),
        "complete" => run_complete(iter),
        "run" => run_loop(iter),
        "web-tool" => run_web_tool(iter),
        _ => Err(usage()),
    }
}

fn run_discover<'a>(mut args: impl Iterator<Item = &'a OsStr>) -> Result<Value, SessionError> {
    let provider_id = args.next().and_then(OsStr::to_str);
    if args.next().is_some() {
        return Err(usage());
    }
    let registry = ProviderRegistry::load().map_err(config_error)?;
    let selected = registry.select(provider_id, None).map_err(config_error)?;
    let protocol = ProviderProtocol::from_str(&selected.profile.protocol)
        .map_err(|msg| error("provider.unsupported_protocol", msg))?;
    let auth_method = selected
        .profile
        .auth_method
        .as_deref()
        .map(AuthMethod::from_str)
        .transpose()
        .map_err(|msg| error("provider.invalid_auth_method", msg))?;
    let environment = Dotenv::load().map_err(config_error)?;
    let api_key = selected
        .credential(&environment)
        .ok_or_else(|| {
            error(
                "provider.missing_credentials",
                format!("Missing API key for {}.", selected.profile.api_key_env),
            )
        })?
        .into_owned();
    let mut request = DiscoveryRequest::new(protocol, selected.base_url, api_key);
    request.auth_method = auth_method;
    request.user_agent = selected.profile.user_agent.clone();
    request.proxy_policy = Some(
        load_provider_proxy_policy_from_dotenv(&environment)
            .map_err(|err| error("provider.invalid_proxy", err.to_string()))?,
    );

    let runtime = build_runtime()?;
    let result = runtime
        .block_on(discover_models(&request))
        .map_err(|err| error("provider.discover_failed", err.to_string()))?;
    serde_json::to_value(result).map_err(|err| error("provider.output_failed", err.to_string()))
}

fn run_complete<'a>(mut args: impl Iterator<Item = &'a OsStr>) -> Result<Value, SessionError> {
    let mut flags = HashMap::new();
    let mut stream = false;
    let mut web_search = false;
    while let Some(arg) = args.next() {
        let flag = arg.to_str().ok_or_else(usage)?;
        match flag {
            "--stream" => stream = true,
            "--web-search" => web_search = true,
            "--provider" | "--model" | "--system" | "--prompt" | "--reasoning-tier"
            | "--max-tokens" | "--temperature" => {
                let value = args.next().and_then(OsStr::to_str).ok_or_else(usage)?;
                if flags.insert(flag, value).is_some() {
                    return Err(usage());
                }
            }
            _ => return Err(usage()),
        }
    }

    let prompt = flags.get("--prompt").copied().ok_or_else(usage)?;
    let mut adapter_config = load_adapter_config(
        flags.get("--provider").copied(),
        flags.get("--model").copied(),
    )?;
    if let Some(tier_raw) = flags.get("--reasoning-tier").copied() {
        adapter_config.default_reasoning_tier = Some(
            ReasoningTier::from_str(tier_raw)
                .map_err(|msg| error("provider.invalid_reasoning_tier", msg))?,
        );
    }
    if web_search {
        require_web_search_support(&adapter_config)?;
        adapter_config.default_web_search = true;
    }
    adapter_config.streaming = stream;

    let generation_override = parse_generation_override(
        flags.get("--max-tokens").copied(),
        flags.get("--temperature").copied(),
    )?;
    let merged_generation =
        merge_generation(adapter_config.default_generation, generation_override);

    let model_ref = ModelRef {
        provider: adapter_config.provider_id.clone(),
        model: adapter_config.model.clone(),
    };
    let system_blocks: Vec<String> = flags
        .get("--system")
        .copied()
        .map(str::to_owned)
        .into_iter()
        .collect();
    let messages = vec![VesicleMessage {
        role: MessageRole::User,
        content: prompt.to_owned(),
        kind: None,
        reasoning_content: None,
        thinking_blocks: None,
        tool_call_id: None,
        tool_ok: None,
        tool_calls: Vec::new(),
        provider_state: None,
        web_search: None,
        images: None,
    }];

    let adapter = create_core_provider_adapter(adapter_config.clone())
        .map_err(|err| error("provider.init_failed", err.to_string()))?;
    let request = ProviderRequest {
        id: "cli-complete",
        model: &model_ref,
        system: &system_blocks,
        messages: &messages,
        tools: &[],
        generation: merged_generation,
        reasoning_tier: adapter_config.default_reasoning_tier,
        web_search: adapter_config.default_web_search,
        project_root: None,
        cancel: None,
        on_retry: None,
    };

    let runtime = build_runtime()?;
    if stream {
        let mut events = Vec::new();
        let response = runtime
            .block_on(adapter.stream_async(&request, |event| events.push(event)))
            .map_err(|err| error("provider.request_failed", err.to_string()))?;
        Ok(json!({ "response": response, "events": events }))
    } else {
        let response = runtime
            .block_on(adapter.complete_async(&request))
            .map_err(|err| error("provider.request_failed", err.to_string()))?;
        Ok(json!({ "response": response }))
    }
}

fn run_loop<'a>(mut args: impl Iterator<Item = &'a OsStr>) -> Result<Value, SessionError> {
    let root = Path::new(args.next().ok_or_else(usage)?);
    let mut flags = HashMap::new();
    let mut stream = false;
    let mut web_search = false;
    while let Some(arg) = args.next() {
        let flag = arg.to_str().ok_or_else(usage)?;
        match flag {
            "--stream" => stream = true,
            "--web-search" => web_search = true,
            "--engine" | "--prompt" | "--provider" | "--model" | "--session"
            | "--reasoning-tier" | "--permission-mode" => {
                let value = args.next().and_then(OsStr::to_str).ok_or_else(usage)?;
                if flags.insert(flag, value).is_some() {
                    return Err(usage());
                }
            }
            _ => return Err(usage()),
        }
    }

    let engine = flags
        .get("--engine")
        .copied()
        .filter(|value| ENGINE_IDS.contains(value))
        .ok_or_else(usage)?;
    let prompt = flags.get("--prompt").copied().ok_or_else(usage)?;
    let permission_mode_override = flags
        .get("--permission-mode")
        .copied()
        .map(|value| serde_json::from_value(json!(value)).map_err(|_| usage()))
        .transpose()?;

    let config_dir = user_directory().map_err(|code| error(code, code))?;
    let config_path = Path::new(&config_dir);
    let bundle = bundled_root().map_err(|code| error(code, code))?;
    let selection = load_selection(root, config_path, &bundle).map_err(|code| error(code, code))?;
    let assets = AssetStack::new(&selection, root, config_path, &bundle);
    let (profile, system, _) =
        crate::prompt::load_engine_prompt(&assets, engine).map_err(SessionError::from)?;
    let engine_admits_web_search = profile
        .default_tools
        .iter()
        .any(|name| name == "web_search");

    let mut adapter_config = load_adapter_config(
        flags.get("--provider").copied(),
        flags.get("--model").copied(),
    )?;
    if let Some(tier_raw) = flags.get("--reasoning-tier").copied() {
        adapter_config.default_reasoning_tier = Some(
            ReasoningTier::from_str(tier_raw)
                .map_err(|msg| error("provider.invalid_reasoning_tier", msg))?,
        );
    }
    if web_search {
        require_web_search_support(&adapter_config)?;
        if !engine_admits_web_search {
            return Err(error(
                "provider.web_search_unsupported",
                format!(
                    "Engine '{engine}' does not include 'web_search' in its model-visible tool surface."
                ),
            ));
        }
        adapter_config.default_web_search = true;
    } else {
        adapter_config.default_web_search =
            adapter_config.default_web_search && engine_admits_web_search;
    }
    adapter_config.streaming = stream;
    adapter_config.project_root = Some(root.to_path_buf());
    adapter_config.session_id = flags.get("--session").copied().map(str::to_owned);

    let vision_enabled = adapter_config.vision_enabled;
    let builtin_search_enabled = adapter_config.default_web_search;
    let environment = Dotenv::load().map_err(config_error)?;
    let tavily_api_key = load_tavily_api_key_from_dotenv(&environment);
    let model_ref = ModelRef {
        provider: adapter_config.provider_id.clone(),
        model: adapter_config.model.clone(),
    };
    let mut provider = create_core_provider_adapter(adapter_config)
        .map_err(|err| error("provider.init_failed", err.to_string()))?;

    let mut tools = filesystem_tool_definitions();
    tools.retain(|tool| {
        profile.default_tools.iter().any(|name| name == tool.name())
            && (vision_enabled || tool.name() != "view_image")
    });
    tools.extend(filter_tavily_tools(
        engine,
        &profile.default_tools,
        WebSearchSurfaceOptions {
            builtin_search_enabled,
            tavily_configured: tavily_api_key.is_some(),
        },
    ));
    tools.extend(
        interaction_tool_definitions()
            .into_iter()
            .filter(|tool| match tool.name() {
                "request_confirmation" => !profile.stop_gates.is_empty(),
                _ => engine != "stage",
            }),
    );

    let mut web_executor = tavily_api_key.map(TavilyToolExecutor::new).transpose()?;
    let executor = GuardedFsToolExecutor::new(
        &assets,
        web_executor
            .as_mut()
            .map(|exec| exec as &mut dyn ToolExecutor),
    );
    let mut events: Vec<AgentLoopEvent> = Vec::new();
    let mut on_event = |event: AgentLoopEvent| events.push(event);
    let mut agent_loop = AgentLoop {
        options: LoopOptions {
            root,
            engine,
            stop_gates: &profile.stop_gates,
            validators: &profile.validators,
            user_config: config_path,
            model: model_ref,
            system: vec![system],
            system_suffix: Vec::new(),
            skill_catalog_snapshot: None,
            tools,
            permission: PermissionRuntimeOptions::default(),
            permission_mode_override,
            harness: Some(&selection.identity),
        },
        provider: &mut provider,
        prompt_cache: Default::default(),
        auto_compact: None,
        executor,
        shell_resolver: None,
        on_event: &mut on_event,
    };

    let result = agent_loop.run_prompt(flags.get("--session").copied(), prompt)?;
    Ok(json!({ "result": result, "events": events }))
}

fn load_adapter_config(
    provider: Option<&str>,
    model: Option<&str>,
) -> Result<ProviderAdapterConfig, SessionError> {
    let registry = ProviderRegistry::load().map_err(config_error)?;
    let selected = registry.select(provider, model).map_err(config_error)?;
    let environment = Dotenv::load().map_err(config_error)?;
    let api_key = selected
        .credential(&environment)
        .ok_or_else(|| {
            error(
                "provider.missing_credentials",
                format!("Missing API key for {}.", selected.profile.api_key_env),
            )
        })?
        .into_owned();
    let mut config = ProviderAdapterConfig::from_registry(&selected, api_key)
        .map_err(|msg| error("provider.config_invalid", msg))?;
    config.proxy_policy = Some(
        load_provider_proxy_policy_from_dotenv(&environment)
            .map_err(|err| error("provider.invalid_proxy", err.to_string()))?,
    );
    Ok(config)
}

fn run_web_tool<'a>(mut args: impl Iterator<Item = &'a OsStr>) -> Result<Value, SessionError> {
    let tool_name = args
        .next()
        .and_then(OsStr::to_str)
        .filter(|name| is_tavily_tool_name(name))
        .ok_or_else(usage)?;
    let mut flags = HashMap::new();
    while let Some(arg) = args.next() {
        let flag = arg.to_str().ok_or_else(usage)?;
        match flag {
            "--args-json" | "--base-url" => {
                let value = args.next().and_then(OsStr::to_str).ok_or_else(usage)?;
                if flags.insert(flag, value).is_some() {
                    return Err(usage());
                }
            }
            _ => return Err(usage()),
        }
    }
    let args_json = flags.get("--args-json").copied().ok_or_else(usage)?;
    let environment = Dotenv::load().map_err(config_error)?;
    let api_key = load_tavily_api_key_from_dotenv(&environment);
    let call = ToolCall {
        id: "cli-web-tool".to_owned(),
        name: tool_name.to_owned(),
        arguments: args_json.to_owned(),
    };
    let mut options = WebToolExecutionOptions {
        api_key: api_key.as_deref(),
        ..WebToolExecutionOptions::default()
    };
    if let Some(base_url) = flags.get("--base-url").copied() {
        options.base_url = base_url;
    }
    let runtime = build_runtime()?;
    let result = runtime.block_on(execute_web_tool(&call, &options));
    serde_json::to_value(result).map_err(|err| error("provider.output_failed", err.to_string()))
}

struct TavilyToolExecutor {
    api_key: String,
    runtime: tokio::runtime::Runtime,
}

impl TavilyToolExecutor {
    fn new(api_key: String) -> Result<Self, SessionError> {
        Ok(Self {
            api_key,
            runtime: build_runtime()?,
        })
    }
}

impl ToolExecutor for TavilyToolExecutor {
    fn execute(
        &mut self,
        call: &ToolCall,
        _context: ToolExecutionContext<'_>,
    ) -> ToolExecutionResult {
        if !is_tavily_tool_name(&call.name) {
            return ToolExecutionResult::failure(format!(
                "No executor is available for {}.",
                call.name
            ));
        }
        let options = WebToolExecutionOptions {
            api_key: Some(&self.api_key),
            ..WebToolExecutionOptions::default()
        };
        let outcome = self.runtime.block_on(execute_web_tool(call, &options));
        ToolExecutionResult {
            ok: outcome.ok,
            result: outcome.content,
            file_event: None,
            process_event: None,
            web_event: outcome
                .web_event
                .and_then(|event| serde_json::to_value(event).ok()),
            images: None,
        }
    }
}

fn parse_generation_override(
    max_tokens: Option<&str>,
    temperature: Option<&str>,
) -> Result<Option<GenerationDefaults>, SessionError> {
    let max_tokens = max_tokens
        .map(|raw| {
            raw.parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v > 0.0 && v.fract() == 0.0)
                .ok_or_else(|| error("provider.invalid_max_tokens", "Invalid --max-tokens value."))
        })
        .transpose()?;
    let temperature = temperature
        .map(|raw| {
            raw.parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(|| {
                    error(
                        "provider.invalid_temperature",
                        "Invalid --temperature value.",
                    )
                })
        })
        .transpose()?;
    if max_tokens.is_none() && temperature.is_none() {
        Ok(None)
    } else {
        Ok(Some(GenerationDefaults {
            max_tokens,
            temperature,
        }))
    }
}

fn require_web_search_support(config: &ProviderAdapterConfig) -> Result<(), SessionError> {
    if !protocol_admits_builtin_web_search(config.protocol, config.responses_profile) {
        let detail = match config.responses_profile {
            Some(profile) => format!(
                "Protocol '{}' with profile '{}' does not admit provider-native built-in web search.",
                config.protocol, profile
            ),
            None => format!(
                "Protocol '{}' does not support provider-native built-in web search in the core provider runtime.",
                config.protocol
            ),
        };
        return Err(error("provider.web_search_unsupported", detail));
    }
    if !config.builtin_web_search_capable {
        return Err(error(
            "provider.web_search_unsupported",
            format!(
                "Model '{}/{}' does not declare capabilities.builtinWebSearch: true.",
                config.provider_id, config.model
            ),
        ));
    }
    Ok(())
}

fn build_runtime() -> Result<tokio::runtime::Runtime, SessionError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| error("provider.runtime_failed", err.to_string()))
}

fn config_error(err: vesicle_config::ConfigError) -> SessionError {
    let mut session_err = SessionError::new(err.code, err.code);
    session_err.line = err.line;
    session_err
}

fn error(code: &'static str, message: impl Into<String>) -> SessionError {
    SessionError::new(code, message)
}

fn usage() -> SessionError {
    SessionError::new("provider.usage", USAGE.trim())
}
