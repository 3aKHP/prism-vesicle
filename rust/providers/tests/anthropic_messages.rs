//! Integration tests for Anthropic Messages adapter: streaming & unary, thinking signature
//! preservation & Turn-2 replay, tool_use/tool_result (with is_error), cache usage,
//! vision base64 blocks, retry count header, and incomplete stream non-commit.

mod common;

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::json;
use tempfile::TempDir;
use vesicle_agent_loop::provider::{
    FunctionDefinition, MessageRole, ModelRef, ProviderAttemptCommitBarrier, ProviderStreamEvent,
    ToolDefinition, VesicleMessage,
};
use vesicle_attachments::store_attachment;
use vesicle_compact::GenerationDefaults;
use vesicle_providers::{
    ProviderAdapterConfig, ProviderErrorKind, ProviderProtocol, ProviderRequest, ReasoningTier,
    RetryPolicy, create_core_provider_adapter,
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

#[tokio::test]
async fn anthropic_stream_preserves_thinking_signature_and_replays_verbatim_on_turn_two() {
    let server = MockServer::start(vec![
        // Turn 1: SSE stream with thinking + signature_delta + redacted_thinking + tool_use + cache usage
        MockResponse::sse(vec![
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_01\",\"model\":\"claude-sonnet\",\"usage\":{\"input_tokens\":100,\"cache_creation_input_tokens\":50,\"cache_read_input_tokens\":200}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Inspecting file.\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"EqQBCgIYAhIM-cryptographic-sig-v1\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"opaque-redacted-blob\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"text_delta\",\"text\":\"Reading config.\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":3,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read_file\",\"input\":{}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":3,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"app.toml\\\"}\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":3}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":45}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ]),
        // Turn 2: Unary response after receiving replayed thinking blocks + failed tool_result
        MockResponse::json(
            200,
            json!({
                "id": "msg_02",
                "stop_reason": "end_turn",
                "content": [{ "type": "text", "text": "File was missing." }],
                "usage": { "input_tokens": 120, "output_tokens": 12 }
            }),
        ),
    ])
    .await;

    let cfg = ProviderAdapterConfig::new(
        "anthropic",
        ProviderProtocol::AnthropicMessages,
        format!("{}/v1", server.base_url),
        "sk-ant-secret-key",
        "claude-sonnet",
    );
    let adapter = create_core_provider_adapter(cfg).unwrap();
    let model = ModelRef {
        provider: "anthropic".into(),
        model: "claude-sonnet".into(),
    };
    let system = vec!["System A".to_owned(), "System B".to_owned()];
    let tools = vec![ToolDefinition::Function {
        function: FunctionDefinition {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
        },
    }];

    // Turn 1
    let turn1_messages = vec![user_message("Check app.toml")];
    let turn1_req = ProviderRequest {
        id: "turn-1",
        model: &model,
        system: &system,
        messages: &turn1_messages,
        tools: &tools,
        generation: Some(GenerationDefaults {
            max_tokens: Some(4096.0),
            temperature: None,
        }),
        reasoning_tier: Some(ReasoningTier::Medium),
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: None,
    };

    let mut events = Vec::new();
    let turn1 = adapter
        .stream_async(&turn1_req, |event| events.push(event))
        .await
        .expect("turn 1 stream succeeds");

    assert_eq!(turn1.id, "msg_01");
    assert_eq!(turn1.content, "Reading config.");
    assert_eq!(turn1.finish_reason.as_deref(), Some("tool_use"));
    assert_eq!(turn1.tool_calls.len(), 1);
    assert_eq!(turn1.tool_calls[0].id, "toolu_1");
    assert_eq!(turn1.tool_calls[0].arguments, "{\"path\":\"app.toml\"}");

    let blocks = turn1
        .thinking_blocks
        .as_ref()
        .expect("thinking blocks preserved");
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["type"], "thinking");
    assert_eq!(blocks[0]["thinking"], "Inspecting file.");
    assert_eq!(blocks[0]["signature"], "EqQBCgIYAhIM-cryptographic-sig-v1");
    assert_eq!(blocks[1]["type"], "redacted_thinking");
    assert_eq!(blocks[1]["data"], "opaque-redacted-blob");

    // Verify Anthropic cache accounting: contextInputTokens = 100 + 50 + 200 = 350.
    let usage = turn1.usage.as_ref().expect("usage present");
    assert_eq!(usage.context_input_tokens, Some(350.0));
    assert_eq!(usage.input_tokens, Some(100.0));
    assert_eq!(usage.output_tokens, Some(45.0));
    assert_eq!(usage.cache_write_input_tokens, Some(50.0));
    assert_eq!(usage.cache_read_input_tokens, Some(200.0));

    // Turn 2: Replay Turn 1 assistant message (with thinking_blocks & tool_calls) + failed tool_result
    let turn2_messages = vec![
        user_message("Check app.toml"),
        VesicleMessage {
            role: MessageRole::Assistant,
            content: turn1.content.clone(),
            kind: None,
            reasoning_content: turn1.reasoning_content.clone(),
            thinking_blocks: turn1.thinking_blocks.clone(),
            tool_call_id: None,
            tool_ok: None,
            tool_calls: turn1.tool_calls.clone(),
            provider_state: None,
            web_search: None,
            images: None,
        },
        VesicleMessage {
            role: MessageRole::Tool,
            content: "ENOENT: app.toml".into(),
            kind: None,
            reasoning_content: None,
            thinking_blocks: None,
            tool_call_id: Some("toolu_1".into()),
            tool_ok: Some(false),
            tool_calls: Vec::new(),
            provider_state: None,
            web_search: None,
            images: None,
        },
    ];

    let turn2_req = ProviderRequest {
        id: "turn-2",
        model: &model,
        system: &system,
        messages: &turn2_messages,
        tools: &tools,
        generation: Some(GenerationDefaults {
            max_tokens: Some(4096.0),
            temperature: None,
        }),
        reasoning_tier: Some(ReasoningTier::Medium),
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: None,
    };

    let turn2 = adapter.complete_async(&turn2_req).await.unwrap();
    assert_eq!(turn2.content, "File was missing.");

    let captured = server.captured();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0].path, "/v1/messages?beta=true");
    assert_eq!(captured[0].header("x-api-key"), Some("sk-ant-secret-key"));
    assert_eq!(captured[0].header("anthropic-version"), Some("2023-06-01"));

    let req1_body = captured[0].json_body();
    assert_eq!(req1_body["system"], "System A\n\nSystem B");
    assert_eq!(req1_body["thinking"]["type"], "enabled");
    assert_eq!(req1_body["thinking"]["budget_tokens"], 2048);

    // Turn 2 wire verification: thinking + signature + redacted_thinking MUST precede text & tool_use!
    let req2_body = captured[1].json_body();
    let assistant_content = req2_body["messages"][1]["content"].as_array().unwrap();
    assert_eq!(assistant_content[0]["type"], "thinking");
    assert_eq!(
        assistant_content[0]["signature"],
        "EqQBCgIYAhIM-cryptographic-sig-v1"
    );
    assert_eq!(assistant_content[1]["type"], "redacted_thinking");
    assert_eq!(assistant_content[1]["data"], "opaque-redacted-blob");
    assert_eq!(assistant_content[2]["type"], "text");
    assert_eq!(assistant_content[3]["type"], "tool_use");
    assert_eq!(assistant_content[3]["id"], "toolu_1");
    assert_eq!(assistant_content[3]["input"]["path"], "app.toml");

    // Failed tool result must carry native `is_error: true`.
    let tool_result_block = &req2_body["messages"][2]["content"][0];
    assert_eq!(tool_result_block["type"], "tool_result");
    assert_eq!(tool_result_block["tool_use_id"], "toolu_1");
    assert_eq!(tool_result_block["is_error"], true);
}

