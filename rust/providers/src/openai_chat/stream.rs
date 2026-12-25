//! OpenAI Chat Completions SSE stream decoder with terminal-only commit semantics.

use std::collections::BTreeMap;

use reqwest::Response;
use serde::Deserialize;
use vesicle_agent_loop::provider::{ProviderStreamEvent, ResponseUsage, ToolCall, VesicleResponse};

use crate::{
    error::{ProviderError, ProviderErrorKind, redact_secrets},
    openai_chat::{
        response::OpenAiErrorBody,
        usage::{OpenAiUsage, usage_from_chat_completion},
    },
    sse::SseDecoder,
    thinking::thinking_blocks_from_reasoning_content,
    transport::next_chunk_cancellable,
    types::CancelToken,
};

#[derive(Clone, Debug, Deserialize)]
struct ChatCompletionStreamChunk {
    id: Option<String>,
    choices: Option<Vec<StreamChoice>>,
    usage: Option<OpenAiUsage>,
    error: Option<OpenAiErrorBody>,
}

#[derive(Clone, Debug, Deserialize)]
struct StreamChoice {
    finish_reason: Option<String>,
    delta: Option<StreamDelta>,
}

#[derive(Clone, Debug, Deserialize)]
struct StreamDelta {
    content: Option<String>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    tool_calls: Option<Vec<StreamToolCallDelta>>,
}

#[derive(Clone, Debug, Deserialize)]
struct StreamToolCallDelta {
    index: usize,
    id: Option<String>,
    function: Option<StreamFunctionDelta>,
}

#[derive(Clone, Debug, Deserialize)]
struct StreamFunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

