//! Fixture-driven OpenAI Responses conformance suite against the tracked JSON
//! evidence under `tests/fixtures/openai-responses/`.

use std::{
    collections::{BTreeSet, HashSet},
    fs,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};
use vesicle_agent_loop::provider::{
    FunctionDefinition, MessageRole, ModelRef, ProviderAttemptCommitBarrier, ProviderStreamEvent,
    ToolCall, ToolDefinition, VesicleMessage,
};
use vesicle_compact::GenerationDefaults;
use vesicle_providers::{
    ProviderRequest, ReasoningTier, ResponsesProfile,
    openai_responses::{
        owner::responses_endpoint_fingerprint,
        request::{
            RequestContext, ResponsesContinuation, to_responses_body,
            to_responses_websocket_message,
        },
        stream::{StreamContext, read_responses_event_payloads},
    },
};

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/openai-responses")
}

fn load_fixture(name: &str) -> Value {
    let path = fixtures_dir().join(name);
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("failed to read fixture {}: {err}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|err| panic!("failed to parse fixture {}: {err}", path.display()))
}

fn user_msg(content: &str) -> VesicleMessage {
    VesicleMessage {
        role: MessageRole::User,
        content: content.to_owned(),
        kind: None,
        reasoning_content: None,
        thinking_blocks: None,
        tool_call_id: None,
        tool_ok: None,
        tool_calls: Vec::new(),
        provider_state: None,
        web_search: None,
        images: None,
    }
}

fn read_fixture_tool() -> ToolDefinition {
    ToolDefinition::Function {
        function: FunctionDefinition {
            name: "read_fixture".into(),
            description: "Read fixture data".into(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        },
    }
}

#[test]
fn matches_frozen_request_captures_and_ordered_body_keys() {
    let captures = load_fixture("request-captures-v1.json");
    let ledger = load_fixture("compatibility-ledger-v1.json");
    let fp = responses_endpoint_fingerprint("https://api.openai.com/v1").unwrap();
    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
    };
    let system = vec!["fixture instructions".to_owned()];
    let tools = vec![read_fixture_tool()];

    let find_capture = |id: &str| -> &Value {
        captures["captures"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"].as_str() == Some(id))
            .unwrap_or_else(|| panic!("missing capture {id}"))
    };

    // 1. codex-http-sse-sanitized
    let http_messages = vec![user_msg("fixture prompt")];
    let http_req = ProviderRequest {
        id: "<dynamic:prompt-cache-key>",
        model: &model,
        system: &system,
        messages: &http_messages,
        tools: &tools,
        generation: None,
        reasoning_tier: Some(ReasoningTier::High),
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: None,
    };
    let http_ctx = RequestContext {
        provider_id: "openai",
        endpoint_fingerprint: &fp,
        profile: ResponsesProfile::OpenAiPublic,
    };
    let http_body = to_responses_body(&http_req, &http_messages, &http_ctx, true).unwrap();
    let expected_http = find_capture("codex-http-sse-sanitized");
    assert_eq!(http_body, expected_http["body"]);
    let actual_keys: Vec<&str> = http_body
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let expected_keys: Vec<&str> = expected_http["orderedBodyKeys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(actual_keys, expected_keys);

    // 2. openai-public-ws-generate, codex-beta-ws-generate, openai-public-ws-prewarm
    let inc_messages = vec![user_msg("incremental fixture prompt")];
    let inc_req = ProviderRequest {
        id: "<dynamic:prompt-cache-key>",
        model: &model,
        system: &system,
        messages: &inc_messages,
        tools: &tools,
        generation: None,
        reasoning_tier: Some(ReasoningTier::High),
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: None,
    };
    let continuation = ResponsesContinuation {
        response_id: "<dynamic:response-id>".into(),
        after_message_index: 0,
        pending_call_ids: Vec::new(),
    };

    let public_ws = to_responses_websocket_message(
        &inc_req,
        &inc_messages,
        &RequestContext {
            provider_id: "openai",
            endpoint_fingerprint: &fp,
            profile: ResponsesProfile::OpenAiPublic,
        },
        Some(&continuation),
        true,
    )
    .unwrap();
    let codex_ws = to_responses_websocket_message(
        &inc_req,
        &inc_messages,
        &RequestContext {
            provider_id: "openai",
            endpoint_fingerprint: &fp,
            profile: ResponsesProfile::CodexBeta20260206,
        },
        Some(&continuation),
        true,
    )
    .unwrap();
    let prewarm_ws = to_responses_websocket_message(
        &http_req,
        &http_messages,
        &RequestContext {
            provider_id: "openai",
            endpoint_fingerprint: &fp,
            profile: ResponsesProfile::OpenAiPublic,
        },
        None,
        false,
    )
    .unwrap();

    for (capture_id, actual) in [
        ("openai-public-ws-generate", &public_ws),
        ("codex-beta-ws-generate", &codex_ws),
        ("openai-public-ws-prewarm", &prewarm_ws),
    ] {
        let expected = find_capture(capture_id);
        assert_eq!(actual, &expected["body"], "capture {capture_id} body");
        let actual_order: Vec<&str> = actual
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let expected_order: Vec<&str> = expected["orderedBodyKeys"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            actual_order, expected_order,
            "capture {capture_id} key order"
        );
    }

    // Verify public vs codex-beta WebSocket body differences match ONLY the
    // ledger-declared `ws-stream-field` differences (`stream`, `stream_options`).
    let ws_entry = ledger["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"].as_str() == Some("ws-stream-field"))
        .expect("ws-stream-field ledger entry");
    let allowed_body_diffs: HashSet<&str> = ws_entry["allowedCaptureDifferences"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str()?.strip_prefix("$.body."))
        .collect();
    let public_obj = public_ws.as_object().unwrap();
    let codex_obj = codex_ws.as_object().unwrap();
    let all_keys: BTreeSet<&str> = public_obj
        .keys()
        .chain(codex_obj.keys())
        .map(String::as_str)
        .collect();
    for key in all_keys {
        if public_obj.get(key) != codex_obj.get(key) {
            assert!(
                allowed_body_diffs.contains(key),
                "undeclared public vs codex-beta WS body diff on key {key}"
            );
        }
    }

    // Verify zero private-identity fields from fieldClassifications appear in any emitted body.
    let private_body_keys: HashSet<&str> = captures["fieldClassifications"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["class"].as_str() == Some("private-identity"))
        .filter_map(|entry| entry["path"].as_str()?.strip_prefix("body."))
        .filter(|key| !key.contains('.'))
        .collect();
    for emitted in [&http_body, &public_ws, &codex_ws, &prewarm_ws] {
        let obj = emitted.as_object().unwrap();
        for private_key in &private_body_keys {
            assert!(
                !obj.contains_key(*private_key),
                "private field {private_key} leaked into emitted body"
            );
        }
    }
}

#[test]
fn enforces_profile_v1_matrix_across_all_six_profiles() {
    let profile_fixture = load_fixture("profile-v1.json");
    let profiles_obj = profile_fixture["profiles"].as_object().unwrap();
    let fp = responses_endpoint_fingerprint("https://api.openai.com/v1").unwrap();
    let system = vec!["system".to_owned()];
    let messages = vec![user_msg("hello")];
    let tools = vec![read_fixture_tool()];

    let matrix = [
        ("openaiPublic", ResponsesProfile::OpenAiPublic, "gpt-5.6"),
        (
            "codexHttpRelay",
            ResponsesProfile::CodexHttpRelay,
            "gpt-5.6",
        ),
        (
            "codexBeta20260206",
            ResponsesProfile::CodexBeta20260206,
            "gpt-5.6",
        ),
        (
            "mimoSubset20260730",
            ResponsesProfile::MimoSubset20260730,
            "mimo-v2.5-pro",
        ),
        (
            "deepseekSubset20260731",
            ResponsesProfile::DeepSeekSubset20260731,
            "deepseek-v4-pro",
        ),
        (
            "deepseekSubset20260819",
            ResponsesProfile::DeepSeekSubset20260819,
            "deepseek-v4-pro",
        ),
    ];

    for (fixture_key, profile, model_id) in matrix {
        let spec = &profiles_obj[fixture_key];
        assert_eq!(
            profile.supports_websocket(),
            spec["websocket"].is_object(),
            "websocket capability mismatch for {profile}"
        );
        assert_eq!(
            profile.supports_web_search(),
            spec["builtInWebSearch"].as_str() == Some("declared-tool-and-admitted-items"),
            "web search capability mismatch for {profile}"
        );
        assert_eq!(
            profile.is_reasoning_text_profile(),
            spec["reasoningItems"].as_str() == Some("plaintext"),
            "reasoning item kind mismatch for {profile}"
        );

        let model = ModelRef {
            provider: "p".into(),
            model: model_id.into(),
        };
        let req = ProviderRequest {
            id: "req_matrix",
            model: &model,
            system: &system,
            messages: &messages,
            tools: &tools,
            generation: Some(GenerationDefaults {
                max_tokens: Some(512.0),
                temperature: Some(0.2),
            }),
            reasoning_tier: Some(ReasoningTier::Max),
            web_search: true,
            project_root: None,
            cancel: None,
            on_retry: None,
        };
        let ctx = RequestContext {
            provider_id: "p",
            endpoint_fingerprint: &fp,
            profile,
        };
        let body = to_responses_body(&req, &messages, &ctx, true).unwrap();
        let obj = body.as_object().unwrap();

        let supported: HashSet<&str> = spec["supportedRequestFields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        for key in obj.keys() {
            let allowed = supported.contains(key.as_str())
                || matches!(key.as_str(), "temperature" | "max_output_tokens");
            assert!(allowed, "profile {profile} emitted unsupported field {key}");
        }
        if let Some(unsupported) = spec["unsupportedRequestFields"].as_array() {
            for field in unsupported {
                let name = field.as_str().unwrap();
                assert!(
                    !obj.contains_key(name),
                    "profile {profile} leaked forbidden subset field {name}"
                );
            }
        }

        // Verify web_search tool admission matches profile-v1.json strictly.
        let has_web_search_tool = obj["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["type"].as_str() == Some("web_search"));
        assert_eq!(
            has_web_search_tool,
            profile.supports_web_search(),
            "web_search declaration mismatch for {profile}"
        );

        // Verify codex-http-relay omits service_tier while openai-public / codex-beta send it.
        if profile == ResponsesProfile::CodexHttpRelay {
            assert!(!obj.contains_key("service_tier"));
        } else if !profile.is_stateless_http_subset() {
            assert_eq!(obj["service_tier"], "auto");
        }

        // Verify reasoning tier mapping for Max: OpenAI/Codex -> xhigh+summary, MiMo -> high, DeepSeek -> max.
        match profile {
            ResponsesProfile::OpenAiPublic
            | ResponsesProfile::CodexHttpRelay
            | ResponsesProfile::CodexBeta20260206 => {
                assert_eq!(
                    obj["reasoning"],
                    json!({ "effort": "xhigh", "summary": "auto" })
                );
            }
            ResponsesProfile::MimoSubset20260730 => {
                assert_eq!(obj["reasoning"], json!({ "effort": "high" }));
            }
            ResponsesProfile::DeepSeekSubset20260731 | ResponsesProfile::DeepSeekSubset20260819 => {
                assert_eq!(obj["reasoning"], json!({ "effort": "max" }));
            }
        }
    }
}

#[test]
fn replays_event_captures_v1_and_enforces_commit_barrier() {
    let event_fixture = load_fixture("event-captures-v1.json");
    let lifecycle_fixture = load_fixture("lifecycle-v1.json");
    assert_eq!(
        lifecycle_fixture["retry"]["maxRetriesBeforeWebSocketDowngrade"].as_u64(),
        Some(5)
    );
    assert_eq!(
        lifecycle_fixture["commitBarrier"]["vesicleSelectedBehavior"]["toolDispatchBeforeCommit"]
            .as_bool(),
        Some(false)
    );

    let fp = responses_endpoint_fingerprint("https://api.openai.com/v1").unwrap();
    let find_capture = |id: &str| -> &Value {
        event_fixture["captures"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"].as_str() == Some(id))
            .unwrap_or_else(|| panic!("missing event capture {id}"))
    };

    // 1. completed-function-call: exact call_id pairing + commit barrier + next-turn replay.
    let completed_cap = find_capture("completed-function-call");
    let completed_payloads: Vec<String> = completed_cap["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|ev| serde_json::to_string(ev).unwrap())
        .collect();
    let out = read_responses_event_payloads(
        &completed_payloads,
        &StreamContext {
            request_id: "req_cap",
            provider_id: "openai",
            model: "gpt-5.6",
            endpoint_fingerprint: &fp,
            attempt: 1,
            profile: ResponsesProfile::OpenAiPublic,
            allow_empty_output: false,
        },
        &[],
    )
    .expect("completed-function-call capture must succeed");

    let mut barrier = ProviderAttemptCommitBarrier::default();
    let mut committed = None;
    for ev in &out.events {
        match ev {
            ProviderStreamEvent::AttemptStarted { attempt } => barrier.start(*attempt).unwrap(),
            ProviderStreamEvent::ToolCallCandidate { attempt, tool_call } => {
                barrier.add_candidate(*attempt, tool_call.clone()).unwrap()
            }
            ProviderStreamEvent::Complete { attempt, response } => {
                committed = Some(barrier.commit((**response).clone(), *attempt).unwrap());
            }
            _ => {}
        }
    }
    let committed = committed.expect("attempt committed at response.completed");
    assert_eq!(
        committed.tool_calls,
        vec![ToolCall {
            id: "call_fixture".into(),
            name: "read_fixture".into(),
            arguments: "{}".into(),
        }]
    );
    let usage = committed.usage.as_ref().unwrap();
    assert_eq!(usage.input_tokens, Some(100.0));
    assert_eq!(usage.output_tokens, Some(20.0));
    assert_eq!(usage.total_tokens, Some(120.0));

    // Replaying committed native state + tool output pairs call_id cleanly.
    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
    };
    let next_messages = vec![
        VesicleMessage {
            role: MessageRole::Assistant,
            content: String::new(),
            kind: None,
            reasoning_content: None,
            thinking_blocks: None,
            tool_call_id: None,
            tool_ok: None,
            tool_calls: committed.tool_calls.clone(),
            provider_state: committed.provider_state.clone(),
            web_search: None,
            images: None,
        },
        VesicleMessage {
            role: MessageRole::Tool,
            content: "fixture output".into(),
            kind: None,
            reasoning_content: None,
            thinking_blocks: None,
            tool_call_id: Some("call_fixture".into()),
            tool_ok: Some(true),
            tool_calls: Vec::new(),
            provider_state: None,
            web_search: None,
            images: None,
        },
    ];
    let next_req = ProviderRequest {
        id: "req_next",
        model: &model,
        system: &[],
        messages: &next_messages,
        tools: &[],
        generation: None,
        reasoning_tier: None,
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: None,
    };
    let next_body = to_responses_body(
        &next_req,
        &next_messages,
        &RequestContext {
            provider_id: "openai",
            endpoint_fingerprint: &fp,
            profile: ResponsesProfile::OpenAiPublic,
        },
        true,
    )
    .unwrap();
    let input = next_body["input"].as_array().unwrap();
    assert_eq!(input.len(), 3);
    assert_eq!(input[0]["type"], "reasoning");
    assert_eq!(input[1]["type"], "function_call");
    assert_eq!(input[2], completed_cap["nextRequestInput"][0]);

    // 2. codex-http-relay-empty-terminal-output: reconstructs ONLY on codex-http-relay.
    let relay_cap = find_capture("codex-http-relay-empty-terminal-output");
    let relay_payloads: Vec<String> = relay_cap["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|ev| serde_json::to_string(ev).unwrap())
        .collect();
    let relay_ok = read_responses_event_payloads(
        &relay_payloads,
        &StreamContext {
            request_id: "req_relay",
            provider_id: "openai",
            model: "gpt-5.6",
            endpoint_fingerprint: &fp,
            attempt: 1,
            profile: ResponsesProfile::CodexHttpRelay,
            allow_empty_output: false,
        },
        &[],
    )
    .expect("codex-http-relay must reconstruct empty terminal from contiguous output_item.done");
    assert_eq!(relay_ok.response.tool_calls.len(), 2);
    assert_eq!(relay_ok.response.tool_calls[0].id, "call_relay_a");
    assert_eq!(relay_ok.response.tool_calls[1].id, "call_relay_b");

    let public_err = read_responses_event_payloads(
        &relay_payloads,
        &StreamContext {
            request_id: "req_relay",
            provider_id: "openai",
            model: "gpt-5.6",
            endpoint_fingerprint: &fp,
            attempt: 1,
            profile: ResponsesProfile::OpenAiPublic,
            allow_empty_output: false,
        },
        &[],
    )
    .err()
    .expect("openai-public must reject empty terminal output");
    assert!(
        public_err
            .message
            .contains("did not include assistant content or function calls")
    );

    // 3. codex-premature-eof-after-function-item: fails closed with zero commits.
    let eof_cap = find_capture("codex-premature-eof-after-function-item");
    let eof_payloads: Vec<String> = eof_cap["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|ev| ev["type"].as_str() != Some("premature-eof"))
        .map(|ev| serde_json::to_string(ev).unwrap())
        .collect();
    let eof_err = read_responses_event_payloads(
        &eof_payloads,
        &StreamContext {
            request_id: "req_eof",
            provider_id: "openai",
            model: "gpt-5.6",
            endpoint_fingerprint: &fp,
            attempt: 1,
            profile: ResponsesProfile::CodexHttpRelay,
            allow_empty_output: false,
        },
        &[],
    )
    .err()
    .expect("premature EOF after function_call must never commit");
    assert!(eof_err.message.contains("ended before response.completed"));
    assert!(eof_err.summarize().retryable);

    // 4. failed-incomplete-and-error-terminals: all non-completed terminals fail closed.
    let variants = find_capture("failed-incomplete-and-error-terminals")["terminalVariants"]
        .as_array()
        .unwrap();
    for variant in variants {
        let payloads = match variant["type"].as_str().unwrap() {
            "response.failed" => vec![
                json!({
                    "type": "response.failed",
                    "response": { "id": "resp_f", "status": "failed", "error": variant["error"] }
                })
                .to_string(),
            ],
            "response.incomplete" => vec![
                json!({
                    "type": "response.incomplete",
                    "response": { "id": "resp_i", "status": "incomplete", "incomplete_details": variant["incomplete_details"] }
                })
                .to_string(),
            ],
            "error" => vec![
                json!({
                    "type": "error",
                    "error": variant["error"]
                })
                .to_string(),
            ],
            "premature-eof" => vec![json!({ "type": "response.created" }).to_string()],
            other => panic!("unexpected terminal variant {other}"),
        };
        assert!(
            read_responses_event_payloads(
                &payloads,
                &StreamContext {
                    request_id: "req_term",
                    provider_id: "openai",
                    model: "gpt-5.6",
                    endpoint_fingerprint: &fp,
                    attempt: 1,
                    profile: ResponsesProfile::OpenAiPublic,
                    allow_empty_output: false,
                },
                &[],
            )
            .is_err(),
            "terminal variant {} must fail closed",
            variant["type"]
        );
    }
}
