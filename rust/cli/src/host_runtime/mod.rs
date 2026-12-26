//! Unified real-Registry Rust Host assembling all S3 domain crates
//! (`vesicle-harness`, `vesicle-instructions`, `vesicle-tools`, `vesicle-process`,
//! `vesicle-skills`, `vesicle-mcp`, `vesicle-providers`, `vesicle-subagents`,
//! `vesicle-quality`, `vesicle-stage`) behind a single cohesive runtime.

pub mod compaction;
pub mod executor;
pub mod surface;

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use serde_json::Value;
use vesicle_agent_loop::{
    AgentLoop, AgentLoopEvent, AutoCompactOptions, LoopOptions, ResolveEngineSwitchResult,
    RunPromptResult, TurnPromptCache,
    executor::GuardedFsToolExecutor,
    interactions::{GateResolution, UserQuestionAnswer},
    provider::ModelRef,
};
use vesicle_compact::{
    Cancellation, CompactSession, CompactionBackend, CompactionSummarizer, ConversationCompact,
    GenerationDefaults, ModelLimits, NativeCompactionHook, compact_conversation_with_skills,
};
use vesicle_config::{ProjectPreferences, project_preferences_at};
use vesicle_harness::{AssetStack, QualityMode, Selection, bundled_root, load_selection};
use vesicle_mcp::{
    McpConfig, McpOutputPersistenceOptions, McpRegistry, McpRegistryOptions,
    create_mcp_registry_for_engine,
};
use vesicle_permissions::{
    PermissionMode, PermissionResolution, PermissionRuntimeOptions, ToolPermissionBroker, new_uuid,
    restore_permission_mode,
};
use vesicle_process::{
    manager::ProcessManager, runtime::ProcessCancellation, shell_profile::HostShellPlanResolver,
};
use vesicle_providers::{ProviderAdapterConfig, create_core_provider_adapter};
use vesicle_quality::{
    BoundQualityEvaluation, ExperimentalQualityProfileSnapshot, LiveTitleOutcome,
    PendingQualityRecovery, QualityDecisionAction, QualityDecisionSettlement, QualityRewriteState,
    QualityRuntimeContext, evaluate_bound_quality, load_quality_runtime_from_pack,
    maybe_generate_session_title, quality_mode_for_engine, record_quality_event,
    recover_pending_quality, settle_quality_decision,
};
use vesicle_session::{SessionError, SessionStore, SnapshotOptions, load_session_snapshot};
use vesicle_skills::{
    ActivationRegistry, ResolveFilesystemSkillsOptions, SessionCatalogRegistry, SessionSkillMount,
    parse_skill_catalog_snapshot, prepare_skill_compaction_reattach,
};
use vesicle_subagents::{
    AgentContinuationScheduler, AgentDeliveryError, AgentInboxEntry, AgentManager,
    AgentManagerOptions, AgentMetadata, AgentRuntimeEvent, AgentStore, HarnessRuntimeContext,
    load_harness_runtime_context, persist_agent_results_packet,
};

use self::{
    compaction::{ProviderCompactionSummarizer, responses_native_hook},
    executor::{AgentPathOwnershipGuard, HostCompositeToolExecutor, build_child_provider_factory},
    surface::{ResolvedHostSurface, SurfaceInputs, resolve_host_surface},
};

/// Configuration used to initialize a real-Registry `HostRuntime`.
pub struct HostRuntimeOptions {
    pub project_root: PathBuf,
    pub user_config_dir: PathBuf,
    pub bundle_dir: Option<PathBuf>,
    pub engine: String,
    pub mcp_config_override: Option<McpConfig>,
    pub mcp_session_id_for_persistence: Option<String>,
    pub max_concurrent_subagents: Option<usize>,
}

/// Per-turn execution parameters for `HostRuntime::run_turn` and continuations.
#[derive(Clone)]
pub struct HostTurnOptions {
    pub session_id: Option<String>,
    pub prompt: String,
    pub adapter_config: ProviderAdapterConfig,
    pub permission: PermissionRuntimeOptions,
    pub permission_mode_override: Option<PermissionMode>,
    pub context_window: Option<f64>,
    pub auto_compact_limits: Option<ModelLimits>,
    pub auto_compact_generation: Option<GenerationDefaults>,
    pub tavily_api_key: Option<String>,
    pub tavily_base_url: Option<String>,
    pub enable_quality_guard: bool,
    pub enable_auto_title: bool,
}

/// Manual compaction parameters for `HostRuntime::compact_session`.
pub struct HostCompactionOptions {
    pub adapter_config: ProviderAdapterConfig,
    pub instructions: Option<String>,
    pub context_window: Option<f64>,
    pub enable_remote_compact: bool,
    pub summary_override: Option<String>,
}

/// Complete observable outcome of a `HostRuntime` turn.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostTurnOutcome {
    pub session_id: String,
    pub result: RunPromptResult,
    pub events: Vec<AgentLoopEvent>,
    pub tool_names: Vec<String>,
    pub system_blocks: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality_outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_outcome: Option<LiveTitleOutcome>,
}

/// Result of draining background SubAgent inbox completions into a parent session.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundAgentDelivery {
    pub delivered_record_uuids: Vec<String>,
    pub packets: Vec<String>,
    pub entries: Vec<AgentInboxEntry>,
}

