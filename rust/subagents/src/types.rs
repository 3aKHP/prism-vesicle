use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Notify;
use vesicle_agent_loop::provider::{
    ModelRef, ProviderAdapter, ResponseUsage, ToolCall, ToolDefinition, VesicleMessage,
};
use vesicle_compact::GenerationDefaults;
use vesicle_permissions::{PermissionRuntimeOptions, ToolPermissionBroker};
use vesicle_tools::ToolExecutionResult;

use crate::driver::{
    BoundHarnessDelegation, HarnessAdapterErrorCategory, HarnessDelegationDecision,
    HarnessDelegationFailureInteraction, HarnessRuntimeContext,
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentContextMode {
    Fresh,
    Summary,
    Fork,
}

impl AgentContextMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Summary => "summary",
            Self::Fork => "fork",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentExecutionMode {
    Foreground,
    Background,
}

impl AgentExecutionMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Foreground => "foreground",
            Self::Background => "background",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentModelPolicy {
    Inherit,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProfileAsset {
    pub path: String,
    pub source: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProfile {
    pub id: String,
    pub display_name: String,
    pub description: String,
    pub system_prompt: Vec<String>,
    pub tools: Vec<String>,
    pub context_mode: AgentContextMode,
    pub model_policy: AgentModelPolicy,
    pub default_mode: AgentExecutionMode,
    pub max_turns: u32,
    pub asset: AgentProfileAsset,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentStatus {
    Created,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl AgentStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub const fn is_controllable(self) -> bool {
        matches!(self, Self::Created | Self::Running)
    }

    pub const fn as_terminal(self) -> Option<AgentTerminalStatus> {
        match self {
            Self::Completed => Some(AgentTerminalStatus::Completed),
            Self::Failed => Some(AgentTerminalStatus::Failed),
            Self::Cancelled => Some(AgentTerminalStatus::Cancelled),
            Self::Created | Self::Running => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentTerminalStatus {
    Completed,
    Failed,
    Cancelled,
}

impl AgentTerminalStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub const fn as_status(self) -> AgentStatus {
        match self {
            Self::Completed => AgentStatus::Completed,
            Self::Failed => AgentStatus::Failed,
            Self::Cancelled => AgentStatus::Cancelled,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentDelegationMetadata {
    #[serde(flatten)]
    pub bound: BoundHarnessDelegation,
    pub attempt: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAttemptMetadata {
    pub attempt: u32,
    pub status: AgentTerminalStatus,
    pub finished_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_category: Option<HarnessAdapterErrorCategory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSpec {
    pub profile_id: String,
    pub description: String,
    pub prompt: String,
    pub mode: AgentExecutionMode,
    pub parent_session_id: String,
    pub parent_tool_call_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegation: Option<AgentDelegationMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegation_failure: Option<HarnessDelegationFailureInteraction>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMetadata {
    #[serde(flatten)]
    pub spec: AgentSpec,
    pub run_id: String,
    pub handle: String,
    pub status: AgentStatus,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<ResponseUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_uses: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_complete: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempts: Option<Vec<AgentAttemptMetadata>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_category: Option<HarnessAdapterErrorCategory>,
}

impl AgentMetadata {
    /// Whether this run was marked interrupted by restart crash recovery.
    pub fn is_restart_interrupted(&self) -> bool {
        self.status == AgentStatus::Failed
            && self.error.as_deref() == Some(crate::store::INTERRUPTED_ERROR)
            && self.recovery_complete == Some(true)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTerminalResult {
    pub run_id: String,
    pub handle: String,
    pub parent_session_id: String,
    pub profile_id: String,
    pub description: String,
    pub mode: AgentExecutionMode,
    pub status: AgentTerminalStatus,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<ResponseUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_uses: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegation: Option<AgentDelegationMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempts: Option<Vec<AgentAttemptMetadata>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_category: Option<HarnessAdapterErrorCategory>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AgentRuntimeEvent {
    AgentCreated {
        agent: Box<AgentMetadata>,
    },
    AgentStarted {
        agent: Box<AgentMetadata>,
    },
    AgentProgress {
        run_id: String,
        handle: String,
        parent_session_id: String,
        text: String,
    },
    AgentCompleted {
        result: Box<AgentTerminalResult>,
    },
    AgentIntegrated {
        run_id: String,
        handle: String,
        parent_session_id: String,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentInboxState {
    Pending,
    Delivered,
    Acknowledged,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInboxEntry {
    pub inbox_id: String,
    pub parent_session_id: String,
    pub run_id: String,
    pub handle: String,
    pub profile_id: String,
    pub description: String,
    pub status: AgentTerminalStatus,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<ResponseUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_uses: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegation: Option<AgentDelegationMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempts: Option<Vec<AgentAttemptMetadata>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_category: Option<HarnessAdapterErrorCategory>,
    pub created_at: String,
    pub state: AgentInboxState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acknowledged_at: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct AgentRunOutput {
    pub content: String,
    pub child_session_id: Option<String>,
    pub usage: Option<ResponseUsage>,
    pub tool_uses: Option<u32>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentToolResult {
    pub call_id: String,
    pub name: String,
    pub ok: bool,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_event: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegation_decision: Option<HarnessDelegationDecision>,
}

/// Lightweight cooperative cancellation signal equivalent to `AbortSignal`.
#[derive(Clone, Default)]
pub struct AgentCancellation {
    inner: Arc<CancellationInner>,
}

#[derive(Default)]
struct CancellationInner {
    cancelled: AtomicBool,
    notify: Notify,
}

impl AgentCancellation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        if !self.inner.cancelled.swap(true, Ordering::SeqCst) {
            self.inner.notify.notify_waiters();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.inner.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

/// Optional extra tool executor (e.g., MCP tools wired by Slice 9) for children.
pub trait ChildExtraToolExecutor: Send + Sync {
    fn definitions(&self) -> Vec<ToolDefinition>;

    fn has_tool(&self, name: &str) -> bool;

    fn execute(
        &self,
        call: &ToolCall,
        root_dir: &std::path::Path,
        vision_enabled: bool,
        cancellation: &AgentCancellation,
    ) -> ToolExecutionResult;
}

/// Factory creating a `ProviderAdapter` for one child session run.
pub type ChildProviderFactory =
    Arc<dyn Fn(&str) -> Result<Box<dyn ProviderAdapter + Send>, String> + Send + Sync>;

/// Optional host mutation hook invoked before a child mutates project paths.
pub type MutationHookFn = dyn Fn(&[String]) -> Result<(), String> + Send + Sync;
pub type BeforeMutationHook = Arc<MutationHookFn>;

/// Host invocation context passed when spawning a child SubAgent.
#[derive(Clone)]
pub struct AgentInvocationContext {
    pub root_dir: PathBuf,
    pub user_config_dir: PathBuf,
    pub bundle_dir: PathBuf,
    pub parent_engine: String,
    pub model: ModelRef,
    pub provider_protocol: String,
    pub vision_enabled: bool,
    pub built_in_search_enabled: bool,
    pub generation: Option<GenerationDefaults>,
    pub parent_tool_definitions: Vec<ToolDefinition>,
    pub parent_system_prompt: String,
    pub parent_messages: Vec<VesicleMessage>,
    pub parent_signal: Option<AgentCancellation>,
    pub before_mutation: Option<BeforeMutationHook>,
    pub permission: PermissionRuntimeOptions,
    pub permission_broker: Option<Arc<ToolPermissionBroker>>,
    pub harness: Option<Arc<HarnessRuntimeContext>>,
    pub extra_tools: Option<Arc<dyn ChildExtraToolExecutor>>,
    pub provider_factory: Option<ChildProviderFactory>,
}

/// Runtime callbacks exposed to an `AgentRunner` execution.
pub struct AgentRunContext {
    pub run_id: String,
    pub handle: String,
    pub spec: AgentSpec,
    pub cancellation: AgentCancellation,
    pub invocation: Option<AgentInvocationContext>,
    on_progress: Arc<dyn Fn(String) + Send + Sync>,
    take_messages: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    claim_mutation: BeforeMutationHook,
    register_child_session: Arc<dyn Fn(String) -> Result<(), String> + Send + Sync>,
}

impl AgentRunContext {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        run_id: String,
        handle: String,
        spec: AgentSpec,
        cancellation: AgentCancellation,
        invocation: Option<AgentInvocationContext>,
        on_progress: Arc<dyn Fn(String) + Send + Sync>,
        take_messages: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
        claim_mutation: BeforeMutationHook,
        register_child_session: Arc<dyn Fn(String) -> Result<(), String> + Send + Sync>,
    ) -> Self {
        Self {
            run_id,
            handle,
            spec,
            cancellation,
            invocation,
            on_progress,
            take_messages,
            claim_mutation,
            register_child_session,
        }
    }

    pub fn on_progress(&self, text: impl Into<String>) {
        (self.on_progress)(text.into());
    }

    pub fn on_progress_sink(&self) -> Arc<dyn Fn(String) + Send + Sync> {
        Arc::clone(&self.on_progress)
    }

    pub fn take_messages(&self) -> Vec<String> {
        (self.take_messages)()
    }

    pub fn claim_mutation(&self, paths: &[String]) -> Result<(), String> {
        (self.claim_mutation)(paths)
    }

    pub fn claim_mutation_hook(&self) -> &MutationHookFn {
        self.claim_mutation.as_ref()
    }

    pub fn claim_mutation_arc(&self) -> BeforeMutationHook {
        Arc::clone(&self.claim_mutation)
    }

    pub fn register_child_session(
        &self,
        child_session_id: impl Into<String>,
    ) -> Result<(), String> {
        (self.register_child_session)(child_session_id.into())
    }

    pub fn register_child_session_arc(
        &self,
    ) -> Arc<dyn Fn(String) -> Result<(), String> + Send + Sync> {
        Arc::clone(&self.register_child_session)
    }
}
