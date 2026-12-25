//! Integration tests for Gemini `generateContent` / `streamGenerateContent` adapter:
//! thoughtSignature preservation & replay, empty/dataless part filtering, strict separation
//! of batched functionResponse Contents vs ordinary multimodal/image Contents, grounding
//! metadata (`web_search`), URL `?key=` redaction on error, and incomplete stream non-commit.

mod common;

use serde_json::json;
use vesicle_agent_loop::provider::{
    FunctionDefinition, MessageRole, ModelRef, ProviderAttemptCommitBarrier, ProviderStreamEvent,
    ToolCall, ToolDefinition, VesicleMessage,
};
use vesicle_providers::{
    ProviderAdapterConfig, ProviderErrorKind, ProviderProtocol, ProviderRequest, ReasoningTier,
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

#[tokio::test]
async fn gemini_separates_parallel_function_responses_from_multimodal_image_contents() {
    // Mirrors `tests/acceptance/provider/gemini-image-tool-result.acceptance.ts`:
    // Two parallel function calls, both tool results carrying images, followed by a user turn.
    let server = MockServer::start(vec![MockResponse::json(
        200,
        json!({
            "candidates": [{
                "finishReason": "STOP",
                "content": { "parts": [{ "text": "Both images are solid red squares." }] }
            }],
            "usageMetadata": {
                "promptTokenCount": 420,
                "candidatesTokenCount": 14,
                "totalTokenCount": 434,
                "cachedContentTokenCount": 120,
                "thoughtsTokenCount": 5
            }
        }),
    )])
    .await;

    let mut cfg = ProviderAdapterConfig::new(
        "google",
        ProviderProtocol::GeminiGenerateContent,
        format!("{}/v1beta", server.base_url),
        "AIza-test-gemini-key",
        "gemini-2.5-pro",
    );
    cfg.vision_enabled = true;
    let adapter = create_core_provider_adapter(cfg).unwrap();

    let model = ModelRef {
        provider: "google".into(),
        model: "gemini-2.5-pro".into(),
    };
    let tools = vec![
        ToolDefinition::Function {
            function: FunctionDefinition {
                name: "mcp_demo_fetch_artwork".into(),
                description: "Fetch first artwork".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
        },
        ToolDefinition::Function {
            function: FunctionDefinition {
                name: "mcp_demo_fetch_alternate_artwork".into(),
                description: "Fetch second artwork".into(),
                parameters: json!({ "type": "object", "properties": {} }),
            },
        },
    ];

    let messages = vec![
        user_message("Fetch both artworks and describe them."),
        VesicleMessage {
            role: MessageRole::Assistant,
            content: String::new(),
            kind: None,
            reasoning_content: None,
            thinking_blocks: None,
            tool_call_id: None,
            tool_ok: None,
            tool_calls: vec![
                ToolCall {
                    id: "call_mcp_img".into(),
                    name: "mcp_demo_fetch_artwork".into(),
                    arguments: "{}".into(),
                },
                ToolCall {
                    id: "call_mcp_text".into(),
                    name: "mcp_demo_fetch_alternate_artwork".into(),
                    arguments: "{}".into(),
                },
            ],
            provider_state: None,
            web_search: None,
            images: None,
        },
        VesicleMessage {
            role: MessageRole::Tool,
            content: "fetched artwork image".into(),
            kind: None,
            reasoning_content: None,
            thinking_blocks: None,
            tool_call_id: Some("call_mcp_img".into()),
            tool_ok: Some(true),
            tool_calls: Vec::new(),
            provider_state: None,
            web_search: None,
            images: Some(vec![json!({
                "id": "img_1",
                "path": ".vesicle/attachments/img_1.png",
                "mediaType": "image/png",
                "bytes": 81,
                "sha256": "5e032d8615fac126693f8d4a12d5008a80ff1794f43cb4982954f7c1f3d458c1",
                "source": "mcp",
                "sourcePath": "artwork.png",
                "data": RED_PNG_BASE64
            })]),
        },
        VesicleMessage {
            role: MessageRole::Tool,
            content: "fetched second artwork image".into(),
            kind: None,
            reasoning_content: None,
            thinking_blocks: None,
            tool_call_id: Some("call_mcp_text".into()),
            tool_ok: Some(true),
            tool_calls: Vec::new(),
            provider_state: None,
            web_search: None,
            images: Some(vec![json!({
                "id": "img_2",
                "path": ".vesicle/attachments/img_2.png",
                "mediaType": "image/png",
                "bytes": 81,
                "sha256": "5e032d8615fac126693f8d4a12d5008a80ff1794f43cb4982954f7c1f3d458c1",
                "source": "mcp",
                "sourcePath": "artwork-second.png",
                "data": RED_PNG_BASE64
            })]),
        },
        user_message("In one short sentence, what do they look like?"),
    ];

    let req = ProviderRequest {
        id: "req-gem-img",
        model: &model,
        system: &["Verify carefully.".to_owned()],
        messages: &messages,
        tools: &tools,
        generation: None,
        reasoning_tier: Some(ReasoningTier::High),
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: None,
    };

    let response = adapter.complete_async(&req).await.unwrap();
    assert_eq!(response.content, "Both images are solid red squares.");
    let usage = response.usage.expect("usage normalized");
    assert_eq!(usage.context_input_tokens, Some(420.0));
    assert_eq!(usage.cache_read_input_tokens, Some(120.0));
    assert_eq!(usage.reasoning_tokens, Some(5.0));
    assert_eq!(usage.effective_tokens, Some(314.0));

    let captured = server.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(
        captured[0].path,
        "/v1beta/models/gemini-2.5-pro:generateContent"
    );
    assert_eq!(
        captured[0].header("x-goog-api-key"),
        Some("AIza-test-gemini-key")
    );

    let body = captured[0].json_body();
    // Schema sanitization must strip unsupported JSON schema keys like `additionalProperties`.
    assert!(
        body["tools"][0]["functionDeclarations"][0]["parameters"]
            .get("additionalProperties")
            .is_none()
    );
    // Gemini 2.5 uses thinkingBudget.
    assert_eq!(
        body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        4096
    );
    assert_eq!(
        body["generationConfig"]["thinkingConfig"]["includeThoughts"],
        true
    );

    // Exact wire contract:
    // - ONE user Content holding BOTH functionResponse parts and ZERO text/inlineData parts.
    // - TWO separate ordinary user Contents holding the images.
    // - ONE final ordinary user Content holding the follow-up question.
    let contents = body["contents"].as_array().unwrap();
    let user_contents: Vec<_> = contents
        .iter()
        .filter(|entry| entry["role"] == "user")
        .collect();
    let fn_response_contents: Vec<_> = user_contents
        .iter()
        .filter(|entry| {
            entry["parts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|part| part.get("functionResponse").is_some())
        })
        .collect();
    let image_contents: Vec<_> = user_contents
        .iter()
        .filter(|entry| {
            entry["parts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|part| part.get("inlineData").is_some())
        })
        .collect();

    assert_eq!(fn_response_contents.len(), 1);
    let fn_parts = fn_response_contents[0]["parts"].as_array().unwrap();
    assert_eq!(fn_parts.len(), 2);
    assert!(
        fn_parts
            .iter()
            .all(|part| part.get("functionResponse").is_some()),
        "functionResponse Content must never mix text/inlineData parts"
    );
    assert_eq!(
        fn_parts[0]["functionResponse"]["name"],
        "mcp_demo_fetch_artwork"
    );
    assert_eq!(
        fn_parts[1]["functionResponse"]["name"],
        "mcp_demo_fetch_alternate_artwork"
    );

    assert_eq!(image_contents.len(), 2);
    for img_content in &image_contents {
        let parts = img_content["parts"].as_array().unwrap();
        assert!(
            parts
                .iter()
                .all(|part| part.get("functionResponse").is_none()),
            "image Content must not contain functionResponse parts"
        );
    }
    assert_eq!(
        user_contents.last().unwrap()["parts"][0]["text"],
        "In one short sentence, what do they look like?"
    );
}

#[tokio::test]
async fn gemini_stream_preserves_thought_signature_filters_dataless_parts_and_normalizes_web_search()
 {
    let server = MockServer::start(vec![
        // Turn 1 SSE stream: thought + thoughtSignature, bare empty part (must be dropped),
        // trailing signature-carrier empty part (must be kept!), groundingMetadata
        MockResponse::sse(vec![
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Reasoning...\",\"thought\":true,\"thoughtSignature\":\"sig-thought-1\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Grounded answer.\"},{\"text\":\"\"},{},{\"thought\":true},{\"text\":\"\",\"thoughtSignature\":\"sig-trailing\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"finishReason\":\"STOP\",\"groundingMetadata\":{\"webSearchQueries\":[\"rust edition 2024\"],\"groundingChunks\":[{\"web\":{\"uri\":\"https://doc.rust-lang.org\",\"title\":\"Rust Docs\"}}]}}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":8,\"totalTokenCount\":28}}\n\n",
        ]),
        // Turn 2 unary: verify Turn 1 parts are replayed verbatim with dataless parts stripped
        MockResponse::json(
            200,
            json!({
                "candidates": [{
                    "finishReason": "STOP",
                    "content": { "parts": [{ "text": "Confirmed." }] }
                }]
            }),
        ),
    ])
    .await;

    let cfg = ProviderAdapterConfig::new(
        "google",
        ProviderProtocol::GeminiGenerateContent,
        format!("{}/v1beta", server.base_url),
        "AIza-stream-key",
        "gemini-3-pro",
    );
    let adapter = create_core_provider_adapter(cfg).unwrap();
    let model = ModelRef {
        provider: "google".into(),
        model: "gemini-3-pro".into(),
    };

    let turn1_messages = vec![user_message("What is Rust 2024?")];
    let turn1_req = ProviderRequest {
        id: "gem-turn-1",
        model: &model,
        system: &["Be factual.".to_owned(), String::new()],
        messages: &turn1_messages,
        tools: &[],
        generation: None,
        reasoning_tier: Some(ReasoningTier::Low),
        web_search: true,
        project_root: None,
        cancel: None,
        on_retry: None,
    };

    let mut events = Vec::new();
    let turn1 = adapter
        .stream_async(&turn1_req, |event| events.push(event))
        .await
        .expect("gemini stream succeeds");

    assert_eq!(turn1.content, "Grounded answer.");
    assert_eq!(turn1.reasoning_content.as_deref(), Some("Reasoning..."));

    // Grounding metadata -> normalized web_search carrier
    let web_search = turn1.web_search.as_ref().expect("web_search normalized");
    assert_eq!(web_search["provider"], "google");
    assert_eq!(web_search["queries"], json!(["rust edition 2024"]));
    assert_eq!(
        web_search["citations"][0]["url"],
        "https://doc.rust-lang.org"
    );
    assert_eq!(web_search["citations"][0]["title"], "Rust Docs");

    // Captured thinking_blocks must drop `{"text":""}`, `{}`, `{"thought":true}`
    // while keeping `sig-thought-1`, `Grounded answer.`, and `{"text":"","thoughtSignature":"sig-trailing"}`.
    let blocks = turn1
        .thinking_blocks
        .as_ref()
        .expect("thinking blocks captured");
    assert_eq!(blocks.len(), 3);
    assert_eq!(blocks[0]["part"]["thoughtSignature"], "sig-thought-1");
    assert_eq!(blocks[1]["part"]["text"], "Grounded answer.");
    assert_eq!(blocks[2]["part"]["thoughtSignature"], "sig-trailing");

    // Also inject a legacy degenerate dataless part into Turn 2 history to verify replay-side filtering too!
    let mut turn2_blocks = blocks.clone();
    turn2_blocks.push(json!({ "type": "gemini_part", "part": {} }));
    turn2_blocks.push(json!({ "type": "gemini_part", "part": { "text": "", "thought": true } }));

    let turn2_messages = vec![
        user_message("What is Rust 2024?"),
        VesicleMessage {
            role: MessageRole::Assistant,
            content: turn1.content.clone(),
            kind: None,
            reasoning_content: turn1.reasoning_content.clone(),
            thinking_blocks: Some(turn2_blocks),
            tool_call_id: None,
            tool_ok: None,
            tool_calls: Vec::new(),
            provider_state: None,
            web_search: turn1.web_search.clone(),
            images: None,
        },
        user_message("Thanks"),
    ];

    let turn2_req = ProviderRequest {
        id: "gem-turn-2",
        model: &model,
        system: &[],
        messages: &turn2_messages,
        tools: &[],
        generation: None,
        reasoning_tier: Some(ReasoningTier::Low),
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: None,
    };

    let turn2 = adapter.complete_async(&turn2_req).await.unwrap();
    assert_eq!(turn2.content, "Confirmed.");

    let captured = server.captured();
    assert_eq!(captured.len(), 2);
    assert_eq!(
        captured[0].path,
        "/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse"
    );

    let req1 = captured[0].json_body();
    // Empty system string filtered out; googleSearch appended; gemini-3 uses thinkingLevel.
    assert_eq!(
        req1["systemInstruction"]["parts"],
        json!([{ "text": "Be factual." }])
    );
    assert_eq!(req1["tools"], json!([{ "googleSearch": {} }]));
    assert_eq!(
        req1["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "low"
    );

    // Turn 2 model parts must replay the 3 valid parts verbatim and omit the injected dataless ones.
    let replayed_parts = captured[1].json_body()["contents"][1]["parts"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(replayed_parts.len(), 3);
    assert_eq!(replayed_parts[0]["thoughtSignature"], "sig-thought-1");
    assert_eq!(replayed_parts[2]["thoughtSignature"], "sig-trailing");
}

#[tokio::test]
async fn gemini_redacts_query_key_on_error_and_incomplete_stream_never_commits() {
    let server = MockServer::start(vec![
        // 1. HTTP 403 error echoing a URL with ?key=
        MockResponse::json(
            403,
            json!({
                "error": {
                    "message": "Denied for https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent?key=AIzaLeakMe999&alt=sse"
                }
            }),
        ),
        // 2. Incomplete SSE stream without finishReason or [DONE]
        MockResponse::sse(vec![
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"fc_1\",\"name\":\"read_file\",\"args\":{\"path\":\"x\"}}}]}}]}\n\n",
        ]),
    ])
    .await;

    let cfg = ProviderAdapterConfig::new(
        "google",
        ProviderProtocol::GeminiGenerateContent,
        format!("{}/v1beta?key=AIzaLeakMe999", server.base_url),
        "AIzaHeaderSecret888",
        "gemini-2.5-pro",
    );
    let adapter = create_core_provider_adapter(cfg).unwrap();
    let model = ModelRef {
        provider: "google".into(),
        model: "gemini-2.5-pro".into(),
    };
    let messages = vec![user_message("test")];
    let req = ProviderRequest {
        id: "gem-err",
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

    let err = adapter.complete_async(&req).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::HttpError);
    assert_eq!(err.status, Some(403));
    assert!(!err.message.contains("AIzaLeakMe999"));
    assert!(!err.message.contains("AIzaHeaderSecret888"));
    assert!(err.message.contains("?key=[REDACTED]"));

    // Incomplete stream must emit AttemptDiscarded and NEVER emit Complete.
    let mut events = Vec::new();
    let stream_err = adapter
        .stream_async(&req, |event| events.push(event))
        .await
        .unwrap_err();
    assert_eq!(stream_err.kind, ProviderErrorKind::StreamError);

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
                panic!("incomplete Gemini stream must never emit Complete");
            }
            _ => {}
        }
    }
    assert!(discarded);
}

#[tokio::test]
async fn gemini_degrades_malformed_tool_args_and_redacts_sse_error_query_key() {
    let server = MockServer::start(vec![
        MockResponse::json(
            200,
            json!({
                "candidates": [{
                    "finishReason": "STOP",
                    "content": { "parts": [{ "text": "Degraded args handled." }] }
                }]
            }),
        ),
        MockResponse::sse(vec![
            "data: {\"error\":{\"message\":\"stream error at https://example.test/v1beta?key=AIzaStreamSecret777\"}}\n\n",
        ]),
    ])
    .await;

    let cfg = ProviderAdapterConfig::new(
        "google",
        ProviderProtocol::GeminiGenerateContent,
        format!("{}/v1beta", server.base_url),
        "AIzaHeaderSecret777",
        "gemini-2.5-pro",
    );
    let adapter = create_core_provider_adapter(cfg).unwrap();
    let model = ModelRef {
        provider: "google".into(),
        model: "gemini-2.5-pro".into(),
    };
    let messages = vec![
        user_message("run tool"),
        VesicleMessage {
            role: MessageRole::Assistant,
            content: String::new(),
            kind: None,
            reasoning_content: None,
            thinking_blocks: None,
            tool_call_id: None,
            tool_ok: None,
            tool_calls: vec![ToolCall {
                id: "call_bad_json".into(),
                name: "read_file".into(),
                arguments: "[1, 2, 3]".into(),
            }],
            provider_state: None,
            web_search: None,
            images: None,
        },
        VesicleMessage {
            role: MessageRole::Tool,
            content: "malformed tool args".into(),
            kind: None,
            reasoning_content: None,
            thinking_blocks: None,
            tool_call_id: Some("call_bad_json".into()),
            tool_ok: Some(false),
            tool_calls: Vec::new(),
            provider_state: None,
            web_search: None,
            images: None,
        },
    ];
    let req = ProviderRequest {
        id: "gem-degrade",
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

    let resp = adapter.complete_async(&req).await.unwrap();
    assert_eq!(resp.content, "Degraded args handled.");
    assert_eq!(
        server.captured()[0].json_body()["contents"][1]["parts"][0]["functionCall"]["args"],
        json!({})
    );

    let sse_err = adapter.stream_async(&req, |_| {}).await.unwrap_err();
    assert_eq!(sse_err.kind, ProviderErrorKind::StreamError);
    assert!(!sse_err.message.contains("AIzaStreamSecret777"));
    assert!(sse_err.message.contains("?key=[REDACTED]"));
}
