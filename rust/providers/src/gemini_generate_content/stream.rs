//! Gemini `streamGenerateContent?alt=sse` decoder with terminal-only commit semantics.

use reqwest::Response;
use serde_json::Value;
use vesicle_agent_loop::provider::{ProviderStreamEvent, VesicleResponse};

use crate::{
    error::{ProviderError, ProviderErrorKind, redact_secrets},
    gemini_generate_content::{
        response::response_from_gemini_parts,
        types::{GeminiGroundingMetadata, GeminiResponse, GeminiUsageMetadata},
    },
    sse::SseDecoder,
    transport::next_chunk_cancellable,
    types::CancelToken,
};

#[derive(Default)]
struct GeminiStreamState {
    parts: Vec<Value>,
    finish_reason: Option<String>,
    usage: Option<GeminiUsageMetadata>,
    grounding_metadata: Option<GeminiGroundingMetadata>,
}

pub async fn read_gemini_generate_content_stream(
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

    let mut state = GeminiStreamState::default();
    let outcome = async {
        consume_sse(
            &mut response,
            &mut state,
            provider_id,
            cancel,
            secrets,
            proxy_active,
            &mut emit,
        )
        .await?;
        response_from_gemini_parts(
            &state.parts,
            state.finish_reason.clone(),
            state.usage.as_ref(),
            state.grounding_metadata.as_ref(),
            fallback_id,
            provider_id,
        )
    }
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
    state: &mut GeminiStreamState,
    provider_id: &str,
    cancel: Option<&CancelToken>,
    secrets: &[&str],
    proxy_active: bool,
    emit: &mut impl FnMut(ProviderStreamEvent),
) -> Result<(), ProviderError> {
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
            absorb_sse_payload(state, &sse.event, &sse.data, provider_id, secrets, emit)?;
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
            absorb_sse_payload(
                state,
                &trailing.event,
                &trailing.data,
                provider_id,
                secrets,
                emit,
            )?;
        }
    }

    if !saw_done && state.finish_reason.is_none() {
        return Err(ProviderError::new(
            ProviderErrorKind::StreamError,
            "Provider stream ended before a terminal finishReason or [DONE].",
        )
        .with_provider(provider_id)
        .with_retryable(true));
    }

    Ok(())
}

fn absorb_sse_payload(
    state: &mut GeminiStreamState,
    event_name: &str,
    payload: &str,
    provider_id: &str,
    secrets: &[&str],
    emit: &mut impl FnMut(ProviderStreamEvent),
) -> Result<(), ProviderError> {
    let chunk: GeminiResponse = serde_json::from_str(payload).map_err(|err| {
        ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            format!("Provider stream delivered unparseable data: {err}"),
        )
        .with_provider(provider_id)
    })?;

    if event_name == "error"
        || chunk
            .error
            .as_ref()
            .and_then(|e| e.message.as_ref())
            .is_some()
    {
        let raw_message = chunk
            .error
            .and_then(|e| e.message)
            .unwrap_or_else(|| payload.to_owned());
        let message = redact_secrets(&raw_message, secrets);
        return Err(ProviderError::new(
            ProviderErrorKind::StreamError,
            format!("Provider stream failed: {message}"),
        )
        .with_provider(provider_id));
    }

    if let Some(candidate) = chunk.candidates.and_then(|mut list| {
        if list.is_empty() {
            None
        } else {
            Some(list.remove(0))
        }
    }) {
        let chunk_parts = candidate.content.and_then(|c| c.parts).unwrap_or_default();
        let start_index = if has_processed_prefix(&state.parts, &chunk_parts) {
            state.parts.len()
        } else {
            0
        };
        for part in chunk_parts.into_iter().skip(start_index) {
            let index = state.parts.len();
            let is_thought = part.get("thought").and_then(Value::as_bool) == Some(true);
            if let Some(text) = part.get("text").and_then(Value::as_str)
                && !text.is_empty()
            {
                if is_thought {
                    emit(ProviderStreamEvent::ReasoningDelta {
                        delta: text.to_owned(),
                    });
                } else {
                    emit(ProviderStreamEvent::ContentDelta {
                        delta: text.to_owned(),
                    });
                }
            } else if let Some(call) = part.get("functionCall").and_then(Value::as_object) {
                let name = call
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        ProviderError::new(
                            ProviderErrorKind::MalformedResponse,
                            "Provider stream included a functionCall without name.",
                        )
                        .with_provider(provider_id)
                    })?;
                let id = call
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("gemini_tool_{}", index + 1));
                let arguments_delta = call
                    .get("args")
                    .and_then(|args| serde_json::to_string(args).ok())
                    .unwrap_or_else(|| "{}".to_owned());
                emit(ProviderStreamEvent::ToolCallDelta {
                    index,
                    id: Some(id),
                    name: Some(name.to_owned()),
                    arguments_delta: Some(arguments_delta),
                });
            }
            state.parts.push(part);
        }

        if let Some(reason) = candidate.finish_reason.filter(|value| !value.is_empty()) {
            state.finish_reason = Some(reason);
        }
        if let Some(grounding) = candidate.grounding_metadata {
            state.grounding_metadata = Some(grounding);
        }
    }

    if let Some(usage) = chunk.usage_metadata {
        state.usage = Some(usage);
    }

    Ok(())
}

fn has_processed_prefix(processed: &[Value], incoming: &[Value]) -> bool {
    if processed.is_empty() {
        return true;
    }
    if incoming.len() < processed.len() {
        return false;
    }
    processed
        .iter()
        .zip(incoming.iter())
        .all(|(left, right)| left == right)
}
