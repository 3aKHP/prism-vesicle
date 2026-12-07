use serde::Serialize;
use serde_json::Value;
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
        file_event: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        process_event: Option<Value>,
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
    NoProgressBreaker {
        consecutive_failures: usize,
    },
}
