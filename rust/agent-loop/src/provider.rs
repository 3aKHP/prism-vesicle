//! Normalized provider boundary. Adapters own transport and retries.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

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
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VesicleResponse {
    pub id: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_blocks: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_state: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_search: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<ResponseUsage>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResponseUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_input_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_input_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_hit_input_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_miss_input_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_details: Option<Map<String, Value>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ProviderStreamEvent {
    ContentDelta {
        delta: String,
    },
    ReasoningDelta {
        delta: String,
    },
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: Option<String>,
    },
    AttemptStarted {
        attempt: u64,
    },
    ToolCallCandidate {
        attempt: u64,
        tool_call: ToolCall,
    },
    AttemptDiscarded {
        attempt: u64,
    },
    Complete {
        attempt: Option<u64>,
        response: Box<VesicleResponse>,
    },
}

pub type ProviderStream<'a> = Box<dyn Iterator<Item = Result<ProviderStreamEvent, String>> + 'a>;

pub trait ProviderAdapter {
    fn complete(&mut self, request: &VesicleRequest<'_>) -> Result<VesicleResponse, String>;

    fn stream<'a>(&'a mut self, _request: &'a VesicleRequest<'_>) -> Option<ProviderStream<'a>> {
        None
    }
}

/// One generation may retry. Only a successful terminal commit returns calls.
#[derive(Default)]
pub struct ProviderAttemptCommitBarrier {
    pending: Option<(u64, Vec<ToolCall>)>,
    seen: HashSet<u64>,
    closed: bool,
}

impl ProviderAttemptCommitBarrier {
    pub fn start(&mut self, attempt: u64) -> Result<(), String> {
        self.require_open()?;
        require_attempt(attempt)?;
        if self.seen.contains(&attempt) {
            return Err(format!("Provider attempt {attempt} was already started."));
        }
        if self.pending.is_some() {
            return Err("A provider attempt is already pending and must be discarded before another attempt starts.".into());
        }
        self.seen.insert(attempt);
        self.pending = Some((attempt, Vec::new()));
        Ok(())
    }

    pub fn add_candidate(&mut self, attempt: u64, call: ToolCall) -> Result<(), String> {
        self.require_open()?;
        let calls = self
            .pending
            .as_mut()
            .filter(|(id, _)| *id == attempt)
            .map(|(_, calls)| calls)
            .ok_or_else(|| {
                format!(
                    "Provider attempt {attempt} was not started before a tool candidate arrived."
                )
            })?;
        if calls.iter().any(|existing| existing.id == call.id) {
            return Err(format!(
                "Provider attempt {attempt} emitted duplicate tool call id {}.",
                call.id
            ));
        }
        calls.push(call);
        Ok(())
    }

    pub fn discard(&mut self, attempt: u64) -> Result<(), String> {
        self.require_open()?;
        require_attempt(attempt)?;
        if !matches!(&self.pending, Some((id, _)) if *id == attempt) {
            return Err(format!(
                "Provider attempt {attempt} is not pending and cannot be discarded."
            ));
        }
        self.pending = None;
        Ok(())
    }

    pub fn commit(
        &mut self,
        response: VesicleResponse,
        attempt: Option<u64>,
    ) -> Result<VesicleResponse, String> {
        self.require_open()?;
        if let Some(attempt) = attempt {
            let (_, candidates) = self.pending.as_ref().filter(|(id, _)| *id == attempt)
                .ok_or_else(|| format!("Provider attempt {attempt} completed without an active attempt transaction."))?;
            if !candidates.is_empty() && candidates != &response.tool_calls {
                return Err(format!(
                    "Provider attempt {attempt} completed with tool calls that do not match its pending candidates."
                ));
            }
        } else if self.pending.is_some() {
            return Err(
                "A terminal provider response must identify its pending attempt transaction."
                    .into(),
            );
        }
        let mut ids = HashSet::new();
        for call in &response.tool_calls {
            if !ids.insert(&call.id) {
                return Err(format!(
                    "Provider response contains duplicate tool call id {}.",
                    call.id
                ));
            }
        }
        self.pending = None;
        self.closed = true;
        Ok(response)
    }

    fn require_open(&self) -> Result<(), String> {
        if self.closed {
            return Err("Provider attempt transaction is already committed.".into());
        }
        Ok(())
    }
}

fn require_attempt(attempt: u64) -> Result<(), String> {
    if !(1..=9_007_199_254_740_991).contains(&attempt) {
        return Err(format!("Provider attempt {attempt} is invalid."));
    }
    Ok(())
}
