//! Clean Host boundary (`TuiHostBridge`) separating `vesicle-tui` presentation
//! and interaction routing from `HostRuntime`, provider I/O, sessions, tools,
//! and permission enforcement (`docs/dev/ARCHITECTURE.md`).

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;
use vesicle_agent_loop::{
    interactions::{
        EngineSwitchRequest, GateRequest, GateResolution, UserQuestionAnswer, UserQuestionRequest,
    },
    provider::VesicleResponse,
};
use vesicle_config::ProviderRegistry;
use vesicle_permissions::{PermissionMode, PermissionRequest, PermissionResolution};
use vesicle_providers::{CancelToken, ReasoningTier};

use crate::{
    chat_view::{SidebarArtifact, SidebarMcpState, SidebarProcess},
    commands::{
        AgentsAction, EffortTarget, InitCommandArgs, QualityAction, ReasoningDisplayMode,
        TitleAction,
    },
    composer::ComposerAttachment,
    panels::{
        BranchTreeFork, MigrationPreflightReport, QualityDecisionRequest,
        QualityDecisionResolution, RewindDiffStats, RewindPoint, RewindRestoreOption,
        SessionSummary, SkillCatalogItem,
    },
    side_question::FrozenSideContext,
    theme::ThemePreference,
    transcript::{AgentCardView, ReasoningMode, TranscriptItem, UsageSummary},
};

/// Durable or host-raised pending interaction that requires explicit user input.
#[derive(Clone, Debug)]
pub enum PendingHostInteraction {
    Permission(Box<PermissionRequest>),
    Gate {
        gate: GateRequest,
        tool_call_id: String,
    },
    EngineSwitch {
        request: EngineSwitchRequest,
        tool_call_id: String,
    },
    Question {
        question: UserQuestionRequest,
        tool_call_id: String,
    },
    Quality(QualityDecisionRequest),
    Migration {
        session_id: String,
        report: MigrationPreflightReport,
    },
}

/// Complete read-only projection of Host state consumed by `TuiApp`.
#[derive(Clone)]
pub struct HostSessionSnapshot {
    pub project_root: PathBuf,
    pub session_id: Option<String>,
    pub session_path: String,
    pub engine: String,
    pub provider_id: String,
    pub model_id: String,
    pub has_api_key: bool,
    pub vision_enabled: bool,
    pub web_search_enabled: bool,
    pub effort_tier: Option<ReasoningTier>,
    pub reasoning_mode: ReasoningMode,
    pub permission_mode: PermissionMode,
    pub dangerously_skip_permissions: bool,
    pub quality_mode: String,
    pub theme_project_preference: Option<ThemePreference>,
    pub title: Option<String>,
    pub transcript: Vec<TranscriptItem>,
    pub session_records: Vec<Value>,
    pub artifacts: Vec<SidebarArtifact>,
    pub active_skills: Vec<String>,
    pub agents: Vec<AgentCardView>,
    pub processes: Vec<SidebarProcess>,
    pub mcp: SidebarMcpState,
    pub session_usage: Option<UsageSummary>,
    pub context_window_tokens: u64,
    pub provider_registry: Option<Arc<ProviderRegistry>>,
    pub pending_interaction: Option<PendingHostInteraction>,
    pub frozen_side_context: Option<FrozenSideContext>,
    pub startup_notices: Vec<String>,
}

impl Default for HostSessionSnapshot {
    fn default() -> Self {
        Self {
            project_root: PathBuf::from("."),
            session_id: None,
            session_path: "(new session)".to_owned(),
            engine: "etl".to_owned(),
            provider_id: "default".to_owned(),
            model_id: "unconfigured".to_owned(),
            has_api_key: false,
            vision_enabled: false,
            web_search_enabled: false,
            effort_tier: None,
            reasoning_mode: ReasoningMode::Collapsed,
            permission_mode: PermissionMode::Momentum,
            dangerously_skip_permissions: false,
            quality_mode: "off".to_owned(),
            theme_project_preference: None,
            title: None,
            transcript: Vec::new(),
            session_records: Vec::new(),
            artifacts: Vec::new(),
            active_skills: Vec::new(),
            agents: Vec::new(),
            processes: Vec::new(),
            mcp: SidebarMcpState::default(),
            session_usage: None,
            context_window_tokens: 0,
            provider_registry: None,
            pending_interaction: None,
            frozen_side_context: None,
            startup_notices: Vec::new(),
        }
    }
}

