use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;
use vesicle_harness::PackIdentity;
use vesicle_permissions::{
    PermissionMode, PermissionRequest, PermissionRuntimeOptions, ShellPlanResolver,
};
use vesicle_session::SessionError;

use crate::{
    events::AgentLoopEvent,
    executor::GuardedFsToolExecutor,
    interactions::{EngineSwitchRequest, EngineTransition, GateRequest, UserQuestionRequest},
    provider::{ModelRef, ProviderAdapter, ToolCall, ToolDefinition, VesicleResponse},
};

pub type LoopResult<T> = Result<T, SessionError>;

pub struct LoopOptions<'a> {
    pub root: &'a Path,
    pub engine: &'a str,
    pub stop_gates: &'a [String],
    pub validators: &'a [String],
    pub user_config: &'a Path,
    pub model: ModelRef,
    pub system: Vec<String>,
    pub system_suffix: Vec<String>,
    pub skill_catalog_snapshot: Option<Value>,
    pub tools: Vec<ToolDefinition>,
    pub permission: PermissionRuntimeOptions,
    pub permission_mode_override: Option<PermissionMode>,
    pub harness: Option<&'a PackIdentity>,
}

pub struct AgentLoop<'a> {
    pub options: LoopOptions<'a>,
    pub provider: &'a mut dyn ProviderAdapter,
    pub prompt_cache: crate::TurnPromptCache,
    pub auto_compact: Option<crate::AutoCompactOptions<'a>>,
    pub executor: GuardedFsToolExecutor<'a>,
    pub shell_resolver: Option<&'a dyn ShellPlanResolver>,
    pub on_event: &'a mut dyn FnMut(AgentLoopEvent),
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionRound {
    pub logical_turn_id: String,
    pub provider_round_id: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnContext {
    pub session_id: String,
    pub session_path: PathBuf,
    pub engine: String,
    pub permission_mode: PermissionMode,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub round: Option<ExecutionRound>,
}

#[derive(Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum RunPromptResult {
    Complete {
        #[serde(flatten)]
        turn: TurnContext,
        assistant_record_uuid: Option<String>,
        response: Box<VesicleResponse>,
        #[serde(skip_serializing_if = "Option::is_none")]
        validation: Option<vesicle_validators::ValidationOutcome>,
    },
    NeedsPermission {
        #[serde(flatten)]
        turn: TurnContext,
        request: Box<PermissionRequest>,
        remaining_tool_calls: Vec<ToolCall>,
    },
    NeedsUser {
        #[serde(flatten)]
        turn: TurnContext,
        gate: GateRequest,
        tool_call_id: String,
    },
    NeedsUserQuestion {
        #[serde(flatten)]
        turn: TurnContext,
        question: UserQuestionRequest,
        tool_call_id: String,
    },
    NeedsEngineSwitch {
        #[serde(flatten)]
        turn: TurnContext,
        request: EngineSwitchRequest,
        tool_call_id: String,
    },
}

#[derive(Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ResolveEngineSwitchResult {
    Continued {
        result: Box<RunPromptResult>,
    },
    EngineSwitched {
        #[serde(flatten)]
        turn: TurnContext,
        transition: Box<EngineTransition>,
    },
}

pub(crate) fn metadata(record: &Value, name: &str) -> Option<String> {
    record["metadata"][name]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

impl ExecutionRound {
    pub(crate) fn fresh(logical_turn_id: Option<String>) -> LoopResult<Self> {
        Ok(Self {
            logical_turn_id: match logical_turn_id {
                Some(id) => id,
                None => new_identity("turn")?,
            },
            provider_round_id: new_identity("round")?,
        })
    }

    pub(crate) fn recover(records: &[Value]) -> Option<Self> {
        records.iter().rev().find_map(|record| {
            Some(Self {
                logical_turn_id: metadata(record, "logicalTurnId")?,
                provider_round_id: metadata(record, "providerRoundId")?,
            })
        })
    }

    pub(crate) fn advance(&mut self) -> LoopResult<()> {
        self.provider_round_id = new_identity("round")?;
        Ok(())
    }
}

pub(crate) fn new_identity(prefix: &str) -> LoopResult<String> {
    vesicle_permissions::new_uuid()
        .map(|id| format!("{prefix}_{id}"))
        .map_err(|error| SessionError::new("session.random_failed", error.to_string()))
}
