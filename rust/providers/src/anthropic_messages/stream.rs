//! Anthropic Messages SSE stream decoder with terminal-only commit semantics.

use std::collections::BTreeMap;

use reqwest::Response;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use vesicle_agent_loop::provider::{ProviderStreamEvent, ToolCall, VesicleResponse};

use crate::{
    anthropic_messages::{
        response::AnthropicErrorBody,
        usage::{AnthropicUsage, usage_from_anthropic},
    },
    error::{ProviderError, ProviderErrorKind, redact_secrets},
    sse::SseDecoder,
    thinking::display_text_from_thinking_blocks,
    transport::next_chunk_cancellable,
    types::CancelToken,
};

#[derive(Clone, Debug, Deserialize)]
struct AnthropicStreamEvent {
    #[serde(rename = "type")]
    kind: Option<String>,
    index: Option<usize>,
    message: Option<StreamMessageStart>,
    content_block: Option<Value>,
    delta: Option<StreamDelta>,
    usage: Option<AnthropicUsage>,
    error: Option<AnthropicErrorBody>,
}

#[derive(Clone, Debug, Deserialize)]
struct StreamMessageStart {
    id: Option<String>,
    usage: Option<AnthropicUsage>,
}

#[derive(Clone, Debug, Deserialize)]
struct StreamDelta {
    #[serde(rename = "type")]
    kind: Option<String>,
    text: Option<String>,
    thinking: Option<String>,
    signature: Option<String>,
    partial_json: Option<String>,
    stop_reason: Option<String>,
}

enum StreamThinkingBlock {
    Thinking {
        thinking: String,
        signature: Option<String>,
    },
    Redacted {
        data: String,
    },
}

struct StreamToolCall {
    id: String,
    name: String,
    input_json: String,
}

struct AnthropicStreamState {
    id: String,
    text_parts: Vec<String>,
    thinking_blocks: BTreeMap<usize, StreamThinkingBlock>,
    tool_calls: BTreeMap<usize, StreamToolCall>,
    finish_reason: Option<String>,
    usage: AnthropicUsage,
}