/// Asynchronous or streamed Host event emitted into `TuiApp`.
#[derive(Clone)]
pub enum HostEvent {
    AssistantDelta(String),
    ReasoningDelta(String),
    ToolCallStart {
        name: String,
        call_id: String,
        target: String,
    },
    ToolCallEnd {
        name: String,
        call_id: String,
        ok: bool,
        summary: String,
    },
    UsageUpdated {
        turn: Option<UsageSummary>,
        session: Option<UsageSummary>,
        context_window: u64,
    },
    PendingInteraction {
        snapshot: Box<HostSessionSnapshot>,
        interaction: PendingHostInteraction,
    },
    TurnCompleted {
        snapshot: Box<HostSessionSnapshot>,
        notice: Option<String>,
    },
    TurnFailed {
        message: String,
        cancelled: bool,
        snapshot: Option<Box<HostSessionSnapshot>>,
    },
    BackgroundAgentsDelivered {
        notice: String,
        snapshot: Box<HostSessionSnapshot>,
    },
    TitleUpdated(String),
    SideQuestionDelta {
        session_id: String,
        exchange_id: String,
        delta: String,
    },
    SideQuestionFinished {
        session_id: String,
        exchange_id: String,
        response: Result<Box<VesicleResponse>, String>,
    },
    SystemNotice {
        text: String,
        is_error: bool,
    },
}

/// Result returned by `TuiHostBridge::rewind` including any restored composer
/// draft and attachments from the rewound authored prompt.
#[derive(Clone)]
pub struct RewindBridgeResult {
    pub snapshot: HostSessionSnapshot,
    pub notice: String,
    pub restored_prompt: Option<String>,
    pub restored_images: Vec<ComposerAttachment>,
}

/// Boundary trait implemented by `vesicle-cli` (`RealHostBridge`) and test
/// harnesses so `vesicle-tui` never owns provider calls, session mutation, or
/// permission policy.
pub trait TuiHostBridge {
    /// Load the initial Host projection (and optional resumed session).
    fn initial_snapshot(&mut self) -> Result<HostSessionSnapshot, String>;

    /// Drain any asynchronous Host events produced since the last poll.
    fn poll_events(&mut self) -> Vec<HostEvent>;

    /// Submit a user turn with optional vision-validated image attachments.
    fn start_turn(
        &mut self,
        prompt: &str,
        attachments: &[ComposerAttachment],
    ) -> Result<(), String>;

    /// Request cooperative cancellation of the currently running turn.
    fn cancel_active_turn(&mut self);

    /// Resolve a pending durable tool permission request.
    fn resolve_permission(
        &mut self,
        request_id: &str,
        plan_hash: Option<&str>,
        resolution: PermissionResolution,
    ) -> Result<(), String>;

    /// Resolve a pending Engine stop gate confirmation.
    fn resolve_gate(
        &mut self,
        tool_call_id: &str,
        resolution: GateResolution,
    ) -> Result<(), String>;

    /// Resolve a pending host clarification question.
    fn resolve_question(
        &mut self,
        tool_call_id: &str,
        answer: UserQuestionAnswer,
    ) -> Result<(), String>;

    /// Resolve a pending Engine switch confirmation.
    fn resolve_engine_switch(
        &mut self,
        tool_call_id: &str,
        resolution: GateResolution,
        summarize_context: bool,
    ) -> Result<(), String>;

    /// Settle a pending Output Quality Guard delivery decision.
    fn resolve_quality_decision(
        &mut self,
        resolution: QualityDecisionResolution,
    ) -> Result<(HostSessionSnapshot, String), String>;

    /// Commit a confirmed session migration after Harness baseline preflight.
    fn confirm_migration(&mut self, session_id: &str) -> Result<HostSessionSnapshot, String>;

    /// Switch active provider/model (host-only, no LLM call).
    fn switch_model(
        &mut self,
        provider_id: &str,
        model_id: &str,
    ) -> Result<HostSessionSnapshot, String>;

    /// Switch active Engine (host-only unless `summary` requests handoff summary).
    fn switch_engine(
        &mut self,
        engine: &str,
        summary: bool,
        summary_instructions: Option<&str>,
    ) -> Result<(HostSessionSnapshot, String), String>;

    /// Update active permission mode (YOLO requires prior two-stage confirmation).
    fn set_permission_mode(
        &mut self,
        mode: PermissionMode,
        confirmed_yolo: bool,
    ) -> Result<HostSessionSnapshot, String>;

    /// Apply or persist project theme preference.
    fn set_theme(
        &mut self,
        pref: Option<ThemePreference>,
        persist: bool,
        unset_project: bool,
    ) -> Result<String, String>;

    /// Toggle provider-native web search for this session.
    fn set_web_search(&mut self, enabled: bool) -> Result<HostSessionSnapshot, String>;

    /// Set or reset reasoning effort tier.
    fn set_effort(&mut self, target: EffortTarget) -> Result<HostSessionSnapshot, String>;

    /// Update reasoning display mode (`hidden`, `collapsed`, `expanded`).
    fn set_reasoning_display(&mut self, mode: ReasoningDisplayMode) -> Result<String, String>;

    /// Enumerate project sessions for `/resume`.
    fn list_sessions(&mut self) -> Result<Vec<SessionSummary>, String>;

