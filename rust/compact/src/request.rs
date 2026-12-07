use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::GenerationDefaults;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolDefinition {
    Function { function: FunctionDefinition },
}

impl ToolDefinition {
    pub fn name(&self) -> &str {
        let Self::Function { function } = self;
        &function.name
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FunctionDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VesicleMessage {
    pub role: MessageRole,
    pub content: String,
    pub kind: Option<String>,
    pub reasoning_content: Option<String>,
    pub thinking_blocks: Option<Vec<Value>>,
    pub tool_call_id: Option<String>,
    pub tool_ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    pub provider_state: Option<Value>,
    pub web_search: Option<Value>,
    pub images: Option<Vec<Value>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ModelRef {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VesicleRequest<'a> {
    pub id: &'a str,
    pub model: &'a ModelRef,
    pub system: &'a [String],
    pub messages: &'a [VesicleMessage],
    pub tools: &'a [ToolDefinition],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<GenerationDefaults>,
}
