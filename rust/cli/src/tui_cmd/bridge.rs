//! `RealHostBridge` implementing `vesicle_tui::app::TuiHostBridge` backed by
//! the REAL `HostRuntime`, `vesicle-session`, `vesicle-checkpoints`,
//! `vesicle-config`, `vesicle-attachments`, `vesicle-skills`,
//! `vesicle-subagents`, `vesicle-quality`, `vesicle-stage`,
//! `vesicle-instructions`, `vesicle-validators`, and `vesicle-providers`.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock, mpsc},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use vesicle_agent_loop::{
    AgentLoopEvent, ResolveEngineSwitchResult, RunPromptResult,
    interactions::{GateResolution, UserQuestionAnswer},
    provider::{MessageRole, ModelRef, VesicleMessage},
};
use vesicle_attachments::store_attachment;
use vesicle_checkpoints::{
    candidate_files::{candidate_switch_preview, switch_candidate_file_state},
    file_history::file_checkpointing_enabled,
    rewind::{find_rewind_point, rewind_code, rewind_code_and_conversation, rewind_conversation},
};
use vesicle_compact::{BudgetInputs, ModelLimits, inspect_context_status};
use vesicle_config::{
    DEFAULT_EXPERIMENTAL_QUALITY_TIMEOUT_MS, Dotenv, ExperimentalQualityMode,
    ExperimentalQualitySettingsInput, ProviderRegistry, load_experimental_quality_settings,
    permission_settings, permission_settings_at, project_preferences_at, quality_settings_path,
    set_project_preference_at, unset_project_preference_at, user_directory,
    write_experimental_quality_settings,
};
use vesicle_harness::{AssetStack, Selection, bundled_root};
use vesicle_i18n::{Locale, MessageKey, t_for};
use vesicle_instructions::{
    InstructionEngine, InstructionRoots, generate_project_instructions, resolve_effective_selection,
};
use vesicle_mcp::McpRegistry;
use vesicle_permissions::{PermissionMode, PermissionResolution, PermissionRuntimeOptions};
use vesicle_providers::{
    CancelToken, ProviderAdapterConfig, ProviderRequest, ReasoningTier, WebSearchConfigView,
    clear_session_web_search_override, create_core_provider_adapter,
    load_provider_proxy_policy_from_dotenv, load_tavily_api_key_from_dotenv,
    set_session_web_search_override, web_search_supported,
};
use vesicle_quality::{QualityDecisionAction, maybe_generate_session_title};
use vesicle_session::{
    SessionStore, SnapshotHead, SnapshotOptions, load_session_records, load_session_snapshot,
    title::set_session_title,
};
use vesicle_skills::{
    ActivateSkillForSessionOptions, ActivationRegistry, ResolveFilesystemSkillsOptions,
    SessionCatalogRegistry, SkillActivationMode, activate_skill_for_session,
    refresh_session_skill_catalog, resolve_engine_eligible_catalog,
};
use vesicle_stage::{StartStageSessionOptions, start_stage_session};
use vesicle_subagents::AgentManager;
use vesicle_tui::{
    app::{
        HostEvent, HostSessionSnapshot, PendingHostInteraction, RewindBridgeResult, TuiHostBridge,
    },
    chat_view::{SidebarArtifact, SidebarMcpServer, SidebarMcpState},
    commands::{
        AgentsAction, EffortTarget, InitCommandArgs, QualityAction, ReasoningDisplayMode,
        TitleAction, permission_mode_str, reasoning_tier_str,
    },
    composer::ComposerAttachment,
    panels::{
        BranchTreeFork, QualityDecisionResolution, RewindDiffStats, RewindPoint,
        RewindRestoreOption, SessionSummary, SkillCatalogItem,
    },
    side_question::{FrozenSideContext, build_side_question_request, load_side_question_prompt},
    theme::ThemePreference,
    transcript::{ReasoningMode, UsageSummary},
};
use vesicle_validators::{artifact_entry, load_artifact_preview, scan_artifacts};

use crate::host_runtime::{
    HostCompactionOptions, HostRuntime, HostRuntimeOptions, HostTurnOptions, HostTurnOutcome,
};

use super::projection::{
    FrozenSideContextInput, parse_diff_stats, project_agent_cards, project_branch_tree,
    project_composer_attachments, project_frozen_side_context, project_migration_preflight,
    project_pending_interaction, project_rewind_points, project_session_summaries,
    project_session_usage_from_snapshot, project_sidebar_artifacts, project_title_from_records,
    project_transcript_items_from_snapshot,
};

/// Startup parameters for constructing a `RealHostBridge`.
#[derive(Clone, Debug)]
pub struct RealHostBridgeOptions {
    pub project_root: PathBuf,
    pub user_config_dir: Option<PathBuf>,
    pub bundle_dir: Option<PathBuf>,
    pub engine: String,
    pub provider_override: Option<String>,
    pub model_override: Option<String>,
    pub resume_session_id: Option<String>,
    pub dangerously_skip_permissions: bool,
    pub locale: Locale,
}

impl Default for RealHostBridgeOptions {
    fn default() -> Self {
        Self {
            project_root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            user_config_dir: None,
            bundle_dir: None,
            engine: "etl".to_owned(),
            provider_override: None,
            model_override: None,
            resume_session_id: None,
            dangerously_skip_permissions: false,
            locale: Locale::En,
        }
    }
}

/// Lightweight shared metadata & internally-synchronized handles read by
/// `IMMEDIATE` commands (`/context`, `/title`, `/skill`, `/agents`, snapshot
/// projection) WITHOUT ever waiting on an active turn holding `turn_host`.
#[derive(Clone)]
struct BridgeSharedHandles {
    project_root: PathBuf,
    user_config_dir: PathBuf,
    explicit_user_config_dir: bool,
    bundle_dir: PathBuf,
    host_assets_dir: PathBuf,
    engine: String,
    engine_system_prompt: String,
    engine_admits_web_search: bool,
    session_id: Option<String>,
    selection: Arc<Selection>,
    skill_catalogs: Arc<SessionCatalogRegistry>,
    skill_activations: Arc<ActivationRegistry>,
    agent_manager: Arc<AgentManager>,
    mcp_registry: Option<Arc<McpRegistry>>,
    provider_id: Option<String>,
    model_id: Option<String>,
    permission: PermissionRuntimeOptions,
    default_permission_mode: PermissionMode,
    permission_mode_override: Option<PermissionMode>,
    web_search_override: Option<bool>,
    effort_override: Option<Option<ReasoningTier>>,
    reasoning_mode: ReasoningMode,
    locale: Locale,
}

impl BridgeSharedHandles {
    fn from_host(
        host: &HostRuntime,
        options: &RealHostBridgeOptions,
        explicit_user_config_dir: bool,
        permission: PermissionRuntimeOptions,
    ) -> Self {
        Self {
            project_root: host.project_root().to_path_buf(),
            user_config_dir: host.user_config_dir().to_path_buf(),
            explicit_user_config_dir,
            bundle_dir: host.bundle_dir().to_path_buf(),
            host_assets_dir: host.host_assets_dir().to_path_buf(),
            engine: host.engine().to_owned(),
            engine_system_prompt: host.load_engine_system_prompt().unwrap_or_default(),
            engine_admits_web_search: host.engine_admits_web_search().unwrap_or(false),
            session_id: options.resume_session_id.clone(),
            selection: Arc::clone(host.selection_arc()),
            skill_catalogs: Arc::clone(host.skill_catalogs()),
            skill_activations: Arc::clone(host.skill_activations()),
            agent_manager: Arc::clone(host.agent_manager()),
            mcp_registry: host.mcp_registry().cloned(),
            provider_id: options.provider_override.clone(),
            model_id: options.model_override.clone(),
            default_permission_mode: permission.mode,
            permission,
            permission_mode_override: options
                .dangerously_skip_permissions
                .then_some(PermissionMode::Yolo),
            web_search_override: None,
            effort_override: None,
            reasoning_mode: ReasoningMode::Collapsed,
            locale: options.locale,
        }
    }

    fn with_rebound_host(&self, host: &HostRuntime, session_id: Option<String>) -> Self {
        Self {
            project_root: host.project_root().to_path_buf(),
            user_config_dir: host.user_config_dir().to_path_buf(),
            explicit_user_config_dir: self.explicit_user_config_dir,
            bundle_dir: host.bundle_dir().to_path_buf(),
            host_assets_dir: host.host_assets_dir().to_path_buf(),
            engine: host.engine().to_owned(),
            engine_system_prompt: host.load_engine_system_prompt().unwrap_or_default(),
            engine_admits_web_search: host.engine_admits_web_search().unwrap_or(false),
            session_id,
            selection: Arc::clone(host.selection_arc()),
            skill_catalogs: Arc::clone(host.skill_catalogs()),
            skill_activations: Arc::clone(host.skill_activations()),
            agent_manager: Arc::clone(host.agent_manager()),
            mcp_registry: host.mcp_registry().cloned(),
            provider_id: self.provider_id.clone(),
            model_id: self.model_id.clone(),
            permission: self.permission.clone(),
            default_permission_mode: self.default_permission_mode,
            permission_mode_override: self.permission_mode_override,
            web_search_override: None,
            effort_override: self.effort_override,
            reasoning_mode: self.reasoning_mode,
            locale: self.locale,
        }
    }

    fn load_registry(&self) -> Result<ProviderRegistry, vesicle_config::ConfigError> {
        let path = self.user_config_dir.join("providers.yaml");
        if self.explicit_user_config_dir || path.is_file() {
            let source = std::fs::read_to_string(&path)
                .map_err(|_| vesicle_config::ConfigError::from("config.providers_missing"))?;
            return ProviderRegistry::parse(&source);
        }
        ProviderRegistry::load()
    }

    fn load_dotenv(&self) -> Result<Dotenv, vesicle_config::ConfigError> {
        let path = self.user_config_dir.join(".env");
        if self.explicit_user_config_dir || path.is_file() {
            if !path.is_file() {
                return Dotenv::parse("");
            }
            let source = std::fs::read_to_string(&path)
                .map_err(|_| vesicle_config::ConfigError::from("config.read_failed"))?;
            return Dotenv::parse(&source);
        }
        Dotenv::load()
    }

