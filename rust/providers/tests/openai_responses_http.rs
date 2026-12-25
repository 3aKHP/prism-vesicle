//! Local loopback HTTP/SSE & unary integration tests for all OpenAI Responses profiles.

mod common;

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use common::{MockResponse, MockServer, RED_PNG_BASE64};
use serde_json::{Value, json};
use vesicle_agent_loop::provider::{
    FunctionDefinition, MessageRole, ModelRef, ProviderAttemptCommitBarrier, ProviderStreamEvent,
    ToolCall, ToolDefinition, VesicleMessage,
};
use vesicle_providers::{
    AuthMethod, CancelToken, PROVIDER_NATIVE_CHECKPOINT_KIND, ProviderAdapterConfig,
    ProviderErrorKind, ProviderProtocol, ProviderRequest, ReasoningTier, ResponsesProfile,
    ResponsesTransport, RetryPolicy, create_core_provider_adapter,
    openai_responses::{
        OpenAiResponsesAdapter,
        owner::responses_endpoint_fingerprint,
        request::{RequestContext, to_responses_body},
    },
};

fn sse_event(seq: u64, payload: Value) -> String {
    let mut obj = payload.as_object().unwrap().clone();
    obj.insert("sequence_number".into(), json!(seq));
    format!("event: message\ndata: {}\n\n", Value::Object(obj))
}

