use serde::{Serialize, Serializer};
use serde_json::Value;
use vesicle_compact::{
    BudgetCheckResult, CompactCompletion, CompactLifecycle, CompactPhase, CompactionEvent,
};
use vesicle_permissions::{PermissionMode, PermissionRequest};

use crate::{
    provider::{ResponseUsage, ToolCall},
    types::ExecutionRound,
};

#[derive(Debug, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AgentLoopEvent {
    RootCreationFailed {
        root: &'static str,
        message: String,
    },
    PermissionModeRestored {
        mode: PermissionMode,
        downgraded_from_yolo: bool,
    },
    CompactCheck {
        phase: CompactPhase,
        #[serde(flatten, serialize_with = "serialize_compact_check")]
        check: BudgetCheckResult,
    },
    CompactStarted {
        #[serde(flatten)]
        lifecycle: CompactLifecycle,
    },
    CompactCompleted {
        #[serde(flatten)]
        lifecycle: CompactLifecycle,
        #[serde(flatten)]
        completion: CompactCompletion,
    },
    CompactFailed {
        #[serde(flatten)]
        lifecycle: CompactLifecycle,
        duration_ms: u64,
        error_message: String,
    },
    CompactCancelled {
        #[serde(flatten)]
        lifecycle: CompactLifecycle,
        duration_ms: u64,
    },
    CompactDeferred {
        phase: CompactPhase,
        reason: &'static str,
    },
    ProviderRequest {
        iteration: usize,
        #[serde(flatten, skip_serializing_if = "Option::is_none")]
        round: Option<ExecutionRound>,
    },
    AssistantDelta {
        delta: String,
    },
    AssistantReasoningDelta {
        delta: String,
    },
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: Option<String>,
    },
    AssistantResponse {
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
        tool_calls: Vec<ToolCall>,
        #[serde(skip_serializing_if = "Option::is_none")]
        usage: Option<Box<ResponseUsage>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        thinking_blocks: Option<Vec<Value>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        web_search: Option<Value>,
    },
    ToolCall {
        name: String,
        call_id: String,
        arguments: String,
    },
    ToolResult {
        name: String,
        call_id: String,
        ok: bool,
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        file_event: Option<Box<Value>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        process_event: Option<Box<Value>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        web_event: Option<Box<Value>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        mcp_event: Option<Box<Value>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        skill_event: Option<Box<Value>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        agent_event: Option<Box<Value>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        instruction_event: Option<Box<vesicle_instructions::InstructionToolEvent>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        images: Option<Vec<Value>>,
    },
    PermissionPending {
        request: Box<PermissionRequest>,
    },
    GatePending {
        gate: String,
    },
    UserQuestionPending {
        header: String,
    },
    EngineSwitchPending {
        target_engine: String,
    },
    Validation {
        ok: bool,
    },
    ValidationRecordFailed {
        message: String,
    },
    NoProgressBreaker {
        consecutive_failures: usize,
    },
}

impl From<CompactionEvent> for AgentLoopEvent {
    fn from(event: CompactionEvent) -> Self {
        match event {
            CompactionEvent::Check { phase, check } => Self::CompactCheck { phase, check },
            CompactionEvent::Started(lifecycle) => Self::CompactStarted { lifecycle },
            CompactionEvent::Completed {
                lifecycle,
                completion,
            } => Self::CompactCompleted {
                lifecycle,
                completion,
            },
            CompactionEvent::Failed {
                lifecycle,
                duration_ms,
                error_message,
            } => Self::CompactFailed {
                lifecycle,
                duration_ms,
                error_message,
            },
            CompactionEvent::Cancelled {
                lifecycle,
                duration_ms,
            } => Self::CompactCancelled {
                lifecycle,
                duration_ms,
            },
        }
    }
}

fn serialize_compact_check<S: Serializer>(
    check: &BudgetCheckResult,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut fields = serde_json::to_value(check).map_err(serde::ser::Error::custom)?;
    fields["result"] = fields["kind"].take();
    let object = fields.as_object_mut().expect("budget check fields");
    object.shift_remove("kind");
    if let Some(reason) = object.shift_remove("reason") {
        object.insert("inactiveReason".into(), reason);
    }
    fields.serialize(serializer)
}