    fn resolve_adapter_config(&self) -> Result<(ProviderAdapterConfig, Option<f64>), String> {
        let registry = self.load_registry().map_err(|e| {
            format!(
                "{} ({})",
                t_for(self.locale, MessageKey::TuiNoProvidersConfigured, &[]),
                e.code
            )
        })?;
        let selected = registry
            .select(self.provider_id.as_deref(), self.model_id.as_deref())
            .map_err(|e| format!("Provider selection error ({})", e.code))?;
        let dotenv = self
            .load_dotenv()
            .map_err(|e| format!("Dotenv load failed ({})", e.code))?;
        let api_key = selected
            .credential(&dotenv)
            .ok_or_else(|| format!("Missing API key for {}.", selected.profile.api_key_env))?
            .into_owned();
        let mut config = ProviderAdapterConfig::from_registry(&selected, api_key)?;
        config.proxy_policy =
            Some(load_provider_proxy_policy_from_dotenv(&dotenv).map_err(|e| e.to_string())?);
        if let Some(ws) = self.web_search_override {
            config.default_web_search = ws;
        }
        if let Some(effort) = self.effort_override {
            config.default_reasoning_tier = effort;
        }
        config.streaming = true;
        let window = selected
            .model
            .limits
            .as_ref()
            .and_then(|l| l.context_window);
        Ok((config, window))
    }

    /// Single canonical snapshot projection shared by main thread & turn workers.
    fn build_snapshot(
        &self,
        pending_override: Option<PendingHostInteraction>,
        snapshot_value_override: Option<Value>,
    ) -> HostSessionSnapshot {
        let registry = self.load_registry().ok();
        let dotenv = self.load_dotenv().ok();
        let selected_info = registry.as_ref().and_then(|reg| {
            reg.select(self.provider_id.as_deref(), self.model_id.as_deref())
                .ok()
                .map(|sel| {
                    let has_key = dotenv.as_ref().and_then(|d| sel.credential(d)).is_some();
                    let vision = sel
                        .model
                        .capabilities
                        .get("vision")
                        .copied()
                        .unwrap_or(false);
                    let web_search = self.web_search_override.unwrap_or_else(|| {
                        sel.model.web_search_default.unwrap_or(false)
                            && self.engine_admits_web_search
                    });
                    let ctx_window = sel
                        .model
                        .limits
                        .as_ref()
                        .and_then(|l| l.context_window)
                        .map(|w| w.max(0.0) as u64)
                        .unwrap_or(0);
                    (
                        sel.profile.id.clone(),
                        sel.model.id.clone(),
                        has_key,
                        vision,
                        web_search,
                        ctx_window,
                    )
                })
        });

        let (provider_id, model_id, has_api_key, vision_enabled, web_search_enabled, ctx_window) =
            selected_info.unwrap_or_else(|| {
                (
                    self.provider_id
                        .clone()
                        .unwrap_or_else(|| "default".to_owned()),
                    self.model_id
                        .clone()
                        .unwrap_or_else(|| "unconfigured".to_owned()),
                    false,
                    false,
                    false,
                    0,
                )
            });

        let mut startup_notices = Vec::new();
        if registry.is_none() {
            startup_notices.push(t_for(
                self.locale,
                MessageKey::TuiNoProvidersConfigured,
                &[],
            ));
        }

        let session_id = self.session_id.clone();
        let engine = self.engine.clone();

        let (transcript, session_records, title, session_usage, pending_from_session, frozen_side) =
            if let Some(ref sid) = session_id {
                let raw_records = load_session_records(&self.project_root, sid).unwrap_or_default();
                let snap_val = snapshot_value_override.unwrap_or_else(|| {
                    load_session_snapshot(&self.project_root, sid, SnapshotOptions::default())
                        .unwrap_or(Value::Null)
                });
                let items = project_transcript_items_from_snapshot(&snap_val, &engine);
                let title = project_title_from_records(&raw_records);
                let usage = project_session_usage_from_snapshot(&snap_val);
                let pending = project_pending_interaction(&snap_val);
                let frozen = project_frozen_side_context(
                    &FrozenSideContextInput {
                        session_id: sid,
                        engine: &engine,
                        provider_id: &provider_id,
                        model_id: &model_id,
                        reasoning_tier: self.effort_override.flatten(),
                        vision_enabled,
                        engine_system_prompt: &self.engine_system_prompt,
                    },
                    &snap_val,
                );
                let branch_records = snap_val["records"]
                    .as_array()
                    .cloned()
                    .unwrap_or(raw_records);
                (items, branch_records, title, usage, pending, Some(frozen))
            } else {
                (Vec::new(), Vec::new(), None, None, None, None)
            };

        let active_skills: Vec<String> = session_id
            .as_deref()
            .map(|sid| {
                self.skill_activations
                    .list(sid)
                    .into_iter()
                    .map(|a| a.name)
                    .collect()
            })
            .unwrap_or_default();

        let agents_meta = session_id
            .as_deref()
            .and_then(|sid| self.agent_manager.store().list_by_parent(sid).ok())
            .unwrap_or_default();
        let agents = project_agent_cards(&agents_meta);

        let mcp = match self.mcp_registry.as_deref() {
            Some(reg) => {
                let statuses = reg.statuses();
                SidebarMcpState {
                    loading: false,
                    configured: !statuses.is_empty(),
                    enabled: statuses.iter().any(|s| s.enabled),
                    servers: statuses
                        .iter()
                        .map(|s| SidebarMcpServer {
                            id: s.id.clone(),
                            enabled: s.enabled,
                            connected: s.connected,
                            tool_count: s.tool_count,
                            era: s.era.map(|e| format!("{e:?}").to_lowercase()),
                        })
                        .collect(),
                }
            }
            None => SidebarMcpState::default(),
        };

        let prefs = project_preferences_at(&self.project_root).unwrap_or_default();
        let theme_project_preference = prefs.theme.as_deref().and_then(ThemePreference::parse);

        let quality_path = quality_settings_path(&self.user_config_dir);
        let quality_mode = load_experimental_quality_settings(&quality_path)
            .map(|q| q.mode.as_str().to_owned())
            .unwrap_or_else(|_| "off".to_owned());

        let effective_perm_mode = self
            .permission_mode_override
            .unwrap_or(self.permission.mode);
        let session_path = session_id
            .as_deref()
            .map(|sid| format!(".vesicle/sessions/{sid}.jsonl"))
            .unwrap_or_else(|| "(new session)".to_owned());

        HostSessionSnapshot {
            project_root: self.project_root.clone(),
            session_id,
            session_path,
            engine,
            provider_id,
            model_id,
            has_api_key,
            vision_enabled,
            web_search_enabled,
            effort_tier: self.effort_override.flatten(),
            reasoning_mode: self.reasoning_mode,
            permission_mode: effective_perm_mode,
            dangerously_skip_permissions: self.permission.dangerously_skip_permissions,
            quality_mode,
            theme_project_preference,
            title,
            transcript,
            session_records,
            artifacts: project_sidebar_artifacts(&self.project_root),
            active_skills,
            agents,
            processes: Vec::new(),
            mcp,
            session_usage,
            context_window_tokens: ctx_window,
            provider_registry: registry.map(Arc::new),
            pending_interaction: pending_override.or(pending_from_session),
            frozen_side_context: frozen_side,
            startup_notices,
        }
    }
}

/// Production `TuiHostBridge` backed by the REAL `HostRuntime` and all Rust
/// domain crates. Runs provider turns and `/btw` side questions asynchronously
/// on worker threads without blocking `IMMEDIATE` host commands.
pub struct RealHostBridge {
    turn_host: Arc<Mutex<HostRuntime>>,
    shared: Arc<RwLock<BridgeSharedHandles>>,
    event_tx: mpsc::Sender<HostEvent>,
    event_rx: mpsc::Receiver<HostEvent>,
    active_cancel: Arc<Mutex<Option<CancelToken>>>,
    initial_resume: Option<String>,
    pending_parent_uuid: Option<Option<String>>,
    ingested_attachments: HashMap<String, Value>,
    bundle_dir_override: Option<PathBuf>,
}

impl RealHostBridge {
    /// Construct a `RealHostBridge` backed by `HostRuntime`.
    pub fn new(options: RealHostBridgeOptions) -> Result<Self, String> {
        let explicit_user_config_dir = options.user_config_dir.is_some();
        let user_config_dir = match options.user_config_dir.clone() {
            Some(dir) => dir,
            None => PathBuf::from(user_directory().map_err(|code| code.to_owned())?),
        };

        let perm_cfg = if explicit_user_config_dir {
            permission_settings_at(&user_config_dir).ok()
        } else {
            permission_settings().ok()
        };
        let default_mode = perm_cfg
            .as_ref()
            .and_then(|p| parse_permission_mode_str(&p.mode))
            .unwrap_or(PermissionMode::Momentum);
        let permission = PermissionRuntimeOptions {
            mode: if options.dangerously_skip_permissions {
                PermissionMode::Yolo
            } else {
                default_mode
            },
            shell_exec_enabled: perm_cfg.as_ref().is_some_and(|p| p.shell_exec),
            shell_interpreter: perm_cfg
                .as_ref()
                .map_or_else(|| "auto".to_owned(), |p| p.shell_interpreter.clone()),
            dangerously_skip_permissions: options.dangerously_skip_permissions,
        };

        let host = HostRuntime::new(HostRuntimeOptions {
            project_root: options.project_root.clone(),
            user_config_dir: user_config_dir.clone(),
            bundle_dir: options.bundle_dir.clone(),
            engine: options.engine.clone(),
            mcp_config_override: None,
            mcp_session_id_for_persistence: options.resume_session_id.clone(),
            max_concurrent_subagents: None,
        })
        .map_err(|err| err.message)?;

        let shared =
            BridgeSharedHandles::from_host(&host, &options, explicit_user_config_dir, permission);

        let (event_tx, event_rx) = mpsc::channel();
        Ok(Self {
            turn_host: Arc::new(Mutex::new(host)),
            shared: Arc::new(RwLock::new(shared)),
            event_tx,
            event_rx,
            active_cancel: Arc::new(Mutex::new(None)),
            initial_resume: options.resume_session_id,
            pending_parent_uuid: None,
            ingested_attachments: HashMap::new(),
            bundle_dir_override: options.bundle_dir,
        })
    }

