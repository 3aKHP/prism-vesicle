//! Integration tests for OpenAI Chat Completions adapter wire parity, attachments,
//! commit barrier non-commit on EOF, retry with Retry-After, and host cancellation.

mod common;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::json;
use tempfile::TempDir;
use vesicle_agent_loop::provider::{
    FunctionDefinition, MessageRole, ModelRef, ProviderAdapter, ProviderAttemptCommitBarrier,
    ProviderStreamEvent, ToolDefinition, VesicleMessage, VesicleRequest,
};
use vesicle_attachments::store_attachment;
use vesicle_compact::GenerationDefaults;
use vesicle_providers::{
    CancelToken, NON_VISION_MODEL_ERROR, ProviderAdapterConfig, ProviderErrorKind,
    ProviderProtocol, ProviderRequest, ProviderRetryInfo, ReasoningTier, RetryPolicy,
    create_core_provider_adapter,
};

use common::{MockResponse, MockServer, RED_PNG_BASE64};

fn user_message(content: &str) -> VesicleMessage {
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

fn sample_tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition::Function {
            function: FunctionDefinition {
                name: "read_file".into(),
                description: "Read a file".into(),
                parameters: json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"]
                }),
            },
        },
        ToolDefinition::Function {
            function: FunctionDefinition {
                name: "list_dir".into(),
                description: "List directory".into(),
                parameters: json!({ "type": "object", "properties": {} }),
            },
        },
    ]
}