    /// Resume an existing session by id (may surface pending migration preflight).
    fn resume_session(&mut self, session_id: &str) -> Result<HostSessionSnapshot, String>;

    /// Start a fresh session (`/new`, `/clear`).
    fn new_session(&mut self) -> Result<HostSessionSnapshot, String>;

    /// Inspect candidate branches for `/branch` (`Ctrl+B`).
    fn list_branch_tree(&mut self) -> Result<Vec<BranchTreeFork>, String>;

    /// Compute read-only file-diff preview when opening branch switch confirmation.
    fn preview_branch_switch(
        &mut self,
        target_leaf: &str,
    ) -> Result<Option<RewindDiffStats>, String>;

    /// Switch active session branch to `target_leaf` after confirmation.
    fn switch_branch(&mut self, target_leaf: &str) -> Result<HostSessionSnapshot, String>;

    /// List selectable rewind points and whether file checkpointing is active.
    fn list_rewind_points(&mut self) -> Result<(Vec<RewindPoint>, bool), String>;

    /// Execute `/rewind` (`conversation`, `code`, `both`, or `summarize`).
    fn rewind(
        &mut self,
        point_uuid: &str,
        option: RewindRestoreOption,
        summary_feedback: Option<&str>,
    ) -> Result<RewindBridgeResult, String>;

    /// Regenerate the focused or latest completed turn (`Ctrl+R`).
    fn regenerate_turn(&mut self, target_fork_uuid: Option<&str>) -> Result<(), String>;

    /// Run manual context compaction (`/compact [instructions]`).
    fn compact_session(
        &mut self,
        instructions: Option<&str>,
    ) -> Result<(HostSessionSnapshot, String), String>;

    /// Format `/context` occupancy and budgeting summary.
    fn context_status(&mut self) -> Result<String, String>;

    /// Format `/instructions` effective instruction selection summary.
    fn instructions_status(&mut self) -> Result<String, String>;

    /// Run `/init [--force] [notes]` project instruction initialization.
    fn init_instructions(&mut self, args: &InitCommandArgs) -> Result<String, String>;

    /// List eligible Agent Skills for `/skill`.
    fn list_skills(&mut self) -> Result<Vec<SkillCatalogItem>, String>;

    /// Activate an Agent Skill (`/skill <name> [--context-only] [task]`).
    fn activate_skill(
        &mut self,
        name: &str,
        context_only: bool,
        task_text: Option<&str>,
    ) -> Result<(HostSessionSnapshot, String), String>;

    /// Refresh Skill catalog discovery (`/skill refresh`).
    fn refresh_skills(&mut self) -> Result<(HostSessionSnapshot, String), String>;

    /// Handle `/agents [handle | stop <handle> | retry]`.
    fn agents_action(
        &mut self,
        action: &AgentsAction,
    ) -> Result<(Option<HostSessionSnapshot>, String), String>;

    /// Poll and deliver any completed background SubAgent inbox entries when idle.
    fn drain_background_agents(&mut self) -> Result<Option<(HostSessionSnapshot, String)>, String>;

    /// Inspect `/quality status`.
    fn quality_status(&mut self) -> Result<String, String>;

    /// Update `/quality` mode (rewrite requires prior two-stage confirmation).
    fn set_quality_mode(
        &mut self,
        action: &QualityAction,
        confirmed_rewrite: bool,
    ) -> Result<(HostSessionSnapshot, String), String>;

    /// Bootstrap a Stage consumer narrative session (`/stage <character> <scenario>`).
    fn stage_bootstrap(
        &mut self,
        character_path: &str,
        scenario_path: &str,
    ) -> Result<(HostSessionSnapshot, String), String>;

    /// Show, rename, or regenerate the durable session title (`/title`).
    fn title_action(
        &mut self,
        action: &TitleAction,
    ) -> Result<(HostSessionSnapshot, String), String>;

    /// Ask a frozen, tool-free `/btw` side question without touching main state.
    fn ask_side_question(
        &mut self,
        session_id: &str,
        exchange_id: &str,
        frozen: FrozenSideContext,
        question: &str,
        cancel: CancelToken,
    ) -> Result<(), String>;

    /// Refresh approved-root artifacts for the Host sidebar and completion.
    fn list_artifacts(&mut self) -> Result<Vec<SidebarArtifact>, String>;

    /// Preview an artifact by 1-based index or project-relative path.
    fn preview_artifact(&mut self, target: &str) -> Result<String, String>;

    /// Validate an artifact by 1-based index or project-relative path.
    fn validate_artifact(&mut self, target: &str) -> Result<String, String>;

    /// Persist a validated clipboard image into the content-addressed attachment store.
    fn ingest_clipboard_image(
        &mut self,
        bytes: &[u8],
        media_type: &str,
    ) -> Result<ComposerAttachment, String>;
}