    pub fn current_session_id(&self) -> Option<String> {
        self.shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .session_id
            .clone()
    }

    fn build_turn_options(
        &self,
        prompt: &str,
        cancel: CancelToken,
    ) -> Result<HostTurnOptions, String> {
        let snapshot = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (mut adapter_config, context_window) = snapshot.resolve_adapter_config()?;
        adapter_config.cancel = cancel;
        let dotenv = snapshot.load_dotenv().ok();
        let tavily_api_key = dotenv.as_ref().and_then(load_tavily_api_key_from_dotenv);

        Ok(HostTurnOptions {
            session_id: snapshot.session_id,
            prompt: prompt.to_owned(),
            adapter_config,
            permission: snapshot.permission,
            permission_mode_override: snapshot.permission_mode_override,
            context_window,
            auto_compact_limits: None,
            auto_compact_generation: None,
            tavily_api_key,
            tavily_base_url: None,
            enable_quality_guard: true,
            enable_auto_title: true,
        })
    }

    fn set_active_cancel(&self, token: CancelToken) {
        *self.active_cancel.lock().unwrap_or_else(|e| e.into_inner()) = Some(token);
    }

    fn spawn_turn_worker<F>(&mut self, cancel: CancelToken, work: F)
    where
        F: FnOnce(
                &mut HostRuntime,
                &mut dyn FnMut(&AgentLoopEvent),
            ) -> Result<HostTurnOutcome, vesicle_session::SessionError>
            + Send
            + 'static,
    {
        self.set_active_cancel(cancel.clone());
        let turn_host = Arc::clone(&self.turn_host);
        let shared = Arc::clone(&self.shared);
        let active_cancel = Arc::clone(&self.active_cancel);
        let tx = self.event_tx.clone();

        thread::spawn(move || {
            let mut host = turn_host.lock().unwrap_or_else(|e| e.into_inner());
            let tx_live = tx.clone();
            let mut forward = |ev: &AgentLoopEvent| {
                if let Some(mapped) = map_agent_loop_event(ev) {
                    let _ = tx_live.send(mapped);
                }
            };
            let outcome = work(&mut host, &mut forward);
            drop(host);
            *active_cancel.lock().unwrap_or_else(|e| e.into_inner()) = None;

            match outcome {
                Ok(out) => {
                    let pending = pending_from_run_result(&out.result);
                    let snap = {
                        let mut sh = shared.write().unwrap_or_else(|e| e.into_inner());
                        sh.session_id = Some(out.session_id.clone());
                        sh.build_snapshot(pending.clone(), None)
                    };
                    if let Some(interaction) = pending {
                        let _ = tx.send(HostEvent::PendingInteraction {
                            snapshot: Box::new(snap),
                            interaction,
                        });
                    } else {
                        let _ = tx.send(HostEvent::TurnCompleted {
                            snapshot: Box::new(snap),
                            notice: None,
                        });
                    }
                }
                Err(err) => {
                    let cancelled = cancel.is_cancelled() || err.code.contains("cancel");
                    let snap = {
                        let sh = shared.read().unwrap_or_else(|e| e.into_inner());
                        let rebuilt = sh.session_id.as_deref().and_then(|sid| {
                            load_session_snapshot(
                                &sh.project_root,
                                sid,
                                SnapshotOptions {
                                    head: SnapshotHead::Latest,
                                    synthesize_dangling_tool_results: true,
                                },
                            )
                            .ok()
                        });
                        if let Some(rebuilt) = rebuilt {
                            Some(Box::new(sh.build_snapshot(None, Some(rebuilt))))
                        } else if !cancelled {
                            Some(Box::new(sh.build_snapshot(None, None)))
                        } else {
                            None
                        }
                    };
                    let _ = tx.send(HostEvent::TurnFailed {
                        message: err.message,
                        cancelled,
                        snapshot: snap,
                    });
                }
            }
        });
    }

    fn construct_rebound_host(
        &self,
        prev: &BridgeSharedHandles,
        next_engine: &str,
        session_id: Option<String>,
    ) -> Result<HostRuntime, String> {
        let new_host = HostRuntime::new(HostRuntimeOptions {
            project_root: prev.project_root.clone(),
            user_config_dir: prev.user_config_dir.clone(),
            bundle_dir: self.bundle_dir_override.clone(),
            engine: next_engine.to_owned(),
            mcp_config_override: None,
            mcp_session_id_for_persistence: session_id,
            max_concurrent_subagents: None,
        })
        .map_err(|e| e.message)?;
        if new_host.load_engine_system_prompt().is_none() {
            new_host.close();
            return Err(format!("Unknown or unavailable engine: {next_engine}"));
        }
        Ok(new_host)
    }

    fn install_rebound_host(
        &mut self,
        prev: &BridgeSharedHandles,
        new_host: HostRuntime,
        session_id: Option<String>,
    ) {
        if let Some(ref sid) = session_id {
            clear_session_web_search_override(sid);
        }
        let updated = prev.with_rebound_host(&new_host, session_id);
        {
            let mut host = self.turn_host.lock().unwrap_or_else(|e| e.into_inner());
            host.close();
            *host = new_host;
        }
        *self.shared.write().unwrap_or_else(|e| e.into_inner()) = updated;
    }

    fn rebind_engine(
        &mut self,
        next_engine: &str,
        session_id: Option<String>,
    ) -> Result<(), String> {
        let prev = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let new_host = self.construct_rebound_host(&prev, next_engine, session_id.clone())?;
        self.install_rebound_host(&prev, new_host, session_id);
        Ok(())
    }

    fn append_host_preference_record(&self, content: &str, metadata: Value) {
        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        let Some(sid) = sh.session_id.as_deref() else {
            return;
        };
        if let Ok(store) = SessionStore::open(&sh.project_root, sid) {
            let _ = store.append(json!({
                "role": "system",
                "content": content,
                "metadata": metadata,
            }));
        }
    }

    fn clear_web_search_for_current_session(&self) {
        if let Some(sid) = self.current_session_id() {
            clear_session_web_search_override(&sid);
        }
        self.shared
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .web_search_override = None;
    }

    fn resolve_attachment_records(&self, attachments: &[ComposerAttachment]) -> Option<Vec<Value>> {
        if attachments.is_empty() {
            return None;
        }
        let records: Vec<Value> = attachments
            .iter()
            .filter_map(|att| self.ingested_attachments.get(&att.id).cloned())
            .collect();
        (!records.is_empty()).then_some(records)
    }

    fn register_restored_images(&mut self, images: Option<&Value>) {
        if let Some(arr) = images.and_then(Value::as_array) {
            for img in arr {
                if let Some(id) = img["id"].as_str().filter(|s| !s.is_empty()) {
                    self.ingested_attachments.insert(id.to_owned(), img.clone());
                }
            }
        }
    }
}

impl TuiHostBridge for RealHostBridge {
    fn initial_snapshot(&mut self) -> Result<HostSessionSnapshot, String> {
        if let Some(resume_id) = self.initial_resume.take() {
            return self.resume_session(&resume_id);
        }
        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        Ok(sh.build_snapshot(None, None))
    }