/// Unified real-Registry Rust Host.
pub struct HostRuntime {
    project_root: PathBuf,
    user_config_dir: PathBuf,
    bundle_dir: PathBuf,
    host_assets_dir: PathBuf,
    engine: String,
    selection: Arc<Selection>,
    harness_runtime: Option<Arc<HarnessRuntimeContext>>,
    quality_runtime: Option<QualityRuntimeContext>,
    skill_catalogs: Arc<SessionCatalogRegistry>,
    skill_activations: Arc<ActivationRegistry>,
    permission_broker: Arc<ToolPermissionBroker>,
    agent_manager: Arc<AgentManager>,
    agent_events: Arc<Mutex<Vec<AgentRuntimeEvent>>>,
    recovered_agents: Vec<AgentMetadata>,
    mcp_registry: Option<Arc<McpRegistry>>,
    process_manager: Option<ProcessManager>,
    prompt_cache: TurnPromptCache,
    runtime: Arc<tokio::runtime::Runtime>,
    closed: AtomicBool,
}

impl HostRuntime {
    /// Initialize the Host, verify the active Harness, recover interrupted
    /// SubAgents, load the Quality Guard runtime, and connect MCP servers for
    /// the active Engine (Stage strictly skips MCP connections).
    pub fn new(options: HostRuntimeOptions) -> Result<Self, SessionError> {
        let bundle_dir = match options.bundle_dir {
            Some(dir) => dir,
            None => resolve_bundle_root(&options.project_root)?,
        };
        let host_assets_dir = crate::runtime_paths::resolve_host_assets_dir(&bundle_dir);

        let selection =
            load_selection(&options.project_root, &options.user_config_dir, &bundle_dir).map_err(
                |code| SessionError::new(code, format!("Harness verification failed: {code}")),
            )?;

        let harness_runtime = load_harness_runtime_context(&selection).ok().map(Arc::new);
        let quality_runtime =
            load_quality_runtime_from_pack(&selection.pack, &selection.baseline_directory).ok();

        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .map_err(|err| SessionError::new("host.runtime_failed", err.to_string()))?,
        );

        let agent_store = AgentStore::new(&options.project_root);
        let recovered_agents = agent_store
            .recover_interrupted()
            .map_err(|msg| SessionError::new("subagent.recovery_failed", msg))?;

        let agent_events: Arc<Mutex<Vec<AgentRuntimeEvent>>> = Arc::default();
        let sink = Arc::clone(&agent_events);
        let agent_manager = AgentManager::with_default_runner(
            agent_store,
            AgentManagerOptions {
                max_concurrent: options
                    .max_concurrent_subagents
                    .unwrap_or(vesicle_subagents::DEFAULT_MAX_CONCURRENT),
                on_event: Some(Arc::new(move |event| {
                    sink.lock().unwrap_or_else(|e| e.into_inner()).push(event);
                })),
            },
        )
        .map_err(|msg| SessionError::new("subagent.init_failed", msg))?;

        // Stage stays strictly tool-less and never connects MCP servers.
        let mcp_registry = if options.engine == "stage" {
            None
        } else {
            let prefs = project_preferences_at(&options.project_root).unwrap_or_default();
            let mcp_options = McpRegistryOptions {
                cancel: None,
                output_persistence: prefs
                    .mcp_output_persistence
                    .then_some(options.mcp_session_id_for_persistence)
                    .flatten()
                    .map(|session_id| McpOutputPersistenceOptions {
                        session_id,
                        auto_truncate: prefs.mcp_output_auto_truncate,
                    }),
            };
            let connected = runtime.block_on(async {
                match options.mcp_config_override {
                    Some(ref config) => {
                        McpRegistry::from_config(config, Some(&options.engine), mcp_options).await
                    }
                    None => create_mcp_registry_for_engine(&options.engine, mcp_options).await,
                }
            });
            match connected {
                Ok(registry)
                    if !registry.definitions().is_empty() || !registry.statuses().is_empty() =>
                {
                    Some(Arc::new(registry))
                }
                Ok(_) => None,
                Err(error) => {
                    return Err(SessionError::new("mcp.init_failed", error.message));
                }
            }
        };

