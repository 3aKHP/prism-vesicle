//! Unified host tool executor routing Process, Skills, MCP, Tavily Web, and
//! SubAgent tool calls through the live Registries.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use vesicle_agent_loop::{
    executor::{HostMutationGuard, ToolExecutionContext, ToolExecutor},
    provider::{ModelRef, ProviderAdapter, ToolCall, ToolDefinition, VesicleMessage},
};
use vesicle_checkpoints::file_history::{FileCheckpointManager, file_checkpointing_enabled};
use vesicle_compact::GenerationDefaults;
use vesicle_mcp::{
    McpCancellation, McpExecutionContext, McpOutputPersistenceOptions, McpPermissionApprover,
    McpRegistry, McpToolCall,
};
use vesicle_permissions::{
    PermissionMode, PermissionRequest, PermissionResolution, PermissionRuntimeOptions,
    ToolPermissionBroker, timestamp,
};
use vesicle_process::{
    manager::ProcessManager,
    runtime::ProcessCancellation,
    tools::{ShellExecOptions, execute_shell_exec, execute_shell_output, execute_shell_stop},
};
use vesicle_providers::{
    CancelToken, ProviderAdapterConfig, WebToolExecutionOptions, create_core_provider_adapter,
    execute_web_tool, is_tavily_tool_name, tavily_tool_definitions,
};
use vesicle_session::{SnapshotOptions, load_session_snapshot};
use vesicle_skills::{
    ActivationRegistry, ResolvedSkillCatalog, SkillToolResult, SkillToolRuntimeOptions,
    default_self_invocation_env, execute_activate_skill, execute_read_skill_resource,
    execute_run_skill_script,
};
use vesicle_subagents::{
    AgentCancellation, AgentInvocationContext, AgentManager, BeforeMutationHook,
    ChildExtraToolExecutor, ChildProviderFactory, HarnessRuntimeContext, execute_agent_tool,
    is_agent_tool,
};
use vesicle_tools::{PreMutationHook, ToolExecutionResult};

/// Approver used by `HostCompositeToolExecutor` and `HostChildExtraToolExecutor`
/// ONLY after `AgentLoop` or `execute_child_tool` has already enforced
/// `PermissionMode` and obtained policy or user approval.
struct HostPreApprovedMcpApprover;

impl McpPermissionApprover for HostPreApprovedMcpApprover {
    fn approve(&self, _request: &PermissionRequest) -> PermissionResolution {
        PermissionResolution::AllowOnce {
            resolved_at: timestamp(),
        }
    }
}

/// Bridges `AgentManager`'s path-ownership claims into `GuardedFsToolExecutor`.
pub struct AgentPathOwnershipGuard {
    manager: Arc<AgentManager>,
    owner_id: String,
}

impl AgentPathOwnershipGuard {
    pub fn new(manager: Arc<AgentManager>, owner_id: impl Into<String>) -> Self {
        Self {
            manager,
            owner_id: owner_id.into(),
        }
    }
}

impl HostMutationGuard for AgentPathOwnershipGuard {
    fn claim(&self, paths: &[String]) -> Result<(), String> {
        self.manager.claim_host_mutation(&self.owner_id, paths)
    }

    fn release(&self) {
        self.manager.release_host_mutations(&self.owner_id);
    }
}

/// Bridges live `McpRegistry` (and configured Tavily web tools) into child
/// SubAgents via `vesicle_subagents::ChildExtraToolExecutor`.
pub struct HostChildExtraToolExecutor {
    mcp_registry: Option<Arc<McpRegistry>>,
    mcp_output_persistence: Option<McpOutputPersistenceOptions>,
    tavily_api_key: Option<String>,
    tavily_base_url: Option<String>,
    permission_mode: PermissionMode,
    session_id: String,
    runtime: Arc<tokio::runtime::Runtime>,
}

impl HostChildExtraToolExecutor {
    pub fn new(
        mcp_registry: Option<Arc<McpRegistry>>,
        mcp_output_persistence: Option<McpOutputPersistenceOptions>,
        tavily_api_key: Option<String>,
        tavily_base_url: Option<String>,
        permission_mode: PermissionMode,
        session_id: String,
        runtime: Arc<tokio::runtime::Runtime>,
    ) -> Self {
        Self {
            mcp_registry,
            mcp_output_persistence,
            tavily_api_key,
            tavily_base_url,
            permission_mode,
            session_id,
            runtime,
        }
    }
}