    fn poll_events(&mut self) -> Vec<HostEvent> {
        let mut events = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            events.push(ev);
        }
        events
    }

    fn start_turn(
        &mut self,
        prompt: &str,
        attachments: &[ComposerAttachment],
    ) -> Result<(), String> {
        let cancel = CancelToken::new();
        let options = self.build_turn_options(prompt, cancel.clone())?;
        let parent_uuid = self.pending_parent_uuid.take();
        let images = self.resolve_attachment_records(attachments);
        self.spawn_turn_worker(cancel, move |host, observer| {
            host.run_turn_with_prompt_options(options, parent_uuid, images, Some(observer))
        });
        Ok(())
    }

    fn cancel_active_turn(&mut self) {
        if let Some(token) = self
            .active_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            token.cancel();
        }
    }

    fn resolve_permission(
        &mut self,
        request_id: &str,
        plan_hash: Option<&str>,
        resolution: PermissionResolution,
    ) -> Result<(), String> {
        let session_id = self
            .current_session_id()
            .ok_or_else(|| "No active session to resolve permission.".to_owned())?;
        let cancel = CancelToken::new();
        let options = self.build_turn_options("", cancel.clone())?;
        let req_id = request_id.to_owned();
        let hash = plan_hash.map(str::to_owned);
        self.spawn_turn_worker(cancel, move |host, observer| {
            host.resolve_permission_with_observer(
                &session_id,
                &req_id,
                hash.as_deref(),
                resolution,
                options,
                Some(observer),
            )
        });
        Ok(())
    }

    fn resolve_gate(
        &mut self,
        tool_call_id: &str,
        resolution: GateResolution,
    ) -> Result<(), String> {
        let session_id = self
            .current_session_id()
            .ok_or_else(|| "No active session to resolve gate.".to_owned())?;
        let cancel = CancelToken::new();
        let options = self.build_turn_options("", cancel.clone())?;
        let call_id = tool_call_id.to_owned();
        self.spawn_turn_worker(cancel, move |host, observer| {
            host.resolve_gate_with_observer(
                &session_id,
                &call_id,
                resolution,
                options,
                Some(observer),
            )
        });
        Ok(())
    }

    fn resolve_question(
        &mut self,
        tool_call_id: &str,
        answer: UserQuestionAnswer,
    ) -> Result<(), String> {
        let session_id = self
            .current_session_id()
            .ok_or_else(|| "No active session to resolve question.".to_owned())?;
        let cancel = CancelToken::new();
        let options = self.build_turn_options("", cancel.clone())?;
        let call_id = tool_call_id.to_owned();
        self.spawn_turn_worker(cancel, move |host, observer| {
            host.resolve_user_question_with_observer(
                &session_id,
                &call_id,
                answer,
                options,
                Some(observer),
            )
        });
        Ok(())
    }

    fn resolve_engine_switch(
        &mut self,
        tool_call_id: &str,
        resolution: GateResolution,
        _summarize_context: bool,
    ) -> Result<(), String> {
        let session_id = self
            .current_session_id()
            .ok_or_else(|| "No active session to resolve engine switch.".to_owned())?;
        let cancel = CancelToken::new();
        let options = self.build_turn_options("", cancel.clone())?;
        self.set_active_cancel(cancel.clone());

        let turn_host = Arc::clone(&self.turn_host);
        let shared = Arc::clone(&self.shared);
        let active_cancel = Arc::clone(&self.active_cancel);
        let bundle_override = self.bundle_dir_override.clone();
        let tx = self.event_tx.clone();
        let call_id = tool_call_id.to_owned();

        thread::spawn(move || {
            let mut host = turn_host.lock().unwrap_or_else(|e| e.into_inner());
            let tx_live = tx.clone();
            let mut forward = |ev: &AgentLoopEvent| {
                if let Some(mapped) = map_agent_loop_event(ev) {
                    let _ = tx_live.send(mapped);
                }
            };
            let res = host.resolve_engine_switch_with_observer(
                &session_id,
                &call_id,
                resolution,
                options,
                Some(&mut forward),
            );
            match res {
                Ok((ResolveEngineSwitchResult::EngineSwitched { transition, .. }, _)) => {
                    let prev = shared.read().unwrap_or_else(|e| e.into_inner()).clone();
                    match HostRuntime::new(HostRuntimeOptions {
                        project_root: prev.project_root.clone(),
                        user_config_dir: prev.user_config_dir.clone(),
                        bundle_dir: bundle_override,
                        engine: transition.to_engine.clone(),
                        mcp_config_override: None,
                        mcp_session_id_for_persistence: Some(session_id.clone()),
                        max_concurrent_subagents: None,
                    }) {
                        Ok(new_host) => {
                            clear_session_web_search_override(&session_id);
                            let updated =
                                prev.with_rebound_host(&new_host, Some(session_id.clone()));
                            host.close();
                            *host = new_host;
                            drop(host);
                            let notice = t_for(
                                updated.locale,
                                MessageKey::TuiEngineSwitched,
                                &[("engine", transition.to_engine.into())],
                            );
                            let snap = updated.build_snapshot(None, None);
                            *shared.write().unwrap_or_else(|e| e.into_inner()) = updated;
                            *active_cancel.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            let _ = tx.send(HostEvent::TurnCompleted {
                                snapshot: Box::new(snap),
                                notice: Some(notice),
                            });
                        }
                        Err(err) => {
                            drop(host);
                            *active_cancel.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            let _ = tx.send(HostEvent::TurnFailed {
                                message: err.message,
                                cancelled: false,
                                snapshot: None,
                            });
                        }
                    }
                }
                Ok((ResolveEngineSwitchResult::Continued { result }, _)) => {
                    drop(host);
                    *active_cancel.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    let pending = pending_from_run_result(&result);
                    let snap = shared
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .build_snapshot(pending.clone(), None);
                    if let Some(interaction) = pending {
                        let _ = tx.send(HostEvent::PendingInteraction {
                            snapshot: Box::new(snap),
                            interaction,
                        });
                    } else {
                        let _ = tx.send(HostEvent::TurnCompleted {
                            snapshot: Box::new(snap),
                            notice: None,
                        });
                    }
                }
                Err(err) => {
                    drop(host);
                    *active_cancel.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    let cancelled = cancel.is_cancelled() || err.code.contains("cancel");
                    let snap = shared
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .build_snapshot(None, None);
                    let _ = tx.send(HostEvent::TurnFailed {
                        message: err.message,
                        cancelled,
                        snapshot: Some(Box::new(snap)),
                    });
                }
            }
        });
        Ok(())
    }

    fn resolve_quality_decision(
        &mut self,
        resolution: QualityDecisionResolution,
    ) -> Result<(HostSessionSnapshot, String), String> {
        let session_id = self
            .current_session_id()
            .ok_or_else(|| "No active session for quality decision.".to_owned())?;
        let action = match resolution {
            QualityDecisionResolution::Accept => QualityDecisionAction::Accept,
            QualityDecisionResolution::Stop => QualityDecisionAction::Stop,
            QualityDecisionResolution::Retry => QualityDecisionAction::Retry,
        };
        {
            let host = self.turn_host.lock().unwrap_or_else(|e| e.into_inner());
            host.settle_quality_decision(&session_id, action, None)
                .map_err(|e| e.message)?;
        }
        let snap = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .build_snapshot(None, None);
        Ok((snap, format!("Quality decision settled ({action:?}).")))
    }

    fn confirm_migration(&mut self, session_id: &str) -> Result<HostSessionSnapshot, String> {
        let (project_root, user_config_dir, bundle_dir) = {
            let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
            (
                sh.project_root.clone(),
                sh.user_config_dir.clone(),
                sh.bundle_dir.clone(),
            )
        };
        let flags = [std::ffi::OsString::from("--confirm")];
        crate::migration::commit_at(
            &project_root,
            session_id,
            &user_config_dir,
            &bundle_dir,
            &flags,
        )
        .map_err(|e| e.message)?;
        self.resume_session(session_id)
    }

    fn switch_model(
        &mut self,
        provider_id: &str,
        model_id: &str,
    ) -> Result<HostSessionSnapshot, String> {
        let (selected_provider, selected_model) = {
            let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
            let registry = sh
                .load_registry()
                .map_err(|e| format!("Registry error: {}", e.code))?;
            let selected = registry
                .select(Some(provider_id), Some(model_id))
                .map_err(|e| format!("Invalid provider/model ({})", e.code))?;
            (selected.profile.id.clone(), selected.model.id.clone())
        };
        self.clear_web_search_for_current_session();
        {
            let mut sh = self.shared.write().unwrap_or_else(|e| e.into_inner());
            sh.provider_id = Some(selected_provider.clone());
            sh.model_id = Some(selected_model.clone());
        }
        self.append_host_preference_record(
            &format!("Switched model to {selected_provider}/{selected_model}."),
            json!({
                "kind": "host-preference",
                "providerId": selected_provider,
                "model": selected_model,
            }),
        );
        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        Ok(sh.build_snapshot(None, None))
    }

    fn switch_engine(
        &mut self,
        engine: &str,
        summary: bool,
        summary_instructions: Option<&str>,
    ) -> Result<(HostSessionSnapshot, String), String> {
        let prev = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let existing_sid = prev.session_id.clone();

        // Validate and construct the target engine HostRuntime BEFORE generating any
        // handoff summary or mutating durable session JSONL!
        let new_host = self.construct_rebound_host(&prev, engine, existing_sid.clone())?;

        let handoff_text = if let Some(ref sid) = existing_sid {
            let text = if summary {
                let (mut cfg, _) = match prev.resolve_adapter_config() {
                    Ok(v) => v,
                    Err(e) => {
                        new_host.close();
                        return Err(e);
                    }
                };
                cfg.streaming = false;
                cfg.default_web_search = false;
                cfg.default_reasoning_tier = None;
                let adapter = match create_core_provider_adapter(cfg.clone()) {
                    Ok(a) => a,
                    Err(e) => {
                        new_host.close();
                        return Err(e.to_string());
                    }
                };
                let model_ref = ModelRef {
                    provider: cfg.provider_id,
                    model: cfg.model,
                };
                let mut msgs = Vec::new();
                if let Ok(snapshot) =
                    load_session_snapshot(&prev.project_root, sid, SnapshotOptions::default())
                    && let Some(history) = snapshot["messages"].as_array()
                {
                    for msg in history {
                        let role = match msg["role"].as_str() {
                            Some("user") => MessageRole::User,
                            Some("assistant") => MessageRole::Assistant,
                            _ => continue,
                        };
                        let content = msg["content"].as_str().unwrap_or("");
                        if content.is_empty() {
                            continue;
                        }
                        msgs.push(VesicleMessage {
                            role,
                            content: content.to_owned(),
                            kind: None,
                            reasoning_content: None,
                            thinking_blocks: None,
                            tool_call_id: None,
                            tool_ok: None,
                            tool_calls: Vec::new(),
                            provider_state: None,
                            web_search: None,
                            images: None,
                        });
                    }
                }
                let prompt = format!(
                    "Summarize the session state above for handing off from {} to {}. {}",
                    prev.engine,
                    engine,
                    summary_instructions.unwrap_or("")
                );
                msgs.push(VesicleMessage {
                    role: MessageRole::User,
                    content: prompt,
                    kind: None,
                    reasoning_content: None,
                    thinking_blocks: None,
                    tool_call_id: None,
                    tool_ok: None,
                    tool_calls: Vec::new(),
                    provider_state: None,
                    web_search: None,
                    images: None,
                });
                let system = vec!["Provide a concise handoff summary.".to_owned()];
                let req = ProviderRequest {
                    id: "engine-handoff-summary",
                    model: &model_ref,
                    system: &system,
                    messages: &msgs,
                    tools: &[],
                    generation: None,
                    reasoning_tier: None,
                    web_search: false,
                    project_root: Some(&prev.project_root),
                    cancel: None,
                    on_retry: None,
                };
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        new_host.close();
                        return Err(e.to_string());
                    }
                };
                match rt.block_on(adapter.complete_async(&req)) {
                    Ok(r) => r.content,
                    Err(e) => {
                        new_host.close();
                        return Err(e.to_string());
                    }
                }
            } else {
                format!("Switched engine from {} to {}.", prev.engine, engine)
            };
            Some(text)
        } else {
            None
        };

        // Install the validated HostRuntime (clears session web-search override and preserves session_id).
        self.install_rebound_host(&prev, new_host, existing_sid.clone());
        self.pending_parent_uuid = None;

        if let (Some(sid), Some(handoff_text)) = (existing_sid.as_deref(), handoff_text)
            && let Ok(store) = SessionStore::open(&prev.project_root, sid)
        {
            let _ = store.append(json!({
                "role": "system",
                "content": format!("Engine switched to {engine}."),
                "metadata": {
                    "kind": "engine-switch",
                    "engine": engine,
                    "fromEngine": prev.engine,
                    "targetEngine": engine,
                    "handoffSummary": handoff_text,
                }
            }));
            let _ = store.append(json!({
                "role": "user",
                "content": format!("[Engine Handoff -> {engine}]\n{handoff_text}"),
                "metadata": {
                    "kind": "engine-handoff",
                    "engine": engine,
                }
            }));
        }

        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        let snap = sh.build_snapshot(None, None);
        let notice = t_for(
            sh.locale,
            MessageKey::TuiEngineSwitched,
            &[("engine", engine.into())],
        );
        Ok((snap, notice))
    }

    fn set_permission_mode(
        &mut self,
        mode: PermissionMode,
        confirmed_yolo: bool,
    ) -> Result<HostSessionSnapshot, String> {
        if mode == PermissionMode::Yolo && !confirmed_yolo {
            return Err("YOLO requires explicit two-stage confirmation.".to_owned());
        }
        {
            let mut sh = self.shared.write().unwrap_or_else(|e| e.into_inner());
            sh.permission.mode = mode;
            sh.permission_mode_override = Some(mode);
        }
        self.append_host_preference_record(
            &format!("Permission mode set to {}.", permission_mode_str(mode)),
            json!({
                "kind": "host-preference",
                "permissionMode": permission_mode_str(mode),
            }),
        );
        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        Ok(sh.build_snapshot(None, None))
    }

    fn set_theme(
        &mut self,
        pref: Option<ThemePreference>,
        persist: bool,
        unset_project: bool,
    ) -> Result<String, String> {
        let project_root = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .project_root
            .clone();
        if unset_project {
            unset_project_preference_at(&project_root, "theme")
                .map_err(|e| format!("Config error: {}", e.code))?;
            return Ok("Removed project theme preference.".to_owned());
        }
        if persist && let Some(p) = pref {
            set_project_preference_at(&project_root, "theme", p.as_str())
                .map_err(|e| format!("Config error: {}", e.code))?;
            return Ok(format!("Persisted project theme: {}.", p.as_str()));
        }
        Ok(format!(
            "Session theme updated to {}.",
            pref.map_or("default", ThemePreference::as_str)
        ))
    }

    fn set_web_search(&mut self, enabled: bool) -> Result<HostSessionSnapshot, String> {
        let sh_snap = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if enabled {
            if !sh_snap.engine_admits_web_search {
                return Err(format!(
                    "Engine '{}' does not admit built-in web search.",
                    sh_snap.engine
                ));
            }
            let (adapter_cfg, _) = sh_snap.resolve_adapter_config()?;
            let view = WebSearchConfigView::from(&adapter_cfg);
            if !web_search_supported(&view) {
                return Err(format!(
                    "Selected model '{}/{}' does not support provider-native built-in web search.",
                    adapter_cfg.provider_id, adapter_cfg.model
                ));
            }
        }
        if let Some(ref sid) = sh_snap.session_id {
            set_session_web_search_override(sid, enabled);
        }
        {
            let mut sh = self.shared.write().unwrap_or_else(|e| e.into_inner());
            sh.web_search_override = Some(enabled);
        }
        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        Ok(sh.build_snapshot(None, None))
    }

    fn set_effort(&mut self, target: EffortTarget) -> Result<HostSessionSnapshot, String> {
        let next = match target {
            EffortTarget::Auto => None,
            EffortTarget::Tier(tier) => Some(tier),
        };
        {
            let mut sh = self.shared.write().unwrap_or_else(|e| e.into_inner());
            sh.effort_override = Some(next);
        }
        let tier_val = next.map(reasoning_tier_str);
        self.append_host_preference_record(
            &format!("Reasoning effort set to {}.", tier_val.unwrap_or("auto")),
            json!({
                "kind": "host-preference",
                "reasoningTier": tier_val,
            }),
        );
        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        Ok(sh.build_snapshot(None, None))
    }

    fn set_reasoning_display(&mut self, mode: ReasoningDisplayMode) -> Result<String, String> {
        let mapped = match mode {
            ReasoningDisplayMode::Hidden => ReasoningMode::Hidden,
            ReasoningDisplayMode::Collapsed => ReasoningMode::Collapsed,
            ReasoningDisplayMode::Expanded => ReasoningMode::Expanded,
        };
        let wire = match mode {
            ReasoningDisplayMode::Hidden => "hidden",
            ReasoningDisplayMode::Collapsed => "collapsed",
            ReasoningDisplayMode::Expanded => "expanded",
        };
        {
            let mut sh = self.shared.write().unwrap_or_else(|e| e.into_inner());
            sh.reasoning_mode = mapped;
        }
        self.append_host_preference_record(
            &format!("Reasoning display set to {wire}."),
            json!({
                "kind": "host-preference",
                "reasoningDisplayMode": wire,
            }),
        );
        Ok(format!("Reasoning display: {}", mapped.label()))
    }

    fn list_sessions(&mut self) -> Result<Vec<SessionSummary>, String> {
        let root = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .project_root
            .clone();
        project_session_summaries(&root)
    }

    fn resume_session(&mut self, session_id: &str) -> Result<HostSessionSnapshot, String> {
        let prev = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let snapshot =
            load_session_snapshot(&prev.project_root, session_id, SnapshotOptions::default())
                .map_err(|e| e.message)?;
        let session_engine = snapshot["engine"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(&prev.engine)
            .to_owned();

        let preflight = crate::migration::preflight_at(
            &prev.project_root,
            session_id,
            &prev.user_config_dir,
            &prev.bundle_dir,
        );
        if let Some(report) = project_migration_preflight(session_id, &session_engine, &preflight) {
            // Do NOT mutate active session_id or engine before migration is confirmed!
            // If the user cancels the migration modal, the active session remains untouched.
            return Ok(prev.build_snapshot(
                Some(PendingHostInteraction::Migration {
                    session_id: session_id.to_owned(),
                    report,
                }),
                None,
            ));
        }

        self.clear_web_search_for_current_session();
        self.pending_parent_uuid = None;

        if session_engine != prev.engine {
            self.rebind_engine(&session_engine, Some(session_id.to_owned()))?;
        } else {
            self.shared
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .session_id = Some(session_id.to_owned());
        }

        // Restore durable host preferences projected from the resumed session.
        {
            let mut sh = self.shared.write().unwrap_or_else(|e| e.into_inner());
            if let Some(sel) = snapshot["providerSelection"].as_object()
                && let (Some(p), Some(m)) = (
                    sel.get("provider").and_then(Value::as_str),
                    sel.get("model").and_then(Value::as_str),
                )
            {
                sh.provider_id = Some(p.to_owned());
                sh.model_id = Some(m.to_owned());
            }
            if let Some(tier_str) = snapshot["reasoningTier"].as_str()
                && let Ok(tier) = tier_str.parse::<ReasoningTier>()
            {
                sh.effort_override = Some(Some(tier));
            } else {
                sh.effort_override = None;
            }
            if let Some(disp) = snapshot["reasoningDisplayMode"].as_str() {
                sh.reasoning_mode = match disp {
                    "hidden" => ReasoningMode::Hidden,
                    "expanded" => ReasoningMode::Expanded,
                    _ => ReasoningMode::Collapsed,
                };
            } else {
                sh.reasoning_mode = ReasoningMode::Collapsed;
            }
            if !sh.permission.dangerously_skip_permissions {
                if let Some(mode_str) = snapshot["permissionMode"].as_str()
                    && let Some(mode) = parse_permission_mode_str(mode_str)
                {
                    sh.permission.mode = mode;
                    sh.permission_mode_override = Some(mode);
                } else {
                    sh.permission.mode = sh.default_permission_mode;
                    sh.permission_mode_override = None;
                }
            }
        }

        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        Ok(sh.build_snapshot(None, Some(snapshot)))
    }

    fn new_session(&mut self) -> Result<HostSessionSnapshot, String> {
        self.clear_web_search_for_current_session();
        self.pending_parent_uuid = None;
        self.ingested_attachments.clear();
        {
            let mut sh = self.shared.write().unwrap_or_else(|e| e.into_inner());
            sh.session_id = None;
        }
        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        Ok(sh.build_snapshot(None, None))
    }

    fn list_branch_tree(&mut self) -> Result<Vec<BranchTreeFork>, String> {
        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        let sid = sh
            .session_id
            .as_deref()
            .ok_or_else(|| "No active session to inspect branches.".to_owned())?;
        project_branch_tree(&sh.project_root, sid)
    }

    fn preview_branch_switch(
        &mut self,
        target_leaf: &str,
    ) -> Result<Option<RewindDiffStats>, String> {
        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        let sid = sh
            .session_id
            .as_deref()
            .ok_or_else(|| "No active session.".to_owned())?;
        let preview =
            candidate_switch_preview(&sh.project_root, sid, target_leaf).map_err(|e| e.message)?;
        let val = serde_json::to_value(preview).map_err(|e| e.to_string())?;
        Ok(parse_diff_stats(&val["diffStats"]))
    }

    fn switch_branch(&mut self, target_leaf: &str) -> Result<HostSessionSnapshot, String> {
        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        let sid = sh
            .session_id
            .as_deref()
            .ok_or_else(|| "No active session to switch branches.".to_owned())?;
        switch_candidate_file_state(&sh.project_root, sid, target_leaf, || Ok(()))
            .map_err(|e| e.message)?;
        let snap = sh.build_snapshot(None, None);
        drop(sh);
        self.pending_parent_uuid = None;
        Ok(snap)
    }

    fn list_rewind_points(&mut self) -> Result<(Vec<RewindPoint>, bool), String> {
        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        let sid = sh
            .session_id
            .as_deref()
            .ok_or_else(|| "No active session to rewind.".to_owned())?;
        let points = project_rewind_points(&sh.project_root, sid)?;
        Ok((points, file_checkpointing_enabled()))
    }

    fn rewind(
        &mut self,
        point_uuid: &str,
        option: RewindRestoreOption,
        summary_feedback: Option<&str>,
    ) -> Result<RewindBridgeResult, String> {
        let sh = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let sid = sh
            .session_id
            .as_deref()
            .ok_or_else(|| "No active session to rewind.".to_owned())?;
        let point = find_rewind_point(&sh.project_root, sid, SnapshotHead::Latest, point_uuid)
            .map_err(|e| e.message)?;

        match option {
            RewindRestoreOption::Conversation => {
                let rewound =
                    rewind_conversation(&sh.project_root, sid, &point).map_err(|e| e.message)?;
                let val = serde_json::to_value(&rewound).map_err(|e| e.to_string())?;
                let parent = val["parentUuid"].as_str().map(str::to_owned);
                let restored_prompt = val["prompt"].as_str().map(str::to_owned);
                self.register_restored_images(val.get("images"));
                let restored_images = project_composer_attachments(val.get("images"));
                self.pending_parent_uuid = Some(parent);
                let snap = sh.build_snapshot(None, Some(val["snapshot"].clone()));
                let notice = t_for(
                    sh.locale,
                    MessageKey::TuiRewindComplete,
                    &[("mode", "conversation".into())],
                );
                Ok(RewindBridgeResult {
                    snapshot: snap,
                    notice,
                    restored_prompt,
                    restored_images,
                })
            }
            RewindRestoreOption::Code => {
                let _ = rewind_code(&sh.project_root, sid, &point).map_err(|e| e.message)?;
                let snap = sh.build_snapshot(None, None);
                let notice = t_for(
                    sh.locale,
                    MessageKey::TuiRewindComplete,
                    &[("mode", "code".into())],
                );
                Ok(RewindBridgeResult {
                    snapshot: snap,
                    notice,
                    restored_prompt: None,
                    restored_images: Vec::new(),
                })
            }
            RewindRestoreOption::Both => {
                let rewound = rewind_code_and_conversation(&sh.project_root, sid, &point)
                    .map_err(|e| e.message)?;
                let val = serde_json::to_value(&rewound).map_err(|e| e.to_string())?;
                let parent = val["parentUuid"].as_str().map(str::to_owned);
                let restored_prompt = val["prompt"].as_str().map(str::to_owned);
                self.register_restored_images(val.get("images"));
                let restored_images = project_composer_attachments(val.get("images"));
                self.pending_parent_uuid = Some(parent);
                let snap = sh.build_snapshot(None, Some(val["snapshot"].clone()));
                let notice = t_for(
                    sh.locale,
                    MessageKey::TuiRewindComplete,
                    &[("mode", "both".into())],
                );
                Ok(RewindBridgeResult {
                    snapshot: snap,
                    notice,
                    restored_prompt,
                    restored_images,
                })
            }
            RewindRestoreOption::Summarize => {
                let (snap, notice) = self.compact_session(summary_feedback)?;
                Ok(RewindBridgeResult {
                    snapshot: snap,
                    notice,
                    restored_prompt: None,
                    restored_images: Vec::new(),
                })
            }
            RewindRestoreOption::Nevermind => Ok(RewindBridgeResult {
                snapshot: sh.build_snapshot(None, None),
                notice: String::new(),
                restored_prompt: None,
                restored_images: Vec::new(),
            }),
        }
    }

    fn regenerate_turn(&mut self, target_fork_uuid: Option<&str>) -> Result<(), String> {
        let sh = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let session_id = sh
            .session_id
            .clone()
            .ok_or_else(|| "No active session to regenerate.".to_owned())?;
        let target_uuid = match target_fork_uuid {
            Some(uuid) => uuid.to_owned(),
            None => {
                let points = project_rewind_points(&sh.project_root, &session_id)?;
                points
                    .last()
                    .map(|p| p.uuid.clone())
                    .ok_or_else(|| "No authored turn available to regenerate.".to_owned())?
            }
        };
        let cancel = CancelToken::new();
        let options = self.build_turn_options("", cancel.clone())?;
        self.spawn_turn_worker(cancel, move |host, observer| {
            host.regenerate_turn_with_observer(&session_id, &target_uuid, options, Some(observer))
        });
        Ok(())
    }

    fn compact_session(
        &mut self,
        instructions: Option<&str>,
    ) -> Result<(HostSessionSnapshot, String), String> {
        let sh = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let session_id = sh
            .session_id
            .clone()
            .ok_or_else(|| "No active session to compact.".to_owned())?;
        let (adapter_config, context_window) = sh.resolve_adapter_config()?;
        let compact_opts = HostCompactionOptions {
            adapter_config,
            instructions: instructions.map(str::to_owned),
            context_window,
            enable_remote_compact: false,
            summary_override: None,
        };
        {
            let host = self.turn_host.lock().unwrap_or_else(|e| e.into_inner());
            host.compact_session(&session_id, compact_opts)
                .map_err(|e| e.message)?;
        }
        self.pending_parent_uuid = None;
        let snap = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .build_snapshot(None, None);
        let notice = t_for(sh.locale, MessageKey::TuiCompactComplete, &[]);
        Ok((snap, notice))
    }

    fn context_status(&mut self) -> Result<String, String> {
        // Non-blocking: reads only from `shared` (never locks `turn_host`).
        let sh = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(sid) = sh.session_id.as_deref() else {
            return Ok("No active session yet.".to_owned());
        };
        let snapshot = load_session_snapshot(&sh.project_root, sid, SnapshotOptions::default())
            .map_err(|e| e.message)?;
        let (provider, model, window) = sh
            .load_registry()
            .ok()
            .and_then(|reg| {
                reg.select(sh.provider_id.as_deref(), sh.model_id.as_deref())
                    .ok()
                    .map(|sel| {
                        (
                            sel.profile.id.clone(),
                            sel.model.id.clone(),
                            sel.model.limits.as_ref().and_then(|l| l.context_window),
                        )
                    })
            })
            .unwrap_or_else(|| {
                (
                    sh.provider_id.unwrap_or_else(|| "default".to_owned()),
                    sh.model_id.unwrap_or_else(|| "default".to_owned()),
                    None,
                )
            });
        let model_ref = ModelRef { provider, model };
        let mut budget = BudgetInputs::default();
        if let Some(w) = window {
            budget.limits = Some(ModelLimits {
                context_window: Some(w),
                max_output_tokens: None,
                auto_compact: None,
            });
        }
        let status = inspect_context_status(&snapshot, &model_ref, &budget);
        serde_json::to_string_pretty(&status).map_err(|e| e.to_string())
    }

    fn instructions_status(&mut self) -> Result<String, String> {
        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        let engine = InstructionEngine::active(&sh.engine)
            .ok_or_else(|| format!("Unknown engine: {}", sh.engine))?;
        let roots = InstructionRoots {
            user: &sh.user_config_dir,
            project: &sh.project_root,
        };
        let selection = resolve_effective_selection(roots, engine);
        serde_json::to_string_pretty(&selection).map_err(|e| e.to_string())
    }

    fn init_instructions(&mut self, args: &InitCommandArgs) -> Result<String, String> {
        let sh = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let notes = args.notes.as_deref();
        let result =
            generate_project_instructions(&sh.project_root, args.force, notes, |digest| {
                let (mut cfg, _) = sh.resolve_adapter_config()?;
                cfg.streaming = false;
                cfg.default_web_search = false;
                cfg.default_reasoning_tier = None;
                let adapter =
                    create_core_provider_adapter(cfg.clone()).map_err(|e| e.to_string())?;
                let model_ref = ModelRef {
                    provider: cfg.provider_id,
                    model: cfg.model,
                };
                let system = vec![
                    "Draft concise project instructions (VESICLE.md) based on the project scan."
                        .to_owned(),
                ];
                let msgs = vec![VesicleMessage {
                    role: MessageRole::User,
                    content: digest.to_owned(),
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
                let req = ProviderRequest {
                    id: "init-instructions-draft",
                    model: &model_ref,
                    system: &system,
                    messages: &msgs,
                    tools: &[],
                    generation: None,
                    reasoning_tier: None,
                    web_search: false,
                    project_root: Some(&sh.project_root),
                    cancel: None,
                    on_retry: None,
                };
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())?;
                rt.block_on(adapter.complete_async(&req))
                    .map(|r| r.content)
                    .map_err(|e| e.to_string())
            })?;
        let mut msg = format!("Initialized project instructions at {}.", result.path);
        if let Some(backup) = result.backup_path {
            msg.push_str(&format!(" Previous file backed up to {backup}."));
        }
        if !result.masked_by_engine_overrides.is_empty() {
            msg.push_str(&format!(
                " Note: engine overrides present ({:?}).",
                result.masked_by_engine_overrides
            ));
        }
        Ok(msg)
    }

    fn list_skills(&mut self) -> Result<Vec<SkillCatalogItem>, String> {
        // Non-blocking: reads only from `shared`.
        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        let assets = AssetStack::new(
            &sh.selection,
            &sh.project_root,
            &sh.user_config_dir,
            &sh.bundle_dir,
        );
        let fs_opts = ResolveFilesystemSkillsOptions {
            host_assets_directory: Some(&sh.host_assets_dir),
            asset_stack: Some(&assets),
            harness_roots_override: None,
        };
        let sid = sh.session_id.as_deref().unwrap_or("__tui-preview__");
        let frozen = sh.skill_catalogs.resolve_session_catalog(
            &sh.project_root,
            &sh.user_config_dir,
            &sh.engine,
            sid,
            None,
            None,
            &fs_opts,
        );
        let eligible = resolve_engine_eligible_catalog(&frozen, &sh.engine);
        Ok(eligible
            .catalog
            .entries
            .into_iter()
            .map(|entry| SkillCatalogItem {
                name: entry.name,
                scope: format!("{:?}", entry.scope).to_lowercase(),
                description: entry.description,
                script_count: 0,
            })
            .collect())
    }

    fn activate_skill(
        &mut self,
        name: &str,
        context_only: bool,
        _task_text: Option<&str>,
    ) -> Result<(HostSessionSnapshot, String), String> {
        // Non-blocking: uses internally-synchronized Skill registries without locking `turn_host`.
        let session_id = match self.current_session_id() {
            Some(sid) => sid,
            None => {
                let id = format!(
                    "session_{}",
                    vesicle_permissions::new_uuid().map_err(|e| e.to_string())?
                );
                self.shared
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .session_id = Some(id.clone());
                id
            }
        };
        let sh = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let assets = AssetStack::new(
            &sh.selection,
            &sh.project_root,
            &sh.user_config_dir,
            &sh.bundle_dir,
        );
        let fs_opts = ResolveFilesystemSkillsOptions {
            host_assets_directory: Some(&sh.host_assets_dir),
            asset_stack: Some(&assets),
            harness_roots_override: None,
        };
        let mode = if context_only {
            SkillActivationMode::ContextOnly
        } else {
            SkillActivationMode::Invoke
        };
        let act_opts = ActivateSkillForSessionOptions {
            engine_id: &sh.engine,
            mode,
            parent_uuid: None,
            context_window: None,
            filesystem_options: fs_opts,
        };
        activate_skill_for_session(
            &sh.project_root,
            &sh.user_config_dir,
            &session_id,
            name,
            &sh.skill_catalogs,
            &sh.skill_activations,
            &act_opts,
        )
        .map_err(|e| e.message)?;

        let snap = sh.build_snapshot(None, None);
        let notice = t_for(
            sh.locale,
            MessageKey::TuiSkillActivated,
            &[("name", name.into())],
        );
        Ok((snap, notice))
    }

    fn refresh_skills(&mut self) -> Result<(HostSessionSnapshot, String), String> {
        let sh = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let assets = AssetStack::new(
            &sh.selection,
            &sh.project_root,
            &sh.user_config_dir,
            &sh.bundle_dir,
        );
        let fs_opts = ResolveFilesystemSkillsOptions {
            host_assets_directory: Some(&sh.host_assets_dir),
            asset_stack: Some(&assets),
            harness_roots_override: None,
        };
        if let Some(ref sid) = sh.session_id {
            let refreshed = refresh_session_skill_catalog(
                &sh.project_root,
                &sh.user_config_dir,
                sid,
                None,
                &sh.skill_catalogs,
                &fs_opts,
            )
            .map_err(|e| e.message)?;
            let count = refreshed.drift.catalog.catalog.entries.len();
            let snap = sh.build_snapshot(None, None);
            Ok((snap, format!("Skill catalog refreshed ({count} eligible).")))
        } else {
            let items = self.list_skills()?;
            let snap = sh.build_snapshot(None, None);
            Ok((
                snap,
                format!("Skill catalog refreshed ({} eligible).", items.len()),
            ))
        }
    }

    fn agents_action(
        &mut self,
        action: &AgentsAction,
    ) -> Result<(Option<HostSessionSnapshot>, String), String> {
        // Non-blocking for List / Inspect / Stop: reads `shared.agent_manager` directly!
        let sh = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let sid = sh.session_id.as_deref();
        match action {
            AgentsAction::List => {
                let agents = sid
                    .and_then(|s| sh.agent_manager.store().list_by_parent(s).ok())
                    .unwrap_or_default();
                if agents.is_empty() {
                    Ok((None, "No SubAgents in this session.".to_owned()))
                } else {
                    let text = agents
                        .iter()
                        .map(|a| format!("{} ({:?}): {}", a.handle, a.status, a.spec.description))
                        .collect::<Vec<_>>()
                        .join("\n");
                    Ok((None, text))
                }
            }
            AgentsAction::Inspect(handle) => {
                let Some(sid) = sid else {
                    return Err("No active session.".to_owned());
                };
                let resolved = sh.agent_manager.store().resolve_reference(handle, sid)?;
                serde_json::to_string_pretty(&resolved)
                    .map(|s| (None, s))
                    .map_err(|e| e.to_string())
            }
            AgentsAction::Stop(handle) => {
                let Some(sid) = sid else {
                    return Err("No active session.".to_owned());
                };
                let stopped = sh.agent_manager.interrupt(handle, sid);
                let snap = sh.build_snapshot(None, None);
                if stopped {
                    Ok((Some(snap), format!("Stopped SubAgent {handle}.")))
                } else {
                    Err(format!("SubAgent {handle} is not running."))
                }
            }
            AgentsAction::Retry => {
                let Some(sid) = sid else {
                    return Err("No active session.".to_owned());
                };
                let delivered = {
                    let host = self.turn_host.lock().unwrap_or_else(|e| e.into_inner());
                    host.deliver_background_agents(sid, true)
                        .map_err(|e| e.message)?
                };
                let snap = sh.build_snapshot(None, None);
                Ok((
                    Some(snap),
                    format!(
                        "Delivered {} background SubAgent result(s).",
                        delivered.entries.len()
                    ),
                ))
            }
        }
    }

    fn drain_background_agents(&mut self) -> Result<Option<(HostSessionSnapshot, String)>, String> {
        let sh = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(sid) = sh.session_id.as_deref() else {
            return Ok(None);
        };
        let Ok(host) = self.turn_host.try_lock() else {
            return Ok(None);
        };
        let delivered = host
            .deliver_background_agents(sid, true)
            .map_err(|e| e.message)?;
        drop(host);
        if delivered.entries.is_empty() {
            return Ok(None);
        }
        let snap = sh.build_snapshot(None, None);
        Ok(Some((
            snap,
            format!(
                "Delivered {} completed SubAgent result(s).",
                delivered.entries.len()
            ),
        )))
    }

    fn quality_status(&mut self) -> Result<String, String> {
        let user_dir = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .user_config_dir
            .clone();
        let q_path = quality_settings_path(&user_dir);
        let settings = load_experimental_quality_settings(&q_path)
            .map_err(|e| format!("Quality config error ({})", e.code))?;
        Ok(format!(
            "Experimental Quality Judge mode: {}",
            settings.mode.as_str()
        ))
    }

    fn set_quality_mode(
        &mut self,
        action: &QualityAction,
        confirmed_rewrite: bool,
    ) -> Result<(HostSessionSnapshot, String), String> {
        let sh = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let active_tuple = || -> Result<(String, String), String> {
            let reg = sh
                .load_registry()
                .map_err(|e| format!("Registry unavailable ({})", e.code))?;
            let sel = reg
                .select(sh.provider_id.as_deref(), sh.model_id.as_deref())
                .map_err(|e| format!("Active provider/model unavailable ({})", e.code))?;
            Ok((sel.profile.id.clone(), sel.model.id.clone()))
        };

        let (mode, provider, model, timeout_ms) = match action {
            QualityAction::Off => (ExperimentalQualityMode::Off, None, None, None),
            QualityAction::ObserveBare => {
                let (p, m) = active_tuple()?;
                (
                    ExperimentalQualityMode::Observe,
                    Some(p),
                    Some(m),
                    Some(DEFAULT_EXPERIMENTAL_QUALITY_TIMEOUT_MS),
                )
            }
            QualityAction::ObserveExplicit {
                provider,
                model,
                timeout_ms,
            } => (
                ExperimentalQualityMode::Observe,
                Some(provider.clone()),
                Some(model.clone()),
                Some(*timeout_ms),
            ),
            QualityAction::RewriteBare => {
                if !confirmed_rewrite {
                    return Err("Rewrite mode requires two-stage confirmation.".to_owned());
                }
                let (p, m) = active_tuple()?;
                (
                    ExperimentalQualityMode::Rewrite,
                    Some(p),
                    Some(m),
                    Some(DEFAULT_EXPERIMENTAL_QUALITY_TIMEOUT_MS),
                )
            }
            QualityAction::RewriteExplicit {
                provider,
                model,
                timeout_ms,
            } => {
                if !confirmed_rewrite {
                    return Err("Rewrite mode requires two-stage confirmation.".to_owned());
                }
                (
                    ExperimentalQualityMode::Rewrite,
                    Some(provider.clone()),
                    Some(model.clone()),
                    Some(*timeout_ms),
                )
            }
            QualityAction::OpenPicker | QualityAction::Status => {
                let status = self.quality_status()?;
                return Ok((sh.build_snapshot(None, None), status));
            }
        };

        let input = ExperimentalQualitySettingsInput {
            mode,
            provider_alias: provider,
            model_id: model,
            judge_timeout_ms: timeout_ms,
        };
        let q_path = quality_settings_path(&sh.user_config_dir);
        write_experimental_quality_settings(&q_path, &input)
            .map_err(|e| format!("Failed to save quality.yaml ({})", e.code))?;
        let snap = sh.build_snapshot(None, None);
        Ok((
            snap,
            format!("Quality Guard mode set to {}.", mode.as_str()),
        ))
    }

    fn stage_bootstrap(
        &mut self,
        character_path: &str,
        scenario_path: &str,
    ) -> Result<(HostSessionSnapshot, String), String> {
        let sh = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let bundle_dir = match self.bundle_dir_override.clone() {
            Some(dir) => dir,
            None => {
                if !crate::runtime_paths::has_explicit_bundle_dir()
                    && sh.project_root.join("harness-manifest.json").is_file()
                {
                    sh.project_root.clone()
                } else {
                    bundled_root().map_err(|c| c.to_owned())?
                }
            }
        };
        let (provider_id, model_id) = sh
            .load_registry()
            .ok()
            .and_then(|reg| {
                reg.select(sh.provider_id.as_deref(), sh.model_id.as_deref())
                    .ok()
                    .map(|sel| (sel.profile.id.clone(), sel.model.id.clone()))
            })
            .unwrap_or_else(|| {
                (
                    sh.provider_id
                        .clone()
                        .unwrap_or_else(|| "default".to_owned()),
                    sh.model_id
                        .clone()
                        .unwrap_or_else(|| "default-model".to_owned()),
                )
            });

        let started = start_stage_session(&StartStageSessionOptions {
            root_dir: &sh.project_root,
            user_config_dir: &sh.user_config_dir,
            bundle_root: &bundle_dir,
            character_path,
            scenario_path,
            provider: &provider_id,
            provider_id: &provider_id,
            model: &model_id,
            permission_mode: sh.permission_mode_override.unwrap_or(sh.permission.mode),
            reasoning_tier: sh.effort_override.flatten().map(reasoning_tier_str),
            session_id: None,
        })
        .map_err(|e| e.message)?;

        self.rebind_engine("stage", Some(started.session_id.clone()))?;
        let updated = self.shared.read().unwrap_or_else(|e| e.into_inner());
        let snap = updated.build_snapshot(None, None);
        let notice = t_for(
            updated.locale,
            MessageKey::TuiStageBootstrapped,
            &[("session_id", started.session_id.into())],
        );
        Ok((snap, notice))
    }

    fn title_action(
        &mut self,
        action: &TitleAction,
    ) -> Result<(HostSessionSnapshot, String), String> {
        // Non-blocking for Show and Rename (never locks `turn_host`).
        let sh = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let sid = sh
            .session_id
            .clone()
            .ok_or_else(|| "No active session for /title.".to_owned())?;
        match action {
            TitleAction::Show => {
                let records =
                    load_session_records(&sh.project_root, &sid).map_err(|e| e.message)?;
                let title =
                    project_title_from_records(&records).unwrap_or_else(|| "(untitled)".to_owned());
                Ok((
                    sh.build_snapshot(None, None),
                    format!("Session title: {title}"),
                ))
            }
            TitleAction::Rename(new_title) => {
                set_session_title(&sh.project_root, &sid, new_title).map_err(|e| e.message)?;
                let snap = sh.build_snapshot(None, None);
                let notice = t_for(
                    sh.locale,
                    MessageKey::TuiTitleUpdated,
                    &[("title", new_title.as_str().into())],
                );
                Ok((snap, notice))
            }
            TitleAction::Regenerate => {
                let (mut cfg, _) = sh.resolve_adapter_config()?;
                cfg.streaming = false;
                cfg.default_web_search = false;
                cfg.default_reasoning_tier = None;
                let model_ref = ModelRef {
                    provider: cfg.provider_id.clone(),
                    model: cfg.model.clone(),
                };
                let mut adapter = create_core_provider_adapter(cfg).map_err(|e| e.to_string())?;
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64;
                let _ = maybe_generate_session_title(
                    &sh.project_root,
                    &sid,
                    &mut adapter,
                    &model_ref,
                    now_ms,
                    false,
                    None,
                )
                .map_err(|e| e.message)?;
                let snap = sh.build_snapshot(None, None);
                let display = snap
                    .title
                    .clone()
                    .unwrap_or_else(|| "(untitled)".to_owned());
                let notice = t_for(
                    sh.locale,
                    MessageKey::TuiTitleUpdated,
                    &[("title", display.into())],
                );
                Ok((snap, notice))
            }
        }
    }

    fn ask_side_question(
        &mut self,
        session_id: &str,
        exchange_id: &str,
        frozen: FrozenSideContext,
        question: &str,
        cancel: CancelToken,
    ) -> Result<(), String> {
        let sh = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (mut adapter_cfg, _) = sh.resolve_adapter_config()?;
        adapter_cfg.streaming = false;
        adapter_cfg.default_web_search = false;
        adapter_cfg.default_reasoning_tier = None;
        let side_prompt = load_side_question_prompt(&sh.project_root);
        let built = build_side_question_request(exchange_id, &frozen, question, Some(&side_prompt));
        let tx = self.event_tx.clone();
        let sid = session_id.to_owned();
        let ex_id = exchange_id.to_owned();
        let project_root = sh.project_root;

        // Isolated detached thread: NEVER locks `turn_host` or mutates session state.
        thread::spawn(move || {
            let result = (|| -> Result<vesicle_agent_loop::provider::VesicleResponse, String> {
                if cancel.is_cancelled() {
                    return Err("Side question cancelled.".to_owned());
                }
                let adapter =
                    create_core_provider_adapter(adapter_cfg).map_err(|e| e.to_string())?;
                let req = built.as_provider_request(Some(&project_root), &cancel, None);
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())?;
                rt.block_on(adapter.complete_async(&req))
                    .map_err(|e| e.to_string())
            })();
            let _ = tx.send(HostEvent::SideQuestionFinished {
                session_id: sid,
                exchange_id: ex_id,
                response: result.map(Box::new),
            });
        });
        Ok(())
    }

    fn list_artifacts(&mut self) -> Result<Vec<SidebarArtifact>, String> {
        let root = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .project_root
            .clone();
        Ok(project_sidebar_artifacts(&root))
    }

    fn preview_artifact(&mut self, target: &str) -> Result<String, String> {
        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        let entry = resolve_artifact_target(&sh.project_root, target)?;
        let assets = AssetStack::new(
            &sh.selection,
            &sh.project_root,
            &sh.user_config_dir,
            &sh.bundle_dir,
        );
        let preview = load_artifact_preview(&sh.project_root, &assets, entry, false)?;
        Ok(preview.content.preview)
    }

    fn validate_artifact(&mut self, target: &str) -> Result<String, String> {
        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        let entry = resolve_artifact_target(&sh.project_root, target)?;
        let assets = AssetStack::new(
            &sh.selection,
            &sh.project_root,
            &sh.user_config_dir,
            &sh.bundle_dir,
        );
        let preview = load_artifact_preview(&sh.project_root, &assets, entry, true)?;
        serde_json::to_string_pretty(&preview.validation).map_err(|e| e.to_string())
    }

    fn ingest_clipboard_image(
        &mut self,
        bytes: &[u8],
        media_type: &str,
    ) -> Result<ComposerAttachment, String> {
        let root = self
            .shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .project_root
            .clone();
        let ext = match media_type {
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            "image/gif" => "gif",
            _ => "png",
        };
        let filename = format!("clipboard.{ext}");
        let stored = store_attachment(&root, bytes, media_type, "clipboard", &filename)
            .map_err(|e| e.code.to_owned())?;
        let id = stored["id"].as_str().unwrap_or("clipboard-img").to_owned();
        let path = stored["path"].as_str().map(str::to_owned);
        self.ingested_attachments.insert(id.clone(), stored);
        Ok(ComposerAttachment {
            id,
            media_type: media_type.to_owned(),
            bytes: bytes.len(),
            source: "clipboard".to_owned(),
            filename: Some(filename),
            source_path: path,
        })
    }
}