#[tokio::test]
async fn anthropic_vision_materializes_base64_and_increments_retry_header() {
    let project = TempDir::new().unwrap();
    let png_bytes = STANDARD.decode(RED_PNG_BASE64).unwrap();
    let stored = store_attachment(
        project.path(),
        &png_bytes,
        "image/png",
        "project",
        "swatch.png",
    )
    .unwrap();

    let server = MockServer::start(vec![
        MockResponse::json(500, json!({ "error": { "message": "temporary error" } })),
        MockResponse::json(
            200,
            json!({
                "id": "msg_vision",
                "stop_reason": "end_turn",
                "content": [{ "type": "text", "text": "Solid red swatch." }]
            }),
        ),
    ])
    .await;

    let mut cfg = ProviderAdapterConfig::new(
        "anthropic",
        ProviderProtocol::AnthropicMessages,
        format!("{}/v1", server.base_url),
        "sk-ant-vision",
        "claude-sonnet",
    );
    cfg.vision_enabled = true;
    cfg.retry_policy = RetryPolicy {
        max_retries: 1,
        base_delay_ms: 1,
        max_delay_ms: 10,
    };
    let adapter = create_core_provider_adapter(cfg).unwrap();

    let mut msg = user_message("What color?");
    msg.images = Some(vec![stored]);
    let messages = vec![msg];
    let model = ModelRef {
        provider: "anthropic".into(),
        model: "claude-sonnet".into(),
    };
    let req = ProviderRequest {
        id: "req-ant-vision",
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

    let response = adapter.complete_async(&req).await.unwrap();
    assert_eq!(response.content, "Solid red swatch.");

    let captured = server.captured();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0].header("x-stainless-retry-count"), Some("0"));
    assert_eq!(captured[1].header("x-stainless-retry-count"), Some("1"));

    let blocks = captured[1].json_body()["messages"][0]["content"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(blocks[2]["type"], "image");
    assert_eq!(blocks[2]["source"]["type"], "base64");
    assert_eq!(blocks[2]["source"]["media_type"], "image/png");
    assert_eq!(blocks[2]["source"]["data"], RED_PNG_BASE64);
}