impl ChildExtraToolExecutor for HostChildExtraToolExecutor {
    fn definitions(&self) -> Vec<ToolDefinition> {
        let mut defs = Vec::new();
        if let Some(ref registry) = self.mcp_registry {
            for mcp_def in registry.definitions() {
                if let Ok(val) = serde_json::to_value(&mcp_def)
                    && let Ok(def) = serde_json::from_value::<ToolDefinition>(val)
                {
                    defs.push(def);
                }
            }
        }
        if self.tavily_api_key.is_some() {
            defs.extend(tavily_tool_definitions());
        }
        defs
    }

    fn has_tool(&self, name: &str) -> bool {
        self.mcp_registry
            .as_ref()
            .is_some_and(|registry| registry.has_tool(name))
            || (self.tavily_api_key.is_some() && is_tavily_tool_name(name))
    }

    fn execute(
        &self,
        call: &ToolCall,
        root_dir: &Path,
        vision_enabled: bool,
        cancellation: &AgentCancellation,
    ) -> ToolExecutionResult {
        if let Some(ref registry) = self.mcp_registry
            && registry.has_tool(&call.name)
        {
            let mcp_cancel = McpCancellation::new();
            if cancellation.is_cancelled() {
                mcp_cancel.cancel();
            }
            let forward_cancel = mcp_cancel.clone();
            let child_cancel = cancellation.clone();
            let exec_ctx = McpExecutionContext {
                root_dir: root_dir.to_path_buf(),
                vision_enabled,
                permission_mode: self.permission_mode,
                session_id: self.session_id.clone(),
                permission_approver: Some(Arc::new(HostPreApprovedMcpApprover)),
                cancel: Some(mcp_cancel),
                output_persistence: self.mcp_output_persistence.clone(),
            };
            let mcp_call = McpToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            };
            let registry = Arc::clone(registry);
            return self.runtime.block_on(async move {
                let forwarder = tokio::spawn(async move {
                    child_cancel.cancelled().await;
                    forward_cancel.cancel();
                });
                let outcome = registry.execute(&mcp_call, &exec_ctx).await;
                forwarder.abort();
                match outcome {
                    Ok(res) => mcp_result_to_tool_execution(res),
                    Err(err) => ToolExecutionResult::failure(err.message),
                }
            });
        }

        if is_tavily_tool_name(&call.name) {
            return execute_tavily_call(
                &self.runtime,
                call,
                self.tavily_api_key.as_deref(),
                self.tavily_base_url.as_deref(),
                Some(cancellation),
            );
        }

        ToolExecutionResult::failure(format!("No child executor is available for {}.", call.name))
    }
}

/// Real `ChildProviderFactory` that constructs a fresh `CoreProviderAdapter`
/// per child SubAgent session (inheriting the parent's protocol, base URL,
/// credentials, proxy policy, and capabilities).
pub fn build_child_provider_factory(
    base_config: ProviderAdapterConfig,
    project_root: PathBuf,
) -> ChildProviderFactory {
    Arc::new(move |child_session_id: &str| {
        let mut child_cfg = base_config.clone();
        child_cfg.streaming = false;
        child_cfg.project_root = Some(project_root.clone());
        child_cfg.session_id = Some(child_session_id.to_owned());
        let adapter = create_core_provider_adapter(child_cfg).map_err(|err| err.to_string())?;
        Ok(Box::new(adapter) as Box<dyn ProviderAdapter + Send>)
    })
}

/// Composite host executor plugged into `GuardedFsToolExecutor::new(&assets, Some(&mut composite))`.
pub struct HostCompositeToolExecutor<'a> {
    pub runtime: Arc<tokio::runtime::Runtime>,
    pub process_manager: Option<&'a ProcessManager>,
    pub process_cancellation: ProcessCancellation,
    pub skill_catalog: ResolvedSkillCatalog,
    pub skill_activations: Arc<ActivationRegistry>,
    pub mcp_registry: Option<Arc<McpRegistry>>,
    pub mcp_output_persistence: Option<McpOutputPersistenceOptions>,
    pub tavily_api_key: Option<String>,
    pub tavily_base_url: Option<String>,
    pub agent_manager: Arc<AgentManager>,
    pub permission_broker: Arc<ToolPermissionBroker>,
    pub harness_runtime: Option<Arc<HarnessRuntimeContext>>,
    pub child_provider_factory: ChildProviderFactory,
    pub user_config_dir: PathBuf,
    pub bundle_dir: PathBuf,
    pub model: ModelRef,
    pub provider_protocol: String,
    pub vision_enabled: bool,
    pub built_in_search_enabled: bool,
    pub generation: Option<GenerationDefaults>,
    pub permission: PermissionRuntimeOptions,
    pub parent_tool_definitions: Vec<ToolDefinition>,
}