fn pending_from_run_result(result: &RunPromptResult) -> Option<PendingHostInteraction> {
    match result {
        RunPromptResult::NeedsPermission { request, .. } => {
            Some(PendingHostInteraction::Permission(request.clone()))
        }
        RunPromptResult::NeedsUser {
            gate, tool_call_id, ..
        } => Some(PendingHostInteraction::Gate {
            gate: gate.clone(),
            tool_call_id: tool_call_id.clone(),
        }),
        RunPromptResult::NeedsUserQuestion {
            question,
            tool_call_id,
            ..
        } => Some(PendingHostInteraction::Question {
            question: question.clone(),
            tool_call_id: tool_call_id.clone(),
        }),
        RunPromptResult::NeedsEngineSwitch {
            request,
            tool_call_id,
            ..
        } => Some(PendingHostInteraction::EngineSwitch {
            request: request.clone(),
            tool_call_id: tool_call_id.clone(),
        }),
        RunPromptResult::Complete { .. } => None,
    }
}

fn resolve_artifact_target(
    project_root: &Path,
    target: &str,
) -> Result<vesicle_validators::ArtifactEntry, String> {
    if let Ok(index) = target.parse::<usize>() {
        let mut entries = scan_artifacts(project_root);
        if index == 0 || index > entries.len() {
            return Err("Artifact index is out of range.".to_owned());
        }
        return Ok(entries.remove(index - 1));
    }
    artifact_entry(project_root, target)
}