#[tokio::test]
async fn openai_chat_stream_assembles_multi_tool_calls_reasoning_and_usage() {
    let server = MockServer::start(vec![MockResponse::sse(vec![
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"delta\":{\"reasoning_content\":\"Step 1: \"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"delta\":{\"reasoning_content\":\"check files\",\"content\":\"Checking \"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"delta\":{\"content\":\"both.\",\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\"}},{\"index\":1,\"id\":\"call_b\",\"type\":\"function\",\"function\":{\"name\":\"list_dir\",\"arguments\":\"{\" }}]},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"a.txt\\\"}\"}},{\"index\":1,\"function\":{\"arguments\":\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":30,\"total_tokens\":130,\"prompt_tokens_details\":{\"cached_tokens\":40},\"completion_tokens_details\":{\"reasoning_tokens\":12}}}\n\n",
        "data: [DONE]\n\n",
    ])])
    .await;

    let mut cfg = ProviderAdapterConfig::new(
        "deepseek",
        ProviderProtocol::OpenAiChatCompatible,
        format!("{}/v1", server.base_url),
        "sk-test-secret-1234",
        "deepseek-reasoner",
    );
    cfg.default_reasoning_tier = Some(ReasoningTier::Max);
    let adapter = create_core_provider_adapter(cfg).unwrap();

    let model = ModelRef {
        provider: "deepseek".into(),
        model: "deepseek-reasoner".into(),
    };
    let system = vec!["You are concise.".to_owned()];
    let messages = vec![user_message("Inspect workspace")];
    let tools = sample_tools();
    let request = ProviderRequest {
        id: "req-1",
        model: &model,
        system: &system,
        messages: &messages,
        tools: &tools,
        generation: Some(GenerationDefaults {
            max_tokens: Some(1024.0),
            temperature: Some(0.2),
        }),
        reasoning_tier: Some(ReasoningTier::Max),
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: None,
    };

    let mut events = Vec::new();
    let response = adapter
        .stream_async(&request, |event| events.push(event))
        .await
        .expect("stream succeeds");

    // Verify commit barrier accepts the emitted sequence cleanly.
    let mut barrier = ProviderAttemptCommitBarrier::default();
    let mut committed = None;
    for event in &events {
        match event.clone() {
            ProviderStreamEvent::AttemptStarted { attempt } => barrier.start(attempt).unwrap(),
            ProviderStreamEvent::ToolCallCandidate { attempt, tool_call } => {
                barrier.add_candidate(attempt, tool_call).unwrap()
            }
            ProviderStreamEvent::AttemptDiscarded { attempt } => barrier.discard(attempt).unwrap(),
            ProviderStreamEvent::Complete { attempt, response } => {
                committed = Some(barrier.commit(*response, attempt).unwrap());
            }
            _ => {}
        }
    }
    let committed = committed.expect("attempt committed");

    assert_eq!(committed.id, "chatcmpl-1");
    assert_eq!(committed.content, "Checking both.");
    assert_eq!(
        committed.reasoning_content.as_deref(),
        Some("Step 1: check files")
    );
    assert_eq!(committed.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(committed.tool_calls.len(), 2);
    assert_eq!(committed.tool_calls[0].id, "call_a");
    assert_eq!(committed.tool_calls[0].name, "read_file");
    assert_eq!(committed.tool_calls[0].arguments, "{\"path\":\"a.txt\"}");
    assert_eq!(committed.tool_calls[1].id, "call_b");
    assert_eq!(committed.tool_calls[1].name, "list_dir");
    assert_eq!(committed.tool_calls[1].arguments, "{}");

    let usage = response.usage.expect("usage normalized");
    assert_eq!(usage.context_input_tokens, Some(100.0));
    assert_eq!(usage.input_tokens, Some(100.0));
    assert_eq!(usage.output_tokens, Some(30.0));
    assert_eq!(usage.total_tokens, Some(130.0));
    assert_eq!(usage.cache_read_input_tokens, Some(40.0));
    assert_eq!(usage.cache_hit_input_tokens, Some(40.0));
    assert_eq!(usage.reasoning_tokens, Some(12.0));
    assert_eq!(usage.effective_tokens, Some(90.0));
    assert!(usage.provider_details.is_some());

    // Verify wire request body and headers.
    let captured = server.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/v1/chat/completions");
    assert_eq!(
        captured[0].header("authorization"),
        Some("Bearer sk-test-secret-1234")
    );
    let body = captured[0].json_body();
    assert_eq!(body["thinking"]["type"], "enabled");
    assert_eq!(body["reasoning_effort"], "max");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert_eq!(body["tool_choice"], "auto");
    assert_eq!(body["max_tokens"], 1024);
}

#[tokio::test]
async fn openai_chat_unary_vision_materializes_attachment_and_enforces_vision_and_integrity() {
    let project = TempDir::new().unwrap();
    let png_bytes = STANDARD.decode(RED_PNG_BASE64).unwrap();
    let stored = store_attachment(
        project.path(),
        &png_bytes,
        "image/png",
        "project",
        "diagram.png",
    )
    .expect("store png attachment");

    let server = MockServer::start(vec![MockResponse::json(
        200,
        json!({
            "id": "chatcmpl-vision",
            "choices": [{
                "finish_reason": "stop",
                "message": { "content": "It is a red square." }
            }],
            "usage": { "prompt_tokens": 50, "completion_tokens": 10, "total_tokens": 60 }
        }),
    )])
    .await;

    let model = ModelRef {
        provider: "openai-compat".into(),
        model: "vision-model".into(),
    };
    let mut msg_with_image = user_message("Describe this");
    msg_with_image.images = Some(vec![stored.clone()]);
    let messages = vec![msg_with_image];

    // 1. Non-vision model MUST reject with explicit guidance error before sending HTTP.
    let non_vision_cfg = ProviderAdapterConfig::new(
        "openai-compat",
        ProviderProtocol::OpenAiChatCompatible,
        format!("{}/v1", server.base_url),
        "sk-vision-key",
        "vision-model",
    );
    let non_vision_adapter = create_core_provider_adapter(non_vision_cfg).unwrap();
    let req = ProviderRequest {
        id: "req-nv",
        model: &model,
        system: &[],
        messages: &messages,
        tools: &[],
        generation: None,
        reasoning_tier: None,
        web_search: false,
        project_root: Some(project.path()),
        cancel: None,
        on_retry: None,
    };
    let err = non_vision_adapter.complete_async(&req).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::InvalidRequest);
    assert_eq!(err.message, NON_VISION_MODEL_ERROR);
    assert!(server.captured().is_empty());

    // 2. Vision-enabled model materializes the attachment into a data URI.
    let mut vision_cfg = ProviderAdapterConfig::new(
        "openai-compat",
        ProviderProtocol::OpenAiChatCompatible,
        format!("{}/v1", server.base_url),
        "sk-vision-key",
        "vision-model",
    );
    vision_cfg.vision_enabled = true;
    let vision_adapter = create_core_provider_adapter(vision_cfg).unwrap();
    let resp = vision_adapter.complete_async(&req).await.unwrap();
    assert_eq!(resp.content, "It is a red square.");

    let captured = server.captured();
    assert_eq!(captured.len(), 1);
    let body = captured[0].json_body();
    let content = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(content[0]["text"], "Describe this");
    assert_eq!(content[1]["text"], "[Image #1: diagram.png]");
    assert_eq!(content[2]["type"], "image_url");
    assert_eq!(
        content[2]["image_url"]["url"],
        format!("data:image/png;base64,{RED_PNG_BASE64}")
    );

    // 3. Missing attachment file fails explicitly with attachment.read_failed.
    let rel_path = stored["path"].as_str().unwrap();
    std::fs::remove_file(project.path().join(rel_path)).unwrap();
    let missing_err = vision_adapter.complete_async(&req).await.unwrap_err();
    assert_eq!(missing_err.kind, ProviderErrorKind::InvalidRequest);
    assert_eq!(missing_err.code.as_deref(), Some("attachment.read_failed"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openai_chat_incomplete_stream_eof_discards_attempt_and_never_commits() {
    // Stream emits a tool call delta and content delta, then closes EOF WITHOUT `[DONE]`.
    let server = MockServer::start(vec![MockResponse::sse(vec![
        "data: {\"id\":\"chatcmpl-eof\",\"choices\":[{\"delta\":{\"content\":\"Partial\",\"tool_calls\":[{\"index\":0,\"id\":\"call_cut\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"x\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
    ])])
    .await;

    let cfg = ProviderAdapterConfig::new(
        "openai-compat",
        ProviderProtocol::OpenAiChatCompatible,
        format!("{}/v1", server.base_url),
        "sk-eof-key",
        "gpt-test",
    );
    let mut adapter = create_core_provider_adapter(cfg).unwrap();

    // Exercise the synchronous ProviderAdapter::stream bridge + ProviderAttemptCommitBarrier
    // from a blocking thread so the loopback mock server stays responsive.
    let (saw_discard, saw_complete, terminal_err) = tokio::task::spawn_blocking(move || {
        let model = ModelRef {
            provider: "openai-compat".into(),
            model: "gpt-test".into(),
        };
        let messages = vec![user_message("Read x")];
        let vesicle_req = VesicleRequest {
            id: "req-eof",
            model: &model,
            system: &[],
            messages: &messages,
            tools: &[],
            generation: None,
        };

        let stream = adapter.stream(&vesicle_req).expect("streaming enabled");
        let mut barrier = ProviderAttemptCommitBarrier::default();
        let mut saw_discard = false;
        let mut saw_complete = false;
        let mut terminal_err = None;

        for item in stream {
            match item {
                Ok(ProviderStreamEvent::AttemptStarted { attempt }) => {
                    barrier.start(attempt).unwrap()
                }
                Ok(ProviderStreamEvent::ToolCallCandidate { attempt, tool_call }) => {
                    barrier.add_candidate(attempt, tool_call).unwrap()
                }
                Ok(ProviderStreamEvent::AttemptDiscarded { attempt }) => {
                    saw_discard = true;
                    barrier.discard(attempt).unwrap();
                }
                Ok(ProviderStreamEvent::Complete { .. }) => {
                    saw_complete = true;
                }
                Ok(_) => {}
                Err(err) => {
                    terminal_err = Some(err);
                    break;
                }
            }
        }
        (saw_discard, saw_complete, terminal_err)
    })
    .await
    .unwrap();

    assert!(
        saw_discard,
        "incomplete stream must discard pending attempt"
    );
    assert!(!saw_complete, "incomplete stream must never commit");
    let err = terminal_err.expect("stream must report premature EOF error");
    assert!(err.contains("[DONE]"), "unexpected error: {err}");
}

#[tokio::test]
async fn openai_chat_retries_429_and_503_with_retry_after_and_does_not_retry_401() {
    let server = MockServer::start(vec![
        MockResponse::json_with_headers(
            429,
            vec![("retry-after", "0.01")],
            json!({ "error": { "message": "rate limited" } }),
        ),
        MockResponse::json(503, json!({ "error": { "message": "upstream busy" } })),
        MockResponse::json(
            200,
            json!({
                "id": "chatcmpl-ok",
                "choices": [{ "finish_reason": "stop", "message": { "content": "Recovered." } }]
            }),
        ),
        MockResponse::json(
            401,
            json!({ "error": { "message": "bad key sk-secret-must-hide" } }),
        ),
    ])
    .await;

    let observed_retries: Arc<Mutex<Vec<ProviderRetryInfo>>> = Arc::new(Mutex::new(Vec::new()));
    let observer_sink = observed_retries.clone();

    let mut cfg = ProviderAdapterConfig::new(
        "openai-compat",
        ProviderProtocol::OpenAiChatCompatible,
        format!("{}/v1", server.base_url),
        "sk-secret-must-hide",
        "gpt-test",
    );
    cfg.retry_policy = RetryPolicy {
        max_retries: 2,
        base_delay_ms: 5,
        max_delay_ms: 50,
    };
    cfg.on_retry = Some(Arc::new(move |info| {
        observer_sink.lock().unwrap().push(info);
    }));

    let adapter = create_core_provider_adapter(cfg).unwrap();
    let model = ModelRef {
        provider: "openai-compat".into(),
        model: "gpt-test".into(),
    };
    let messages = vec![user_message("hello")];
    let req = ProviderRequest {
        id: "req-retry",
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

    let response = adapter
        .complete_async(&req)
        .await
        .expect("recovers after 2 retries");
    assert_eq!(response.content, "Recovered.");
    let retries = observed_retries.lock().unwrap().clone();
    assert_eq!(retries.len(), 2);
    assert_eq!(retries[0].status, Some(429));
    assert_eq!(retries[0].delay_ms, 10); // Honored Retry-After: 0.01s
    assert_eq!(retries[1].status, Some(503));

    // Next call hits 401 -> must NOT retry and must scrub API key from error message.
    let err = adapter.complete_async(&req).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::HttpError);
    assert_eq!(err.status, Some(401));
    assert!(!err.message.contains("sk-secret-must-hide"));
    assert!(err.message.contains("[REDACTED]"));
    assert_eq!(server.captured().len(), 4);
}

#[tokio::test]
async fn openai_chat_cancel_aborts_in_flight_request_without_retrying() {
    let server = MockServer::start(vec![MockResponse::Hang {
        delay: Duration::from_secs(5),
    }])
    .await;

    let cancel = CancelToken::new();
    let mut cfg = ProviderAdapterConfig::new(
        "openai-compat",
        ProviderProtocol::OpenAiChatCompatible,
        format!("{}/v1", server.base_url),
        "sk-cancel-key",
        "gpt-test",
    );
    cfg.retry_policy = RetryPolicy {
        max_retries: 2,
        base_delay_ms: 5,
        max_delay_ms: 20,
    };
    let adapter = create_core_provider_adapter(cfg).unwrap();

    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        trigger.cancel();
    });

    let model = ModelRef {
        provider: "openai-compat".into(),
        model: "gpt-test".into(),
    };
    let messages = vec![user_message("hello")];
    let req = ProviderRequest {
        id: "req-cancel",
        model: &model,
        system: &[],
        messages: &messages,
        tools: &[],
        generation: None,
        reasoning_tier: None,
        web_search: false,
        project_root: None,
        cancel: Some(&cancel),
        on_retry: None,
    };

    let err = adapter.complete_async(&req).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Cancelled);
    assert_eq!(server.captured().len(), 1);
}