fn msg(role: MessageRole, content: &str) -> VesicleMessage {
    VesicleMessage {
        role,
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

fn read_file_tool() -> ToolDefinition {
    ToolDefinition::Function {
        function: FunctionDefinition {
            name: "read_file".into(),
            description: "Read a workspace file".into(),
            parameters: json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
        },
    }
}

fn base_config(
    base_url: &str,
    api_key: &str,
    model: &str,
    profile: ResponsesProfile,
) -> ProviderAdapterConfig {
    let mut cfg = ProviderAdapterConfig::new(
        "openai",
        ProviderProtocol::OpenAiResponses,
        base_url,
        api_key,
        model,
    );
    cfg.responses_profile = Some(profile);
    cfg.responses_transport = Some(ResponsesTransport::Http);
    cfg.retry_policy = RetryPolicy {
        max_retries: 2,
        base_delay_ms: 1,
        max_delay_ms: 5,
    };
    cfg
}

#[tokio::test]
async fn openai_public_sse_and_unary_function_loop_encrypted_state_and_url_citation_web_search() {
    let turn1_chunks = [
        sse_event(
            0,
            json!({ "type": "response.created", "response": { "id": "resp_t1" } }),
        ),
        sse_event(
            1,
            json!({ "type": "response.reasoning_summary_text.delta", "delta": "checking docs" }),
        ),
        sse_event(2, json!({ "type": "response.web_search_call.in_progress" })),
        sse_event(3, json!({ "type": "response.web_search_call.searching" })),
        sse_event(4, json!({ "type": "response.web_search_call.completed" })),
        sse_event(
            5,
            json!({ "type": "response.output_text.delta", "delta": "Cited answer." }),
        ),
        sse_event(
            6,
            json!({
                "type": "response.output_text.annotation.added",
                "annotation": {
                    "type": "url_citation",
                    "url": "https://example.com/spec",
                    "title": "Example Spec",
                    "start_index": 0,
                    "end_index": 12
                }
            }),
        ),
        sse_event(
            7,
            json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 3,
                "delta": "{\"path\":\"workspace/a.md\"}"
            }),
        ),
        sse_event(
            8,
            json!({
                "type": "response.output_item.done",
                "output_index": 3,
                "item": {
                    "id": "fc_1",
                    "type": "function_call",
                    "call_id": "call_read_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"workspace/a.md\"}"
                }
            }),
        ),
        sse_event(
            9,
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_t1",
                    "status": "completed",
                    "output": [
                        {
                            "id": "rs_1",
                            "type": "reasoning",
                            "encrypted_content": "opaque-enc-blob",
                            "content": [],
                            "summary": [{ "type": "summary_text", "text": "checking docs" }]
                        },
                        {
                            "id": "ws_1",
                            "type": "web_search_call",
                            "status": "completed",
                            "action": { "type": "search", "query": "prism vesicle spec" }
                        },
                        {
                            "id": "msg_1",
                            "type": "message",
                            "role": "assistant",
                            "content": [{
                                "type": "output_text",
                                "text": "Cited answer.",
                                "annotations": [{
                                    "type": "url_citation",
                                    "url": "https://example.com/spec",
                                    "title": "Example Spec",
                                    "start_index": 0,
                                    "end_index": 12
                                }]
                            }]
                        },
                        {
                            "id": "fc_1",
                            "type": "function_call",
                            "call_id": "call_read_1",
                            "name": "read_file",
                            "arguments": "{\"path\":\"workspace/a.md\"}"
                        }
                    ],
                    "usage": {
                        "input_tokens": 120,
                        "output_tokens": 30,
                        "total_tokens": 150,
                        "input_tokens_details": { "cached_tokens": 40 },
                        "output_tokens_details": { "reasoning_tokens": 10 }
                    }
                }
            }),
        ),
    ];

    let turn2_body = json!({
        "id": "resp_t2",
        "status": "completed",
        "output": [{
            "id": "msg_2",
            "type": "message",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": "Final answer." }]
        }],
        "usage": { "input_tokens": 140, "output_tokens": 12, "total_tokens": 152 }
    });

    // Turn 3 tests fail-closed rejection on non-url_citation annotation (`file_citation`).
    let turn3_bad_annotation = [
        sse_event(
            0,
            json!({ "type": "response.created", "response": { "id": "resp_bad" } }),
        ),
        sse_event(
            1,
            json!({
                "type": "response.output_text.annotation.added",
                "annotation": { "type": "file_citation", "file_id": "file_1" }
            }),
        ),
    ];

    let server = MockServer::start(vec![
        MockResponse::sse(turn1_chunks.iter().map(String::as_str).collect()),
        MockResponse::json(200, turn2_body),
        MockResponse::sse(turn3_bad_annotation.iter().map(String::as_str).collect()),
    ])
    .await;

    let mut cfg = base_config(
        &format!("{}/v1", server.base_url),
        "sk-public-secret",
        "gpt-5.6",
        ResponsesProfile::OpenAiPublic,
    );
    cfg.vision_enabled = true;
    let adapter = create_core_provider_adapter(cfg).unwrap();

    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
    };
    let system = vec!["system prompt".to_owned()];
    let tools = vec![read_file_tool()];
    let turn1_msgs = vec![msg(MessageRole::User, "search and read")];
    let turn1_req = ProviderRequest {
        id: "req_t1",
        model: &model,
        system: &system,
        messages: &turn1_msgs,
        tools: &tools,
        generation: None,
        reasoning_tier: Some(ReasoningTier::High),
        web_search: true,
        project_root: None,
        cancel: None,
        on_retry: None,
    };

    let mut events = Vec::new();
    let resp1 = adapter
        .stream_async(&turn1_req, |ev| events.push(ev))
        .await
        .expect("turn 1 SSE succeeds");

    // Verify commit barrier invariants on emitted stream events.
    let mut barrier = ProviderAttemptCommitBarrier::default();
    let mut committed = None;
    for ev in &events {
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
    let committed = committed.expect("committed response");
    assert_eq!(committed.content, "Cited answer.");
    assert_eq!(
        committed.reasoning_content.as_deref(),
        Some("checking docs")
    );
    assert_eq!(
        committed.tool_calls,
        vec![ToolCall {
            id: "call_read_1".into(),
            name: "read_file".into(),
            arguments: "{\"path\":\"workspace/a.md\"}".into(),
        }]
    );
    let usage = committed.usage.as_ref().unwrap();
    assert_eq!(usage.context_input_tokens, Some(120.0));
    assert_eq!(usage.cache_read_input_tokens, Some(40.0));
    assert_eq!(usage.reasoning_tokens, Some(10.0));

    let web_search = committed.web_search.as_ref().expect("webSearch report");
    assert_eq!(web_search["queries"], json!(["prism vesicle spec"]));
    assert_eq!(
        web_search["citations"],
        json!([{
            "url": "https://example.com/spec",
            "title": "Example Spec",
            "startIndex": 0,
            "endIndex": 12
        }])
    );
    assert_eq!(web_search["calls"][0]["id"], "ws_1");

    let state = committed.provider_state.as_ref().expect("providerState");
    assert_eq!(state["protocol"], "openai-responses");
    assert!(
        state["endpointFingerprint"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    assert!(
        !state["endpointFingerprint"]
            .as_str()
            .unwrap()
            .contains("127.0.0.1")
    );

    // Turn 2 (unary JSON): replay native state + paired function_call_output + tool image attachment.
    let mut assistant_turn1 = msg(MessageRole::Assistant, "Cited answer.");
    assistant_turn1.tool_calls = resp1.tool_calls.clone();
    assistant_turn1.provider_state = resp1.provider_state.clone();
    assistant_turn1.web_search = resp1.web_search.clone();

    let mut tool_msg = msg(MessageRole::Tool, "{\"ok\":true}");
    tool_msg.tool_call_id = Some("call_read_1".into());
    tool_msg.images = Some(vec![json!({
        "id": "img_1",
        "mediaType": "image/png",
        "data": RED_PNG_BASE64,
        "detail": "original"
    })]);

    let turn2_msgs = vec![
        msg(MessageRole::User, "search and read"),
        assistant_turn1,
        tool_msg,
    ];
    let turn2_req = ProviderRequest {
        id: "req_t2",
        model: &model,
        system: &system,
        messages: &turn2_msgs,
        tools: &tools,
        generation: None,
        reasoning_tier: Some(ReasoningTier::Off),
        web_search: true,
        project_root: None,
        cancel: None,
        on_retry: None,
    };

    let resp2 = adapter
        .complete_async(&turn2_req)
        .await
        .expect("turn 2 unary succeeds");
    assert_eq!(resp2.content, "Final answer.");

    // Turn 3: non-url_citation annotation must fail closed on openai-public.
    let err3 = adapter
        .stream_async(&turn1_req, |_| {})
        .await
        .expect_err("file_citation annotation must fail closed");
    assert_eq!(err3.kind, ProviderErrorKind::MalformedResponse);
    assert!(
        err3.message
            .contains("Unsupported semantic Responses event")
    );

    // Verify wire captures for Turn 1 and Turn 2.
    let captured = server.captured();
    assert_eq!(captured[0].path, "/v1/responses");
    assert_eq!(captured[0].header("accept"), Some("text/event-stream"));
    assert_eq!(
        captured[0].header("authorization"),
        Some("Bearer sk-public-secret")
    );
    let body1 = captured[0].json_body();
    assert_eq!(body1["tools"][1], json!({ "type": "web_search" }));

    assert_eq!(captured[1].header("accept"), Some("application/json"));
    let body2 = captured[1].json_body();
    assert_eq!(body2["stream"], false);
    assert_eq!(body2["reasoning"], json!({ "effort": "none" }));
    let input2 = body2["input"].as_array().unwrap();
    // [user, rs_1(encrypted), ws_1, msg_1, fc_1, function_call_output, flushed user image]
    assert_eq!(input2[1]["encrypted_content"], "opaque-enc-blob");
    assert_eq!(input2[2]["type"], "web_search_call");
    assert_eq!(input2[5]["type"], "function_call_output");
    assert_eq!(input2[5]["call_id"], "call_read_1");
    assert_eq!(input2[6]["role"], "user");
    assert_eq!(input2[6]["content"][0]["type"], "input_image");
    assert_eq!(input2[6]["content"][0]["detail"], "high");

    // Verify toggling web_search OFF degrades search-coupled native batch to portable assistant projection.
    let fp = responses_endpoint_fingerprint(&format!("{}/v1", server.base_url)).unwrap();
    let off_req = ProviderRequest {
        web_search: false,
        ..turn2_req
    };
    let off_body = to_responses_body(
        &off_req,
        &turn2_msgs,
        &RequestContext {
            provider_id: "openai",
            endpoint_fingerprint: &fp,
            profile: ResponsesProfile::OpenAiPublic,
        },
        false,
    )
    .unwrap();
    let off_input = off_body["input"].as_array().unwrap();
    assert!(
        !off_input
            .iter()
            .any(|item| item["type"] == "web_search_call" || item["type"] == "reasoning")
    );
}

#[tokio::test]
async fn codex_http_relay_reconstructs_empty_and_subset_terminals_and_fails_closed_on_violations() {
    // 1. Empty terminal with declared relay diagnostics -> reconstructs from output_item.done.
    let relay_empty = [
        sse_event(0, json!({ "type": "codex.rate_limits", "limits": {} })),
        sse_event(
            1,
            json!({ "type": "codex.response.metadata", "metadata": {} }),
        ),
        sse_event(
            2,
            json!({ "type": "responsesapi.websocket_timing", "timing_metrics": {} }),
        ),
        sse_event(
            3,
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": "rs_relay",
                    "type": "reasoning",
                    "encrypted_content": "opaque",
                    "summary": [{ "type": "summary_text", "text": "planned" }]
                }
            }),
        ),
        sse_event(
            4,
            json!({
                "type": "response.output_item.done",
                "output_index": 1,
                "item": {
                    "id": "msg_relay",
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "relay ok" }]
                }
            }),
        ),
        sse_event(
            5,
            json!({
                "type": "response.completed",
                "response": { "id": "resp_r1", "status": "completed", "output": [] }
            }),
        ),
    ];

    // 2. Recursive-subset terminal output (omits id/status/phase/annotations) -> retains fuller done item.
    let relay_subset = [
        sse_event(
            0,
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": "msg_full",
                    "status": "completed",
                    "type": "message",
                    "role": "assistant",
                    "phase": "final_answer",
                    "content": [{ "type": "output_text", "annotations": [], "logprobs": [], "text": "subset ok" }]
                }
            }),
        ),
        sse_event(
            1,
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_r2",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": "subset ok" }]
                    }]
                }
            }),
        ),
    ];

    // 3. Mismatched terminal item -> fails closed.
    let relay_mismatch = [
        sse_event(
            0,
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "stream text" }]
                }
            }),
        ),
        sse_event(
            1,
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_r3",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": "different text" }]
                    }]
                }
            }),
        ),
    ];

    // 4. Non-contiguous output_index -> fails closed.
    let relay_sparse = [sse_event(
        0,
        json!({
            "type": "response.output_item.done",
            "output_index": 2,
            "item": {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "gap" }]
            }
        }),
    )];

    // 5. annotation.added -> fails closed on codex-http-relay.
    let relay_annotation = [
        sse_event(0, json!({ "type": "response.created" })),
        sse_event(
            1,
            json!({
                "type": "response.output_text.annotation.added",
                "annotation": { "type": "url_citation", "url": "https://example.com", "title": "Ex" }
            }),
        ),
    ];

    let server = MockServer::start(vec![
        MockResponse::sse(relay_empty.iter().map(String::as_str).collect()),
        MockResponse::sse(relay_subset.iter().map(String::as_str).collect()),
        MockResponse::sse(relay_mismatch.iter().map(String::as_str).collect()),
        MockResponse::sse(relay_sparse.iter().map(String::as_str).collect()),
        MockResponse::sse(relay_annotation.iter().map(String::as_str).collect()),
    ])
    .await;

    let adapter = OpenAiResponsesAdapter::new(base_config(
        &format!("{}/v1", server.base_url),
        "sk-relay",
        "gpt-5.6",
        ResponsesProfile::CodexHttpRelay,
    ))
    .unwrap()
    .with_stream_retry_backoff(1, 5);

    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
    };
    let messages = vec![msg(MessageRole::User, "hi")];
    let req = ProviderRequest {
        id: "req_relay",
        model: &model,
        system: &[],
        messages: &messages,
        tools: &[],
        generation: None,
        reasoning_tier: None,
        web_search: true,
        project_root: None,
        cancel: None,
        on_retry: None,
    };

    let r1 = adapter.stream_async(&req, |_| {}).await.unwrap();
    assert_eq!(r1.content, "relay ok");
    assert_eq!(r1.reasoning_content.as_deref(), Some("planned"));
    assert_eq!(
        r1.provider_state.as_ref().unwrap()["payload"]["outputItems"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let r2 = adapter.stream_async(&req, |_| {}).await.unwrap();
    assert_eq!(r2.content, "subset ok");
    assert_eq!(
        r2.provider_state.as_ref().unwrap()["payload"]["outputItems"][0]["id"],
        "msg_full"
    );

    let e3 = adapter.stream_async(&req, |_| {}).await.unwrap_err();
    assert!(
        e3.message
            .contains("did not match response.output_item.done Items")
    );

    let e4 = adapter.stream_async(&req, |_| {}).await.unwrap_err();
    assert!(e4.message.contains("did not match the expected index 0"));

    let e5 = adapter.stream_async(&req, |_| {}).await.unwrap_err();
    assert!(e5.message.contains("Unsupported semantic Responses event"));

    // Verify relay request omitted `service_tier` and never declared `web_search`.
    let sent = server.captured()[0].json_body();
    assert!(sent.get("service_tier").is_none());
    assert!(sent.get("tools").is_none());
}

#[tokio::test]
async fn dated_mimo_and_deepseek_subsets_enforce_constraints_auth_reasoning_and_search() {
    // 1. MiMo x-api-key + reasoning_text stream
    let mimo_ok = [
        sse_event(
            0,
            json!({ "type": "response.reasoning_text.delta", "delta": "mimo thought" }),
        ),
        sse_event(
            1,
            json!({ "type": "response.reasoning_text.done", "text": "mimo thought" }),
        ),
        sse_event(
            2,
            json!({ "type": "response.output_text.delta", "delta": "mimo answer" }),
        ),
        sse_event(
            3,
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_mimo",
                    "status": "completed",
                    "output": [
                        { "type": "reasoning", "content": [{ "type": "reasoning_text", "text": "mimo thought" }], "summary": [] },
                        { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "mimo answer" }] }
                    ]
                }
            }),
        ),
    ];
    // 2. MiMo rejects encrypted_content on reasoning item
    let mimo_bad_enc = json!({
        "id": "resp_mimo_enc",
        "status": "completed",
        "output": [
            { "type": "reasoning", "content": [{ "type": "reasoning_text", "text": "x" }], "summary": [], "encrypted_content": "forbidden" },
            { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "y" }] }
        ]
    });
    // 3. DeepSeek 2026-07-31 rejects web_search_call item
    let ds_old_bad_search = json!({
        "id": "resp_ds_old",
        "status": "completed",
        "output": [
            { "id": "ws_1", "type": "web_search_call", "status": "completed", "action": { "type": "search", "query": "q" } },
            { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "y" }] }
        ]
    });
    // 4. DeepSeek 2026-08-19 admits web_search_call + encrypted_content token + strips ws_call_id=...
    let ds_search_ok = [
        sse_event(
            0,
            json!({ "type": "response.reasoning_text.delta", "delta": "ds thought" }),
        ),
        sse_event(1, json!({ "type": "response.web_search_call.in_progress" })),
        sse_event(2, json!({ "type": "response.web_search_call.searching" })),
        sse_event(3, json!({ "type": "response.web_search_call.completed" })),
        sse_event(
            4,
            json!({ "type": "response.output_text.delta", "delta": "ds grounded" }),
        ),
        sse_event(
            5,
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_ds_search",
                    "status": "completed",
                    "output": [
                        {
                            "id": "ws_ds",
                            "type": "web_search_call",
                            "status": "in_progress",
                            "action": { "type": "search", "queries": ["deepseek docs", "ws_call_id=call_00_x"] }
                        },
                        {
                            "type": "reasoning",
                            "content": [{ "type": "reasoning_text", "text": "ds thought" }],
                            "summary": [],
                            "encrypted_content": "opaque-ds-token"
                        },
                        {
                            "type": "message",
                            "role": "assistant",
                            "content": [{ "type": "output_text", "text": "ds grounded" }]
                        }
                    ]
                }
            }),
        ),
    ];

    let server = MockServer::start(vec![
        MockResponse::sse(mimo_ok.iter().map(String::as_str).collect()),
        MockResponse::json(200, mimo_bad_enc),
        MockResponse::json(200, ds_old_bad_search),
        MockResponse::sse(ds_search_ok.iter().map(String::as_str).collect()),
    ])
    .await;

    let messages = vec![msg(MessageRole::User, "test")];

    // MiMo x-api-key success & encrypted_content rejection
    let mut mimo_cfg = base_config(
        &format!("{}/v1", server.base_url),
        "mimo-key",
        "mimo-v2.5-pro",
        ResponsesProfile::MimoSubset20260730,
    );
    mimo_cfg.auth_method = Some(AuthMethod::XApiKey);
    let mimo = OpenAiResponsesAdapter::new(mimo_cfg).unwrap();
    let mimo_model = ModelRef {
        provider: "mimo".into(),
        model: "mimo-v2.5-pro".into(),
    };
    let mimo_req = ProviderRequest {
        id: "req_mimo",
        model: &mimo_model,
        system: &[],
        messages: &messages,
        tools: &[],
        generation: None,
        reasoning_tier: Some(ReasoningTier::Max),
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: None,
    };
    let resp_mimo = mimo.stream_async(&mimo_req, |_| {}).await.unwrap();
    assert_eq!(resp_mimo.reasoning_content.as_deref(), Some("mimo thought"));
    assert_eq!(resp_mimo.content, "mimo answer");

    let err_mimo_enc = mimo.complete_async(&mimo_req).await.unwrap_err();
    assert!(
        err_mimo_enc
            .message
            .contains("unsupported MiMo reasoning content")
    );

    // DeepSeek 2026-07-31 rejects web_search_call item
    let ds_old = OpenAiResponsesAdapter::new(base_config(
        &format!("{}/v1", server.base_url),
        "ds-key",
        "deepseek-v4-pro",
        ResponsesProfile::DeepSeekSubset20260731,
    ))
    .unwrap();
    let ds_model = ModelRef {
        provider: "deepseek".into(),
        model: "deepseek-v4-pro".into(),
    };
    let ds_req = ProviderRequest {
        id: "req_ds",
        model: &ds_model,
        system: &[],
        messages: &messages,
        tools: &[],
        generation: None,
        reasoning_tier: Some(ReasoningTier::Max),
        web_search: true,
        project_root: None,
        cancel: None,
        on_retry: None,
    };
    let err_ds_old = ds_old.complete_async(&ds_req).await.unwrap_err();
    assert!(
        err_ds_old
            .message
            .contains("malformed web_search_call Item")
    );

    // DeepSeek 2026-08-19 admits search + encrypted reasoning token + strips ws_call_id=...
    let ds_search = OpenAiResponsesAdapter::new(base_config(
        &format!("{}/v1", server.base_url),
        "ds-key",
        "deepseek-v4-pro",
        ResponsesProfile::DeepSeekSubset20260819,
    ))
    .unwrap();
    let resp_ds = ds_search.stream_async(&ds_req, |_| {}).await.unwrap();
    assert_eq!(resp_ds.content, "ds grounded");
    assert_eq!(resp_ds.reasoning_content.as_deref(), Some("ds thought"));
    let ws = resp_ds
        .web_search
        .as_ref()
        .expect("deepseek webSearch report");
    assert_eq!(ws["queries"], json!(["deepseek docs"]));
    assert!(ws.get("citations").is_none());

    // Pre-network guards: bad model on DeepSeek, x-api-key outside MiMo, websocket on subset.
    let bad_ds_model = OpenAiResponsesAdapter::new(base_config(
        &format!("{}/v1", server.base_url),
        "ds-key",
        "deepseek-chat",
        ResponsesProfile::DeepSeekSubset20260819,
    ))
    .unwrap();
    assert!(
        bad_ds_model
            .complete_async(&ds_req)
            .await
            .unwrap_err()
            .message
            .contains("deepseek-v4-flash and deepseek-v4-pro")
    );

    let mut bad_auth_cfg = base_config(
        &format!("{}/v1", server.base_url),
        "k",
        "gpt-5.6",
        ResponsesProfile::OpenAiPublic,
    );
    bad_auth_cfg.auth_method = Some(AuthMethod::XApiKey);
    let bad_auth = OpenAiResponsesAdapter::new(bad_auth_cfg).unwrap();
    assert!(
        bad_auth
            .complete_async(&ds_req)
            .await
            .unwrap_err()
            .message
            .contains("x-api-key authentication requires mimo-subset-2026-07-30")
    );

    let mut bad_ws_cfg = base_config(
        &format!("{}/v1", server.base_url),
        "k",
        "mimo-v2.5-pro",
        ResponsesProfile::MimoSubset20260730,
    );
    bad_ws_cfg.responses_transport = Some(ResponsesTransport::WebSocket);
    let bad_ws = OpenAiResponsesAdapter::new(bad_ws_cfg).unwrap();
    assert!(
        bad_ws
            .stream_async(&mimo_req, |_| {})
            .await
            .unwrap_err()
            .message
            .contains("supports HTTP only")
    );

    // Check MiMo sent x-api-key and no Authorization header; DeepSeek 2026-08-19 declared web_search.
    let captured = server.captured();
    assert_eq!(captured.len(), 4);
    assert_eq!(captured[0].header("x-api-key"), Some("mimo-key"));
    assert_eq!(captured[0].header("authorization"), None);
    assert_eq!(
        captured[3].json_body()["tools"],
        json!([{ "type": "web_search" }])
    );
}

