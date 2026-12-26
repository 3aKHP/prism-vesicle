//! `RealHostBridge` implementing `vesicle_tui::app::TuiHostBridge` backed by
//! the REAL `HostRuntime`, `vesicle-session`, `vesicle-checkpoints`,
//! `vesicle-config`, `vesicle-attachments`, `vesicle-skills`,
//! `vesicle-subagents`, `vesicle-quality`, `vesicle-stage`,
//! `vesicle-instructions`, `vesicle-validators`, and `vesicle-providers`.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::Value;
use vesicle_agent_loop::{
    AgentLoopEvent, ResolveEngineSwitchResult, RunPromptResult,
    interactions::{GateResolution, UserQuestionAnswer},
    provider::ModelRef,
};
use vesicle_attachments::store_attachment;
use vesicle_checkpoints::{
    candidate_files::{candidate_switch_preview, switch_candidate_file_state},
    file_history::file_checkpointing_enabled,
    rewind::{find_rewind_point, rewind_code, rewind_code_and_conversation, rewind_conversation},
};
use vesicle_compact::{BudgetInputs, inspect_context_status};
use vesicle_config::{
    Dotenv, ExperimentalQualityMode, ExperimentalQualitySettingsInput, ProviderRegistry,
    load_experimental_quality_settings, permission_settings, project_preferences_at, set_config,
    unset_config, user_directory, write_experimental_quality_settings,
};
use vesicle_harness::{AssetStack, bundled_root};
use vesicle_i18n::{Locale, MessageKey, t_for};
use vesicle_instructions::{
    InstructionEngine, InstructionRoots, generate_project_instructions, resolve_effective_selection,
};
use vesicle_permissions::{PermissionMode, PermissionResolution, PermissionRuntimeOptions};
use vesicle_providers::{
    CancelToken, ProviderAdapterConfig, ReasoningTier, create_core_provider_adapter,
    load_provider_proxy_policy_from_dotenv, load_tavily_api_key_from_dotenv,
};
use vesicle_quality::{QualityDecisionAction, maybe_generate_session_title};
use vesicle_session::{
    SnapshotHead, SnapshotOptions, load_session_records, load_session_snapshot,
    title::set_session_title,
};
use vesicle_skills::{
    ActivateSkillForSessionOptions, ResolveFilesystemSkillsOptions, SkillActivationMode,
    activate_skill_for_session, resolve_engine_eligible_catalog,
};
use vesicle_stage::{StartStageSessionOptions, start_stage_session};
use vesicle_tui::{
    app::{HostEvent, HostSessionSnapshot, PendingHostInteraction, TuiHostBridge},
    chat_view::SidebarArtifact,
    commands::{
        AgentsAction, EffortTarget, InitCommandArgs, QualityAction, ReasoningDisplayMode,
        TitleAction,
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
    project_frozen_side_context, project_migration_preflight, project_pending_interaction,
    project_rewind_points, project_session_summaries, project_session_usage,
    project_sidebar_artifacts, project_title_from_records, project_transcript_items,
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

struct BridgeRuntimeState {
    host: HostRuntime,
    session_id: Option<String>,
}

/// Production `TuiHostBridge` backed by the REAL `HostRuntime` and all Rust
/// domain crates. Runs provider turns and `/btw` side questions asynchronously
/// on worker threads so the TUI stays responsive during streaming.
pub struct RealHostBridge {
    project_root: PathBuf,
    user_config_dir: PathBuf,
    bundle_dir: Option<PathBuf>,
    engine: String,
    provider_id: Option<String>,
    model_id: Option<String>,
    permission: PermissionRuntimeOptions,
    permission_mode_override: Option<PermissionMode>,
    web_search_override: Option<bool>,
    effort_override: Option<Option<ReasoningTier>>,
    reasoning_mode: ReasoningMode,
    locale: Locale,
    state: Arc<Mutex<BridgeRuntimeState>>,
    event_tx: mpsc::Sender<HostEvent>,
    event_rx: mpsc::Receiver<HostEvent>,
    active_cancel: Arc<AtomicBool>,
    initial_resume: Option<String>,
}

impl RealHostBridge {
    /// Construct a `RealHostBridge` backed by `HostRuntime`.
    pub fn new(options: RealHostBridgeOptions) -> Result<Self, String> {
        let user_config_dir = match options.user_config_dir {
            Some(dir) => dir,
            None => PathBuf::from(user_directory().map_err(|code| code.to_owned())?),
        };

        let perm_cfg = permission_settings().ok();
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

        let (event_tx, event_rx) = mpsc::channel();
        Ok(Self {
            project_root: options.project_root,
            user_config_dir,
            bundle_dir: options.bundle_dir,
            engine: options.engine,
            provider_id: options.provider_override,
            model_id: options.model_override,
            permission,
            permission_mode_override: options
                .dangerously_skip_permissions
                .then_some(PermissionMode::Yolo),
            web_search_override: None,
            effort_override: None,
            reasoning_mode: ReasoningMode::Collapsed,
            locale: options.locale,
            state: Arc::new(Mutex::new(BridgeRuntimeState {
                host,
                session_id: options.resume_session_id.clone(),
            })),
            event_tx,
            event_rx,
            active_cancel: Arc::new(AtomicBool::new(false)),
            initial_resume: options.resume_session_id,
        })
    }

    pub fn current_session_id(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session_id
            .clone()
    }

    fn load_registry(&self) -> Result<ProviderRegistry, vesicle_config::ConfigError> {
        let path = self.user_config_dir.join("providers.yaml");
        if path.is_file() {
            let source = std::fs::read_to_string(&path)
                .map_err(|_| vesicle_config::ConfigError::from("config.read_failed"))?;
            return ProviderRegistry::parse(&source);
        }
        ProviderRegistry::load()
    }

    fn load_dotenv(&self) -> Result<Dotenv, vesicle_config::ConfigError> {
        let path = self.user_config_dir.join(".env");
        if path.is_file() {
            let source = std::fs::read_to_string(&path)
                .map_err(|_| vesicle_config::ConfigError::from("config.read_failed"))?;
            return Dotenv::parse(&source);
        }
        Dotenv::parse("")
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

    fn build_turn_options(&self, prompt: &str) -> Result<HostTurnOptions, String> {
        let (adapter_config, context_window) = self.resolve_adapter_config()?;
        let dotenv = self.load_dotenv().ok();
        let tavily_api_key = dotenv.as_ref().and_then(load_tavily_api_key_from_dotenv);
        let session_id = self.current_session_id();

        Ok(HostTurnOptions {
            session_id,
            prompt: prompt.to_owned(),
            adapter_config,
            permission: self.permission.clone(),
            permission_mode_override: self.permission_mode_override,
            context_window,
            auto_compact_limits: None,
            auto_compact_generation: None,
            tavily_api_key,
            tavily_base_url: None,
            enable_quality_guard: true,
            enable_auto_title: true,
        })
    }

    fn build_snapshot(
        &self,
        migration_override: Option<PendingHostInteraction>,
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
                        sel.model
                            .capabilities
                            .get("builtinWebSearch")
                            .copied()
                            .unwrap_or(false)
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

        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let session_id = guard.session_id.clone();
        let engine = guard.host.engine().to_owned();

        let (transcript, session_records, title, session_usage, pending_from_session, frozen_side) =
            if let Some(ref sid) = session_id {
                let raw_records = load_session_records(&self.project_root, sid).unwrap_or_default();
                let snap_val =
                    load_session_snapshot(&self.project_root, sid, SnapshotOptions::default())
                        .unwrap_or(Value::Null);
                let active_recs = snap_val["records"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let items = project_transcript_items(active_recs, &engine);
                let title = project_title_from_records(&raw_records);
                let usage = project_session_usage(active_recs);
                let pending = project_pending_interaction(&snap_val);
                let frozen = project_frozen_side_context(
                    &FrozenSideContextInput {
                        session_id: sid,
                        engine: &engine,
                        provider_id: &provider_id,
                        model_id: &model_id,
                        reasoning_tier: self.effort_override.flatten(),
                        vision_enabled,
                        engine_system_prompt: "",
                    },
                    &snap_val,
                );
                (items, raw_records, title, usage, pending, Some(frozen))
            } else {
                (Vec::new(), Vec::new(), None, None, None, None)
            };

        let active_skills: Vec<String> = session_id
            .as_deref()
            .map(|sid| {
                guard
                    .host
                    .skill_activations()
                    .list(sid)
                    .into_iter()
                    .map(|a| a.name)
                    .collect()
            })
            .unwrap_or_default();

        let agents_meta = session_id
            .as_deref()
            .and_then(|sid| guard.host.agent_manager().store().list_by_parent(sid).ok())
            .unwrap_or_default();
        let agents = project_agent_cards(&agents_meta);

        let prefs = project_preferences_at(&self.project_root).unwrap_or_default();
        let theme_project_preference = prefs.theme.as_deref().and_then(ThemePreference::parse);

        let quality_mode = load_experimental_quality_settings(&self.user_config_dir)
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
            mcp: Default::default(),
            session_usage,
            context_window_tokens: ctx_window,
            provider_registry: registry.map(Arc::new),
            pending_interaction: migration_override.or(pending_from_session),
            frozen_side_context: frozen_side,
            startup_notices,
        }
    }

    fn spawn_turn_worker<F>(&mut self, work: F)
    where
        F: FnOnce(
                &mut HostRuntime,
                &mut dyn FnMut(&AgentLoopEvent),
            ) -> Result<HostTurnOutcome, vesicle_session::SessionError>
            + Send
            + 'static,
    {
        self.active_cancel.store(false, Ordering::Release);
        let state = Arc::clone(&self.state);
        let tx = self.event_tx.clone();
        let snapshot_builder = SnapshotParams {
            project_root: self.project_root.clone(),
            user_config_dir: self.user_config_dir.clone(),
            provider_id: self.provider_id.clone(),
            model_id: self.model_id.clone(),
            permission: self.permission.clone(),
            permission_mode_override: self.permission_mode_override,
            web_search_override: self.web_search_override,
            effort_override: self.effort_override,
            reasoning_mode: self.reasoning_mode,
            locale: self.locale,
        };

        thread::spawn(move || {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let tx_live = tx.clone();
            let mut forward = |ev: &AgentLoopEvent| {
                if let Some(mapped) = map_agent_loop_event(ev) {
                    let _ = tx_live.send(mapped);
                }
            };
            let outcome = work(&mut guard.host, &mut forward);
            match outcome {
                Ok(out) => {
                    guard.session_id = Some(out.session_id.clone());
                    let pending = match &out.result {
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
                    };
                    let snap = snapshot_builder.build(&guard, pending.clone());
                    drop(guard);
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
                    let cancelled = err.code.contains("cancel");
                    let snap = snapshot_builder.build(&guard, None);
                    drop(guard);
                    let _ = tx.send(HostEvent::TurnFailed {
                        message: err.message,
                        cancelled,
                        snapshot: Some(Box::new(snap)),
                    });
                }
            }
        });
    }

    fn rebind_engine(
        &mut self,
        next_engine: &str,
        session_id: Option<String>,
    ) -> Result<(), String> {
        let new_host = HostRuntime::new(HostRuntimeOptions {
            project_root: self.project_root.clone(),
            user_config_dir: self.user_config_dir.clone(),
            bundle_dir: self.bundle_dir.clone(),
            engine: next_engine.to_owned(),
            mcp_config_override: None,
            mcp_session_id_for_persistence: session_id.clone(),
            max_concurrent_subagents: None,
        })
        .map_err(|e| e.message)?;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.host.close();
        guard.host = new_host;
        guard.session_id = session_id;
        self.engine = next_engine.to_owned();
        Ok(())
    }
}

struct SnapshotParams {
    project_root: PathBuf,
    user_config_dir: PathBuf,
    provider_id: Option<String>,
    model_id: Option<String>,
    permission: PermissionRuntimeOptions,
    permission_mode_override: Option<PermissionMode>,
    web_search_override: Option<bool>,
    effort_override: Option<Option<ReasoningTier>>,
    reasoning_mode: ReasoningMode,
    locale: Locale,
}

impl SnapshotParams {
    fn build(
        &self,
        guard: &BridgeRuntimeState,
        pending_override: Option<PendingHostInteraction>,
    ) -> HostSessionSnapshot {
        let registry = {
            let p = self.user_config_dir.join("providers.yaml");
            if p.is_file() {
                std::fs::read_to_string(&p)
                    .ok()
                    .and_then(|s| ProviderRegistry::parse(&s).ok())
            } else {
                ProviderRegistry::load().ok()
            }
        };
        let dotenv = {
            let p = self.user_config_dir.join(".env");
            if p.is_file() {
                std::fs::read_to_string(&p)
                    .ok()
                    .and_then(|s| Dotenv::parse(&s).ok())
            } else {
                Dotenv::parse("").ok()
            }
        };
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
                        sel.model
                            .capabilities
                            .get("builtinWebSearch")
                            .copied()
                            .unwrap_or(false)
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

        let session_id = guard.session_id.clone();
        let engine = guard.host.engine().to_owned();
        let (transcript, session_records, title, session_usage, pending_from_session, frozen_side) =
            if let Some(ref sid) = session_id {
                let raw_records = load_session_records(&self.project_root, sid).unwrap_or_default();
                let snap_val =
                    load_session_snapshot(&self.project_root, sid, SnapshotOptions::default())
                        .unwrap_or(Value::Null);
                let active_recs = snap_val["records"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let items = project_transcript_items(active_recs, &engine);
                let title = project_title_from_records(&raw_records);
                let usage = project_session_usage(active_recs);
                let pending = project_pending_interaction(&snap_val);
                let frozen = project_frozen_side_context(
                    &FrozenSideContextInput {
                        session_id: sid,
                        engine: &engine,
                        provider_id: &provider_id,
                        model_id: &model_id,
                        reasoning_tier: self.effort_override.flatten(),
                        vision_enabled,
                        engine_system_prompt: "",
                    },
                    &snap_val,
                );
                (items, raw_records, title, usage, pending, Some(frozen))
            } else {
                (Vec::new(), Vec::new(), None, None, None, None)
            };

        let active_skills: Vec<String> = session_id
            .as_deref()
            .map(|sid| {
                guard
                    .host
                    .skill_activations()
                    .list(sid)
                    .into_iter()
                    .map(|a| a.name)
                    .collect()
            })
            .unwrap_or_default();
        let agents_meta = session_id
            .as_deref()
            .and_then(|sid| guard.host.agent_manager().store().list_by_parent(sid).ok())
            .unwrap_or_default();
        let prefs = project_preferences_at(&self.project_root).unwrap_or_default();
        let theme_project_preference = prefs.theme.as_deref().and_then(ThemePreference::parse);
        let quality_mode = load_experimental_quality_settings(&self.user_config_dir)
            .map(|q| q.mode.as_str().to_owned())
            .unwrap_or_else(|_| "off".to_owned());
        let effective_perm_mode = self
            .permission_mode_override
            .unwrap_or(self.permission.mode);
        let session_path = session_id
            .as_deref()
            .map(|sid| format!(".vesicle/sessions/{sid}.jsonl"))
            .unwrap_or_else(|| "(new session)".to_owned());

        let mut startup_notices = Vec::new();
        if registry.is_none() {
            startup_notices.push(t_for(
                self.locale,
                MessageKey::TuiNoProvidersConfigured,
                &[],
            ));
        }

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
            agents: project_agent_cards(&agents_meta),
            processes: Vec::new(),
            mcp: Default::default(),
            session_usage,
            context_window_tokens: ctx_window,
            provider_registry: registry.map(Arc::new),
            pending_interaction: pending_override.or(pending_from_session),
            frozen_side_context: frozen_side,
            startup_notices,
        }
    }
}

impl TuiHostBridge for RealHostBridge {
    fn initial_snapshot(&mut self) -> Result<HostSessionSnapshot, String> {
        if let Some(resume_id) = self.initial_resume.take() {
            return self.resume_session(&resume_id);
        }
        Ok(self.build_snapshot(None))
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
        _attachments: &[ComposerAttachment],
    ) -> Result<(), String> {
        let options = self.build_turn_options(prompt)?;
        self.spawn_turn_worker(move |host, observer| {
            host.run_turn_with_observer(options, Some(observer))
        });
        Ok(())
    }

    fn cancel_active_turn(&mut self) {
        self.active_cancel.store(true, Ordering::Release);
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
        let options = self.build_turn_options("")?;
        let req_id = request_id.to_owned();
        let hash = plan_hash.map(str::to_owned);
        self.spawn_turn_worker(move |host, observer| {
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
        let options = self.build_turn_options("")?;
        let call_id = tool_call_id.to_owned();
        self.spawn_turn_worker(move |host, observer| {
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
        let options = self.build_turn_options("")?;
        let call_id = tool_call_id.to_owned();
        self.spawn_turn_worker(move |host, observer| {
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
        let options = self.build_turn_options("")?;
        let res = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .host
                .resolve_engine_switch(&session_id, tool_call_id, resolution, options)
                .map_err(|e| e.message)?
        };
        match res.0 {
            ResolveEngineSwitchResult::EngineSwitched { transition, .. } => {
                self.rebind_engine(&transition.to_engine, None)?;
                let snap = self.build_snapshot(None);
                let notice = t_for(
                    self.locale,
                    MessageKey::TuiEngineSwitched,
                    &[("engine", transition.to_engine.into())],
                );
                let _ = self.event_tx.send(HostEvent::TurnCompleted {
                    snapshot: Box::new(snap),
                    notice: Some(notice),
                });
            }
            ResolveEngineSwitchResult::Continued { .. } => {
                let snap = self.build_snapshot(None);
                let _ = self.event_tx.send(HostEvent::TurnCompleted {
                    snapshot: Box::new(snap),
                    notice: None,
                });
            }
        }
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
        let _settlement = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .host
                .settle_quality_decision(&session_id, action, None)
                .map_err(|e| e.message)?
        };
        let snap = self.build_snapshot(None);
        Ok((snap, format!("Quality decision settled ({action:?}).")))
    }

    fn confirm_migration(&mut self, session_id: &str) -> Result<HostSessionSnapshot, String> {
        let flags = [std::ffi::OsString::from("--confirm")];
        crate::migration::commit(&self.project_root, session_id, &flags).map_err(|e| e.message)?;
        self.resume_session(session_id)
    }

    fn switch_model(
        &mut self,
        provider_id: &str,
        model_id: &str,
    ) -> Result<HostSessionSnapshot, String> {
        let registry = self
            .load_registry()
            .map_err(|e| format!("Registry error: {}", e.code))?;
        let selected = registry
            .select(Some(provider_id), Some(model_id))
            .map_err(|e| format!("Invalid provider/model ({})", e.code))?;
        self.provider_id = Some(selected.profile.id.clone());
        self.model_id = Some(selected.model.id.clone());
        Ok(self.build_snapshot(None))
    }

    fn switch_engine(
        &mut self,
        engine: &str,
        _summary: bool,
        _summary_instructions: Option<&str>,
    ) -> Result<(HostSessionSnapshot, String), String> {
        self.rebind_engine(engine, None)?;
        let snap = self.build_snapshot(None);
        let notice = t_for(
            self.locale,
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
        self.permission.mode = mode;
        self.permission_mode_override = Some(mode);
        Ok(self.build_snapshot(None))
    }

    fn set_theme(
        &mut self,
        pref: Option<ThemePreference>,
        persist: bool,
        unset_project: bool,
    ) -> Result<String, String> {
        if unset_project {
            unset_config("preferences", "theme")
                .map_err(|e| format!("Config error: {}", e.code))?;
            return Ok("Removed project theme preference.".to_owned());
        }
        if persist && let Some(p) = pref {
            set_config("preferences", "theme", p.as_str())
                .map_err(|e| format!("Config error: {}", e.code))?;
            return Ok(format!("Persisted project theme: {}.", p.as_str()));
        }
        Ok(format!(
            "Session theme updated to {}.",
            pref.map_or("default", ThemePreference::as_str)
        ))
    }

    fn set_web_search(&mut self, enabled: bool) -> Result<HostSessionSnapshot, String> {
        self.web_search_override = Some(enabled);
        Ok(self.build_snapshot(None))
    }

    fn set_effort(&mut self, target: EffortTarget) -> Result<HostSessionSnapshot, String> {
        self.effort_override = match target {
            EffortTarget::Auto => Some(None),
            EffortTarget::Tier(tier) => Some(Some(tier)),
        };
        Ok(self.build_snapshot(None))
    }

    fn set_reasoning_display(&mut self, mode: ReasoningDisplayMode) -> Result<String, String> {
        self.reasoning_mode = match mode {
            ReasoningDisplayMode::Hidden => ReasoningMode::Hidden,
            ReasoningDisplayMode::Collapsed => ReasoningMode::Collapsed,
            ReasoningDisplayMode::Expanded => ReasoningMode::Expanded,
        };
        Ok(format!(
            "Reasoning display: {}",
            self.reasoning_mode.label()
        ))
    }

    fn list_sessions(&mut self) -> Result<Vec<SessionSummary>, String> {
        project_session_summaries(&self.project_root)
    }

    fn resume_session(&mut self, session_id: &str) -> Result<HostSessionSnapshot, String> {
        let snapshot =
            load_session_snapshot(&self.project_root, session_id, SnapshotOptions::default())
                .map_err(|e| e.message)?;
        let session_engine = snapshot["engine"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.engine)
            .to_owned();

        let preflight = crate::migration::preflight(&self.project_root, session_id);
        let migration_interaction =
            project_migration_preflight(session_id, &session_engine, &preflight).map(|report| {
                PendingHostInteraction::Migration {
                    session_id: session_id.to_owned(),
                    report,
                }
            });

        if session_engine != self.engine {
            self.rebind_engine(&session_engine, Some(session_id.to_owned()))?;
        } else {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.session_id = Some(session_id.to_owned());
        }
        Ok(self.build_snapshot(migration_interaction))
    }

    fn new_session(&mut self) -> Result<HostSessionSnapshot, String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.session_id = None;
        drop(guard);
        Ok(self.build_snapshot(None))
    }

    fn list_branch_tree(&mut self) -> Result<Vec<BranchTreeFork>, String> {
        let sid = self
            .current_session_id()
            .ok_or_else(|| "No active session to inspect branches.".to_owned())?;
        project_branch_tree(&self.project_root, &sid)
    }

    fn preview_branch_switch(
        &mut self,
        target_leaf: &str,
    ) -> Result<Option<RewindDiffStats>, String> {
        let sid = self
            .current_session_id()
            .ok_or_else(|| "No active session.".to_owned())?;
        let preview = candidate_switch_preview(&self.project_root, &sid, target_leaf)
            .map_err(|e| e.message)?;
        let val = serde_json::to_value(preview).map_err(|e| e.to_string())?;
        Ok(parse_diff_stats(&val["diffStats"]))
    }

    fn switch_branch(&mut self, target_leaf: &str) -> Result<HostSessionSnapshot, String> {
        let sid = self
            .current_session_id()
            .ok_or_else(|| "No active session to switch branches.".to_owned())?;
        switch_candidate_file_state(&self.project_root, &sid, target_leaf, || Ok(()))
            .map_err(|e| e.message)?;
        Ok(self.build_snapshot(None))
    }

    fn list_rewind_points(&mut self) -> Result<(Vec<RewindPoint>, bool), String> {
        let sid = self
            .current_session_id()
            .ok_or_else(|| "No active session to rewind.".to_owned())?;
        let points = project_rewind_points(&self.project_root, &sid)?;
        Ok((points, file_checkpointing_enabled()))
    }

    fn rewind(
        &mut self,
        point_uuid: &str,
        option: RewindRestoreOption,
        summary_feedback: Option<&str>,
    ) -> Result<(HostSessionSnapshot, String), String> {
        let sid = self
            .current_session_id()
            .ok_or_else(|| "No active session to rewind.".to_owned())?;
        let point = find_rewind_point(&self.project_root, &sid, SnapshotHead::Latest, point_uuid)
            .map_err(|e| e.message)?;
        let mode_label = match option {
            RewindRestoreOption::Conversation => {
                rewind_conversation(&self.project_root, &sid, &point).map_err(|e| e.message)?;
                "conversation"
            }
            RewindRestoreOption::Code => {
                rewind_code(&self.project_root, &sid, &point).map_err(|e| e.message)?;
                "code"
            }
            RewindRestoreOption::Both => {
                rewind_code_and_conversation(&self.project_root, &sid, &point)
                    .map_err(|e| e.message)?;
                "both"
            }
            RewindRestoreOption::Summarize => {
                return self.compact_session(summary_feedback);
            }
            RewindRestoreOption::Nevermind => {
                return Ok((self.build_snapshot(None), String::new()));
            }
        };
        let snap = self.build_snapshot(None);
        let notice = t_for(
            self.locale,
            MessageKey::TuiRewindComplete,
            &[("mode", mode_label.into())],
        );
        Ok((snap, notice))
    }

    fn regenerate_turn(&mut self, target_fork_uuid: Option<&str>) -> Result<(), String> {
        let session_id = self
            .current_session_id()
            .ok_or_else(|| "No active session to regenerate.".to_owned())?;
        let target_uuid = match target_fork_uuid {
            Some(uuid) => uuid.to_owned(),
            None => {
                let points = project_rewind_points(&self.project_root, &session_id)?;
                points
                    .last()
                    .map(|p| p.uuid.clone())
                    .ok_or_else(|| "No authored turn available to regenerate.".to_owned())?
            }
        };
        let options = self.build_turn_options("")?;
        self.spawn_turn_worker(move |host, observer| {
            host.regenerate_turn_with_observer(&session_id, &target_uuid, options, Some(observer))
        });
        Ok(())
    }

    fn compact_session(
        &mut self,
        instructions: Option<&str>,
    ) -> Result<(HostSessionSnapshot, String), String> {
        let session_id = self
            .current_session_id()
            .ok_or_else(|| "No active session to compact.".to_owned())?;
        let (adapter_config, context_window) = self.resolve_adapter_config()?;
        let compact_opts = HostCompactionOptions {
            adapter_config,
            instructions: instructions.map(str::to_owned),
            context_window,
            enable_remote_compact: false,
            summary_override: None,
        };
        let outcome = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .host
                .compact_session(&session_id, compact_opts)
                .map_err(|e| e.message)?
        };
        let snap = self.build_snapshot(None);
        let _ = outcome;
        let notice = t_for(self.locale, MessageKey::TuiCompactComplete, &[]);
        Ok((snap, notice))
    }

    fn context_status(&mut self) -> Result<String, String> {
        let Some(sid) = self.current_session_id() else {
            return Ok("No active session yet.".to_owned());
        };
        let snapshot = load_session_snapshot(&self.project_root, &sid, SnapshotOptions::default())
            .map_err(|e| e.message)?;
        let model = ModelRef {
            provider: self
                .provider_id
                .clone()
                .unwrap_or_else(|| "default".to_owned()),
            model: self
                .model_id
                .clone()
                .unwrap_or_else(|| "default".to_owned()),
        };
        let status = inspect_context_status(&snapshot, &model, &BudgetInputs::default());
        serde_json::to_string_pretty(&status).map_err(|e| e.to_string())
    }

    fn instructions_status(&mut self) -> Result<String, String> {
        let engine = InstructionEngine::active(&self.engine)
            .ok_or_else(|| format!("Unknown engine: {}", self.engine))?;
        let roots = InstructionRoots {
            user: &self.user_config_dir,
            project: &self.project_root,
        };
        let selection = resolve_effective_selection(roots, engine);
        serde_json::to_string_pretty(&selection).map_err(|e| e.to_string())
    }

    fn init_instructions(&mut self, args: &InitCommandArgs) -> Result<String, String> {
        let notes = args.notes.as_deref();
        let default_draft = format!(
            "# Project Instructions\n\n{}\n",
            notes.unwrap_or("Follow project conventions and keep artifacts in approved roots.")
        );
        let result = generate_project_instructions(&self.project_root, args.force, notes, |_| {
            Ok(default_draft.clone())
        })?;
        Ok(format!(
            "Initialized project instructions at {}.",
            result.path
        ))
    }

    fn list_skills(&mut self) -> Result<Vec<SkillCatalogItem>, String> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let assets = AssetStack::new(
            guard.host.selection(),
            guard.host.project_root(),
            guard.host.user_config_dir(),
            guard.host.bundle_dir(),
        );
        let fs_opts = ResolveFilesystemSkillsOptions {
            host_assets_directory: Some(guard.host.host_assets_dir()),
            asset_stack: Some(&assets),
            harness_roots_override: None,
        };
        let sid = guard.session_id.as_deref().unwrap_or("__tui-preview__");
        let frozen = guard.host.skill_catalogs().resolve_session_catalog(
            guard.host.project_root(),
            guard.host.user_config_dir(),
            guard.host.engine(),
            sid,
            None,
            None,
            &fs_opts,
        );
        let eligible = resolve_engine_eligible_catalog(&frozen, guard.host.engine());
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
        _context_only: bool,
        _task_text: Option<&str>,
    ) -> Result<(HostSessionSnapshot, String), String> {
        let session_id = match self.current_session_id() {
            Some(sid) => sid,
            None => {
                let id = format!(
                    "session_{}",
                    vesicle_permissions::new_uuid().map_err(|e| e.to_string())?
                );
                self.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .session_id = Some(id.clone());
                id
            }
        };
        {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let assets = AssetStack::new(
                guard.host.selection(),
                guard.host.project_root(),
                guard.host.user_config_dir(),
                guard.host.bundle_dir(),
            );
            let fs_opts = ResolveFilesystemSkillsOptions {
                host_assets_directory: Some(guard.host.host_assets_dir()),
                asset_stack: Some(&assets),
                harness_roots_override: None,
            };
            let act_opts = ActivateSkillForSessionOptions {
                engine_id: guard.host.engine(),
                mode: SkillActivationMode::ContextOnly,
                parent_uuid: None,
                context_window: None,
                filesystem_options: fs_opts,
            };
            activate_skill_for_session(
                guard.host.project_root(),
                guard.host.user_config_dir(),
                &session_id,
                name,
                guard.host.skill_catalogs(),
                guard.host.skill_activations(),
                &act_opts,
            )
            .map_err(|e| e.message)?;
        }
        let snap = self.build_snapshot(None);
        let notice = t_for(
            self.locale,
            MessageKey::TuiSkillActivated,
            &[("name", name.into())],
        );
        Ok((snap, notice))
    }

    fn refresh_skills(&mut self) -> Result<(HostSessionSnapshot, String), String> {
        let items = self.list_skills()?;
        let snap = self.build_snapshot(None);
        Ok((
            snap,
            format!("Skill catalog refreshed ({} eligible).", items.len()),
        ))
    }

    fn agents_action(
        &mut self,
        action: &AgentsAction,
    ) -> Result<(Option<HostSessionSnapshot>, String), String> {
        let sid = self.current_session_id();
        match action {
            AgentsAction::List => {
                let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let agents = sid
                    .as_deref()
                    .and_then(|s| guard.host.agent_manager().store().list_by_parent(s).ok())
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
                let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let resolved = guard
                    .host
                    .agent_manager()
                    .store()
                    .resolve_reference(handle, &sid)?;
                serde_json::to_string_pretty(&resolved)
                    .map(|s| (None, s))
                    .map_err(|e| e.to_string())
            }
            AgentsAction::Stop(handle) => {
                let Some(sid) = sid else {
                    return Err("No active session.".to_owned());
                };
                let stopped = {
                    let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.host.agent_manager().interrupt(handle, &sid)
                };
                let snap = self.build_snapshot(None);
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
                    let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    guard
                        .host
                        .deliver_background_agents(&sid, true)
                        .map_err(|e| e.message)?
                };
                let snap = self.build_snapshot(None);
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
        let Some(sid) = self.current_session_id() else {
            return Ok(None);
        };
        let delivered = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .host
                .deliver_background_agents(&sid, true)
                .map_err(|e| e.message)?
        };
        if delivered.entries.is_empty() {
            return Ok(None);
        }
        let snap = self.build_snapshot(None);
        Ok(Some((
            snap,
            format!(
                "Delivered {} completed SubAgent result(s).",
                delivered.entries.len()
            ),
        )))
    }

    fn quality_status(&mut self) -> Result<String, String> {
        let settings = load_experimental_quality_settings(&self.user_config_dir)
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
        let (mode, provider, model, timeout_ms) = match action {
            QualityAction::Off => (ExperimentalQualityMode::Off, None, None, None),
            QualityAction::ObserveBare => (
                ExperimentalQualityMode::Observe,
                self.provider_id.clone(),
                self.model_id.clone(),
                None,
            ),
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
                (
                    ExperimentalQualityMode::Rewrite,
                    self.provider_id.clone(),
                    self.model_id.clone(),
                    None,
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
                return Ok((self.build_snapshot(None), status));
            }
        };

        let input = ExperimentalQualitySettingsInput {
            mode,
            provider_alias: provider,
            model_id: model,
            judge_timeout_ms: timeout_ms,
        };
        write_experimental_quality_settings(&self.user_config_dir, &input)
            .map_err(|e| format!("Failed to save quality.yaml ({})", e.code))?;
        let snap = self.build_snapshot(None);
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
        let bundle_dir = match self.bundle_dir.clone() {
            Some(dir) => dir,
            None => {
                if self.project_root.join("harness-manifest.json").is_file() {
                    self.project_root.clone()
                } else {
                    bundled_root().map_err(|c| c.to_owned())?
                }
            }
        };
        let provider_id = self
            .provider_id
            .clone()
            .unwrap_or_else(|| "default".to_owned());
        let model_id = self
            .model_id
            .clone()
            .unwrap_or_else(|| "default-model".to_owned());
        let started = start_stage_session(&StartStageSessionOptions {
            root_dir: &self.project_root,
            user_config_dir: &self.user_config_dir,
            bundle_root: &bundle_dir,
            character_path,
            scenario_path,
            provider: &provider_id,
            provider_id: &provider_id,
            model: &model_id,
            permission_mode: self
                .permission_mode_override
                .unwrap_or(self.permission.mode),
            reasoning_tier: self
                .effort_override
                .flatten()
                .map(vesicle_tui::commands::reasoning_tier_str),
            session_id: None,
        })
        .map_err(|e| e.message)?;

        self.rebind_engine("stage", Some(started.session_id.clone()))?;
        let snap = self.build_snapshot(None);
        let notice = t_for(
            self.locale,
            MessageKey::TuiStageBootstrapped,
            &[("session_id", started.session_id.into())],
        );
        Ok((snap, notice))
    }

    fn title_action(
        &mut self,
        action: &TitleAction,
    ) -> Result<(HostSessionSnapshot, String), String> {
        let sid = self
            .current_session_id()
            .ok_or_else(|| "No active session for /title.".to_owned())?;
        match action {
            TitleAction::Show => {
                let records =
                    load_session_records(&self.project_root, &sid).map_err(|e| e.message)?;
                let title =
                    project_title_from_records(&records).unwrap_or_else(|| "(untitled)".to_owned());
                Ok((self.build_snapshot(None), format!("Session title: {title}")))
            }
            TitleAction::Rename(new_title) => {
                set_session_title(&self.project_root, &sid, new_title).map_err(|e| e.message)?;
                let snap = self.build_snapshot(None);
                let notice = t_for(
                    self.locale,
                    MessageKey::TuiTitleUpdated,
                    &[("title", new_title.as_str().into())],
                );
                Ok((snap, notice))
            }
            TitleAction::Regenerate => {
                let (mut cfg, _) = self.resolve_adapter_config()?;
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
                    &self.project_root,
                    &sid,
                    &mut adapter,
                    &model_ref,
                    now_ms,
                    false,
                    None,
                )
                .map_err(|e| e.message)?;
                let snap = self.build_snapshot(None);
                let display = snap
                    .title
                    .clone()
                    .unwrap_or_else(|| "(untitled)".to_owned());
                let notice = t_for(
                    self.locale,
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
        let (mut adapter_cfg, _) = self.resolve_adapter_config()?;
        adapter_cfg.streaming = false;
        adapter_cfg.default_web_search = false;
        adapter_cfg.default_reasoning_tier = None;
        let side_prompt = load_side_question_prompt(&self.project_root);
        let built = build_side_question_request(exchange_id, &frozen, question, Some(&side_prompt));
        let tx = self.event_tx.clone();
        let sid = session_id.to_owned();
        let ex_id = exchange_id.to_owned();

        let project_root = self.project_root.clone();

        // Isolated detached thread: NEVER locks `HostRuntime` or mutates session state.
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
        Ok(project_sidebar_artifacts(&self.project_root))
    }

    fn preview_artifact(&mut self, target: &str) -> Result<String, String> {
        let entry = resolve_artifact_target(&self.project_root, target)?;
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let assets = AssetStack::new(
            guard.host.selection(),
            guard.host.project_root(),
            guard.host.user_config_dir(),
            guard.host.bundle_dir(),
        );
        let preview = load_artifact_preview(&self.project_root, &assets, entry, false)?;
        Ok(preview.content.preview)
    }

    fn validate_artifact(&mut self, target: &str) -> Result<String, String> {
        let entry = resolve_artifact_target(&self.project_root, target)?;
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let assets = AssetStack::new(
            guard.host.selection(),
            guard.host.project_root(),
            guard.host.user_config_dir(),
            guard.host.bundle_dir(),
        );
        let preview = load_artifact_preview(&self.project_root, &assets, entry, true)?;
        serde_json::to_string_pretty(&preview.validation).map_err(|e| e.to_string())
    }

    fn ingest_clipboard_image(
        &mut self,
        bytes: &[u8],
        media_type: &str,
    ) -> Result<ComposerAttachment, String> {
        let stored = store_attachment(
            &self.project_root,
            bytes,
            media_type,
            "clipboard",
            "clipboard.png",
        )
        .map_err(|e| e.code.to_owned())?;
        let id = stored["id"].as_str().unwrap_or("clipboard-img").to_owned();
        Ok(ComposerAttachment {
            id,
            media_type: media_type.to_owned(),
            bytes: bytes.len(),
            source: "clipboard".to_owned(),
            filename: Some("clipboard.png".to_owned()),
            source_path: None,
        })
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
