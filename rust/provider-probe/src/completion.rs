use serde::{Deserialize, Serialize};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Completion {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

impl ToolCall {
    pub fn valid_id(id: &str) -> bool {
        !id.trim().is_empty() && id.len() <= 512 && !id.chars().any(char::is_control)
    }
}

pub(super) enum Message<'a> {
    System(&'a str),
    User(&'a str),
    AssistantCall {
        content: &'a str,
        call: &'a ToolCall,
    },
    Tool {
        id: &'a str,
        content: &'a str,
    },
}

pub(super) struct ToolDefinition {
    pub name: &'static str,
    pub schema: serde_json::Value,
}