impl ToolExecutor for HostCompositeToolExecutor<'_> {
    fn process_manager(&self) -> Option<&ProcessManager> {
        self.process_manager
    }

    fn execute(
        &mut self,
        call: &ToolCall,
        context: ToolExecutionContext<'_>,
    ) -> ToolExecutionResult {
        match call.name.as_str() {
            "shell_exec" | "shell_output" | "shell_stop" => self.execute_process(call, &context),
            "activate_skill" | "read_skill_resource" | "run_skill_script" => {
                self.execute_skill(call, &context)
            }
            name if is_tavily_tool_name(name) => execute_tavily_call(
                &self.runtime,
                call,
                self.tavily_api_key.as_deref(),
                self.tavily_base_url.as_deref(),
                None,
            ),
            name if is_agent_tool(name) => self.execute_subagent(call, &context),
            name if self
                .mcp_registry
                .as_ref()
                .is_some_and(|registry| registry.has_tool(name)) =>
            {
                self.execute_mcp(call, &context)
            }
            _ => {
                ToolExecutionResult::failure(format!("No executor is available for {}.", call.name))
            }
        }
    }
}

impl HostCompositeToolExecutor<'_> {
    fn execute_process(
        &self,
        call: &ToolCall,
        context: &ToolExecutionContext<'_>,
    ) -> ToolExecutionResult {
        let Some(manager) = self.process_manager else {
            return ToolExecutionResult::failure("Host process runtime is not enabled.");
        };
        let session_id = Some(context.session_id);
        self.runtime.block_on(async {
            match call.name.as_str() {
                "shell_exec" if context.shell_plan.is_some() => {
                    execute_shell_exec(
                        context.root,
                        &call.id,
                        &call.arguments,
                        ShellExecOptions {
                            interpreter: context.shell_interpreter,
                            approved_plan: context.shell_plan,
                            manager: Some(manager),
                            session_id,
                            cancellation: self.process_cancellation.clone(),
                        },
                    )
                    .await
                }
                "shell_exec" => {
                    ToolExecutionResult::failure("A host shell execution plan is required.")
                }
                "shell_output" => {
                    execute_shell_output(
                        manager,
                        session_id,
                        &call.arguments,
                        &self.process_cancellation,
                    )
                    .await
                }
                "shell_stop" => execute_shell_stop(manager, session_id, &call.arguments).await,
                _ => unreachable!("process dispatch"),
            }
        })
    }

    fn execute_skill(
        &self,
        call: &ToolCall,
        context: &ToolExecutionContext<'_>,
    ) -> ToolExecutionResult {
        let mut options = SkillToolRuntimeOptions::new(
            &self.skill_catalog,
            &self.skill_activations,
            context.session_id,
        );
        options.cancellation = self.process_cancellation.clone();
        options.self_invocation_env = default_self_invocation_env();

        let outcome = match call.name.as_str() {
            "activate_skill" => execute_activate_skill(&call.id, &call.arguments, &options),
            "read_skill_resource" => {
                execute_read_skill_resource(&call.id, &call.arguments, &options)
            }
            "run_skill_script" => self.runtime.block_on(execute_run_skill_script(
                context.root,
                &call.id,
                &call.arguments,
                &options,
            )),
            _ => unreachable!("skill dispatch"),
        };
        skill_result_to_tool_execution(outcome)
    }

    fn execute_mcp(
        &self,
        call: &ToolCall,
        context: &ToolExecutionContext<'_>,
    ) -> ToolExecutionResult {
        let Some(ref registry) = self.mcp_registry else {
            return ToolExecutionResult::failure(format!("Unknown MCP tool: {}", call.name));
        };
        let exec_ctx = McpExecutionContext {
            root_dir: context.root.to_path_buf(),
            vision_enabled: self.vision_enabled,
            permission_mode: self.permission.mode,
            session_id: context.session_id.to_owned(),
            permission_approver: Some(Arc::new(HostPreApprovedMcpApprover)),
            cancel: None,
            output_persistence: self.mcp_output_persistence.clone(),
        };
        let mcp_call = McpToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
        };
        match self
            .runtime
            .block_on(registry.execute(&mcp_call, &exec_ctx))
        {
            Ok(result) => mcp_result_to_tool_execution(result),
            Err(error) => ToolExecutionResult::failure(error.message),
        }
    }

    fn execute_subagent(
        &self,
        call: &ToolCall,
        context: &ToolExecutionContext<'_>,
    ) -> ToolExecutionResult {
        let parent_messages: Vec<VesicleMessage> =
            load_session_snapshot(context.root, context.session_id, SnapshotOptions::default())
                .ok()
                .and_then(|snapshot| serde_json::from_value(snapshot["messages"].clone()).ok())
                .unwrap_or_default();

        let extra_tools: Option<Arc<dyn ChildExtraToolExecutor>> =
            if self.mcp_registry.is_some() || self.tavily_api_key.is_some() {
                Some(Arc::new(HostChildExtraToolExecutor::new(
                    self.mcp_registry.clone(),
                    self.mcp_output_persistence.clone(),
                    self.tavily_api_key.clone(),
                    self.tavily_base_url.clone(),
                    self.permission.mode,
                    context.session_id.to_owned(),
                    Arc::clone(&self.runtime),
                )))
            } else {
                None
            };

        let before_mutation: Option<BeforeMutationHook> = if file_checkpointing_enabled()
            && let Some(message_id) = context.checkpoint_message_id
        {
            let root = context.root.to_path_buf();
            let parent_session_id = context.session_id.to_owned();
            let message_id = message_id.to_owned();
            Some(Arc::new(move |paths: &[String]| {
                let mut manager =
                    FileCheckpointManager::open(&root, &parent_session_id, &message_id)
                        .map_err(|err| err.to_string())?;
                manager.before_mutate(paths)
            }))
        } else {
            None
        };

        let invocation = AgentInvocationContext {
            root_dir: context.root.to_path_buf(),
            user_config_dir: self.user_config_dir.clone(),
            bundle_dir: self.bundle_dir.clone(),
            parent_engine: context.engine.to_owned(),
            model: self.model.clone(),
            provider_protocol: self.provider_protocol.clone(),
            vision_enabled: self.vision_enabled,
            built_in_search_enabled: self.built_in_search_enabled,
            generation: self.generation,
            parent_tool_definitions: self.parent_tool_definitions.clone(),
            parent_system_prompt: context.parent_system_prompt.to_owned(),
            parent_messages,
            parent_signal: None,
            before_mutation,
            permission: self.permission.clone(),
            permission_broker: Some(Arc::clone(&self.permission_broker)),
            harness: self.harness_runtime.clone(),
            extra_tools,
            provider_factory: Some(Arc::clone(&self.child_provider_factory)),
        };

        let result = self.runtime.block_on(execute_agent_tool(
            call,
            &self.agent_manager,
            context.session_id,
            invocation,
        ));
        ToolExecutionResult {
            ok: result.ok,
            result: result.content,
            file_event: None,
            process_event: None,
            web_event: None,
            mcp_event: None,
            skill_event: None,
            agent_event: result.agent_event,
            images: None,
        }
    }
}