        Ok(Self {
            project_root: options.project_root,
            user_config_dir: options.user_config_dir,
            bundle_dir,
            host_assets_dir,
            engine: options.engine,
            selection: Arc::new(selection),
            harness_runtime,
            quality_runtime,
            skill_catalogs: Arc::new(SessionCatalogRegistry::new()),
            skill_activations: Arc::new(ActivationRegistry::new()),
            permission_broker: Arc::new(ToolPermissionBroker::default()),
            agent_manager,
            agent_events,
            recovered_agents,
            mcp_registry,
            process_manager: None,
            prompt_cache: TurnPromptCache::default(),
            runtime,
            closed: AtomicBool::new(false),
        })
    }

    /// Check whether the active Engine profile includes `web_search` in its
    /// declared model-visible tool surface.
    pub fn engine_admits_web_search(&self) -> Result<bool, SessionError> {
        let assets = self.asset_stack();
        let (profile, _, _) =
            crate::prompt::load_engine_prompt(&assets, &self.engine).map_err(SessionError::from)?;
        Ok(profile
            .default_tools
            .iter()
            .any(|name| name == "web_search"))
    }

    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    pub fn user_config_dir(&self) -> &Path {
        &self.user_config_dir
    }

    pub fn bundle_dir(&self) -> &Path {
        &self.bundle_dir
    }

    pub fn host_assets_dir(&self) -> &Path {
        &self.host_assets_dir
    }

    pub fn engine(&self) -> &str {
        &self.engine
    }

    pub fn load_engine_system_prompt(&self) -> Option<String> {
        let assets = self.asset_stack();
        crate::prompt::load_engine_prompt(&assets, &self.engine)
            .ok()
            .map(|(_, system, _)| system)
    }

    pub fn selection(&self) -> &Selection {
        &self.selection
    }

    pub fn selection_arc(&self) -> &Arc<Selection> {
        &self.selection
    }

    pub fn skill_catalogs(&self) -> &Arc<SessionCatalogRegistry> {
        &self.skill_catalogs
    }

    pub fn skill_activations(&self) -> &Arc<ActivationRegistry> {
        &self.skill_activations
    }

    pub fn permission_broker(&self) -> &Arc<ToolPermissionBroker> {
        &self.permission_broker
    }

    pub fn agent_manager(&self) -> &Arc<AgentManager> {
        &self.agent_manager
    }

    pub fn recovered_agents(&self) -> &[AgentMetadata] {
        &self.recovered_agents
    }

    pub fn recorded_agent_events(&self) -> Vec<AgentRuntimeEvent> {
        self.agent_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn mcp_registry(&self) -> Option<&Arc<McpRegistry>> {
        self.mcp_registry.as_ref()
    }

    pub fn quality_runtime(&self) -> Option<&QualityRuntimeContext> {
        self.quality_runtime.as_ref()
    }

    /// Inspect the live Registry-assembled tool surface and prompt components
    /// for a session without running a provider turn.
    pub fn inspect_surface(
        &self,
        session_id: &str,
        adapter_config: &ProviderAdapterConfig,
        permission: &PermissionRuntimeOptions,
        context_window: Option<f64>,
        tavily_configured: bool,
    ) -> Result<ResolvedHostSurface, SessionError> {
        let snapshot = self.load_snapshot_or_null(session_id)?;
        let assets = self.asset_stack();
        let prefs = self.project_preferences();
        resolve_host_surface(&SurfaceInputs {
            project_root: &self.project_root,
            user_config_dir: &self.user_config_dir,
            host_assets_dir: &self.host_assets_dir,
            assets: &assets,
            engine: &self.engine,
            session_id,
            snapshot: &snapshot,
            adapter_config,
            permission,
            context_window,
            tavily_configured,
            skill_catalogs: &self.skill_catalogs,
            skill_activations: &self.skill_activations,
            mcp_registry: self.mcp_registry.as_deref(),
            mcp_output_persistence: prefs.mcp_output_persistence,
        })
    }

    /// Execute one full real-Registry prompt turn (or resume an existing session).
    pub fn run_turn(&mut self, options: HostTurnOptions) -> Result<HostTurnOutcome, SessionError> {
        self.run_turn_with_observer(options, None)
    }

    /// Execute a prompt turn while forwarding each `AgentLoopEvent` live.
    pub fn run_turn_with_observer(
        &mut self,
        options: HostTurnOptions,
        observer: Option<&mut dyn FnMut(&AgentLoopEvent)>,
    ) -> Result<HostTurnOutcome, SessionError> {
        self.run_turn_with_prompt_options(options, None, None, observer)
    }

    /// Execute a prompt turn with optional explicit rewind `parent_uuid`,
    /// validated image attachment metadata, and live `AgentLoopEvent` forwarding.
    pub fn run_turn_with_prompt_options(
        &mut self,
        options: HostTurnOptions,
        parent_uuid: Option<Option<String>>,
        images: Option<Vec<Value>>,
        observer: Option<&mut dyn FnMut(&AgentLoopEvent)>,
    ) -> Result<HostTurnOutcome, SessionError> {
        let session_id = match options.session_id.clone() {
            Some(id) => id,
            None => format!(
                "session_{}",
                new_uuid()
                    .map_err(|err| SessionError::new("session.random_failed", err.to_string()))?
            ),
        };
        self.execute_loop_action(session_id, options, observer, |agent_loop, id, prompt| {
            let parent_ref = parent_uuid.as_ref().map(|opt| opt.as_deref());
            agent_loop.run_prompt_with_options(Some(id), prompt, parent_ref, images)
        })
    }

    /// Regenerate an authored user turn on the active branch (`Ctrl+R`).
    pub fn regenerate_turn_with_observer(
        &mut self,
        session_id: &str,
        user_record_uuid: &str,
        options: HostTurnOptions,
        observer: Option<&mut dyn FnMut(&AgentLoopEvent)>,
    ) -> Result<HostTurnOutcome, SessionError> {
        let user_uuid = user_record_uuid.to_owned();
        self.execute_loop_action(
            session_id.to_owned(),
            options,
            observer,
            |agent_loop, id, _| agent_loop.regenerate_turn(id, &user_uuid),
        )
    }

    /// Resume a session paused on a durable tool permission request.
    pub fn resolve_permission(
        &mut self,
        session_id: &str,
        request_id: &str,
        plan_hash: Option<&str>,
        resolution: PermissionResolution,
        options: HostTurnOptions,
    ) -> Result<HostTurnOutcome, SessionError> {
        self.resolve_permission_with_observer(
            session_id, request_id, plan_hash, resolution, options, None,
        )
    }

    /// Resume a durable permission pause while forwarding live events.
    pub fn resolve_permission_with_observer(
        &mut self,
        session_id: &str,
        request_id: &str,
        plan_hash: Option<&str>,
        resolution: PermissionResolution,
        options: HostTurnOptions,
        observer: Option<&mut dyn FnMut(&AgentLoopEvent)>,
    ) -> Result<HostTurnOutcome, SessionError> {
        let request_id = request_id.to_owned();
        let plan_hash = plan_hash.map(str::to_owned);
        self.execute_loop_action(
            session_id.to_owned(),
            options,
            observer,
            |agent_loop, id, _| {
                agent_loop.resolve_permission(id, &request_id, plan_hash.as_deref(), resolution)
            },
        )
    }

    /// Resume a session paused on a workflow gate confirmation.
    pub fn resolve_gate(
        &mut self,
        session_id: &str,
        tool_call_id: &str,
        resolution: GateResolution,
        options: HostTurnOptions,
    ) -> Result<HostTurnOutcome, SessionError> {
        self.resolve_gate_with_observer(session_id, tool_call_id, resolution, options, None)
    }

    /// Resume a workflow gate pause while forwarding live events.
    pub fn resolve_gate_with_observer(
        &mut self,
        session_id: &str,
        tool_call_id: &str,
        resolution: GateResolution,
        options: HostTurnOptions,
        observer: Option<&mut dyn FnMut(&AgentLoopEvent)>,
    ) -> Result<HostTurnOutcome, SessionError> {
        let tool_call_id = tool_call_id.to_owned();
        self.execute_loop_action(
            session_id.to_owned(),
            options,
            observer,
            |agent_loop, id, _| agent_loop.resolve_gate(id, &tool_call_id, resolution),
        )
    }

    /// Resume a session paused on a host clarification question.
    pub fn resolve_user_question(
        &mut self,
        session_id: &str,
        tool_call_id: &str,
        answer: UserQuestionAnswer,
        options: HostTurnOptions,
    ) -> Result<HostTurnOutcome, SessionError> {
        self.resolve_user_question_with_observer(session_id, tool_call_id, answer, options, None)
    }

    /// Resume a clarification question pause while forwarding live events.
    pub fn resolve_user_question_with_observer(
        &mut self,
        session_id: &str,
        tool_call_id: &str,
        answer: UserQuestionAnswer,
        options: HostTurnOptions,
        observer: Option<&mut dyn FnMut(&AgentLoopEvent)>,
    ) -> Result<HostTurnOutcome, SessionError> {
        let tool_call_id = tool_call_id.to_owned();
        self.execute_loop_action(
            session_id.to_owned(),
            options,
            observer,
            |agent_loop, id, _| agent_loop.resolve_user_question(id, &tool_call_id, answer),
        )
    }

    /// Resume a session paused on an Engine switch confirmation.
    pub fn resolve_engine_switch(
        &mut self,
        session_id: &str,
        tool_call_id: &str,
        resolution: GateResolution,
        options: HostTurnOptions,
    ) -> Result<(ResolveEngineSwitchResult, Vec<AgentLoopEvent>), SessionError> {
        self.resolve_engine_switch_with_observer(
            session_id,
            tool_call_id,
            resolution,
            options,
            None,
        )
    }

    /// Resume an Engine switch confirmation while forwarding live events.
    pub fn resolve_engine_switch_with_observer(
        &mut self,
        session_id: &str,
        tool_call_id: &str,
        resolution: GateResolution,
        options: HostTurnOptions,
        observer: Option<&mut dyn FnMut(&AgentLoopEvent)>,
    ) -> Result<(ResolveEngineSwitchResult, Vec<AgentLoopEvent>), SessionError> {
        let tool_call_id = tool_call_id.to_owned();
        let exec = self.with_agent_loop(session_id, &options, observer, |agent_loop, id, _| {
            agent_loop.resolve_engine_switch(id, &tool_call_id, resolution)
        })?;
        Ok((exec.value, exec.events))
    }

    /// Run manual context compaction wired with live `prepare_skill_compaction_reattach`,
    /// `CoreProviderAdapter` summarization (or explicit summary override), and
    /// `ResponsesNativeCompactionHook` when the active provider uses Responses.
    pub fn compact_session(
        &self,
        session_id: &str,
        options: HostCompactionOptions,
    ) -> Result<ConversationCompact, SessionError> {
        let snapshot =
            load_session_snapshot(&self.project_root, session_id, SnapshotOptions::default())?;
        let assets = self.asset_stack();
        let (_, system_prompt, _) =
            crate::prompt::load_engine_prompt(&assets, &self.engine).map_err(SessionError::from)?;

        let mut adapter_config = options.adapter_config;
        adapter_config.streaming = false;
        adapter_config.default_web_search = false;
        adapter_config.default_reasoning_tier = None;
        adapter_config.project_root = Some(self.project_root.clone());
        adapter_config.session_id = Some(session_id.to_owned());
        let model = ModelRef {
            provider: adapter_config.provider_id.clone(),
            model: adapter_config.model.clone(),
        };
        let adapter = create_core_provider_adapter(adapter_config)
            .map_err(|err| SessionError::new("compact.provider_init_failed", err.to_string()))?;

        let mut native_hook = if options.enable_remote_compact {
            responses_native_hook(&adapter)
        } else {
            None
        };

        let persisted = snapshot
            .get("skillCatalogSnapshot")
            .and_then(parse_skill_catalog_snapshot);
        let records = snapshot["records"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let fs_options = ResolveFilesystemSkillsOptions {
            host_assets_directory: Some(&self.host_assets_dir),
            asset_stack: Some(&assets),
            harness_roots_override: None,
        };
        let reattach = prepare_skill_compaction_reattach(
            &self.project_root,
            &self.user_config_dir,
            session_id,
            &self.engine,
            records,
            persisted.as_ref(),
            options.context_window,
            &self.skill_catalogs,
            &fs_options,
        );

        let system = vec![system_prompt];
        let compact_session = CompactSession {
            root: &self.project_root,
            session_id,
            engine: &self.engine,
            model: &model,
            system: &system,
            generation: None,
            instructions: options.instructions.as_deref(),
            context_window: options.context_window,
            cancellation: Cancellation::default(),
        };

        if let Some(summary_text) = options.summary_override {
            let mut summarizer = FixedSummarizer(summary_text);
            let mut backend = CompactionBackend {
                summarizer: &mut summarizer,
                native_hook: native_hook
                    .as_mut()
                    .map(|hook| hook as &mut dyn NativeCompactionHook),
            };
            compact_conversation_with_skills(
                &compact_session,
                &reattach.reattach,
                &reattach.lost,
                &mut backend,
            )
        } else {
            let mut summarizer = ProviderCompactionSummarizer::new(adapter);
            let mut backend = CompactionBackend {
                summarizer: &mut summarizer,
                native_hook: native_hook
                    .as_mut()
                    .map(|hook| hook as &mut dyn NativeCompactionHook),
            };
            compact_conversation_with_skills(
                &compact_session,
                &reattach.reattach,
                &reattach.lost,
                &mut backend,
            )
        }
    }

    /// Drain terminal background SubAgent inbox entries into the parent session
    /// via `AgentContinuationScheduler` + idempotent `persist_agent_results_packet`
    /// (`role: "user"`, `metadata.kind: "subagent-results"`).
    pub fn deliver_background_agents(
        &self,
        parent_session_id: &str,
        parent_idle: bool,
    ) -> Result<BackgroundAgentDelivery, SessionError> {
        let root = self.project_root.clone();
        let delivered_uuids: Arc<Mutex<Vec<String>>> = Arc::default();
        let delivered_packets: Arc<Mutex<Vec<String>>> = Arc::default();
        let delivered_entries: Arc<Mutex<Vec<AgentInboxEntry>>> = Arc::default();
        let uuids_sink = Arc::clone(&delivered_uuids);
        let packets_sink = Arc::clone(&delivered_packets);
        let entries_sink = Arc::clone(&delivered_entries);

        let scheduler = AgentContinuationScheduler::new(
            self.agent_manager.store().clone(),
            Some(Duration::from_millis(0)),
            move |_| parent_idle,
            move |session_id, entries, _packet| {
                let root = root.clone();
                let uuids_sink = Arc::clone(&uuids_sink);
                let packets_sink = Arc::clone(&packets_sink);
                let entries_sink = Arc::clone(&entries_sink);
                Box::pin(async move {
                    let (uuid, persisted_packet) =
                        persist_agent_results_packet(&root, &session_id, &entries)
                            .map_err(|err| AgentDeliveryError::Failed(err.message))?;
                    uuids_sink
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(uuid);
                    packets_sink
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(persisted_packet);
                    entries_sink
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .extend(entries);
                    Ok(())
                })
            },
        );

        self.runtime
            .block_on(scheduler.notify(parent_session_id))
            .map_err(|err| match err {
                AgentDeliveryError::Deferred => {
                    SessionError::new("subagent.delivery_deferred", "Parent session is busy.")
                }
                AgentDeliveryError::Failed(msg) => {
                    SessionError::new("subagent.delivery_failed", msg)
                }
            })?;

        Ok(BackgroundAgentDelivery {
            delivered_record_uuids: delivered_uuids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            packets: delivered_packets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            entries: delivered_entries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        })
    }

    /// Recover durable pending Quality Guard state from a session snapshot.
    pub fn recover_pending_quality(
        &self,
        session_id: &str,
    ) -> Result<PendingQualityRecovery, SessionError> {
        recover_pending_quality(&self.project_root, session_id)
            .map_err(|err| SessionError::new(err.code, err.message))
    }

    /// Settle a pending Quality decision (`accept`, `stop`, or `retry`) using
    /// the active verified Harness Quality Guard runtime.
    pub fn settle_quality_decision(
        &self,
        session_id: &str,
        action: QualityDecisionAction,
        active_experimental_judge: Option<&ExperimentalQualityProfileSnapshot>,
    ) -> Result<QualityDecisionSettlement, SessionError> {
        let Some(ref quality) = self.quality_runtime else {
            return Err(SessionError::new(
                "quality.runtime_unavailable",
                "Active Harness has no Quality Guard binding.",
            ));
        };
        settle_quality_decision(
            &self.project_root,
            session_id,
            quality,
            &self.engine,
            action,
            active_experimental_judge,
        )
        .map_err(|err| SessionError::new(err.code, err.message))
    }

    /// Cleanly close live MCP server connections and shut down supervised processes.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(ref manager) = self.process_manager {
            let _ = self.runtime.block_on(manager.shutdown());
        }
        if let Some(ref registry) = self.mcp_registry {
            self.runtime.block_on(registry.close());
        }
    }

    fn execute_loop_action(
        &mut self,
        session_id: String,
        options: HostTurnOptions,
        observer: Option<&mut dyn FnMut(&AgentLoopEvent)>,
        run_action: impl FnOnce(&mut AgentLoop<'_>, &str, &str) -> Result<RunPromptResult, SessionError>,
    ) -> Result<HostTurnOutcome, SessionError> {
        let exec = self.with_agent_loop(&session_id, &options, observer, run_action)?;
        let result = exec.value;

        // Post-turn Quality Guard observation (always clamped to Observe after
        // an already-committed assistant reply).
        let quality_outcome = if options.enable_quality_guard
            && let RunPromptResult::Complete { ref response, .. } = result
            && let Some(ref quality) = self.quality_runtime
        {
            self.observe_turn_quality(&session_id, quality, response)?
        } else {
            None
        };

        // Post-turn Live Title Generation via isolated CoreProviderAdapter
        // (fire-and-forget: auxiliary title failures must never abort a
        // completed primary turn; honors manual-title precedence).
        let title_outcome =
            if options.enable_auto_title && matches!(result, RunPromptResult::Complete { .. }) {
                let mut title_cfg = exec.adapter_config;
                title_cfg.streaming = false;
                title_cfg.default_web_search = false;
                title_cfg.default_reasoning_tier = None;
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64;
                create_core_provider_adapter(title_cfg)
                    .ok()
                    .and_then(|mut title_adapter| {
                        maybe_generate_session_title(
                            &self.project_root,
                            &session_id,
                            &mut title_adapter,
                            &exec.model_ref,
                            now_ms,
                            true,
                            None,
                        )
                        .ok()
                    })
            } else {
                None
            };

        Ok(HostTurnOutcome {
            session_id,
            result,
            events: exec.events,
            tool_names: exec.tool_names,
            system_blocks: exec.system_blocks,
            quality_outcome,
            title_outcome,
        })
    }

    fn with_agent_loop<R>(
        &mut self,
        session_id: &str,
        options: &HostTurnOptions,
        mut observer: Option<&mut dyn FnMut(&AgentLoopEvent)>,
        run_action: impl FnOnce(&mut AgentLoop<'_>, &str, &str) -> Result<R, SessionError>,
    ) -> Result<LoopExecution<R>, SessionError> {
        let snapshot = self.load_snapshot_or_null(session_id)?;
        let effective_permission = effective_permission_options(
            &snapshot,
            &options.permission,
            options.permission_mode_override,
        );
        let shell_enabled = effective_permission.shell_exec_enabled
            || effective_permission.dangerously_skip_permissions;
        if self.engine != "stage" && shell_enabled && self.process_manager.is_none() {
            self.process_manager = Some(
                ProcessManager::open(&self.project_root)
                    .map_err(|msg| SessionError::new("process.runtime_failed", msg))?,
            );
        }

        let prefs = self.project_preferences();
        let mcp_output_persistence =
            prefs
                .mcp_output_persistence
                .then(|| McpOutputPersistenceOptions {
                    session_id: session_id.to_owned(),
                    auto_truncate: prefs.mcp_output_auto_truncate,
                });

        let assets = AssetStack::new(
            &self.selection,
            &self.project_root,
            &self.user_config_dir,
            &self.bundle_dir,
        );
        let mut adapter_config = options.adapter_config.clone();
        adapter_config.project_root = Some(self.project_root.clone());
        adapter_config.session_id = Some(session_id.to_owned());

        let surface = resolve_host_surface(&SurfaceInputs {
            project_root: &self.project_root,
            user_config_dir: &self.user_config_dir,
            host_assets_dir: &self.host_assets_dir,
            assets: &assets,
            engine: &self.engine,
            session_id,
            snapshot: &snapshot,
            adapter_config: &adapter_config,
            permission: &options.permission,
            context_window: options.context_window,
            tavily_configured: options.tavily_api_key.is_some(),
            skill_catalogs: &self.skill_catalogs,
            skill_activations: &self.skill_activations,
            mcp_registry: self.mcp_registry.as_deref(),
            mcp_output_persistence: prefs.mcp_output_persistence,
        })?;
        adapter_config.default_web_search = surface.web_search_surface.builtin_search_enabled;

        let mut provider = create_core_provider_adapter(adapter_config.clone())
            .map_err(|err| SessionError::new("provider.init_failed", err.to_string()))?;

        let skill_mount = SessionSkillMount::new(
            surface.skill_catalog.clone(),
            Arc::clone(&self.skill_activations),
            session_id,
        );
        let ownership_guard = AgentPathOwnershipGuard::new(
            Arc::clone(&self.agent_manager),
            format!("turn:{session_id}"),
        );
        let child_provider_factory =
            build_child_provider_factory(adapter_config.clone(), self.project_root.clone());
        let model_ref = ModelRef {
            provider: adapter_config.provider_id.clone(),
            model: adapter_config.model.clone(),
        };

        let process_cancellation = ProcessCancellation::default();
        let cancel_bridge = {
            let cancel_token = adapter_config.cancel.clone();
            let proc_cancel = process_cancellation.clone();
            let handle = self.runtime.spawn(async move {
                cancel_token.cancelled().await;
                proc_cancel.cancel();
            });
            AbortOnDrop(handle)
        };

        let mut composite = HostCompositeToolExecutor {
            runtime: Arc::clone(&self.runtime),
            process_manager: self.process_manager.as_ref(),
            process_cancellation,
            skill_catalog: surface.skill_catalog.clone(),
            skill_activations: Arc::clone(&self.skill_activations),
            mcp_registry: self.mcp_registry.clone(),
            mcp_output_persistence,
            tavily_api_key: options.tavily_api_key.clone(),
            tavily_base_url: options.tavily_base_url.clone(),
            agent_manager: Arc::clone(&self.agent_manager),
            permission_broker: Arc::clone(&self.permission_broker),
            harness_runtime: self.harness_runtime.clone(),
            child_provider_factory,
            user_config_dir: self.user_config_dir.clone(),
            bundle_dir: self.bundle_dir.clone(),
            model: model_ref.clone(),
            provider_protocol: adapter_config.protocol.to_string(),
            vision_enabled: adapter_config.vision_enabled,
            built_in_search_enabled: surface.web_search_surface.builtin_search_enabled,
            generation: adapter_config.default_generation,
            permission: effective_permission,
            parent_tool_definitions: surface.tools.clone(),
        };

        // Optional automatic compaction wired with isolated live summarizer,
        // Responses native compaction hook, and Skill compaction reattach.
        let mut auto_summarizer = options
            .auto_compact_limits
            .as_ref()
            .map(|_| {
                let mut sum_cfg = adapter_config.clone();
                sum_cfg.streaming = false;
                sum_cfg.default_web_search = false;
                sum_cfg.default_reasoning_tier = None;
                create_core_provider_adapter(sum_cfg)
                    .map(ProviderCompactionSummarizer::new)
                    .map_err(|err| {
                        SessionError::new("compact.provider_init_failed", err.to_string())
                    })
            })
            .transpose()?;
        let mut auto_native_hook = options
            .auto_compact_limits
            .as_ref()
            .and_then(|_| responses_native_hook(&provider));
        let persisted_skills = snapshot
            .get("skillCatalogSnapshot")
            .and_then(parse_skill_catalog_snapshot);
        let project_root_ref = &self.project_root;
        let user_config_ref = &self.user_config_dir;
        let host_assets_ref = &self.host_assets_dir;
        let engine_ref = self.engine.as_str();
        let catalogs_ref = &self.skill_catalogs;
        let context_window_opt = options.context_window;
        let mut skill_reattach_fn = |sid: &str, records: &[Value]| {
            let fs_opts = ResolveFilesystemSkillsOptions {
                host_assets_directory: Some(host_assets_ref),
                asset_stack: Some(&assets),
                harness_roots_override: None,
            };
            let prepared = prepare_skill_compaction_reattach(
                project_root_ref,
                user_config_ref,
                sid,
                engine_ref,
                records,
                persisted_skills.as_ref(),
                context_window_opt,
                catalogs_ref,
                &fs_opts,
            );
            (prepared.reattach, prepared.lost)
        };
        let auto_compact = match (options.auto_compact_limits, auto_summarizer.as_mut()) {
            (Some(limits), Some(summarizer)) => Some(AutoCompactOptions {
                limits,
                generation: options.auto_compact_generation,
                turn_max_tokens: None,
                backend: CompactionBackend {
                    summarizer,
                    native_hook: auto_native_hook
                        .as_mut()
                        .map(|hook| hook as &mut dyn NativeCompactionHook),
                },
                cancellation: Cancellation::default(),
                skill_reattach: Some(&mut skill_reattach_fn),
            }),
            _ => None,
        };

        let executor = GuardedFsToolExecutor::new(&assets, Some(&mut composite))
            .with_skill_mount(Some(&skill_mount))
            .with_mutation_guard(Some(&ownership_guard));
        let shell_resolver = HostShellPlanResolver;
        let mut events = Vec::new();
        let mut on_event = |event: AgentLoopEvent| {
            if let Some(ref mut cb) = observer {
                cb(&event);
            }
            events.push(event);
        };

        let tool_names: Vec<String> = surface
            .tools
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect();
        let mut system_blocks = vec![surface.system_prompt.clone()];
        system_blocks.extend(surface.system_suffix.clone());

        let prompt_cache = std::mem::take(&mut self.prompt_cache);
        let (result, next_cache) = {
            let mut agent_loop = AgentLoop {
                options: LoopOptions {
                    root: &self.project_root,
                    engine: &self.engine,
                    stop_gates: &surface.profile.stop_gates,
                    validators: &surface.profile.validators,
                    user_config: &self.user_config_dir,
                    model: model_ref.clone(),
                    system: vec![surface.system_prompt.clone()],
                    system_suffix: surface.system_suffix.clone(),
                    skill_catalog_snapshot: surface.skill_catalog_snapshot.clone(),
                    tools: surface.tools.clone(),
                    permission: options.permission.clone(),
                    permission_mode_override: options.permission_mode_override,
                    harness: Some(&self.selection.identity),
                },
                provider: &mut provider,
                prompt_cache,
                auto_compact,
                executor,
                shell_resolver: Some(&shell_resolver),
                on_event: &mut on_event,
            };
            let outcome = run_action(&mut agent_loop, session_id, &options.prompt);
            (outcome, agent_loop.prompt_cache)
        };
        self.prompt_cache = next_cache;
        drop(cancel_bridge);

        Ok(LoopExecution {
            value: result?,
            events,
            tool_names,
            system_blocks,
            adapter_config,
            model_ref,
        })
    }

    fn observe_turn_quality(
        &self,
        session_id: &str,
        quality: &QualityRuntimeContext,
        response: &vesicle_agent_loop::provider::VesicleResponse,
    ) -> Result<Option<String>, SessionError> {
        // Post-turn observation runs after the assistant reply is already
        // committed, so always clamp Rewrite/Strict to Observe to avoid
        // persisting misleading `action: "rewrite"` records.
        let configured_mode = quality_mode_for_engine(Some(quality), &self.engine);
        let mode = match configured_mode {
            QualityMode::Off | QualityMode::Analyze => configured_mode,
            QualityMode::Observe | QualityMode::Rewrite | QualityMode::Strict => {
                QualityMode::Observe
            }
        };
        let mut state = QualityRewriteState::default();
        let evaluated: Option<BoundQualityEvaluation> = evaluate_bound_quality(
            quality,
            &self.engine,
            mode,
            &response.content,
            0,
            &mut state,
            response.usage.as_ref(),
        )
        .map_err(|err| SessionError::new(err.code, err.message))?;
        let Some(bound) = evaluated else {
            return Ok(None);
        };
        let store = SessionStore::open(&self.project_root, session_id)?;
        let _ = record_quality_event(&store, &bound)
            .map_err(|err| SessionError::new(err.code, err.message))?;
        Ok(Some(
            serde_json::to_value(bound.outcome)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| "observed".to_owned()),
        ))
    }

    fn asset_stack(&self) -> AssetStack<'_> {
        AssetStack::new(
            &self.selection,
            &self.project_root,
            &self.user_config_dir,
            &self.bundle_dir,
        )
    }

    fn project_preferences(&self) -> ProjectPreferences {
        project_preferences_at(&self.project_root).unwrap_or_default()
    }

    fn load_snapshot_or_null(&self, session_id: &str) -> Result<Value, SessionError> {
        match load_session_snapshot(&self.project_root, session_id, SnapshotOptions::default()) {
            Ok(snapshot) => Ok(snapshot),
            Err(error) if error.code == "session.not_found" => Ok(Value::Null),
            Err(error) => Err(error),
        }
    }
}