#[tokio::test]
async fn incomplete_sse_eof_retries_without_leaking_drafts_cancellation_and_secret_redaction() {
    let secret = "sk-live-secret-998877";
    let draft_eof = [
        sse_event(
            0,
            json!({ "type": "response.output_text.delta", "delta": "DISCARDED" }),
        ),
        sse_event(
            1,
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": { "type": "function_call", "call_id": "call_bad", "name": "read_file", "arguments": "{}" }
            }),
        ),
    ];
    let recovered = [
        sse_event(
            0,
            json!({ "type": "response.output_text.delta", "delta": "COMMITTED" }),
        ),
        sse_event(
            1,
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_ok",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": "COMMITTED" }]
                    }]
                }
            }),
        ),
    ];
    let fatal_failed = [sse_event(
        0,
        json!({
            "type": "response.failed",
            "response": {
                "id": "resp_fatal",
                "status": "failed",
                "error": { "code": "context_length_exceeded", "message": format!("rejected bearer {secret}") }
            }
        }),
    )];
    let slow_stream = MockResponse::sse_delayed(vec![
        (
            Duration::from_millis(20),
            r#"data: {"type":"response.output_text.delta","delta":"partial"}"#,
        ),
        (Duration::from_secs(5), "\n\n"),
    ]);

    let server = MockServer::start(vec![
        MockResponse::sse(draft_eof.iter().map(String::as_str).collect()),
        MockResponse::sse(recovered.iter().map(String::as_str).collect()),
        MockResponse::sse(fatal_failed.iter().map(String::as_str).collect()),
        slow_stream,
    ])
    .await;

    let adapter = OpenAiResponsesAdapter::new(base_config(
        &format!("{}/v1", server.base_url),
        secret,
        "gpt-5.6",
        ResponsesProfile::OpenAiPublic,
    ))
    .unwrap()
    .with_stream_retry_backoff(1, 5);

    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
    };
    let messages = vec![msg(MessageRole::User, "retry test")];
    let retries = Arc::new(AtomicUsize::new(0));
    let retries_clone = retries.clone();
    let observer: vesicle_providers::RetryObserver = Arc::new(move |_| {
        retries_clone.fetch_add(1, Ordering::SeqCst);
    });
    let req = ProviderRequest {
        id: "req_retry",
        model: &model,
        system: &[],
        messages: &messages,
        tools: &[],
        generation: None,
        reasoning_tier: None,
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: Some(&observer),
    };

    // 1. Premature EOF discards attempt 1 without emitting draft deltas or tool candidates.
    let mut events = Vec::new();
    let resp = adapter
        .stream_async(&req, |ev| events.push(ev))
        .await
        .expect("attempt 2 succeeds");
    assert_eq!(resp.content, "COMMITTED");
    assert_eq!(retries.load(Ordering::SeqCst), 1);
    assert!(matches!(
        events[0],
        ProviderStreamEvent::AttemptStarted { attempt: 1 }
    ));
    assert!(matches!(
        events[1],
        ProviderStreamEvent::AttemptDiscarded { attempt: 1 }
    ));
    assert!(matches!(
        events[2],
        ProviderStreamEvent::AttemptStarted { attempt: 2 }
    ));
    assert!(!events.iter().any(|ev| matches!(
        ev,
        ProviderStreamEvent::ContentDelta { delta } if delta == "DISCARDED"
    )));
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, ProviderStreamEvent::ToolCallCandidate { .. }))
    );

    // 2. Fatal response.failed does not retry and redacts API key secret.
    let fatal_err = adapter.stream_async(&req, |_| {}).await.unwrap_err();
    assert_eq!(fatal_err.code.as_deref(), Some("context_length_exceeded"));
    assert!(!fatal_err.message.contains(secret));
    assert!(fatal_err.message.contains("[REDACTED]"));

    // 3. Mid-stream cancellation aborts cleanly without retry or commit.
    let cancel = CancelToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        cancel_trigger.cancel();
    });
    let cancel_req = ProviderRequest {
        cancel: Some(&cancel),
        on_retry: None,
        ..req
    };
    let mut cancel_events = Vec::new();
    let cancel_err = adapter
        .stream_async(&cancel_req, |ev| cancel_events.push(ev))
        .await
        .unwrap_err();
    assert_eq!(cancel_err.kind, ProviderErrorKind::Cancelled);
    assert!(cancel_events.is_empty());
    assert_eq!(server.captured().len(), 4);
}