pub async fn read_anthropic_messages_stream(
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

    let mut state = AnthropicStreamState {
        id: fallback_id.to_owned(),
        text_parts: Vec::new(),
        thinking_blocks: BTreeMap::new(),
        tool_calls: BTreeMap::new(),
        finish_reason: None,
        usage: AnthropicUsage::default(),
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
    state: &mut AnthropicStreamState,
    provider_id: &str,
    cancel: Option<&CancelToken>,
    secrets: &[&str],
    proxy_active: bool,
    emit: &mut impl FnMut(ProviderStreamEvent),
) -> Result<VesicleResponse, ProviderError> {
    let mut decoder = SseDecoder::default();
    let mut saw_stop = false;

    while let Some(bytes) =
        next_chunk_cancellable(response, cancel, provider_id, secrets, proxy_active).await?
    {
        for sse in decoder
            .push(&bytes)
            .map_err(|err| err.with_provider(provider_id))?
        {
            if handle_event(state, &sse.event, &sse.data, provider_id, secrets, emit)? {
                saw_stop = true;
            }
        }
    }

    if let Some(trailing) = decoder
        .finish()
        .map_err(|err| err.with_provider(provider_id))?
        && handle_event(
            state,
            &trailing.event,
            &trailing.data,
            provider_id,
            secrets,
            emit,
        )?
    {
        saw_stop = true;
    }

    if !saw_stop {
        return Err(ProviderError::new(
            ProviderErrorKind::StreamError,
            "Provider stream ended before message_stop.",
        )
        .with_provider(provider_id)
        .with_retryable(true));
    }

    finalize_stream(state, provider_id)
}

fn handle_event(
    state: &mut AnthropicStreamState,
    sse_event: &str,
    raw_data: &str,
    provider_id: &str,
    secrets: &[&str],
    emit: &mut impl FnMut(ProviderStreamEvent),
) -> Result<bool, ProviderError> {
    let data = parse_event(raw_data, provider_id)?;
    let event_name = if sse_event == "message" {
        data.kind.as_deref().unwrap_or("message")
    } else {
        sse_event
    };

    if event_name == "error"
        || data
            .error
            .as_ref()
            .and_then(|e| e.message.as_ref())
            .is_some()
    {
        let raw_message = data
            .error
            .and_then(|e| e.message)
            .unwrap_or_else(|| raw_data.to_owned());
        let message = redact_secrets(&raw_message, secrets);
        return Err(ProviderError::new(
            ProviderErrorKind::StreamError,
            format!("Provider stream failed: {message}"),
        )
        .with_provider(provider_id));
    }

    match event_name {
        "message_start" => {
            if let Some(msg) = data.message {
                if let Some(id) = msg.id.filter(|v| !v.is_empty()) {
                    state.id = id;
                }
                apply_input_usage(&mut state.usage, msg.usage.as_ref());
            }
        }
        "content_block_start" => {
            absorb_content_block_start(
                state,
                data.index.unwrap_or(0),
                data.content_block,
                provider_id,
                emit,
            )?;
        }
        "content_block_delta" => {
            if let Some(delta) = data.delta {
                absorb_content_block_delta(state, data.index.unwrap_or(0), delta, emit);
            }
        }
        "message_delta" => {
            if let Some(stop_reason) = data
                .delta
                .and_then(|d| d.stop_reason)
                .filter(|v| !v.is_empty())
            {
                state.finish_reason = Some(stop_reason);
            }
            apply_usage(&mut state.usage, data.usage.as_ref());
        }
        "message_stop" => return Ok(true),
        _ => {}
    }

    Ok(false)
}

fn absorb_content_block_start(
    state: &mut AnthropicStreamState,
    index: usize,
    block: Option<Value>,
    provider_id: &str,
    emit: &mut impl FnMut(ProviderStreamEvent),
) -> Result<(), ProviderError> {
    let Some(object) = block.as_ref().and_then(Value::as_object) else {
        return Ok(());
    };
    match object.get("type").and_then(Value::as_str) {
        Some("tool_use") => {
            let id = object
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty());
            let name = object
                .get("name")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty());
            let (Some(id), Some(name)) = (id, name) else {
                return Err(ProviderError::new(
                    ProviderErrorKind::MalformedResponse,
                    "Provider stream included a tool_use block without id or name.",
                )
                .with_provider(provider_id));
            };
            state.tool_calls.insert(
                index,
                StreamToolCall {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    input_json: String::new(),
                },
            );
            emit(ProviderStreamEvent::ToolCallDelta {
                index,
                id: Some(id.to_owned()),
                name: Some(name.to_owned()),
                arguments_delta: None,
            });
        }
        Some("thinking") => {
            let thinking = object
                .get("thinking")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let signature = object
                .get("signature")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            state.thinking_blocks.insert(
                index,
                StreamThinkingBlock::Thinking {
                    thinking,
                    signature,
                },
            );
        }
        Some("redacted_thinking") => {
            let data = object
                .get("data")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            state
                .thinking_blocks
                .insert(index, StreamThinkingBlock::Redacted { data });
        }
        _ => {}
    }
    Ok(())
}

