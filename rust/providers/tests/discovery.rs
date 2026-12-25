//! Integration tests for model discovery across OpenAI-compatible, Anthropic Messages,
//! and Gemini protocols.

mod common;

use serde_json::json;
use vesicle_providers::{DiscoveryRequest, ProviderErrorKind, ProviderProtocol, discover_models};

use common::{MockResponse, MockServer};

#[tokio::test]
async fn discovers_models_across_all_three_core_protocols() {
    let server = MockServer::start(vec![
        // OpenAI /v1/models (includes duplicates + echoed secret key that must be filtered)
        MockResponse::json(
            200,
            json!({
                "data": [
                    { "id": "gpt-4.1" },
                    { "id": "deepseek-v4-flash" },
                    { "id": "gpt-4.1" },
                    { "id": "sk-echoed-secret-key" }
                ]
            }),
        ),
        // Anthropic /v1/models
        MockResponse::json(
            200,
            json!({
                "data": [
                    { "id": "claude-sonnet-4-5", "display_name": "Claude Sonnet 4.5" },
                    { "id": "claude-opus-4-1", "display_name": "Claude Opus 4.1" }
                ]
            }),
        ),
        // Gemini /v1beta/models (embedding model without generateContent must be filtered out)
        MockResponse::json(
            200,
            json!({
                "models": [
                    {
                        "name": "models/gemini-2.5-pro",
                        "displayName": "Gemini 2.5 Pro",
                        "thinking": true,
                        "supportedGenerationMethods": ["generateContent", "streamGenerateContent"]
                    },
                    {
                        "name": "models/text-embedding-004",
                        "supportedGenerationMethods": ["embedContent"]
                    }
                ]
            }),
        ),
    ])
    .await;

    // 1. OpenAI-compatible
    let openai_req = DiscoveryRequest::new(
        ProviderProtocol::OpenAiChatCompatible,
        &server.base_url,
        "sk-echoed-secret-key",
    );
    let openai = discover_models(&openai_req)
        .await
        .expect("openai discovery");
    assert_eq!(openai.models, vec!["deepseek-v4-flash", "gpt-4.1"]);
    assert!(openai.endpoint.ends_with("/v1/models"));
    assert!(openai.details[0].capabilities.is_empty());

    // 2. Anthropic Messages
    let anthropic_req = DiscoveryRequest::new(
        ProviderProtocol::AnthropicMessages,
        format!("{}/v1", server.base_url),
        "sk-ant-discover",
    );
    let anthropic = discover_models(&anthropic_req)
        .await
        .expect("anthropic discovery");
    assert_eq!(
        anthropic.models,
        vec!["claude-opus-4-1", "claude-sonnet-4-5"]
    );
    assert_eq!(
        anthropic.details[0].display_name.as_deref(),
        Some("Claude Opus 4.1")
    );
    assert!(anthropic.details[0].capabilities.is_empty());

    // 3. Gemini
    let gemini_req = DiscoveryRequest::new(
        ProviderProtocol::GeminiGenerateContent,
        format!("{}/v1beta", server.base_url),
        "AIza-discover-key",
    );
    let gemini = discover_models(&gemini_req)
        .await
        .expect("gemini discovery");
    assert_eq!(gemini.models, vec!["gemini-2.5-pro"]);
    assert_eq!(
        gemini.details[0].capabilities.get("reasoningTier"),
        Some(&true)
    );
    assert_eq!(gemini.details[0].capabilities.get("streaming"), Some(&true));
    assert_eq!(gemini.details[0].capabilities.get("tools"), None);

    let captured = server.captured();
    assert_eq!(captured.len(), 3);
    assert_eq!(captured[0].path, "/v1/models");
    assert_eq!(
        captured[0].header("authorization"),
        Some("Bearer sk-echoed-secret-key")
    );
    assert_eq!(captured[1].path, "/v1/models");
    assert_eq!(captured[1].header("x-api-key"), Some("sk-ant-discover"));
    assert_eq!(captured[2].path, "/v1beta/models");
    assert_eq!(
        captured[2].header("x-goog-api-key"),
        Some("AIza-discover-key")
    );
}

#[tokio::test]
async fn discovery_rejects_remote_plain_http_and_auth_failure() {
    let remote_http = DiscoveryRequest::new(
        ProviderProtocol::OpenAiChatCompatible,
        "http://api.example.com/v1",
        "sk-key",
    );
    let err = discover_models(&remote_http).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::InvalidRequest);
    assert!(err.message.contains("HTTPS"));

    let server = MockServer::start(vec![MockResponse::json(
        401,
        json!({ "error": { "message": "invalid api key" } }),
    )])
    .await;
    let auth_req = DiscoveryRequest::new(
        ProviderProtocol::AnthropicMessages,
        format!("{}/v1", server.base_url),
        "bad-key",
    );
    let auth_err = discover_models(&auth_req).await.unwrap_err();
    assert_eq!(auth_err.kind, ProviderErrorKind::HttpError);
    assert_eq!(auth_err.status, Some(401));
}

#[tokio::test]
async fn discovery_follows_anthropic_and_gemini_pagination_and_redacts_debug() {
    let server = MockServer::start(vec![
        MockResponse::json(
            200,
            json!({
                "data": [{ "id": "claude-page-1" }],
                "has_more": true,
                "last_id": "claude-page-1"
            }),
        ),
        MockResponse::json(
            200,
            json!({
                "data": [{ "id": "claude-page-2" }],
                "has_more": false,
                "last_id": "claude-page-2"
            }),
        ),
        MockResponse::json(
            200,
            json!({
                "models": [{ "name": "models/gemini-page-1", "supportedGenerationMethods": ["generateContent"] }],
                "nextPageToken": "tok-page-2"
            }),
        ),
        MockResponse::json(
            200,
            json!({
                "models": [{ "name": "models/gemini-page-2", "supportedGenerationMethods": ["generateContent"] }]
            }),
        ),
    ])
    .await;

    let mut ant_req = DiscoveryRequest::new(
        ProviderProtocol::AnthropicMessages,
        format!("{}/v1", server.base_url),
        "sk-ant-never-debug",
    );
    ant_req.proxy_url = Some("http://user:pass@proxy.local:8080".into());
    let debug_str = format!("{ant_req:?}");
    assert!(!debug_str.contains("sk-ant-never-debug"));
    assert!(!debug_str.contains("user:pass"));
    assert!(!debug_str.contains("proxy.local"));
    ant_req.proxy_url = None;

    let ant = discover_models(&ant_req).await.unwrap();
    assert_eq!(ant.models, vec!["claude-page-1", "claude-page-2"]);

    let gem_req = DiscoveryRequest::new(
        ProviderProtocol::GeminiGenerateContent,
        format!("{}/v1beta", server.base_url),
        "AIza-page-key",
    );
    let gem = discover_models(&gem_req).await.unwrap();
    assert_eq!(gem.models, vec!["gemini-page-1", "gemini-page-2"]);

    let captured = server.captured();
    assert_eq!(captured.len(), 4);
    assert_eq!(captured[0].path, "/v1/models");
    assert_eq!(captured[1].path, "/v1/models?after_id=claude-page-1");
    assert_eq!(captured[2].path, "/v1beta/models");
    assert_eq!(captured[3].path, "/v1beta/models?pageToken=tok-page-2");
}
