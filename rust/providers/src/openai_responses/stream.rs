//! Fail-closed OpenAI Responses SSE and WebSocket event stream accumulator
//! matching `src/providers/openai-responses/stream.ts`.

use std::collections::BTreeMap;

use reqwest::Response;
use serde_json::Value;
use vesicle_agent_loop::provider::{ProviderStreamEvent, ToolCall, VesicleResponse};

use crate::{
    error::{ProviderError, ProviderErrorKind, redact_secrets},
    openai_responses::response::{ResponseContext, response_from_responses_body},
    sse::SseDecoder,
    transport::next_chunk_cancellable,
    types::{CancelToken, ResponsesProfile},
};

#[derive(Clone, Debug)]
pub struct StreamContext<'a> {
    pub request_id: &'a str,
    pub provider_id: &'a str,
    pub model: &'a str,
    pub endpoint_fingerprint: &'a str,
    pub attempt: u64,
    pub profile: ResponsesProfile,
    pub allow_empty_output: bool,
}

impl<'a> StreamContext<'a> {
    fn response_context(&self) -> ResponseContext<'a> {
        ResponseContext {
            request_id: self.request_id,
            provider_id: self.provider_id,
            model: self.model,
            endpoint_fingerprint: self.endpoint_fingerprint,
            allow_empty_output: self.allow_empty_output,
            profile: self.profile,
        }
    }
}

pub struct StreamAttemptOutput {
    pub events: Vec<ProviderStreamEvent>,
    pub response: VesicleResponse,
    pub terminal_raw: Value,
}

/// Read an entire HTTP SSE response into an isolated attempt accumulator.
/// Nothing is returned as committed until `response.completed` passes all checks.
pub async fn read_responses_http_stream(
    mut response: Response,
    context: &StreamContext<'_>,
    cancel: Option<&CancelToken>,
    secrets: &[&str],
    proxy_active: bool,
) -> Result<StreamAttemptOutput, ProviderError> {
    let mut decoder = SseDecoder::default();
    let mut acc = ResponsesStreamAccumulator::new(context);

    while let Some(chunk) = next_chunk_cancellable(
        &mut response,
        cancel,
        context.provider_id,
        secrets,
        proxy_active,
    )
    .await?
    {
        let blocks = decoder
            .push(&chunk)
            .map_err(|err| err.with_provider(context.provider_id))?;
        for block in blocks {
            acc.push_raw_event(&block.data, secrets)?;
        }
    }

    if let Some(trailing) = decoder
        .finish()
        .map_err(|err| err.with_provider(context.provider_id))?
    {
        acc.push_raw_event(&trailing.data, secrets)?;
    }

    acc.finish()
}

/// Process a sequence of pre-collected JSON event payloads (e.g. WebSocket frames
/// or deterministic test captures) through the exact same fail-closed accumulator.
pub fn read_responses_event_payloads(
    payloads: &[String],
    context: &StreamContext<'_>,
    secrets: &[&str],
) -> Result<StreamAttemptOutput, ProviderError> {
    let mut acc = ResponsesStreamAccumulator::new(context);
    for payload in payloads {
        acc.push_raw_event(payload, secrets)?;
    }
    acc.finish()
}

pub struct ResponsesStreamAccumulator<'a> {
    context: &'a StreamContext<'a>,
    events: Vec<ProviderStreamEvent>,
    terminal: Option<Value>,
    streamed_content: String,
    streamed_reasoning: String,
    streamed_arguments: BTreeMap<usize, String>,
    relay_completed_items: Vec<Value>,
    expected_sequence: u64,
}

impl<'a> ResponsesStreamAccumulator<'a> {
    pub fn new(context: &'a StreamContext<'a>) -> Self {
        Self {
            context,
            events: vec![ProviderStreamEvent::AttemptStarted {
                attempt: context.attempt,
            }],
            terminal: None,
            streamed_content: String::new(),
            streamed_reasoning: String::new(),
            streamed_arguments: BTreeMap::new(),
            relay_completed_items: Vec::new(),
            expected_sequence: 0,
        }
    }

    pub fn push_raw_event(&mut self, payload: &str, secrets: &[&str]) -> Result<(), ProviderError> {
        let value: Value = serde_json::from_str(payload).map_err(|_| {
            malformed(
                "Provider stream delivered unparseable event data.",
                self.context.provider_id,
            )
        })?;
        self.push_event(value, secrets)
    }