fn execute_tavily_call(
    runtime: &tokio::runtime::Runtime,
    call: &ToolCall,
    api_key: Option<&str>,
    base_url: Option<&str>,
    cancellation: Option<&AgentCancellation>,
) -> ToolExecutionResult {
    let cancel_token = cancellation.map(|signal| {
        let token = CancelToken::new();
        if signal.is_cancelled() {
            token.cancel();
        }
        token
    });
    let outcome = runtime.block_on(async {
        let forwarder = match (cancellation, cancel_token.as_ref()) {
            (Some(signal), Some(token)) => {
                let signal = signal.clone();
                let token = token.clone();
                Some(tokio::spawn(async move {
                    signal.cancelled().await;
                    token.cancel();
                }))
            }
            _ => None,
        };
        let mut options = WebToolExecutionOptions {
            api_key,
            cancel: cancel_token.as_ref(),
            ..WebToolExecutionOptions::default()
        };
        if let Some(url) = base_url {
            options.base_url = url;
        }
        let outcome = execute_web_tool(call, &options).await;
        if let Some(handle) = forwarder {
            handle.abort();
        }
        outcome
    });
    ToolExecutionResult {
        ok: outcome.ok,
        result: outcome.content,
        file_event: None,
        process_event: None,
        web_event: outcome
            .web_event
            .and_then(|event| serde_json::to_value(event).ok()),
        mcp_event: None,
        skill_event: None,
        agent_event: None,
        images: None,
    }
}

fn mcp_result_to_tool_execution(result: vesicle_mcp::McpToolResult) -> ToolExecutionResult {
    ToolExecutionResult {
        ok: result.ok,
        result: result.content,
        file_event: None,
        process_event: None,
        web_event: None,
        mcp_event: result
            .mcp_event
            .and_then(|event| serde_json::to_value(event).ok()),
        skill_event: None,
        agent_event: None,
        images: result.images,
    }
}

fn skill_result_to_tool_execution(result: SkillToolResult) -> ToolExecutionResult {
    ToolExecutionResult {
        ok: result.ok,
        result: result.content,
        file_event: None,
        process_event: result.process_event,
        web_event: None,
        mcp_event: None,
        skill_event: result
            .skill_event
            .and_then(|event| serde_json::to_value(event).ok()),
        agent_event: None,
        images: None,
    }
}