#[tokio::test]
async fn native_compact_checkpoint_replays_window_and_falls_back_to_portable_on_400() {
    let server = MockServer::start(vec![
        MockResponse::json(
            400,
            json!({ "error": { "message": "expired compact state" } }),
        ),
        MockResponse::json(
            200,
            json!({
                "id": "resp_portable",
                "status": "completed",
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "recovered portable" }]
                }]
            }),
        ),
    ])
    .await;

    let base_url = format!("{}/v1", server.base_url);
    let fp = responses_endpoint_fingerprint(&base_url).unwrap();
    let adapter = OpenAiResponsesAdapter::new(base_config(
        &base_url,
        "sk-compact",
        "gpt-5.6",
        ResponsesProfile::OpenAiPublic,
    ))
    .unwrap();

    let mut summary = msg(MessageRole::User, "[conversation summary]\nportable");
    summary.kind = Some("compact-summary".into());
    let mut marker = msg(MessageRole::User, "");
    marker.kind = Some(PROVIDER_NATIVE_CHECKPOINT_KIND.into());
    marker.provider_state = Some(json!({
        "version": 1,
        "protocol": "openai-responses",
        "providerId": "openai",
        "model": "gpt-5.6",
        "endpointFingerprint": fp,
        "payload": {
            "version": 1,
            "profile": "openai-public",
            "compactedInput": [
                { "type": "compaction", "encrypted_content": "expired-blob" }
            ]
        }
    }));

    let messages = vec![summary, marker, msg(MessageRole::User, "continue")];
    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
    };
    let req = ProviderRequest {
        id: "req_compact_fb",
        model: &model,
        system: &[],
        messages: &messages,
        tools: &[],
        generation: None,
        reasoning_tier: None,
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: None,
    };

    let mut events = Vec::new();
    let resp = adapter
        .stream_async(&req, |ev| events.push(ev))
        .await
        .expect("portable fallback succeeds");
    assert_eq!(resp.content, "recovered portable");
    assert!(matches!(
        events[0],
        ProviderStreamEvent::AttemptStarted { attempt: 1 }
    ));
    assert!(matches!(
        events[1],
        ProviderStreamEvent::AttemptDiscarded { attempt: 1 }
    ));
    assert!(matches!(
        events[2],
        ProviderStreamEvent::AttemptStarted { attempt: 2 }
    ));

    let captured = server.captured();
    assert_eq!(captured.len(), 2);
    assert_eq!(
        captured[0].json_body()["input"],
        json!([
            { "type": "compaction", "encrypted_content": "expired-blob" },
            { "role": "user", "content": "continue" }
        ])
    );
    assert_eq!(
        captured[1].json_body()["input"],
        json!([
            { "role": "user", "content": "[conversation summary]\nportable" },
            { "role": "user", "content": "continue" }
        ])
    );
}