fn absorb_content_block_delta(
    state: &mut AnthropicStreamState,
    index: usize,
    delta: StreamDelta,
    emit: &mut impl FnMut(ProviderStreamEvent),
) {
    match delta.kind.as_deref() {
        Some("text_delta") => {
            if let Some(text) = delta.text.filter(|value| !value.is_empty()) {
                state.text_parts.push(text.clone());
                emit(ProviderStreamEvent::ContentDelta { delta: text });
            }
        }
        Some("input_json_delta") => {
            if let Some(partial) = delta.partial_json.filter(|value| !value.is_empty())
                && let Some(call) = state.tool_calls.get_mut(&index)
            {
                call.input_json.push_str(&partial);
                emit(ProviderStreamEvent::ToolCallDelta {
                    index,
                    id: None,
                    name: None,
                    arguments_delta: Some(partial),
                });
            }
        }
        Some("thinking_delta") => {
            if let Some(thinking_delta) = delta.thinking.filter(|value| !value.is_empty()) {
                match state.thinking_blocks.get_mut(&index) {
                    Some(StreamThinkingBlock::Thinking { thinking, .. }) => {
                        thinking.push_str(&thinking_delta);
                        emit(ProviderStreamEvent::ReasoningDelta {
                            delta: thinking_delta,
                        });
                    }
                    Some(StreamThinkingBlock::Redacted { .. }) => {}
                    None => {
                        state.thinking_blocks.insert(
                            index,
                            StreamThinkingBlock::Thinking {
                                thinking: thinking_delta.clone(),
                                signature: None,
                            },
                        );
                        emit(ProviderStreamEvent::ReasoningDelta {
                            delta: thinking_delta,
                        });
                    }
                }
            }
        }
        Some("signature_delta") => {
            if let Some(sig) = delta.signature.filter(|value| !value.is_empty())
                && let Some(StreamThinkingBlock::Thinking { signature, .. }) =
                    state.thinking_blocks.get_mut(&index)
            {
                match signature {
                    Some(existing) => existing.push_str(&sig),
                    None => *signature = Some(sig),
                }
            }
        }
        _ => {}
    }
}

fn apply_usage(target: &mut AnthropicUsage, source: Option<&AnthropicUsage>) {
    let Some(source) = source else {
        return;
    };
    apply_input_usage(target, Some(source));
    if source.output_tokens.is_some() {
        target.output_tokens = source.output_tokens;
    }
}

fn apply_input_usage(target: &mut AnthropicUsage, source: Option<&AnthropicUsage>) {
    let Some(source) = source else {
        return;
    };
    if source.input_tokens.is_some() {
        target.input_tokens = source.input_tokens;
    }
    if source.cache_creation_input_tokens.is_some() {
        target.cache_creation_input_tokens = source.cache_creation_input_tokens;
    }
    if source.cache_read_input_tokens.is_some() {
        target.cache_read_input_tokens = source.cache_read_input_tokens;
    }
}

fn finalize_stream(
    state: &AnthropicStreamState,
    provider_id: &str,
) -> Result<VesicleResponse, ProviderError> {
    let content = state.text_parts.join("");
    let thinking_blocks: Vec<Value> = state
        .thinking_blocks
        .values()
        .map(|block| match block {
            StreamThinkingBlock::Thinking {
                thinking,
                signature,
            } => {
                let mut entry = Map::new();
                entry.insert("type".into(), json!("thinking"));
                entry.insert("thinking".into(), json!(thinking));
                if let Some(sig) = signature.as_deref().filter(|value| !value.is_empty()) {
                    entry.insert("signature".into(), json!(sig));
                }
                Value::Object(entry)
            }
            StreamThinkingBlock::Redacted { data } => json!({
                "type": "redacted_thinking",
                "data": data,
            }),
        })
        .collect();

    let tool_calls: Vec<ToolCall> = state
        .tool_calls
        .values()
        .map(|call| ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: if call.input_json.is_empty() {
                "{}".to_owned()
            } else {
                call.input_json.clone()
            },
        })
        .collect();

    let reasoning_content = display_text_from_thinking_blocks(
        (!thinking_blocks.is_empty()).then_some(&thinking_blocks),
    );

    if content.is_empty() && tool_calls.is_empty() {
        return Err(ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            "Provider response did not include assistant content or tool calls.",
        )
        .with_provider(provider_id));
    }

    Ok(VesicleResponse {
        id: state.id.clone(),
        content,
        reasoning_content,
        thinking_blocks: (!thinking_blocks.is_empty()).then_some(thinking_blocks),
        tool_calls,
        finish_reason: state.finish_reason.clone(),
        provider_state: None,
        web_search: None,
        usage: usage_from_anthropic(Some(&state.usage)),
    })
}

fn parse_event(payload: &str, provider_id: &str) -> Result<AnthropicStreamEvent, ProviderError> {
    serde_json::from_str(payload).map_err(|err| {
        ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            format!("Provider stream delivered unparseable data: {err}"),
        )
        .with_provider(provider_id)
    })
}