#[tokio::test]
async fn openai_chat_stream_fallback_ladder_tool_image_flush_and_sse_error_redaction() {
    let server = MockServer::start(vec![
        // 1. stream_options rejected with 400
        MockResponse::json(
            400,
            json!({ "error": { "message": "unknown field stream_options" } }),
        ),
        // 2. plain stream rejected with 400
        MockResponse::json(
            400,
            json!({ "error": { "message": "streaming unsupported" } }),
        ),
        // 3. fallback unary succeeds, returning empty reasoning_content + populated reasoning field
        MockResponse::json(
            200,
            json!({
                "id": "chatcmpl-fallback",
                "choices": [{
                    "finish_reason": "stop",
                    "message": {
                        "content": "Unary fallback ok.",
                        "reasoning_content": "",
                        "reasoning": "Fallback reasoning field"
                    }
                }]
            }),
        ),
        // 4. SSE mid-stream error echoing secret key -> must be scrubbed
        MockResponse::sse(vec![
            "data: {\"error\":{\"message\":\"rejected bearer sk-stream-leak-999\"}}\n\n",
        ]),
    ])
    .await;

    let mut cfg = ProviderAdapterConfig::new(
        "openai-compat",
        ProviderProtocol::OpenAiChatCompatible,
        format!("{}/v1", server.base_url),
        "sk-stream-leak-999",
        "gpt-test",
    );
    cfg.vision_enabled = true;
    let adapter = create_core_provider_adapter(cfg).unwrap();

    let model = ModelRef {
        provider: "openai-compat".into(),
        model: "gpt-test".into(),
    };
    let messages = vec![
        user_message("Inspect tool image"),
        VesicleMessage {
            role: MessageRole::Assistant,
            content: String::new(),
            kind: None,
            reasoning_content: None,
            thinking_blocks: None,
            tool_call_id: None,
            tool_ok: None,
            tool_calls: vec![vesicle_agent_loop::provider::ToolCall {
                id: "call_img".into(),
                name: "view_image".into(),
                arguments: "{}".into(),
            }],
            provider_state: None,
            web_search: None,
            images: None,
        },
        VesicleMessage {
            role: MessageRole::Tool,
            content: "loaded image".into(),
            kind: None,
            reasoning_content: None,
            thinking_blocks: None,
            tool_call_id: Some("call_img".into()),
            tool_ok: Some(true),
            tool_calls: Vec::new(),
            provider_state: None,
            web_search: None,
            images: Some(vec![json!({
                "id": "img_tool_1",
                "path": ".vesicle/attachments/img_tool_1.png",
                "mediaType": "image/png",
                "bytes": 81,
                "sha256": "5e032d8615fac126693f8d4a12d5008a80ff1794f43cb4982954f7c1f3d458c1",
                "source": "project",
                "sourcePath": "shot.png",
                "data": RED_PNG_BASE64
            })]),
        },
    ];
    let req = ProviderRequest {
        id: "req-fallback",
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
    let response = adapter
        .stream_async(&req, |event| events.push(event))
        .await
        .expect("fallback ladder succeeds");
    assert_eq!(response.content, "Unary fallback ok.");
    assert_eq!(
        response.reasoning_content.as_deref(),
        Some("Fallback reasoning field")
    );
    assert!(matches!(
        events.as_slice(),
        [ProviderStreamEvent::Complete { attempt: None, .. }]
    ));

    let captured = server.captured();
    assert_eq!(captured.len(), 3);
    assert_eq!(captured[0].json_body()["stream"], true);
    assert!(captured[0].json_body().get("stream_options").is_some());
    assert_eq!(captured[1].json_body()["stream"], true);
    assert!(captured[1].json_body().get("stream_options").is_none());
    assert_eq!(captured[2].json_body()["stream"], false);

    // Tool-result image must be flushed as a separate following `role: "user"` message.
    let wire_msgs = captured[2].json_body()["messages"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(wire_msgs[2]["role"], "tool");
    assert_eq!(wire_msgs[3]["role"], "user");
    assert_eq!(wire_msgs[3]["content"][1]["type"], "image_url");

    // Mid-stream SSE error must scrub secrets.
    let sse_err = adapter.stream_async(&req, |_| {}).await.unwrap_err();
    assert_eq!(sse_err.kind, ProviderErrorKind::StreamError);
    assert!(!sse_err.message.contains("sk-stream-leak-999"));
    assert!(sse_err.message.contains("[REDACTED]"));
}

#[tokio::test]
async fn proxy_407_is_terminal_and_proxy_connect_failure_sanitizes_endpoint() {
    // 1. Proxy 407 must NEVER be retried and must emit stable code `proxy_authentication_required`.
    let proxy_server = MockServer::start(vec![MockResponse::json(
        407,
        json!({ "error": { "message": "proxy auth required" } }),
    )])
    .await;

    let mut cfg = ProviderAdapterConfig::new(
        "openai-compat",
        ProviderProtocol::OpenAiChatCompatible,
        "http://upstream.invalid/v1",
        "sk-proxy-key",
        "gpt-test",
    );
    cfg.proxy_url = Some(format!(
        "http://alice:supersecretpass@127.0.0.1:{}",
        proxy_server
            .base_url
            .rsplit(':')
            .next()
            .expect("proxy port")
    ));
    cfg.retry_policy = RetryPolicy {
        max_retries: 2,
        base_delay_ms: 1,
        max_delay_ms: 5,
    };
    let adapter = create_core_provider_adapter(cfg).unwrap();
    let model = ModelRef {
        provider: "openai-compat".into(),
        model: "gpt-test".into(),
    };
    let messages = vec![user_message("hi")];
    let req = ProviderRequest {
        id: "req-407",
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

    let err_407 = adapter.complete_async(&req).await.unwrap_err();
    assert_eq!(err_407.kind, ProviderErrorKind::HttpError);
    assert_eq!(err_407.status, Some(407));
    assert_eq!(
        err_407.code.as_deref(),
        Some("proxy_authentication_required")
    );
    assert!(!err_407.retryable);
    assert!(!err_407.message.contains("supersecretpass"));
    assert_eq!(proxy_server.captured().len(), 1);

    // 2. Unreachable proxy must emit `proxy_connect_failed` without leaking proxy host/port/userinfo.
    let dead_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);

    let mut dead_cfg = ProviderAdapterConfig::new(
        "openai-compat",
        ProviderProtocol::OpenAiChatCompatible,
        "http://upstream.invalid/v1",
        "sk-proxy-key",
        "gpt-test",
    );
    dead_cfg.proxy_url = Some(format!("http://bob:hiddenpwd@127.0.0.1:{dead_port}"));
    dead_cfg.retry_policy = RetryPolicy {
        max_retries: 0,
        base_delay_ms: 1,
        max_delay_ms: 5,
    };
    let dead_adapter = create_core_provider_adapter(dead_cfg).unwrap();
    let err_conn = dead_adapter.complete_async(&req).await.unwrap_err();
    assert_eq!(err_conn.kind, ProviderErrorKind::NetworkError);
    assert_eq!(err_conn.code.as_deref(), Some("proxy_connect_failed"));
    assert!(!err_conn.message.contains("hiddenpwd"));
    assert!(!err_conn.message.contains("bob"));
    assert!(!err_conn.message.contains(&dead_port.to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_bridge_complete_works_inside_active_tokio_runtime_and_drop_cancels_stream() {
    let server = MockServer::start(vec![
        MockResponse::json(
            200,
            json!({
                "id": "chatcmpl-sync",
                "choices": [{ "finish_reason": "stop", "message": { "content": "Sync inside tokio ok" } }]
            }),
        ),
        MockResponse::sse_delayed(vec![
            (
                Duration::ZERO,
                "data: {\"id\":\"chatcmpl-drop\",\"choices\":[{\"delta\":{\"content\":\"first\"},\"finish_reason\":null}]}\n\n",
            ),
            (
                Duration::from_secs(5),
                "data: {\"id\":\"chatcmpl-drop\",\"choices\":[{\"delta\":{\"content\":\"late\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            ),
        ]),
    ])
    .await;

    let cfg = ProviderAdapterConfig::new(
        "openai-compat",
        ProviderProtocol::OpenAiChatCompatible,
        format!("{}/v1", server.base_url),
        "sk-sync-key",
        "gpt-test",
    );
    let mut adapter = create_core_provider_adapter(cfg).unwrap();
    let model = ModelRef {
        provider: "openai-compat".into(),
        model: "gpt-test".into(),
    };
    let messages = vec![user_message("hello")];
    let vesicle_req = VesicleRequest {
        id: "req-sync",
        model: &model,
        system: &[],
        messages: &messages,
        tools: &[],
        generation: None,
    };

    // Calling sync ProviderAdapter::complete directly inside an active #[tokio::test] must not panic.
    let resp = adapter
        .complete(&vesicle_req)
        .expect("sync complete succeeds");
    assert_eq!(resp.content, "Sync inside tokio ok");

    // Dropping the sync stream iterator early must cancel promptly without waiting for the 5s chunk.
    let start = std::time::Instant::now();
    {
        let mut stream = adapter.stream(&vesicle_req).expect("streaming enabled");
        let first = stream.next().unwrap().unwrap();
        assert!(matches!(first, ProviderStreamEvent::AttemptStarted { .. }));
        let second = stream.next().unwrap().unwrap();
        assert!(matches!(
            second,
            ProviderStreamEvent::ContentDelta { ref delta } if delta == "first"
        ));
    } // drop triggers cancel
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "dropping sync stream should return immediately without waiting for slow server"
    );
}

#[test]
fn prepare_provider_messages_enforces_cumulative_reference_limit_across_messages() {
    let project = TempDir::new().unwrap();
    let png_bytes = STANDARD.decode(RED_PNG_BASE64).unwrap();
    let stored = store_attachment(
        project.path(),
        &png_bytes,
        "image/png",
        "project",
        "tile.png",
    )
    .unwrap();

    // 600 references in message 1 + 600 in message 2 = 1200 > MAX_REFERENCES (1024),
    // even though each message alone is under the limit.
    let mut msg1 = user_message("batch 1");
    msg1.images = Some(vec![stored.clone(); 600]);
    let mut msg2 = user_message("batch 2");
    msg2.images = Some(vec![stored; 600]);

    let err = vesicle_providers::prepare_provider_messages(
        &[msg1, msg2],
        true,
        Some(project.path()),
        "openai-compat",
    )
    .unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::InvalidRequest);
    assert_eq!(err.code.as_deref(), Some("attachment.reference_limit"));
}