fn parse_permission_mode_str(raw: &str) -> Option<PermissionMode> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "MANUAL" => Some(PermissionMode::Manual),
        "INERTIA" => Some(PermissionMode::Inertia),
        "MOMENTUM" => Some(PermissionMode::Momentum),
        "YOLO" => Some(PermissionMode::Yolo),
        _ => None,
    }
}

fn map_agent_loop_event(event: &AgentLoopEvent) -> Option<HostEvent> {
    match event {
        AgentLoopEvent::AssistantDelta { delta } => Some(HostEvent::AssistantDelta(delta.clone())),
        AgentLoopEvent::AssistantReasoningDelta { delta } => {
            Some(HostEvent::ReasoningDelta(delta.clone()))
        }
        AgentLoopEvent::ToolCall {
            name,
            call_id,
            arguments,
        } => Some(HostEvent::ToolCallStart {
            name: name.clone(),
            call_id: call_id.clone(),
            target: arguments.chars().take(80).collect(),
        }),
        AgentLoopEvent::ToolResult {
            name,
            call_id,
            ok,
            content,
            ..
        } => Some(HostEvent::ToolCallEnd {
            name: name.clone(),
            call_id: call_id.clone(),
            ok: *ok,
            summary: content.lines().next().unwrap_or("").to_owned(),
        }),
        AgentLoopEvent::AssistantResponse { usage, .. } => usage.as_ref().map(|u| {
            let summary = UsageSummary {
                input_tokens: u.input_tokens.map(|v| v.max(0.0) as u64).unwrap_or(0),
                output_tokens: u.output_tokens.map(|v| v.max(0.0) as u64).unwrap_or(0),
                cached_input_tokens: u
                    .cache_read_input_tokens
                    .map(|v| v.max(0.0) as u64)
                    .unwrap_or(0),
                context_input_tokens: u
                    .context_input_tokens
                    .or(u.input_tokens)
                    .map(|v| v.max(0.0) as u64)
                    .unwrap_or(0),
            };
            HostEvent::UsageUpdated {
                turn: Some(summary),
                session: None,
                context_window: 0,
            }
        }),
        _ => None,
    }
}