    pub fn push_event(&mut self, value: Value, secrets: &[&str]) -> Result<(), ProviderError> {
        let Some(obj) = value.as_object() else {
            return Err(malformed(
                "Provider stream event did not include a type.",
                self.context.provider_id,
            ));
        };
        let Some(event_type) = obj
            .get("type")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
        else {
            return Err(malformed(
                "Provider stream event did not include a type.",
                self.context.provider_id,
            ));
        };

        if self.terminal.is_some() {
            return Err(malformed(
                format!(
                    "Provider stream emitted {event_type} after its terminal response.completed event."
                ),
                self.context.provider_id,
            ));
        }

        if let Some(seq_val) = obj.get("sequence_number") {
            let Some(seq) = seq_val.as_u64() else {
                return Err(malformed(
                    format!(
                        "Provider stream sequence jumped from {} to {seq_val}.",
                        self.expected_sequence
                    ),
                    self.context.provider_id,
                ));
            };
            if seq != self.expected_sequence {
                return Err(malformed(
                    format!(
                        "Provider stream sequence jumped from {} to {seq}.",
                        self.expected_sequence
                    ),
                    self.context.provider_id,
                ));
            }
            self.expected_sequence += 1;
        }

        let profile = self.context.profile;
        match event_type {
            "response.output_text.delta" | "response.refusal.delta" => {
                let Some(delta) = obj.get("delta").and_then(Value::as_str) else {
                    return Err(malformed(
                        "Output text delta was malformed.",
                        self.context.provider_id,
                    ));
                };
                self.streamed_content.push_str(delta);
                self.events.push(ProviderStreamEvent::ContentDelta {
                    delta: delta.to_owned(),
                });
            }
            "response.reasoning_summary_text.delta" => {
                if profile.is_reasoning_text_profile() {
                    return Err(malformed(
                        format!("Unsupported semantic Responses event: {event_type}."),
                        self.context.provider_id,
                    ));
                }
                let Some(delta) = obj.get("delta").and_then(Value::as_str) else {
                    return Err(malformed(
                        "Reasoning delta was malformed.",
                        self.context.provider_id,
                    ));
                };
                self.streamed_reasoning.push_str(delta);
                self.events.push(ProviderStreamEvent::ReasoningDelta {
                    delta: delta.to_owned(),
                });
            }
            "response.reasoning_text.delta" => {
                if !profile.is_reasoning_text_profile() {
                    return Err(malformed(
                        format!("Unsupported semantic Responses event: {event_type}."),
                        self.context.provider_id,
                    ));
                }
                let Some(delta) = obj.get("delta").and_then(Value::as_str) else {
                    return Err(malformed(
                        "Reasoning delta was malformed.",
                        self.context.provider_id,
                    ));
                };
                self.streamed_reasoning.push_str(delta);
                self.events.push(ProviderStreamEvent::ReasoningDelta {
                    delta: delta.to_owned(),
                });
            }
            "response.function_call_arguments.delta" => {
                let Some(output_index) = obj
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                else {
                    return Err(malformed(
                        "Function argument delta was malformed.",
                        self.context.provider_id,
                    ));
                };
                let Some(delta) = obj.get("delta").and_then(Value::as_str) else {
                    return Err(malformed(
                        "Function argument delta was malformed.",
                        self.context.provider_id,
                    ));
                };
                self.streamed_arguments
                    .entry(output_index)
                    .or_default()
                    .push_str(delta);
                self.events.push(ProviderStreamEvent::ToolCallDelta {
                    index: output_index,
                    id: None,
                    name: None,
                    arguments_delta: Some(delta.to_owned()),
                });
            }
            "response.output_item.done" => {
                if profile == ResponsesProfile::CodexHttpRelay {
                    let Some(item) = obj.get("item") else {
                        return Err(malformed(
                            "Completed codex-http-relay output Item was missing.",
                            self.context.provider_id,
                        ));
                    };
                    let expected_idx = self.relay_completed_items.len();
                    let output_index = match obj.get("output_index") {
                        None => expected_idx,
                        Some(raw) => match raw.as_u64().and_then(|v| usize::try_from(v).ok()) {
                            Some(idx) => idx,
                            None => {
                                return Err(malformed(
                                    format!(
                                        "Completed codex-http-relay output Item index {raw} did not match the expected index {expected_idx}."
                                    ),
                                    self.context.provider_id,
                                ));
                            }
                        },
                    };
                    if output_index != expected_idx {
                        return Err(malformed(
                            format!(
                                "Completed codex-http-relay output Item index {output_index} did not match the expected index {expected_idx}."
                            ),
                            self.context.provider_id,
                        ));
                    }
                    self.relay_completed_items.push(item.clone());
                }
                if let Some(item_obj) = obj.get("item").and_then(Value::as_object)
                    && item_obj.get("type").and_then(Value::as_str) == Some("function_call")
                {
                    let call_id = item_obj
                        .get("call_id")
                        .and_then(Value::as_str)
                        .filter(|v| !v.is_empty());
                    let name = item_obj
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|v| !v.is_empty());
                    let arguments = item_obj.get("arguments").and_then(Value::as_str);
                    let (Some(call_id), Some(name), Some(arguments)) = (call_id, name, arguments)
                    else {
                        return Err(malformed(
                            "Completed function_call Item was malformed.",
                            self.context.provider_id,
                        ));
                    };
                    self.events.push(ProviderStreamEvent::ToolCallCandidate {
                        attempt: self.context.attempt,
                        tool_call: ToolCall {
                            id: call_id.to_owned(),
                            name: name.to_owned(),
                            arguments: arguments.to_owned(),
                        },
                    });
                }
            }
            "response.completed" => {
                let Some(resp) = obj.get("response").filter(|v| v.is_object()) else {
                    return Err(malformed(
                        "Completed event omitted the final response.",
                        self.context.provider_id,
                    ));
                };
                self.terminal = Some(resp.clone());
            }
            "response.failed" => {
                let resp = obj.get("response");
                let err_obj = resp.and_then(|r| r.get("error")).filter(|e| !e.is_null());
                let code = err_obj.and_then(|e| e.get("code")).and_then(Value::as_str);
                let detail = err_obj
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .or_else(|| {
                        resp.and_then(|r| r.get("incomplete_details"))
                            .and_then(|d| d.get("reason"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("unknown");
                let scrubbed = redact_secrets(detail, secrets);
                let mut err = ProviderError::new(
                    ProviderErrorKind::HttpError,
                    format!("Provider stream terminated with response.failed: {scrubbed}."),
                )
                .with_provider(self.context.provider_id)
                .with_retryable(err_obj.is_some() && !is_fatal_response_failure(code));
                if let Some(c) = code {
                    err = err.with_code(c);
                }
                return Err(err);
            }
            "response.incomplete" => {
                let detail = obj
                    .get("response")
                    .and_then(|r| r.get("incomplete_details"))
                    .and_then(|d| d.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let scrubbed = redact_secrets(detail, secrets);
                return Err(ProviderError::new(
                    ProviderErrorKind::HttpError,
                    format!("Provider stream terminated with response.incomplete: {scrubbed}."),
                )
                .with_provider(self.context.provider_id));
            }
            "error" => {
                let err_obj = obj.get("error");
                let code = err_obj.and_then(|e| e.get("code")).and_then(Value::as_str);
                let detail = err_obj
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error");
                let scrubbed = redact_secrets(detail, secrets);
                let code_label = code.map(|c| format!(" ({c})")).unwrap_or_default();
                let mut err = ProviderError::new(
                    ProviderErrorKind::StreamError,
                    format!("Provider stream failed{code_label}: {scrubbed}."),
                )
                .with_provider(self.context.provider_id);
                if let Some(c) = code {
                    err = err.with_code(c);
                }
                return Err(err);
            }
            other => {
                if profile == ResponsesProfile::CodexHttpRelay
                    && matches!(
                        other,
                        "codex.rate_limits"
                            | "codex.response.metadata"
                            | "responsesapi.websocket_timing"
                    )
                {
                    return Ok(());
                }
                if !is_known_additive_event(other, obj, profile) {
                    return Err(malformed(
                        format!("Unsupported semantic Responses event: {other}."),
                        self.context.provider_id,
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<StreamAttemptOutput, ProviderError> {
        let Some(terminal) = self.terminal else {
            return Err(ProviderError::new(
                ProviderErrorKind::StreamError,
                "Provider stream ended before response.completed.",
            )
            .with_provider(self.context.provider_id)
            .with_retryable(true));
        };

        let effective_terminal =
            reconcile_relay_terminal(terminal, &self.relay_completed_items, self.context)?;
        let completed = response_from_responses_body(
            Some(&effective_terminal),
            &self.context.response_context(),
        )?;

        if !self.streamed_content.is_empty() && self.streamed_content != completed.content {
            return Err(malformed(
                "Streamed output text did not match the completed response Items.",
                self.context.provider_id,
            ));
        }
        if !self.streamed_reasoning.is_empty()
            && completed.reasoning_content.as_deref() != Some(self.streamed_reasoning.as_str())
        {
            return Err(malformed(
                "Streamed reasoning did not match the completed response Items.",
                self.context.provider_id,
            ));
        }

        let output = effective_terminal
            .get("output")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for (output_index, arguments_text) in &self.streamed_arguments {
            let matches = output
                .get(*output_index)
                .and_then(Value::as_object)
                .is_some_and(|item| {
                    item.get("type").and_then(Value::as_str) == Some("function_call")
                        && item.get("arguments").and_then(Value::as_str)
                            == Some(arguments_text.as_str())
                });
            if !matches {
                return Err(malformed(
                    format!(
                        "Streamed function arguments at output index {output_index} did not match the completed response Item."
                    ),
                    self.context.provider_id,
                ));
            }
        }

        self.events.push(ProviderStreamEvent::Complete {
            attempt: Some(self.context.attempt),
            response: Box::new(completed.clone()),
        });

        Ok(StreamAttemptOutput {
            events: self.events,
            response: completed,
            terminal_raw: effective_terminal,
        })
    }
}

fn reconcile_relay_terminal(
    mut terminal: Value,
    completed_items: &[Value],
    context: &StreamContext<'_>,
) -> Result<Value, ProviderError> {
    if context.profile != ResponsesProfile::CodexHttpRelay || completed_items.is_empty() {
        return Ok(terminal);
    }
    let Some(obj) = terminal.as_object_mut() else {
        return Ok(terminal);
    };
    let existing = match obj.get("output") {
        None | Some(Value::Null) => {
            obj.insert("output".into(), Value::Array(completed_items.to_vec()));
            return Ok(terminal);
        }
        Some(Value::Array(existing)) if existing.is_empty() => {
            obj.insert("output".into(), Value::Array(completed_items.to_vec()));
            return Ok(terminal);
        }
        Some(Value::Array(existing)) => existing,
        Some(_) => {
            return Err(malformed(
                "Provider response did not include ordered output Items.",
                context.provider_id,
            ));
        }
    };
    if existing.as_slice() == completed_items {
        return Ok(terminal);
    }
    if existing.len() == completed_items.len()
        && existing
            .iter()
            .zip(completed_items.iter())
            .all(|(partial, full)| is_relay_subset(partial, full))
    {
        obj.insert("output".into(), Value::Array(completed_items.to_vec()));
        return Ok(terminal);
    }
    Err(malformed(
        "Completed codex-http-relay output Items did not match response.output_item.done Items.",
        context.provider_id,
    ))
}

fn is_relay_subset(partial: &Value, full: &Value) -> bool {
    match (partial, full) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Number(a), Value::Number(b)) => {
            a == b
                || match (a.as_f64(), b.as_f64()) {
                    (Some(x), Some(y)) if x.is_finite() && y.is_finite() => x == y,
                    _ => false,
                }
        }
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(p, f)| is_relay_subset(p, f))
        }
        (Value::Object(a), Value::Object(b)) => a
            .iter()
            .all(|(k, v)| b.get(k).is_some_and(|fv| is_relay_subset(v, fv))),
        _ => false,
    }
}

fn is_known_additive_event(
    event_type: &str,
    obj: &serde_json::Map<String, Value>,
    profile: ResponsesProfile,
) -> bool {
    match event_type {
        "response.created"
        | "response.in_progress"
        | "response.output_item.added"
        | "response.content_part.added"
        | "response.content_part.done"
        | "response.output_text.done"
        | "response.refusal.done"
        | "response.function_call_arguments.done" => true,
        "response.reasoning_summary_part.added"
        | "response.reasoning_summary_part.done"
        | "response.reasoning_summary_text.done" => !profile.is_reasoning_text_profile(),
        "response.reasoning_text.done" => profile.is_reasoning_text_profile(),
        "response.web_search_call.in_progress"
        | "response.web_search_call.searching"
        | "response.web_search_call.completed" => profile.supports_web_search(),
        "response.output_text.annotation.added" => {
            profile.supports_web_search()
                && obj
                    .get("annotation")
                    .and_then(|ann| ann.get("type"))
                    .and_then(Value::as_str)
                    == Some("url_citation")
        }
        _ => false,
    }
}

fn is_fatal_response_failure(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            "context_length_exceeded"
                | "insufficient_quota"
                | "usage_not_included"
                | "cyber_policy"
                | "invalid_prompt"
                | "bio_policy"
        )
    )
}

fn malformed(message: impl Into<String>, provider_id: &str) -> ProviderError {
    ProviderError::new(ProviderErrorKind::MalformedResponse, message).with_provider(provider_id)
}
