//! OpenAI Chat Completions unary response decoding.

use serde::Deserialize;
use vesicle_agent_loop::provider::{ToolCall, VesicleResponse};

use crate::{
    error::{ProviderError, ProviderErrorKind},
    openai_chat::usage::{OpenAiUsage, usage_from_chat_completion},
    thinking::thinking_blocks_from_reasoning_content,
};

#[derive(Clone, Debug, Deserialize)]
pub struct ChatCompletionResponse {
    pub id: Option<String>,
    pub choices: Option<Vec<ChatCompletionChoice>>,
    pub usage: Option<OpenAiUsage>,
    pub error: Option<OpenAiErrorBody>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ChatCompletionChoice {
    pub finish_reason: Option<String>,
    pub message: Option<ChatCompletionMessage>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ChatCompletionMessage {
    pub content: Option<String>,
    pub reasoning_content: Option<String>,
    pub reasoning: Option<String>,
    pub tool_calls: Option<Vec<ChatCompletionToolCall>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ChatCompletionToolCall {
    pub id: String,
    pub function: ChatCompletionFunctionCall,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ChatCompletionFunctionCall {
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct OpenAiErrorBody {
    pub message: Option<String>,
}

pub fn response_from_chat_completion_body(
    body: Option<ChatCompletionResponse>,
    fallback_id: &str,
    provider_id: &str,
) -> Result<VesicleResponse, ProviderError> {
    let body = body.ok_or_else(|| {
        ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            "Provider response did not include assistant content or tool calls.",
        )
        .with_provider(provider_id)
    })?;

    let choice = body.choices.as_ref().and_then(|list| list.first());
    let message = choice.and_then(|item| item.message.as_ref());
    let content = message
        .and_then(|msg| msg.content.clone())
        .unwrap_or_default();
    let reasoning_content = message.and_then(|msg| {
        msg.reasoning_content
            .as_deref()
            .filter(|value| !value.is_empty())
            .or_else(|| msg.reasoning.as_deref().filter(|value| !value.is_empty()))
            .map(str::to_owned)
    });
    let tool_calls: Vec<ToolCall> = message
        .and_then(|msg| msg.tool_calls.as_ref())
        .map(|calls| {
            calls
                .iter()
                .map(|call| ToolCall {
                    id: call.id.clone(),
                    name: call.function.name.clone(),
                    arguments: call.function.arguments.clone(),
                })
                .collect()
        })
        .unwrap_or_default();

    if content.is_empty() && tool_calls.is_empty() {
        return Err(ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            "Provider response did not include assistant content or tool calls.",
        )
        .with_provider(provider_id));
    }

    let thinking_blocks = thinking_blocks_from_reasoning_content(reasoning_content.as_deref());

    Ok(VesicleResponse {
        id: body.id.unwrap_or_else(|| fallback_id.to_owned()),
        content,
        reasoning_content,
        thinking_blocks,
        tool_calls,
        finish_reason: choice.and_then(|item| item.finish_reason.clone()),
        provider_state: None,
        web_search: None,
        usage: usage_from_chat_completion(body.usage.as_ref()),
    })
}

pub fn extract_error_message(bytes: &[u8], status_text: &str) -> String {
    serde_json::from_slice::<ChatCompletionResponse>(bytes)
        .ok()
        .and_then(|body| body.error)
        .and_then(|err| err.message)
        .filter(|msg| !msg.trim().is_empty())
        .unwrap_or_else(|| status_text.to_owned())
}