#[tokio::test]
async fn anthropic_incomplete_stream_missing_message_stop_never_commits() {
    let server = MockServer::start(vec![MockResponse::sse(vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_cut\",\"model\":\"claude-sonnet\"}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_cut\",\"name\":\"read_file\",\"input\":{}}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"a\\\"}\"}}\n\n",
    ])])
    .await;

    let cfg = ProviderAdapterConfig::new(
        "anthropic",
        ProviderProtocol::AnthropicMessages,
        format!("{}/v1", server.base_url),
        "sk-ant-cut",
        "claude-sonnet",
    );
    let adapter = create_core_provider_adapter(cfg).unwrap();
    let model = ModelRef {
        provider: "anthropic".into(),
        model: "claude-sonnet".into(),
    };
    let messages = vec![user_message("go")];
    let req = ProviderRequest {
        id: "req-cut",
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
    let err = adapter
        .stream_async(&req, |event| events.push(event))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::StreamError);
    assert!(err.message.contains("message_stop"));

    let mut barrier = ProviderAttemptCommitBarrier::default();
    let mut discarded = false;
    for event in events {
        match event {
            ProviderStreamEvent::AttemptStarted { attempt } => barrier.start(attempt).unwrap(),
            ProviderStreamEvent::AttemptDiscarded { attempt } => {
                discarded = true;
                barrier.discard(attempt).unwrap();
            }
            ProviderStreamEvent::Complete { .. } => {
                panic!("incomplete Anthropic stream must never emit Complete");
            }
            _ => {}
        }
    }
    assert!(discarded);
}

#[tokio::test]
async fn anthropic_degrades_malformed_tool_args_rejects_low_thinking_budget_and_redacts_sse_error()
{
    let server = MockServer::start(vec![
        MockResponse::json(
            200,
            json!({
                "id": "msg_degraded",
                "stop_reason": "end_turn",
                "content": [{ "type": "text", "text": "Recovered from malformed history." }]
            }),
        ),
        MockResponse::sse(vec![
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"invalid x-api-key: sk-ant-secret-leak\"}}\n\n",
        ]),
    ])
    .await;

    let cfg = ProviderAdapterConfig::new(
        "anthropic",
        ProviderProtocol::AnthropicMessages,
        format!("{}/v1", server.base_url),
        "sk-ant-secret-leak",
        "claude-sonnet",
    );
    let adapter = create_core_provider_adapter(cfg).unwrap();
    let model = ModelRef {
        provider: "anthropic".into(),
        model: "claude-sonnet".into(),
    };

    // 1. max_tokens <= 1024 with reasoning tier enabled must fail before sending HTTP.
    let low_budget_messages = vec![user_message("think")];
    let low_budget_req = ProviderRequest {
        id: "req-low-budget",
        model: &model,
        system: &[],
        messages: &low_budget_messages,
        tools: &[],
        generation: Some(GenerationDefaults {
            max_tokens: Some(1024.0),
            temperature: None,
        }),
        reasoning_tier: Some(ReasoningTier::Low),
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: None,
    };
    let budget_err = adapter.complete_async(&low_budget_req).await.unwrap_err();
    assert_eq!(budget_err.kind, ProviderErrorKind::MalformedResponse);
    assert!(budget_err.message.contains("1024"));
    assert!(server.captured().is_empty());

    // 2. Malformed legacy tool-call arguments degrade to `{}` instead of throwing.
    let history = vec![
        user_message("read it"),
        VesicleMessage {
            role: MessageRole::Assistant,
            content: String::new(),
            kind: None,
            reasoning_content: None,
            thinking_blocks: None,
            tool_call_id: None,
            tool_ok: None,
            tool_calls: vec![vesicle_agent_loop::provider::ToolCall {
                id: "toolu_bad".into(),
                name: "read_file".into(),
                arguments: "{not-json".into(),
            }],
            provider_state: None,
            web_search: None,
            images: None,
        },
        VesicleMessage {
            role: MessageRole::Tool,
            content: "invalid arguments".into(),
            kind: None,
            reasoning_content: None,
            thinking_blocks: None,
            tool_call_id: Some("toolu_bad".into()),
            tool_ok: Some(false),
            tool_calls: Vec::new(),
            provider_state: None,
            web_search: None,
            images: None,
        },
    ];
    let req = ProviderRequest {
        id: "req-degraded",
        model: &model,
        system: &[],
        messages: &history,
        tools: &[],
        generation: None,
        reasoning_tier: None,
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: None,
    };
    let resp = adapter.complete_async(&req).await.unwrap();
    assert_eq!(resp.content, "Recovered from malformed history.");
    assert_eq!(
        server.captured()[0].json_body()["messages"][1]["content"][0]["input"],
        json!({})
    );

    // 3. SSE error event must redact secret values.
    let sse_err = adapter.stream_async(&req, |_| {}).await.unwrap_err();
    assert_eq!(sse_err.kind, ProviderErrorKind::StreamError);
    assert!(!sse_err.message.contains("sk-ant-secret-leak"));
    assert!(sse_err.message.contains("[REDACTED]"));
}