impl Drop for HostRuntime {
    fn drop(&mut self) {
        self.close();
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct LoopExecution<R> {
    value: R,
    events: Vec<AgentLoopEvent>,
    tool_names: Vec<String>,
    system_blocks: Vec<String>,
    adapter_config: ProviderAdapterConfig,
    model_ref: ModelRef,
}

struct FixedSummarizer(String);

impl CompactionSummarizer for FixedSummarizer {
    fn summarize(
        &mut self,
        _: &vesicle_agent_loop::provider::VesicleRequest<'_>,
        cancellation: Cancellation<'_>,
    ) -> Result<String, vesicle_compact::SummaryError> {
        cancellation.check()?;
        Ok(self.0.clone())
    }
}

fn effective_permission_options(
    snapshot: &Value,
    configured: &PermissionRuntimeOptions,
    override_mode: Option<PermissionMode>,
) -> PermissionRuntimeOptions {
    let mut effective = configured.clone();
    let recorded: Option<PermissionMode> =
        serde_json::from_value(snapshot["permissionMode"].clone()).ok();
    let (mode, _) = restore_permission_mode(
        recorded,
        override_mode,
        effective.mode,
        effective.dangerously_skip_permissions,
    );
    effective.mode = mode;
    effective
}

fn resolve_bundle_root(project_root: &Path) -> Result<PathBuf, SessionError> {
    select_bundle_root(
        bundled_root(),
        crate::runtime_paths::has_explicit_bundle_dir(),
        project_root,
    )
}

fn select_bundle_root(
    bundled: Result<PathBuf, &'static str>,
    explicit_bundle_env: bool,
    project_root: &Path,
) -> Result<PathBuf, SessionError> {
    match bundled {
        Ok(root) => Ok(root),
        Err(code) => {
            if !explicit_bundle_env && project_root.join("harness-manifest.json").is_file() {
                return Ok(project_root.to_path_buf());
            }
            Err(SessionError::new(
                code,
                "Bundled Harness root is unavailable.",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::select_bundle_root;
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn bundled_root_always_takes_precedence_over_untrusted_project_manifest() {
        let project = tempfile::tempdir().unwrap();
        fs::write(
            project.path().join("harness-manifest.json"),
            "{ untrusted }",
        )
        .unwrap();
        let shipped = PathBuf::from("/shipped/release/bundle");

        // Shipped binary's sibling bundle must never be hijacked by project_root/harness-manifest.json.
        let resolved = select_bundle_root(Ok(shipped.clone()), false, project.path()).unwrap();
        assert_eq!(resolved, shipped);

        // Explicit VESICLE_BUNDLE_DIR failing must fail closed even if project_root has a manifest.
        let err = select_bundle_root(Err("harness.bundle_unavailable"), true, project.path())
            .unwrap_err();
        assert_eq!(err.code, "harness.bundle_unavailable");

        // Only when bundled_root() is unavailable AND no explicit override is set (e.g. cargo test deps)
        // may project_root/harness-manifest.json act as a fallback.
        let fallback =
            select_bundle_root(Err("harness.bundle_unavailable"), false, project.path()).unwrap();
        assert_eq!(fallback, project.path());
    }
}