#[tokio::test]
async fn pre_network_call_id_guards_and_stream_protocol_boundaries_fail_closed() {
    // 1. Pre-network call_id pairing errors must fail BEFORE any HTTP request is sent.
    let zero_io_server = MockServer::start(vec![]).await;
    let adapter_zero = OpenAiResponsesAdapter::new(base_config(
        &format!("{}/v1", zero_io_server.base_url),
        "sk-guard",
        "gpt-5.6",
        ResponsesProfile::OpenAiPublic,
    ))
    .unwrap();
    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
    };

    let make_asst_calls = |calls: Vec<ToolCall>| -> VesicleMessage {
        let mut m = msg(MessageRole::Assistant, "");
        m.tool_calls = calls;
        m
    };
    let make_tool = |id: Option<&str>, out: &str| -> VesicleMessage {
        let mut m = msg(MessageRole::Tool, out);
        m.tool_call_id = id.map(str::to_owned);
        m
    };

    let call_id_cases: Vec<(&str, Vec<VesicleMessage>, &str)> = vec![
        (
            "missing call_id on tool output",
            vec![make_tool(None, "res")],
            "missing its call_id",
        ),
        (
            "orphan function_call_output",
            vec![make_tool(Some("call_orphan"), "res")],
            "no preceding call_id call_orphan",
        ),
        (
            "duplicate tool answer",
            vec![
                make_asst_calls(vec![ToolCall {
                    id: "call_dup".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                }]),
                make_tool(Some("call_dup"), "first"),
                make_tool(Some("call_dup"), "second"),
            ],
            "answered more than once",
        ),
        (
            "unanswered function_call",
            vec![make_asst_calls(vec![ToolCall {
                id: "call_unanswered".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }])],
            "has no result",
        ),
        (
            "duplicate function_call declaration",
            vec![
                make_asst_calls(vec![
                    ToolCall {
                        id: "call_twice".into(),
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    },
                    ToolCall {
                        id: "call_twice".into(),
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    },
                ]),
                make_tool(Some("call_twice"), "res"),
            ],
            "declared more than once",
        ),
    ];

    for (label, msgs, expected_substr) in call_id_cases {
        let req = ProviderRequest {
            id: "req_guard",
            model: &model,
            system: &[],
            messages: &msgs,
            tools: &[],
            generation: None,
            reasoning_tier: None,
            web_search: false,
            project_root: None,
            cancel: None,
            on_retry: None,
        };
        let err = adapter_zero.complete_async(&req).await.unwrap_err();
        assert!(
            err.message.contains(expected_substr),
            "{label}: unexpected error '{}'",
            err.message
        );
    }
    assert!(zero_io_server.captured().is_empty());

    // 2. Stream protocol boundary violations: non-array relay output (B2),
    // sequence jump, post-terminal event, streamed-vs-terminal text mismatch,
    // and cancellation on native checkpoint must NOT trigger portable fallback (B3).
    let relay_non_array_output = [
        sse_event(
            0,
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "ok" }]
                }
            }),
        ),
        sse_event(
            1,
            json!({
                "type": "response.completed",
                "response": { "id": "resp_bad_type", "status": "completed", "output": "not-an-array" }
            }),
        ),
    ];
    let seq_jump = [
        sse_event(0, json!({ "type": "response.created" })),
        sse_event(
            2,
            json!({ "type": "response.output_text.delta", "delta": "x" }),
        ),
    ];
    let post_terminal = [
        sse_event(
            0,
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_done",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": "ok" }]
                    }]
                }
            }),
        ),
        sse_event(
            1,
            json!({ "type": "response.output_text.delta", "delta": "late" }),
        ),
    ];
    let text_mismatch = [
        sse_event(
            0,
            json!({ "type": "response.output_text.delta", "delta": "streamed" }),
        ),
        sse_event(
            1,
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_mis",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": "terminal" }]
                    }]
                }
            }),
        ),
    ];

    let server = MockServer::start(vec![
        MockResponse::sse(relay_non_array_output.iter().map(String::as_str).collect()),
        MockResponse::sse(seq_jump.iter().map(String::as_str).collect()),
        MockResponse::sse(post_terminal.iter().map(String::as_str).collect()),
        MockResponse::sse(text_mismatch.iter().map(String::as_str).collect()),
        MockResponse::Hang {
            delay: Duration::from_secs(5),
        },
    ])
    .await;

    let base_url = format!("{}/v1", server.base_url);
    let relay = OpenAiResponsesAdapter::new(base_config(
        &base_url,
        "sk-b2",
        "gpt-5.6",
        ResponsesProfile::CodexHttpRelay,
    ))
    .unwrap();
    let public = OpenAiResponsesAdapter::new(base_config(
        &base_url,
        "sk-b2",
        "gpt-5.6",
        ResponsesProfile::OpenAiPublic,
    ))
    .unwrap();
    let msgs = vec![msg(MessageRole::User, "hi")];
    let req = ProviderRequest {
        id: "req_bound",
        model: &model,
        system: &[],
        messages: &msgs,
        tools: &[],
        generation: None,
        reasoning_tier: None,
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: None,
    };

    let err_non_array = relay.stream_async(&req, |_| {}).await.unwrap_err();
    assert_eq!(err_non_array.kind, ProviderErrorKind::MalformedResponse);
    assert!(
        err_non_array
            .message
            .contains("did not include ordered output Items")
    );

    let err_jump = public.stream_async(&req, |_| {}).await.unwrap_err();
    assert!(err_jump.message.contains("sequence jumped from 1 to 2"));

    let err_post = public.stream_async(&req, |_| {}).await.unwrap_err();
    assert!(
        err_post
            .message
            .contains("after its terminal response.completed")
    );

    let err_mis = public.stream_async(&req, |_| {}).await.unwrap_err();
    assert!(
        err_mis
            .message
            .contains("Streamed output text did not match")
    );

    // Cancellation on a request with a valid native checkpoint must NOT retry with portable fallback.
    let fp = responses_endpoint_fingerprint(&base_url).unwrap();
    let mut marker = msg(MessageRole::User, "");
    marker.kind = Some(PROVIDER_NATIVE_CHECKPOINT_KIND.into());
    marker.provider_state = Some(json!({
        "version": 1,
        "protocol": "openai-responses",
        "providerId": "openai",
        "model": "gpt-5.6",
        "endpointFingerprint": fp,
        "payload": {
            "version": 1,
            "profile": "openai-public",
            "compactedInput": [{ "type": "compaction", "encrypted_content": "opaque" }]
        }
    }));
    let cancel_msgs = vec![marker, msg(MessageRole::User, "hi")];
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        trigger.cancel();
    });
    let cancel_req = ProviderRequest {
        messages: &cancel_msgs,
        cancel: Some(&cancel),
        ..req
    };
    let mut cancel_events = Vec::new();
    let err_cancel = public
        .stream_async(&cancel_req, |ev| cancel_events.push(ev))
        .await
        .unwrap_err();
    assert_eq!(err_cancel.kind, ProviderErrorKind::Cancelled);
    assert!(cancel_events.is_empty());
    assert_eq!(server.captured().len(), 5);
}