struct PartialToolCall {
    index: usize,
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

struct StreamAccumulator {
    id: String,
    content: String,
    reasoning_content: String,
    finish_reason: Option<String>,
    tool_calls: BTreeMap<usize, PartialToolCall>,
    usage: Option<ResponseUsage>,
}

pub fn is_retryable_stream_request_failure(status: u16) -> bool {
    matches!(status, 400 | 404 | 422)
}

pub async fn read_chat_completion_stream(
    mut response: Response,
    fallback_id: &str,
    provider_id: &str,
    cancel: Option<&CancelToken>,
    secrets: &[&str],
    proxy_active: bool,
    mut emit: impl FnMut(ProviderStreamEvent),
) -> Result<VesicleResponse, ProviderError> {
    const ATTEMPT: u64 = 1;
    emit(ProviderStreamEvent::AttemptStarted { attempt: ATTEMPT });

    let mut state = StreamAccumulator {
        id: fallback_id.to_owned(),
        content: String::new(),
        reasoning_content: String::new(),
        finish_reason: None,
        tool_calls: BTreeMap::new(),
        usage: None,
    };

    let outcome = consume_sse(
        &mut response,
        &mut state,
        provider_id,
        cancel,
        secrets,
        proxy_active,
        &mut emit,
    )
    .await;

    match outcome {
        Ok(final_response) => {
            for call in &final_response.tool_calls {
                emit(ProviderStreamEvent::ToolCallCandidate {
                    attempt: ATTEMPT,
                    tool_call: call.clone(),
                });
            }
            emit(ProviderStreamEvent::Complete {
                attempt: Some(ATTEMPT),
                response: Box::new(final_response.clone()),
            });
            Ok(final_response)
        }
        Err(err) => {
            emit(ProviderStreamEvent::AttemptDiscarded { attempt: ATTEMPT });
            Err(err)
        }
    }
}

async fn consume_sse(
    response: &mut Response,
    state: &mut StreamAccumulator,
    provider_id: &str,
    cancel: Option<&CancelToken>,
    secrets: &[&str],
    proxy_active: bool,
    emit: &mut impl FnMut(ProviderStreamEvent),
) -> Result<VesicleResponse, ProviderError> {
    let mut decoder = SseDecoder::default();
    let mut saw_done = false;

    while let Some(bytes) =
        next_chunk_cancellable(response, cancel, provider_id, secrets, proxy_active).await?
    {
        for sse in decoder
            .push(&bytes)
            .map_err(|err| err.with_provider(provider_id))?
        {
            if sse.data == "[DONE]" {
                saw_done = true;
                break;
            }
            let chunk = parse_chunk(&sse.data, provider_id)?;
            if let Some(message) = chunk.error.as_ref().and_then(|e| e.message.as_deref()) {
                return Err(ProviderError::new(
                    ProviderErrorKind::StreamError,
                    format!(
                        "Provider stream failed: {}",
                        redact_secrets(message, secrets)
                    ),
                )
                .with_provider(provider_id));
            }
            absorb_chunk(state, chunk, emit);
        }
        if saw_done {
            break;
        }
    }

    if !saw_done
        && let Some(trailing) = decoder
            .finish()
            .map_err(|err| err.with_provider(provider_id))?
    {
        if trailing.data == "[DONE]" {
            saw_done = true;
        } else {
            let chunk = parse_chunk(&trailing.data, provider_id)?;
            if let Some(message) = chunk.error.as_ref().and_then(|e| e.message.as_deref()) {
                return Err(ProviderError::new(
                    ProviderErrorKind::StreamError,
                    format!(
                        "Provider stream failed: {}",
                        redact_secrets(message, secrets)
                    ),
                )
                .with_provider(provider_id));
            }
            absorb_chunk(state, chunk, emit);
        }
    }

    if !saw_done {
        return Err(ProviderError::new(
            ProviderErrorKind::StreamError,
            "Provider stream ended before [DONE].",
        )
        .with_provider(provider_id)
        .with_retryable(true));
    }

    finalize_stream(state, provider_id)
}

fn absorb_chunk(
    state: &mut StreamAccumulator,
    chunk: ChatCompletionStreamChunk,
    emit: &mut impl FnMut(ProviderStreamEvent),
) {
    if let Some(id) = chunk.id.filter(|value| !value.is_empty()) {
        state.id = id;
    }
    if let Some(usage) = usage_from_chat_completion(chunk.usage.as_ref()) {
        state.usage = Some(usage);
    }

    let Some(choice) = chunk.choices.and_then(|mut list| {
        if list.is_empty() {
            None
        } else {
            Some(list.remove(0))
        }
    }) else {
        return;
    };

    if let Some(reason) = choice.finish_reason.filter(|value| !value.is_empty()) {
        state.finish_reason = Some(reason);
    }

    let Some(delta) = choice.delta else {
        return;
    };

    if let Some(content) = delta.content.filter(|value| !value.is_empty()) {
        state.content.push_str(&content);
        emit(ProviderStreamEvent::ContentDelta { delta: content });
    }

    if let Some(reasoning) = delta
        .reasoning_content
        .filter(|value| !value.is_empty())
        .or_else(|| delta.reasoning.filter(|value| !value.is_empty()))
    {
        state.reasoning_content.push_str(&reasoning);
        emit(ProviderStreamEvent::ReasoningDelta { delta: reasoning });
    }

    for call_delta in delta.tool_calls.unwrap_or_default() {
        let index = call_delta.index;
        let entry = state
            .tool_calls
            .entry(index)
            .or_insert_with(|| PartialToolCall {
                index,
                id: None,
                name: None,
                arguments: String::new(),
            });
        if let Some(id) = call_delta.id.as_ref().filter(|value| !value.is_empty()) {
            entry.id = Some(id.clone());
        }
        let fn_name = call_delta
            .function
            .as_ref()
            .and_then(|f| f.name.as_ref())
            .filter(|value| !value.is_empty())
            .cloned();
        let fn_args = call_delta
            .function
            .as_ref()
            .and_then(|f| f.arguments.as_ref())
            .filter(|value| !value.is_empty())
            .cloned();

        if let Some(name) = &fn_name {
            entry.name = Some(name.clone());
        }
        if let Some(args) = &fn_args {
            entry.arguments.push_str(args);
        }

        emit(ProviderStreamEvent::ToolCallDelta {
            index,
            id: call_delta.id,
            name: fn_name,
            arguments_delta: fn_args,
        });
    }
}

fn finalize_stream(
    state: &StreamAccumulator,
    provider_id: &str,
) -> Result<VesicleResponse, ProviderError> {
    let tool_calls: Vec<ToolCall> = state
        .tool_calls
        .values()
        .filter_map(|call| {
            let name = call.name.as_deref().filter(|value| !value.is_empty())?;
            Some(ToolCall {
                id: call
                    .id
                    .clone()
                    .unwrap_or_else(|| format!("call_{}", call.index)),
                name: name.to_owned(),
                arguments: call.arguments.clone(),
            })
        })
        .collect();

    if state.content.is_empty() && tool_calls.is_empty() {
        return Err(ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            "Provider response did not include assistant content or tool calls.",
        )
        .with_provider(provider_id));
    }

    let reasoning_content =
        (!state.reasoning_content.is_empty()).then(|| state.reasoning_content.clone());
    let thinking_blocks = thinking_blocks_from_reasoning_content(reasoning_content.as_deref());

    Ok(VesicleResponse {
        id: state.id.clone(),
        content: state.content.clone(),
        reasoning_content,
        thinking_blocks,
        tool_calls,
        finish_reason: state.finish_reason.clone(),
        provider_state: None,
        web_search: None,
        usage: state.usage.clone(),
    })
}

fn parse_chunk(
    payload: &str,
    provider_id: &str,
) -> Result<ChatCompletionStreamChunk, ProviderError> {
    serde_json::from_str(payload).map_err(|err| {
        ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            format!("Provider stream delivered unparseable data: {err}"),
        )
        .with_provider(provider_id)
    })
}
